//! Storages of type `smb`: a folder in a share of a NAS (§2.2). One connection
//! per storage, made when first needed. SMB 2 and 3 only, encrypted if the NAS
//! can, or else signed; nothing here writes to the share.

use super::{clean_rel, in_order, Content, FileInfo, NameCache, Names, Provider, Remote};
use crate::disk::answers;
use crate::error::{Error, Result};
use filetag_shared::paths::normalize_dir;
use filetag_shared::SmbSettings;
use serde::{Deserialize, Serialize};
use smb2::client::connection::Connection;
use smb2::client::stream::FileReader;
use smb2::msg::create::{
    CreateDisposition, CreateRequest, CreateResponse, ImpersonationLevel, ShareAccess,
};
use smb2::msg::directory_info::parse_entries;
use smb2::msg::query_directory::{
    FileInformationClass, QueryDirectoryFlags, QueryDirectoryRequest, QueryDirectoryResponse,
};
use smb2::pack::{ReadCursor, Unpack};
use smb2::types::flags::FileAccessMask;
use smb2::types::status::NtStatus;
use smb2::types::{Command, FileId, OplockLevel};
use smb2::{ClientConfig, ErrorKind, FileAttributes, ReparseTag, SmbClient, Tree};
use std::future::Future;
use std::hash::{BuildHasher, RandomState};
use std::io::{Read, Seek, SeekFrom};
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use tokio::runtime::Handle;

/// For the TCP connection to one address.
const CONNECT: Duration = Duration::from_secs(5);
/// For each answer. A NAS may have to wake its disks first.
const ANSWER: Duration = Duration::from_secs(15);
/// How long nobody tries again after the NAS could not be reached: everyone who
/// opens a page would wait for it otherwise.
const PAUSE: Duration = Duration::from_secs(10);
/// The same after it refused the password: many of them block an address or an
/// account that keeps trying.
const REFUSED_PAUSE: Duration = Duration::from_secs(300);
/// Entries of one folder. They are held in memory to be sorted.
const MAX_ENTRIES: usize = 500_000;
/// Bytes of their paths: a NAS can give names of any length.
const MAX_LISTING: usize = 256 << 20;
/// The most one read asks for.
const PIECE: usize = 1 << 20;
/// The most one answer to a listing may hold. One credit pays for it.
const ANSWER_BYTES: u32 = 65536;
/// An entry of a listing with the item's index number, and one without
/// (MS-FSCC 2.4.22 and 2.4.8).
const WITH_IDS: FileInformationClass = FileInformationClass::FileIdBothDirectoryInformation;
const PLAIN: FileInformationClass = FileInformationClass::FileBothDirectoryInformation;

const UNREACHABLE: &str = "the NAS cannot be reached";
const REFUSED: &str = "the NAS refused the account or its password";
const NO_FOLDER: &str = "the storage's folder is not available";
const BAD_LISTING: &str = "the NAS sent a list of this folder that makes no sense";
const TOO_MANY: &str = "this folder has too many items";

/// Something that ends in time, whatever comes of it, so that a call always
/// gets on (see [`crate::disk`]) and tells what is wrong.
async fn step<T>(limited: impl Future<Output = T>) -> T {
    let done = limited.await;
    answers();
    done
}

/// One thing the NAS is asked for. The limit of `smb2` itself is no more than
/// one for silence: it waits longer while the NAS answers anything else.
async fn ask<T>(asked: impl Future<Output = smb2::Result<T>>) -> smb2::Result<T> {
    let done = step(tokio::time::timeout(ANSWER, asked)).await;
    done.unwrap_or(Err(smb2::Error::Timeout))
}

/// `storage_providers.config` → `"smb"`.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Stored {
    #[serde(flatten)]
    pub settings: SmbSettings,
    /// Encrypted with the master key.
    pub password: String,
}

/// The settings in the form they are kept in.
pub fn clean_settings(s: &SmbSettings) -> Result<SmbSettings> {
    let field = |v: &str, required: bool, why: &str| {
        let v = v.trim();
        let bad = v.len() > 255 || v.chars().any(char::is_control) || (required && v.is_empty());
        (!bad).then(|| v.to_string()).ok_or(Error::invalid(why))
    };
    let name = |v: &str, required: bool, why: &str| {
        field(v, required, why).and_then(|v| match v.contains(['/', '\\']) {
            true => Err(Error::invalid(why)),
            false => Ok(v),
        })
    };
    let host = s.host.trim().trim_start_matches('[').trim_end_matches(']');
    Ok(SmbSettings {
        host: name(host, true, "the NAS's address is missing or invalid")?,
        port: match s.port {
            0 => return Err(Error::invalid("the NAS's address is missing or invalid")),
            port => port,
        },
        share: name(&s.share, true, "the share's name is missing or invalid")?,
        folder: clean_rel(&s.folder.replace('\\', "/"))?,
        username: name(&s.username, true, "the NAS account is missing or invalid")?,
        domain: name(&s.domain, false, "the NAS account is missing or invalid")?,
    })
}

/// The whole of it, without the account, for `root_path` and the audit log.
pub fn shown(s: &SmbSettings) -> String {
    let host = match s.host.contains(':') {
        true => format!("[{}]", s.host),
        false => s.host.clone(),
    };
    let port = match s.port {
        445 => String::new(),
        port => format!(":{port}"),
    };
    let folder = match s.folder.as_str() {
        "" => String::new(),
        folder => format!("/{folder}"),
    };
    format!("smb://{host}{port}/{}{folder}", s.share)
}

/// Addresses that are never a NAS, but this machine itself or what a cloud
/// provider tells its machines, passwords included. A private network is where
/// a NAS usually is.
fn refused(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(ip) => {
            ip.is_loopback()
                || ip.is_link_local()
                || ip.is_multicast()
                || ip.is_broadcast()
                || ip.octets()[0] == 0
                // Alibaba, Oracle, Azure
                || [[100, 100, 100, 200], [192, 0, 0, 192], [168, 63, 129, 16]]
                    .contains(&ip.octets())
        }
        IpAddr::V6(ip) => {
            ip.is_loopback()
                || ip.is_unspecified()
                || ip.is_multicast()
                || ip.is_unicast_link_local()
                // AWS, Google
                || [[0xfd00, 0xec2, 0, 0, 0, 0, 0, 0x254], [0xfd20, 0xce, 0, 0, 0, 0, 0, 0x254]]
                    .contains(&ip.segments())
        }
    }
}

/// An established connection.
struct Up {
    client: SmbClient,
    tree: Arc<Tree>,
    /// It broke; the next call makes a new one.
    lost: AtomicBool,
    /// The NAS has no index numbers in its listings.
    no_ids: AtomicBool,
}

impl Up {
    fn conn(&self) -> Connection {
        self.client.connection().clone()
    }
}

#[derive(Default)]
struct Link {
    up: Option<Arc<Up>>,
    /// Not to be tried before then, and what to tell instead.
    down: Option<(Instant, &'static str)>,
}

/// A share of a NAS, for everybody who uses the storage.
pub struct Share {
    settings: SmbSettings,
    password: String,
    link: tokio::sync::Mutex<Link>,
    names: Mutex<NameCache>,
    hasher: RandomState,
}

/// What was found at a path.
struct Located {
    /// From the top of the share.
    at: String,
    /// The same in the NAS's own words, if it has any: see [`Share::named`].
    /// Not for the storage's own folder, which may well be a link.
    real: Option<String>,
    info: smb2::FileInfo,
    /// The index numbers of the folders on the way, and its own.
    ids: Vec<u64>,
}

impl Share {
    pub fn new(settings: SmbSettings, password: String) -> Self {
        Share {
            settings,
            password,
            link: Default::default(),
            names: Default::default(),
            hasher: Default::default(),
        }
    }

    async fn connect(&self) -> Result<Up, &'static str> {
        let s = &self.settings;
        let found = tokio::net::lookup_host((s.host.as_str(), s.port)).await;
        let found = found.map_err(|_| "the NAS's name cannot be found")?;
        // The very addresses that were looked at are used, not the name again:
        // it could lead elsewhere by then.
        let good: Vec<SocketAddr> = found.filter(|a| !refused(a.ip())).take(3).collect();
        if good.is_empty() {
            return Err("this address may not be used for a storage");
        }
        let mut why = UNREACHABLE;
        for addr in good {
            let mut config = ClientConfig {
                addr: addr.to_string(),
                timeout: CONNECT,
                response_timeout: Some(ANSWER),
                username: s.username.clone(),
                password: self.password.clone(),
                domain: s.domain.clone(),
                // It may refer to any other server.
                dfs_enabled: false,
                compression: false,
                require_encryption: true,
                ..Default::default()
            };
            let mut client = SmbClient::connect(config.clone()).await;
            if matches!(client, Err(smb2::Error::EncryptionRequired)) {
                // Before SMB 3, or switched off: signed only.
                config.require_encryption = false;
                client = SmbClient::connect(config).await;
            }
            let mut client = match client {
                Ok(client) => client,
                Err(e) => {
                    tracing::warn!("NAS at {addr}: {e}");
                    why = match e.kind() {
                        ErrorKind::ConnectionLost | ErrorKind::TimedOut | ErrorKind::Io => {
                            continue;
                        }
                        ErrorKind::AuthRequired | ErrorKind::GuestSessionRefused => REFUSED,
                        _ => "no protected connection to the NAS is possible (SMB 2 or later)",
                    };
                    return Err(why);
                }
            };
            if !(client.session().should_sign || client.session().should_encrypt) {
                return Err(REFUSED); // it lets in a guest instead
            }
            let tree = client.connect_share(&s.share).await.map_err(|e| {
                tracing::warn!("share {:?} of the NAS at {addr}: {e}", s.share);
                match e.kind() {
                    ErrorKind::NotFound => "the NAS has no share of this name",
                    ErrorKind::AccessDenied => "the account may not open this share",
                    _ => UNREACHABLE,
                }
            })?;
            return Ok(Up {
                client,
                tree: Arc::new(tree),
                lost: AtomicBool::new(false),
                no_ids: AtomicBool::new(false),
            });
        }
        Err(why)
    }

    async fn up(&self) -> Result<Arc<Up>> {
        // The others wait here while one connects.
        let mut link = step(self.link.lock()).await;
        let alive = |up: &&Arc<Up>| {
            !up.lost.load(Ordering::Relaxed) && !up.client.connection().is_disconnected()
        };
        if let Some(up) = link.up.as_ref().filter(alive) {
            return Ok(up.clone());
        }
        link.up = None;
        if let Some((until, why)) = link.down {
            if Instant::now() < until {
                return Err(Error::conflict(why));
            }
        }
        let made = step(tokio::time::timeout(CONNECT + ANSWER, self.connect())).await;
        match made.unwrap_or(Err(UNREACHABLE)) {
            Ok(up) => {
                let up = Arc::new(up);
                link.up = Some(up.clone());
                link.down = None;
                Ok(up)
            }
            Err(why) => {
                let pause = if why == REFUSED { REFUSED_PAUSE } else { PAUSE };
                link.down = Some((Instant::now() + pause, why));
                Err(Error::conflict(why))
            }
        }
    }

    /// Runs `op`, once more on a new connection if the old one turns out to be
    /// gone: a NAS closes those that were idle.
    async fn run<T>(&self, op: impl AsyncFn(&Arc<Up>) -> Result<T>) -> Result<T> {
        let up = self.up().await?;
        match op(&up).await {
            Err(_) if up.lost.load(Ordering::Relaxed) => op(&self.up().await?).await,
            done => done,
        }
    }

    /// What `e` means to those who asked.
    async fn failed(&self, up: &Up, e: smb2::Error) -> Error {
        match e.kind() {
            ErrorKind::NotFound
            | ErrorKind::NotADirectory
            | ErrorKind::InvalidName
            | ErrorKind::DfsReferral => Error::NotFound,
            ErrorKind::AccessDenied => {
                Error::Io(std::io::Error::new(std::io::ErrorKind::PermissionDenied, e))
            }
            ErrorKind::SharingViolation => Error::conflict("another program is using this file"),
            ErrorKind::ConnectionLost
            | ErrorKind::SessionExpired
            | ErrorKind::SignatureInvalid
            | ErrorKind::Io => {
                tracing::warn!("{}: {e}", shown(&self.settings));
                up.lost.store(true, Ordering::Relaxed);
                Error::conflict(UNREACHABLE)
            }
            ErrorKind::TimedOut => {
                tracing::warn!("{}: {e}", shown(&self.settings));
                let mut link = self.link.lock().await;
                if link.up.as_ref().is_some_and(|u| std::ptr::eq(&**u, up)) {
                    link.up = None;
                    link.down = Some((Instant::now() + PAUSE, UNREACHABLE));
                }
                Error::conflict(UNREACHABLE)
            }
            _ => Error::Io(std::io::Error::other(e)),
        }
    }

    /// The item itself, not what a link leads to.
    async fn look(&self, up: &Up, at: &str) -> Result<(smb2::FileInfo, Option<u64>)> {
        let mut conn = up.conn();
        match ask(up.tree.stat_with_identity(&mut conn, at)).await {
            // Some have no numbers and send zeros.
            Ok((info, id)) => Ok((info, id.map(|i| i.index_number).filter(|&i| i != 0))),
            Err(e) => Err(self.failed(up, e).await),
        }
    }

    /// What the NAS itself calls the item at `at`. Samba follows links and does
    /// not mention it, but this gives away those on the way (not one at the
    /// end). `None` if the NAS does not tell, as many do before SMB 3.1.1.
    async fn named(&self, up: &Up, at: &str) -> Result<Option<String>> {
        let mut conn = up.conn();
        match ask(up.tree.resolve(&mut conn, at)).await {
            Ok(found) => Ok(Some(found.path)),
            Err(e) if e.kind() == ErrorKind::Unsupported => Ok(None),
            Err(e) => Err(self.failed(up, e).await),
        }
    }

    /// Whether the folder is a link after all, which shows in what the NAS
    /// calls the `entries` it lists. One that can be asked about will do.
    async fn leads_away(
        &self,
        up: &Up,
        dir: &Located,
        entries: &[smb2::DirectoryEntry],
    ) -> Result<bool> {
        if dir.real.is_none() {
            return Ok(false);
        }
        for e in entries.iter().filter(|e| !e.is_link()).take(10) {
            match self.named(up, &format!("{}/{}", dir.at, e.name)).await {
                Err(Error::NotFound | Error::Io(_)) => continue,
                named => return Ok(!inside(&dir.real, &named?)),
            }
        }
        Ok(!entries.is_empty())
    }

    /// Everything in the open folder `folder`, which is at `at`. The first
    /// error is the NAS's, the second is what is wrong with what it sent.
    async fn listed(
        &self,
        up: &Up,
        folder: FileId,
        at: &str,
    ) -> smb2::Result<Result<Vec<smb2::DirectoryEntry>>> {
        let asked = up
            .conn()
            .params()
            .map_or(ANSWER_BYTES, |p| p.max_transact_size);
        let asked = asked.min(ANSWER_BYTES);
        let mut form = match up.no_ids.load(Ordering::Relaxed) {
            true => PLAIN,
            false => WITH_IDS,
        };
        let mut out = Vec::new();
        let (mut bytes, mut answers) = (0, 0);
        loop {
            let answer = ask(answer(up, folder, &mut form, answers == 0, asked)).await?;
            let Some(data) = answer else {
                return Ok(Ok(out));
            };
            let Some(batch) = entries(form, &data, asked as usize) else {
                tracing::warn!("{}: {BAD_LISTING}", shown(&self.settings));
                return Ok(Err(Error::invalid(BAD_LISTING)));
            };
            // One with nothing in it counts too: a NAS could send them for ever.
            answers += 1;
            bytes += batch.iter().map(|e| at.len() + e.name.len()).sum::<usize>();
            out.extend(batch);
            if out.len() > MAX_ENTRIES || answers > MAX_ENTRIES || bytes > MAX_LISTING {
                return Ok(Err(Error::invalid(TOO_MANY)));
            }
        }
    }

    /// Reads the folder `at`, last changed at the time `modified`, and
    /// remembers its names.
    async fn read(
        &self,
        up: &Up,
        at: &str,
        modified: smb2::pack::FileTime,
    ) -> Result<(Vec<smb2::DirectoryEntry>, Arc<Names>)> {
        let folder = match ask(open_folder(up, at)).await {
            Ok(folder) => folder,
            Err(e) => return Err(self.failed(up, e).await),
        };
        let listed = self.listed(up, folder, at).await;
        // The NAS keeps the folder open until it is told, or the connection
        // ends, as it soon does with a NAS that no longer answers.
        let closed = match &listed {
            Err(e) if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::ConnectionLost) => Ok(()),
            _ => ask(up.tree.close_handle(&mut up.conn(), folder)).await,
        };
        let mut out = match (listed, closed) {
            (Ok(out), Ok(())) => out?,
            (Err(e), _) | (_, Err(e)) => return Err(self.failed(up, e).await),
        };
        // What cannot be asked for by its name is left out: `.` and `..`,
        // and names that are not valid Unicode.
        out.retain(|e| !e.name.contains('/') && clean_rel(&e.name).is_ok_and(|n| n == e.name));
        let names = Arc::new(Names {
            plain: out.iter().map(|e| self.hasher.hash_one(&*e.name)).collect(),
            odd: Vec::new(),
        });
        if let Some(m) = modified.to_system_time() {
            if m.elapsed().is_ok_and(|age| age > super::SETTLED) {
                self.cache().put(Path::new(at), m, names.clone());
            }
        }
        Ok((out, names))
    }

    fn cache(&self) -> std::sync::MutexGuard<'_, NameCache> {
        self.names.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Finds what is at `clean`, one folder after another from the storage's
    /// own. A name must be spelled as its folder lists it (see
    /// [`super::entry_named`]). Asking the NAS about the one name would not do:
    /// Samba answers with the spelling in the question if its disk ignores case.
    /// Links are not followed, nor those the NAS does not call one: a folder
    /// that is also one above it, or whose items the NAS says are elsewhere.
    async fn locate(&self, up: &Up, clean: &str) -> Result<Located> {
        let at = self.settings.folder.clone();
        let (info, id) = self.look(up, &at).await.map_err(|e| match e {
            Error::NotFound => Error::conflict(NO_FOLDER),
            e => e,
        })?;
        if !info.is_directory {
            return Err(Error::conflict(NO_FOLDER));
        }
        let mut found = Located {
            at,
            real: None,
            info,
            ids: id.into_iter().collect(),
        };
        for name in clean.split('/').filter(|s| !s.is_empty()) {
            if !found.info.is_directory {
                return Err(Error::NotFound);
            }
            let modified = found.info.modified;
            let known = modified
                .to_system_time()
                .and_then(|m| self.cache().get(Path::new(&found.at), m))
                .filter(|names| names.find(name, &self.hasher).is_some());
            let names = match known {
                Some(names) => names,
                None => self.read(up, &found.at, modified).await?.1,
            };
            if names.find(name, &self.hasher).is_none() {
                return Err(Error::NotFound);
            }
            if !found.at.is_empty() {
                found.at.push('/');
            }
            found.at.push_str(name);
            let (item, real) = tokio::join!(self.look(up, &found.at), self.named(up, &found.at));
            let (info, id) = item?;
            if info.is_link() || id.is_some_and(|id| found.ids.contains(&id)) {
                return Err(Error::NotFound);
            }
            let real = real?;
            if !inside(&found.real, &real) {
                return Err(Error::NotFound);
            }
            found.real = real;
            found.info = info;
            found.ids.extend(id);
        }
        Ok(found)
    }

    async fn list(&self, up: &Up, clean: &str) -> Result<Vec<FileInfo>> {
        let dir = self.locate(up, clean).await?;
        if !dir.info.is_directory {
            return Err(Error::NotFound);
        }
        let (entries, _) = self.read(up, &dir.at, dir.info.modified).await?;
        if self.leads_away(up, &dir, &entries).await? {
            return Err(Error::NotFound);
        }
        let above = |e: &smb2::DirectoryEntry| e.index_number.is_some_and(|i| dir.ids.contains(&i));
        let slash = if clean.is_empty() { "" } else { "/" };
        let items = entries
            .iter()
            .filter(|e| !e.is_link() && !above(e))
            .map(|e| {
                let path = [clean, slash, &e.name].concat();
                to_info(path, e.is_directory, e.size, e.modified)
            });
        Ok(in_order(items.collect()))
    }

    /// `None` if the path changed meanwhile: opening follows links.
    async fn open(
        self: &Arc<Self>,
        up: &Arc<Up>,
        clean: &str,
    ) -> Result<Option<(Content, FileInfo)>> {
        let found = self.locate(up, clean).await?;
        if found.info.is_directory {
            return Err(Error::IsDir);
        }
        let reader = up.tree.open_file_reader(up.conn(), &found.at);
        let reader = match ask(reader).await {
            Ok(reader) => reader,
            Err(e) => return Err(self.failed(up, e).await),
        };
        let same = reader.resolved_path() == found.real.as_deref();
        if !same || self.locate(up, clean).await?.ids != found.ids {
            return Ok(None);
        }
        let info = to_info(clean.into(), false, reader.size(), reader.info().modified);
        let file = SmbFile {
            share: self.clone(),
            up: up.clone(),
            reader,
            at: 0,
            rt: Handle::current(),
        };
        Ok(Some((Content::Remote(Box::new(file)), info)))
    }
}

/// `at` as a request has to name it. A share that is part of a DFS wants the
/// names of the server and the share first (MS-SMB2 3.2.4.3), as `smb2` puts
/// them before the paths of its own requests.
fn wire_path(tree: &Tree, at: &str) -> String {
    let at = smb2::encode_path(at);
    match tree.is_dfs {
        true => in_dfs(&tree.server, &tree.share_name, &at),
        false => at,
    }
}

/// `server` is the address that `connect` gave, with its port.
fn in_dfs(server: &str, share: &str, at: &str) -> String {
    let host = match server.parse::<SocketAddr>() {
        Ok(addr) => addr.ip().to_string(),
        Err(_) => server.to_string(),
    };
    match at {
        "" => format!("{host}\\{share}"),
        at => format!("{host}\\{share}\\{at}"),
    }
}

/// Opens the folder `at` to list it. `smb2` has a reader for folders, but it
/// makes entries of whatever the NAS sends before anyone can look at it (see
/// [`sound`]), so the listing is asked for here, one answer at a time.
/// Nothing renews a connection in place (`auto_reconnect` is off), so what
/// was opened on it stays its own.
async fn open_folder(up: &Up, at: &str) -> smb2::Result<FileId> {
    let open = CreateRequest {
        requested_oplock_level: OplockLevel::None,
        impersonation_level: ImpersonationLevel::Impersonation,
        desired_access: FileAccessMask::new(
            FileAccessMask::FILE_READ_DATA
                | FileAccessMask::FILE_READ_ATTRIBUTES
                | FileAccessMask::SYNCHRONIZE,
        ),
        file_attributes: 0,
        share_access: ShareAccess(
            ShareAccess::FILE_SHARE_READ
                | ShareAccess::FILE_SHARE_WRITE
                | ShareAccess::FILE_SHARE_DELETE,
        ),
        create_disposition: CreateDisposition::FileOpen,
        create_options: 1, // FILE_DIRECTORY_FILE: a folder, or nothing
        name: wire_path(&up.tree, at),
        create_contexts: Vec::new(),
    };
    let (command, tree) = (Command::Create, Some(up.tree.tree_id));
    let frame = up.conn().execute(command, &open, tree).await?;
    match frame.header.status {
        NtStatus::SUCCESS => Ok(CreateResponse::unpack(&mut ReadCursor::new(&frame.body))?.file_id),
        status => Err(smb2::Error::Protocol { status, command }),
    }
}

/// The next answer to the listing of the open folder `folder`: its entries as
/// the NAS sent them, in the form `form`, or `None` after the last. It was
/// asked for no more than `asked` bytes; the first one starts from the top.
async fn answer(
    up: &Up,
    folder: FileId,
    form: &mut FileInformationClass,
    first: bool,
    asked: u32,
) -> smb2::Result<Option<Vec<u8>>> {
    let (command, tree) = (Command::QueryDirectory, Some(up.tree.tree_id));
    loop {
        let query = QueryDirectoryRequest {
            file_information_class: *form,
            flags: QueryDirectoryFlags(match first {
                true => QueryDirectoryFlags::RESTART_SCANS,
                false => 0,
            }),
            file_index: 0,
            file_id: folder,
            output_buffer_length: asked,
            file_name: "*".into(),
        };
        let frame = up.conn().execute(command, &query, tree).await?;
        match frame.header.status {
            NtStatus::SUCCESS => {
                let got = QueryDirectoryResponse::unpack(&mut ReadCursor::new(&frame.body))?;
                return Ok(Some(got.output_buffer));
            }
            NtStatus::NO_MORE_FILES => return Ok(None),
            // It has no index numbers in its listings: without them then, on
            // this connection.
            NtStatus::INVALID_INFO_CLASS | NtStatus::NOT_SUPPORTED
                if first && *form == WITH_IDS =>
            {
                up.no_ids.store(true, Ordering::Relaxed);
                *form = PLAIN;
            }
            status => return Err(smb2::Error::Protocol { status, command }),
        }
    }
}

/// Whether entries may be made of `data`, one answer to a listing that asked
/// for `asked` bytes of them, each with `fixed` bytes before its name. `smb2`
/// takes the NAS at its word for every length: of an answer of any size in
/// which an entry starts every few bytes, each with the rest of the answer as
/// its name, it makes gigabytes of names, and that is the end of the server.
/// So an answer has no more than was asked for, and every name ends in the
/// answer and before the next entry, which leaves no more names than bytes.
fn sound(data: &[u8], fixed: usize, asked: usize) -> bool {
    let number = |at: usize| u32::from_le_bytes([0, 1, 2, 3].map(|i| data[at + i])) as usize;
    if data.len() > asked {
        return false;
    }
    let mut at = 0;
    // As `smb2` goes through them: what is too short for an entry ends it.
    while data.len() - at >= fixed {
        // NextEntryOffset and FileNameLength.
        let (next, name) = (number(at), number(at + 60));
        if name % 2 != 0 || name > data.len() - at - fixed {
            return false;
        }
        if next == 0 || next > data.len() - at {
            break;
        }
        if next < fixed + name {
            return false;
        }
        at += next;
    }
    true
}

/// The entries in `data`, one answer to a listing that asked for `asked`
/// bytes of them in the form `form`. `None` if they make no sense.
fn entries(
    form: FileInformationClass,
    data: &[u8],
    asked: usize,
) -> Option<Vec<smb2::DirectoryEntry>> {
    let fixed = if form == WITH_IDS { 104 } else { 94 };
    if !sound(data, fixed, asked) {
        return None;
    }
    let entry = |e: smb2::msg::directory_info::DirectoryInfoEntry| {
        // As `smb2` makes them of its own listings.
        let attributes = FileAttributes::new(e.file_attributes);
        let mut entry = smb2::DirectoryEntry::default();
        entry.name = smb2::decode_name(&e.file_name).into_owned();
        entry.size = e.end_of_file;
        entry.is_directory = attributes.is_directory();
        entry.created = e.creation_time;
        entry.modified = e.last_write_time;
        entry.changed = e.change_time;
        entry.attributes = attributes;
        // Zero is none.
        entry.index_number = e.file_id.filter(|&id| id != 0);
        // Where the size of other items' extended attributes is.
        let tag = attributes.is_reparse_point();
        entry.reparse_tag = tag.then_some(ReparseTag(e.ea_size));
        entry
    };
    Some(
        parse_entries(form, data)
            .ok()?
            .into_iter()
            .map(entry)
            .collect(),
    )
}

/// Whether the item the NAS calls `item` is right in the folder it calls `dir`,
/// as far as it tells (see [`Share::named`]).
fn inside(dir: &Option<String>, item: &Option<String>) -> bool {
    match (dir, item) {
        (Some(dir), Some(item)) => item.rsplit_once('/').map_or("", |(d, _)| d) == dir,
        _ => true,
    }
}

/// `path` in the form of [`clean_rel`].
fn to_info(path: String, is_dir: bool, size: u64, modified: smb2::pack::FileTime) -> FileInfo {
    FileInfo {
        path: if is_dir { normalize_dir(&path) } else { path },
        is_dir,
        size: if is_dir { 0 } else { size as i64 },
        modified: super::time_of(modified.to_system_time()),
        real: None,
        via: Vec::new(),
    }
}

/// Use it on a blocking thread only.
pub struct SmbProvider {
    pub share: Arc<Share>,
}

impl Provider for SmbProvider {
    fn kind(&self) -> &'static str {
        "smb"
    }

    fn list_dir(&self, rel: &str) -> Result<Vec<FileInfo>> {
        let clean = clean_rel(rel)?;
        let list = async |up: &Arc<Up>| self.share.list(up, &clean).await;
        Handle::current().block_on(self.share.run(list))
    }

    fn stat(&self, rel: &str) -> Result<FileInfo> {
        let clean = clean_rel(rel)?;
        let stat = async |up: &Arc<Up>| {
            let i = self.share.locate(up, &clean).await?.info;
            Ok(to_info(clean.clone(), i.is_directory, i.size, i.modified))
        };
        Handle::current().block_on(self.share.run(stat))
    }

    fn open(&self, rel: &str) -> Result<(Content, FileInfo)> {
        let clean = clean_rel(rel)?;
        let open = async |up: &Arc<Up>| self.share.open(up, &clean).await;
        super::LocalProvider::retry(|| Handle::current().block_on(self.share.run(open)))
    }

    fn link(&self, _rel: &str) -> Result<Option<String>> {
        Ok(None)
    }
}

/// An open file on the NAS.
struct SmbFile {
    share: Arc<Share>,
    up: Arc<Up>,
    reader: FileReader,
    at: u64,
    rt: Handle,
}

impl Read for SmbFile {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let len = buf.len().min(PIECE);
        let got = self.rt.block_on(async {
            match ask(self.reader.read_at(self.at, len as u64)).await {
                Ok(got) => Ok(got),
                Err(e) => Err(self.share.failed(&self.up, e).await),
            }
        });
        let got = got.map_err(std::io::Error::other)?;
        let n = got.len().min(len);
        buf[..n].copy_from_slice(&got[..n]);
        self.at += n as u64;
        Ok(n)
    }
}

impl Seek for SmbFile {
    fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
        let at = match to {
            SeekFrom::Start(at) => Some(at),
            SeekFrom::End(by) => self.reader.size().checked_add_signed(by),
            SeekFrom::Current(by) => self.at.checked_add_signed(by),
        };
        self.at = at.ok_or(std::io::ErrorKind::InvalidInput)?;
        Ok(self.at)
    }
}

impl Remote for SmbFile {}

#[cfg(test)]
mod tests {
    use super::*;

    /// The names as Samba 4.19 gives them, one folder after another.
    #[test]
    fn what_a_nas_calls_elsewhere() {
        let name = |s: &str| (s != "-").then(|| s.to_string());
        for (dir, item, want) in [
            ("a/b", "a/b/c", true),
            ("a", "a/b", true),
            // a/link → ../Secret
            ("a/link", "Secret/plan.txt", false),
            ("a/link", "a/other", false),
            ("a", "a/b/c", false),
            ("a", "plan.txt", false),
            // Right in the storage's folder, or no name (impacket has them for
            // the first folder only).
            ("-", "elsewhere/a", true),
            ("a", "-", true),
        ] {
            assert_eq!(inside(&name(dir), &name(item)), want, "{dir} {item}");
        }
    }

    #[test]
    fn paths_in_a_dfs() {
        assert_eq!(in_dfs("192.0.2.7:445", "media", ""), "192.0.2.7\\media");
        let at = smb2::encode_path("Docs/a:b.pdf");
        let want = "fe80::1\\media\\Docs\\a\u{f022}b.pdf";
        assert_eq!(in_dfs("[fe80::1]:1445", "media", &at), want);
    }

    /// A listing answer of `len` bytes in which an entry starts every 8
    /// bytes, each with everything after it as its name.
    fn overlapping(len: usize, fixed: usize) -> Vec<u8> {
        let mut data = vec![0u8; len];
        for at in (0..=len - fixed).step_by(8) {
            data[at..at + 4].copy_from_slice(&8u32.to_le_bytes());
            let name = ((len - at - fixed) & !1) as u32;
            data[at + 60..at + 64].copy_from_slice(&name.to_le_bytes());
        }
        data
    }

    fn item(name: &str, id: u64) -> smb2::msg::directory_info::DirectoryInfoEntry {
        smb2::msg::directory_info::DirectoryInfoEntry {
            end_of_file: name.len() as u64,
            file_attributes: if name.ends_with('.') { 0x10 } else { 0x20 },
            file_id: Some(id),
            file_name: name.into(),
            ..Default::default()
        }
    }

    /// `smb2` 0.45 makes 2 000 entries with 12 MB of names of the first of
    /// these, 200 MB of 64 KiB and 3 GB of 256 KiB, before anything of ours
    /// sees them.
    #[test]
    fn a_listing_is_checked_before_it_is_parsed() {
        let asked = ANSWER_BYTES as usize;
        for (form, fixed) in [(WITH_IDS, 104), (PLAIN, 94)] {
            assert!(entries(form, &overlapping(16 << 10, fixed), asked).is_none());
            assert!(entries(form, &overlapping(asked, fixed), asked).is_none());
            // More than was asked for, however it looks.
            let many: Vec<_> = (0..300).map(|n| item(&format!("{n:0100}"), n)).collect();
            let long = smb2::msg::directory_info::pack_entries(form, &many).unwrap();
            assert!(long.len() > asked && long.len() < 2 * asked);
            assert!(entries(form, &long, asked).is_none());
            assert_eq!(entries(form, &long, 2 * asked).unwrap().len(), 300);

            let two = [item("first.txt", 1), item("second.txt", 2)];
            let good = smb2::msg::directory_info::pack_entries(form, &two).unwrap();
            let next = u32::from_le_bytes(good[..4].try_into().unwrap()) as usize;
            let set = |at: usize, to: usize| {
                let mut bad = good.clone();
                bad[at..at + 4].copy_from_slice(&(to as u32).to_le_bytes());
                bad
            };
            // The second entry starts in the name of the first, or in itself.
            assert!(entries(form, &set(0, fixed + 2), asked).is_none());
            assert!(entries(form, &set(0, 8), asked).is_none());
            // A name that goes on into the next entry, past the end, or ends
            // in half a character.
            assert!(entries(form, &set(60, next), asked).is_none());
            assert!(entries(form, &set(next + 60, 4096), asked).is_none());
            assert!(entries(form, &set(next + 60, u32::MAX as usize), asked).is_none());
            assert!(entries(form, &set(60, 17), asked).is_none());
            // Nothing is made of what is after the last entry.
            let mut padded = good.clone();
            padded.resize(good.len() + 50, 0);
            assert_eq!(entries(form, &padded, asked).unwrap().len(), 2);
            assert_eq!(entries(form, &set(next, 4096), asked).unwrap().len(), 2);
        }
    }

    #[test]
    fn what_a_nas_lists() {
        let asked = ANSWER_BYTES as usize;
        let names = [".", "..", "「夜」 100%.txt", "a\u{f026}b", "𝄞.flac", "x"];
        let items: Vec<_> = (1..).zip(names).map(|(n, name)| item(name, n)).collect();
        for form in [WITH_IDS, PLAIN] {
            let data = smb2::msg::directory_info::pack_entries(form, &items).unwrap();
            let got = entries(form, &data, asked).unwrap();
            let got_names: Vec<_> = got.iter().map(|e| e.name.as_str()).collect();
            // A backslash in a name comes as a character of its own.
            assert_eq!(
                got_names,
                [".", "..", "「夜」 100%.txt", "a\\b", "𝄞.flac", "x"]
            );
            assert!(got[0].is_directory && !got[2].is_directory);
            assert_eq!(got[2].size, names[2].len() as u64);
            let id = (form == WITH_IDS).then_some(3);
            assert_eq!(got[2].index_number, id);
            // As much as fits in an answer.
            let name = "名".repeat(40);
            let (mut full, mut last, mut n) = (Vec::new(), 0, 0);
            loop {
                let next = [item(&format!("{name}{n:05}"), 9)];
                let mut next = smb2::msg::directory_info::pack_entries(form, &next).unwrap();
                next.resize(next.len().next_multiple_of(8), 0);
                if full.len() + next.len() > asked {
                    break;
                }
                let len = next.len() as u32;
                next[..4].copy_from_slice(&len.to_le_bytes());
                last = full.len();
                full.extend(next);
                n += 1;
            }
            full[last..last + 4].fill(0);
            assert!(n > 300 && full.len() > asked - 200);
            let got = entries(form, &full, asked).unwrap();
            assert_eq!(got.len(), n);
            assert_eq!(got[n - 1].name, format!("{name}{:05}", n - 1));
            assert_eq!(entries(form, &[], asked).unwrap().len(), 0);
        }
    }
}
