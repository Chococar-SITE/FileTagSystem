//! Storage providers (§2.2). Every path argument goes through the provider's
//! single `resolve()` choke point (§7.3); callers must STILL enforce `read`
//! (or stronger) permission on top (§6.3).

pub mod smb;

use crate::crypto::KeyRing;
use crate::disk::{answers, hold, Held};
use crate::error::{Error, Result};
use filetag_shared::paths::{file_name, natural_cmp, normalize_dir};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::hash::{BuildHasher, RandomState};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

/// A directory entry. `path` is root-relative, forward-slash, and directories
/// end with `/` (§4.0).
#[derive(Debug, Clone, PartialEq)]
pub struct FileInfo {
    pub path: String,
    pub is_dir: bool,
    pub size: i64,
    pub modified: Option<time::OffsetDateTime>,
    /// Where it really is, in the form of `path`, if a symlink leads there.
    /// A deny on a folder must hold whichever way one gets into it: see
    /// [`crate::perm::Resolver::check_item`].
    pub real: Option<String>,
    /// Where the other symlinks used on the way there really are, in the same
    /// form: one link may lead to the next, and a deny holds for each of them.
    pub via: Vec<String>,
}

impl FileInfo {
    /// The places other than `path` where a deny counts: `real` and `via`.
    pub fn real_places(&self) -> impl Iterator<Item = &str> + Clone {
        let via = self.via.iter().map(String::as_str);
        self.real.as_deref().into_iter().chain(via)
    }
}

/// Where symlinks lead to an item: [`FileInfo::real`] and [`FileInfo::via`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Linked {
    pub real: Option<String>,
    pub via: Vec<String>,
}

/// The server's own files — database, backups, thumbnails, key files. If a
/// storage root happens to contain them (`/`, or the folder the server runs
/// in), they must stay out of reach: whoever may read that storage could
/// otherwise download the master key and every password hash.
#[derive(Debug, Default)]
pub struct PrivatePaths {
    /// Files and folders, with everything below.
    paths: Vec<PathBuf>,
    /// The data folder: the files right in it, which may be earlier databases
    /// and exports of any name. Not the folders, which may be someone's library.
    data_dir: Option<PathBuf>,
    /// The database: also its `-wal`, `-shm` and `.bak-v*` siblings. Several
    /// places if it is a symlink: SQLite puts some beside where that leads.
    db: Vec<PathBuf>,
}

/// Where `p` is: under its own name in the real folder, whether it exists or
/// not; if it is a symlink, also where that leads, by way of other links or not.
fn places(p: &Path) -> Vec<PathBuf> {
    /// The real folder. What does not exist yet is made below what does.
    fn folder(dir: &Path) -> Option<PathBuf> {
        let dir = match dir.as_os_str().is_empty() {
            true => Path::new("."),
            false => dir,
        };
        let below = || Some(folder(dir.parent()?)?.join(dir.file_name()?));
        std::fs::canonicalize(dir).ok().or_else(below)
    }
    let mut found: Vec<_> = std::fs::canonicalize(p).into_iter().collect();
    let mut at = p.to_path_buf();
    // Linux follows as many; more, and they lead in a circle.
    for _ in 0..40 {
        let Some((dir, name)) = at.parent().and_then(folder).zip(at.file_name()) else {
            break;
        };
        let place = dir.join(name);
        let link = std::fs::read_link(&place);
        found.push(place);
        match link {
            Ok(to) => at = dir.join(to),
            Err(_) => break,
        }
    }
    found
}

/// Is `p` the database at `db`, or one of the files beside it?
fn belongs_to(db: &Path, p: &Path) -> bool {
    let name = |p: &Path| p.file_name().map(|n| n.to_string_lossy().into_owned());
    p.parent() == db.parent()
        && matches!((name(p), name(db)), (Some(p), Some(db)) if p.starts_with(&db))
}

impl PrivatePaths {
    pub fn new(db: &Path, data_dir: &Path, paths: &[PathBuf]) -> Self {
        let mut db = places(db);
        // An earlier database is set aside by its name: if that was a symlink,
        // the file is still where it leads.
        for at in db.clone() {
            let beside = at.parent().and_then(|dir| std::fs::read_dir(dir).ok());
            for e in beside.into_iter().flatten().flatten() {
                let is_link = e.file_type().is_ok_and(|t| t.is_symlink());
                if is_link && belongs_to(&at, &e.path()) {
                    db.extend(places(&e.path()));
                }
            }
        }
        PrivatePaths {
            paths: paths.iter().flat_map(|p| places(p)).collect(),
            data_dir: std::fs::canonicalize(data_dir).ok(),
            db,
        }
    }

    /// Is the canonical path `p` one of them?
    pub fn contains(&self, p: &Path) -> bool {
        let kind = |p: &Path| std::fs::symlink_metadata(p).map(|m| m.file_type());
        self.paths.iter().any(|x| p.starts_with(x))
            || self.data_dir.as_deref().is_some_and(|dir| {
                p.parent() == Some(dir) && !kind(p).is_ok_and(|k| k.is_dir() || k.is_symlink())
            })
            || self.db.iter().any(|db| belongs_to(db, p))
    }
}

static PRIVATE: std::sync::OnceLock<PrivatePaths> = std::sync::OnceLock::new();

/// Declares the server's own files, once, at startup.
pub fn set_private(p: PrivatePaths) {
    let _ = PRIVATE.set(p);
}

/// Whether the canonical path `p` belongs to the server itself, or to the
/// system's view of running programs: `/proc/self/environ` holds the keys and
/// passwords the server was started with.
pub fn is_private(p: &Path) -> bool {
    let system = cfg!(unix) && ["/proc", "/sys", "/dev"].iter().any(|d| p.starts_with(d));
    system || PRIVATE.get().is_some_and(|x| x.contains(p))
}

pub trait Provider: Send + Sync {
    fn kind(&self) -> &'static str;
    /// Immediate children of a directory, directories first, then by name
    /// with numbers in numeric order.
    fn list_dir(&self, rel: &str) -> Result<Vec<FileInfo>>;
    fn stat(&self, rel: &str) -> Result<FileInfo>;
    /// Opens a regular file for reading (seekable, so HTTP Range works).
    fn open(&self, rel: &str) -> Result<(Content, FileInfo)>;
    /// `Some(url)` for sources that redirect (cloud 302); `None` to proxy.
    fn link(&self, rel: &str) -> Result<Option<String>>;
    /// The names in a folder, as they are shown, and whether each is a folder;
    /// `None` if only [`stat`](Self::stat) can tell.
    fn entries(&self, rel: &str) -> Result<HashMap<String, Option<bool>>> {
        let items = self.list_dir(rel)?.into_iter();
        Ok(items
            .map(|fi| (file_name(&fi.path).to_string(), Some(fi.is_dir)))
            .collect())
    }
    /// The validated on-disk path, if it is on this machine.
    fn local_path(&self, _rel: &str) -> Result<Option<PathBuf>> {
        Ok(None)
    }
    /// The same without symlinks, and whether one leads there.
    fn real_path(&self, _rel: &str) -> Result<Option<(PathBuf, bool)>> {
        Ok(None)
    }
}

/// An opened file.
pub enum Content {
    Local(Held<File>),
    Remote(Box<dyn Remote>),
}

/// An open file on another machine. Each read may wait for the network, so it
/// belongs on a blocking thread (see [`crate::disk::Disk::run`]).
pub trait Remote: Read + Seek + Send {}

impl Read for Content {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Content::Local(f) => f.read(buf),
            Content::Remote(f) => f.read(buf),
        }
    }
}

impl Seek for Content {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        match self {
            Content::Local(f) => f.seek(pos),
            Content::Remote(f) => f.seek(pos),
        }
    }
}

/// How to get at the files of a storage.
pub struct Source {
    pub kind: String,
    pub root_path: String,
    pub smb: Option<smb::Stored>,
}

/// Where a storage is.
#[derive(Clone)]
pub enum Place {
    /// A folder on this machine.
    Local(PathBuf),
    Smb(Arc<smb::Share>),
}

impl From<PathBuf> for Place {
    fn from(root: PathBuf) -> Self {
        Place::Local(root)
    }
}

impl Place {
    /// Everything a provider does — even creating it — may wait for a disk or
    /// the network, so use it on a blocking thread (see [`crate::disk`]), and
    /// never while holding a database connection: one hung mount would tie up
    /// the whole server.
    pub fn open(&self) -> Result<Box<dyn Provider>> {
        Ok(match self {
            Place::Local(root) => Box::new(LocalProvider::new(root)?),
            Place::Smb(share) => Box::new(smb::SmbProvider {
                share: share.clone(),
            }),
        })
    }
}

/// The connections to other machines, by storage.
pub struct Shares {
    keys: KeyRing,
    open: Mutex<HashMap<i64, (smb::Stored, Place)>>,
}

impl Shares {
    pub fn new(keys: KeyRing) -> Self {
        Shares {
            keys,
            open: Default::default(),
        }
    }

    /// Where the storage `id` is, as described by its `source`. Connects to
    /// nothing yet.
    pub fn place(&self, id: i64, source: &Source) -> Result<Place> {
        match (source.kind.as_str(), &source.smb) {
            ("local", _) => Ok(PathBuf::from(&source.root_path).into()),
            ("smb", Some(stored)) => {
                let mut open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
                if let Some((_, place)) = open.get(&id).filter(|(s, _)| s == stored) {
                    return Ok(place.clone());
                }
                let place = self.unsaved(stored)?;
                open.insert(id, (stored.clone(), place.clone()));
                Ok(place)
            }
            _ => Err(Error::invalid("unsupported storage type")),
        }
    }

    /// The same for settings that are only being tried.
    pub fn unsaved(&self, stored: &smb::Stored) -> Result<Place> {
        // Not with this master key: it must have been replaced.
        let password = (self.keys.decrypt_str(&stored.password))
            .map_err(|_| Error::conflict("enter the password of the NAS account"))?;
        let share = smb::Share::new(stored.settings.clone(), password);
        Ok(Place::Smb(Arc::new(share)))
    }

    pub fn encrypt(&self, password: &str) -> Result<String> {
        self.keys.encrypt_str(password)
    }

    /// Drops the connection of a deleted storage.
    pub fn forget(&self, id: i64) {
        let mut open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        open.remove(&id);
    }
}

/// [`Provider::stat`] for someone who only `may` know about certain items. If
/// there is none at `rel`, but a symlink on the way, they learn that only if
/// they might know about an item there.
pub fn stat_permitted(
    prov: &dyn Provider,
    rel: &str,
    may: impl Fn(&FileInfo) -> bool,
) -> Result<FileInfo> {
    let found = prov.stat(rel);
    let ok = match &found {
        Ok(fi) => may(fi),
        Err(_) => real_of_absent(prov, rel).is_none_or(|at| {
            may(&FileInfo {
                path: rel.to_string(),
                is_dir: false,
                size: 0,
                modified: None,
                real: at.real,
                via: at.via,
            })
        }),
    };
    if ok {
        found
    } else {
        Err(Error::forbidden())
    }
}

/// Where symlinks lead to the remembered item `rel`, also if it is gone.
pub fn real_place(prov: &dyn Provider, rel: &str) -> Result<Linked> {
    match prov.stat(rel) {
        Ok(FileInfo { real, via, .. }) => Ok(Linked { real, via }),
        Err(Error::NotFound | Error::PathEscape) => {
            Ok(real_of_absent(prov, rel).unwrap_or_default())
        }
        Err(e) => Err(e),
    }
}

/// Where `rel`, which is not there, would be if a symlink on the way leads
/// somewhere else.
fn real_of_absent(prov: &dyn Provider, rel: &str) -> Option<Linked> {
    // The last folder that is there. Below one that is not, there is
    // nothing either, so this takes a few looks however deep `rel` is.
    let ends: Vec<usize> = rel.match_indices('/').map(|(i, _)| i).collect();
    let there = ends.partition_point(|&i| prov.stat(&rel[..i]).is_ok());
    let (dir, below) = rel.split_at(ends[there.checked_sub(1)?] + 1);
    let found = prov.stat(dir).ok()?;
    let real = normalize_dir(&found.real?);
    Some(Linked {
        real: Some(format!("{real}{below}")),
        via: found.via,
    })
}

/// [`Provider::open`] for someone who only `may` read certain items. What was
/// known of the path before may no longer be so: it can have been swapped for a
/// link since. This decides on the file that is really open.
pub fn open_permitted(
    prov: &dyn Provider,
    rel: &str,
    may: impl Fn(&FileInfo) -> bool,
) -> Result<(Content, FileInfo)> {
    let (file, fi) = prov.open(rel)?;
    if may(&fi) {
        Ok((file, fi))
    } else {
        Err(Error::forbidden())
    }
}

/// Serves a local directory subtree.
pub struct LocalProvider {
    root: PathBuf,
    real_root: PathBuf,
}

/// An existing item on the disk.
#[derive(PartialEq)]
struct Located {
    abs: PathBuf,
    /// The same without symlinks.
    canonical: PathBuf,
    /// [`FileInfo::real`], in the form of [`clean_rel`].
    real: Option<String>,
    /// [`FileInfo::via`].
    via: Vec<String>,
}

/// Linux follows as many symlinks for one path; more, and they lead in a
/// circle.
const LINKS: usize = 40;

impl LocalProvider {
    pub fn new(root: impl AsRef<Path>) -> Result<Self> {
        let root = root.as_ref();
        let abs = if root.is_absolute() {
            root.to_path_buf()
        } else {
            std::env::current_dir()?.join(root)
        };
        let abs = lexical_clean(&abs);
        let real_root = std::fs::canonicalize(&abs).unwrap_or_else(|_| abs.clone());
        Ok(LocalProvider {
            root: abs,
            real_root,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Validates a relative path and returns the absolute on-disk path of an
    /// existing item. Layers: reject NUL/control chars and drive prefixes;
    /// normalize `..` lexically against a virtual `/`; then walk down one name
    /// at a time. Each name must be spelled exactly as the folder lists it (see
    /// [`entry_named`]), and a symlink must lead to a place inside the root.
    pub fn resolve(&self, rel: &str) -> Result<PathBuf> {
        Ok(self.locate(rel, &Seen::default())?.abs)
    }

    /// [`resolve`](Self::resolve), and where the item really is.
    fn locate(&self, rel: &str, seen: &Seen) -> Result<Located> {
        let clean = clean_rel(rel)?;
        if !self.root.is_dir() {
            return Err(Error::conflict("the storage's folder is not available"));
        }
        answers();
        let mut at = Located {
            abs: self.root.clone(),
            canonical: self.real_root.clone(),
            real: None,
            via: Vec::new(),
        };
        let mut linked = false;
        for name in clean.split('/').filter(|s| !s.is_empty()) {
            let entry = entry_named(&at.abs, name, seen)?;
            linked |= self.enter(&mut at, &entry, linked, seen)?;
        }
        if linked {
            at.real = Some(self.real_rel(&at.canonical, seen)?);
        }
        Ok(at)
    }

    /// One step down, to the `entry` that the folder `at` lists. Was it a
    /// symlink? `at.real` is left to the caller. `linked`: one led to `at`.
    fn enter(&self, at: &mut Located, entry: &OsStr, linked: bool, seen: &Seen) -> Result<bool> {
        at.abs.push(entry);
        let link = std::fs::symlink_metadata(&at.abs)?.is_symlink();
        if link {
            let place = at.canonical.join(entry);
            at.canonical = std::fs::canonicalize(&at.abs)?;
            if !at.canonical.starts_with(&self.real_root) {
                return Err(Error::PathEscape);
            }
            // The link is not where the path says if another led to it.
            if linked {
                self.passed(&place, &mut at.via, seen)?;
            }
            let mut left = LINKS;
            self.links_in(&place, &mut at.via, &mut left, seen)?;
        } else {
            at.canonical.push(entry);
        }
        if is_private(&at.canonical) {
            return Err(Error::NotFound);
        }
        Ok(link)
    }

    /// Notes the symlinks that the one at the canonical path `link` leads
    /// through: those named in what it says, and in what they say. The disk
    /// tells only where all of them end.
    fn links_in(
        &self,
        link: &Path,
        via: &mut Vec<String>,
        left: &mut usize,
        seen: &Seen,
    ) -> Result<()> {
        *left = left.checked_sub(1).ok_or(Error::NotFound)?;
        // Without links up to here, so `..` is simply the folder above.
        let mut at = link.parent().ok_or(Error::NotFound)?.to_path_buf();
        for part in std::fs::read_link(link)?.components() {
            match part {
                Component::CurDir => {}
                Component::ParentDir => {
                    at.pop();
                }
                Component::Normal(name) => {
                    at.push(name);
                    if std::fs::symlink_metadata(&at)?.is_symlink() {
                        // Spelled as the disk does, where the link need not.
                        let dir = at.parent().map(std::fs::canonicalize);
                        let place = dir.ok_or(Error::NotFound)??.join(name);
                        self.passed(&place, via, seen)?;
                        self.links_in(&place, via, left, seen)?;
                        at = std::fs::canonicalize(&place)?;
                    }
                }
                Component::Prefix(_) => at.push(part),
                // From the top.
                Component::RootDir => {
                    at.push(part);
                    at = std::fs::canonicalize(&at)?;
                }
            }
        }
        Ok(())
    }

    /// Notes the symlink at the canonical path `place` for [`FileInfo::via`].
    /// Outside the storage, no rule is about it.
    fn passed(&self, place: &Path, via: &mut Vec<String>, seen: &Seen) -> Result<()> {
        if is_private(place) {
            return Err(Error::NotFound);
        }
        if !place.starts_with(&self.real_root) {
            return Ok(());
        }
        let rel = self.real_rel(place, seen)?;
        let rel = match std::fs::metadata(place)?.is_dir() {
            true => normalize_dir(&rel),
            false => rel,
        };
        if !via.contains(&rel) {
            via.push(rel);
        }
        Ok(())
    }

    /// The canonical path `real` relative to the root. A link may spell the
    /// names differently, too, so they must be the listed ones here as well.
    fn real_rel(&self, real: &Path, seen: &Seen) -> Result<String> {
        let inside = real.strip_prefix(&self.real_root);
        let mut at = self.real_root.clone();
        let mut names = Vec::new();
        for c in inside.map_err(|_| Error::PathEscape)?.components() {
            let name = c.as_os_str().to_string_lossy().into_owned();
            at.push(entry_named(&at, &name, seen)?);
            names.push(name);
        }
        Ok(names.join("/"))
    }
}

/// What a folder really contains, for [`entry_named`].
struct Names {
    /// Hashes of the names that are valid Unicode.
    plain: HashSet<u64>,
    /// The others, with the form they are shown in.
    odd: Vec<(String, OsString)>,
}

impl Names {
    fn read(dir: &Path, hasher: &RandomState) -> Result<Names> {
        #[cfg(test)]
        tests::READ.set(tests::READ.get() + 1);
        let (mut plain, mut odd) = (HashSet::new(), Vec::new());
        for entry in std::fs::read_dir(dir)?.flatten() {
            answers();
            match entry.file_name().into_string() {
                Ok(name) => {
                    plain.insert(hasher.hash_one(name.as_str()));
                }
                Err(name) => odd.push((name.to_string_lossy().into_owned(), name)),
            }
        }
        Ok(Names { plain, odd })
    }

    fn find(&self, name: &str, hasher: &RandomState) -> Option<Result<OsString>> {
        if self.plain.contains(&hasher.hash_one(name)) {
            return Some(Ok(name.into()));
        }
        let mut same = self.odd.iter().filter(|(shown, _)| shown == name);
        let (_, real) = same.next()?;
        Some(if same.next().is_some() {
            Err(Error::invalid(
                "several names in this folder are not valid Unicode and look the same; rename them on the server",
            ))
        } else {
            Ok(real.clone())
        })
    }
}

/// Folders read for the question at hand. None is read again for it: while a
/// folder changes, [`NameCache`] does not keep it, and a thousand links to files
/// in it would take a thousand readings.
#[derive(Default)]
struct Seen(RefCell<HashMap<PathBuf, Arc<Names>>>);

/// Recently read folders: their modification time then, and their names.
#[derive(Default)]
struct NameCache {
    dirs: HashMap<PathBuf, (SystemTime, u64, Arc<Names>)>,
    tick: u64,
}

/// A folder changed just now may change again within the same tick of its clock
/// (2 s on FAT), which nobody could tell from its time.
const SETTLED: Duration = Duration::from_secs(3);

/// Folders kept, and names kept in all of them together.
const CACHED_DIRS: usize = 256;
const CACHED_NAMES: usize = 500_000;

impl NameCache {
    fn get(&mut self, dir: &Path, modified: SystemTime) -> Option<Arc<Names>> {
        self.tick += 1;
        let (at, used, names) = self.dirs.get_mut(dir)?;
        *used = self.tick;
        (*at == modified).then(|| names.clone())
    }

    fn put(&mut self, dir: &Path, modified: SystemTime, names: Arc<Names>) {
        self.tick += 1;
        self.dirs
            .insert(dir.to_path_buf(), (modified, self.tick, names));
        let total = |c: &Self| c.dirs.values().map(|d| d.2.plain.len()).sum::<usize>();
        while self.dirs.len() > CACHED_DIRS || total(self) > CACHED_NAMES {
            let oldest = self.dirs.iter().min_by_key(|(_, d)| d.1);
            let Some(dir) = oldest.map(|(k, _)| k.clone()) else {
                break;
            };
            self.dirs.remove(&dir);
        }
    }
}

/// The entry of `dir` that is shown as `name`: `name` itself if the folder
/// lists exactly that, or the one entry whose name is not valid Unicode and
/// reads so.
///
/// Asking the disk for `name` would not do. Windows, macOS and many mounted
/// drives (exFAT, NTFS, SMB) also answer to other spellings of it — `secret`
/// for `Secret`, `SECRET~1`, `Secret.`, another Unicode normalization — while
/// permissions and tags belong to the real one: a rule that denies `Secret/`
/// would not stop someone who asks for `secret/`.
fn entry_named(dir: &Path, name: &str, seen: &Seen) -> Result<OsString> {
    static CACHE: LazyLock<(RandomState, Mutex<NameCache>)> = LazyLock::new(Default::default);
    let (hasher, cache) = &*CACHE;
    if let Some(names) = seen.0.borrow().get(dir) {
        return names.find(name, hasher).unwrap_or(Err(Error::NotFound));
    }
    let cache = || cache.lock().unwrap_or_else(PoisonError::into_inner);
    let modified = std::fs::metadata(dir)?.modified().ok();
    if let Some(found) = modified
        .and_then(|m| cache().get(dir, m))
        .and_then(|names| names.find(name, hasher))
    {
        return found;
    }
    // Not remembered, changed since, or new to it: look.
    let names = Arc::new(Names::read(dir, hasher)?);
    if let Some(m) = modified {
        if m.elapsed().is_ok_and(|age| age > SETTLED) {
            cache().put(dir, m, names.clone());
        }
    }
    let found = names.find(name, hasher).unwrap_or(Err(Error::NotFound));
    seen.0.borrow_mut().insert(dir.to_path_buf(), names);
    found
}

impl LocalProvider {
    /// Is `f`, just opened, really the item found `at` the path `rel`? Between
    /// the two, a part of the path may have been swapped for a symlink. Linux
    /// tells where an opened file is (`/proc/self/fd`). Elsewhere we look again,
    /// which only somebody who swaps it back in time could get around.
    fn verify_opened(&self, f: &File, rel: &str, at: &Located, seen: &Seen) -> Result<bool> {
        self.verify_at(f, &at.canonical, rel, at, seen)
    }

    /// [`verify_opened`](Self::verify_opened), where `f` is expected at the
    /// canonical path `place`: that of the item, or of the folder it is in.
    fn verify_at(
        &self,
        f: &File,
        place: &Path,
        rel: &str,
        at: &Located,
        seen: &Seen,
    ) -> Result<bool> {
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            if let Ok(now) = std::fs::read_link(format!("/proc/self/fd/{}", f.as_raw_fd())) {
                if now == place {
                    return Ok(true);
                }
                if !now.starts_with(&self.real_root) {
                    return Err(Error::PathEscape);
                }
                if is_private(&now) {
                    return Err(Error::NotFound);
                }
                if self.real_rel(&now, seen).is_ok() {
                    return Ok(false);
                }
                // No such name: deleted since, or on a drive that ignores
                // case, where the kernel may remember another spelling.
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let (opened, there) = (f.metadata()?, std::fs::metadata(place)?);
            if (opened.dev(), opened.ino()) != (there.dev(), there.ino()) {
                return Ok(false);
            }
        }
        #[cfg(not(unix))]
        let _ = (f, place);
        Ok(self.locate(rel, seen)? == *at)
    }

    /// What there is at the path `rel`, found `at` this place; `None` if the
    /// path changed meanwhile.
    fn look(&self, rel: &str, at: Located, seen: &Seen) -> Result<Option<FileInfo>> {
        // Not by opening the item: that takes the right to read it, and blocks
        // on a named pipe. (`O_PATH` would do, but the static (musl) build
        // cannot ask for it: its `O_ACCMODE` includes that flag, and Rust
        // removes it.) The folder it is in will do, once that one is open.
        #[cfg(target_os = "linux")]
        let (meta, same) = {
            use std::os::fd::AsRawFd;
            let name = at.canonical.file_name();
            let (dir, name) = match at.canonical.parent().zip(name) {
                Some(inside) if at.canonical != self.real_root => inside,
                _ => (&*at.canonical, OsStr::new(".")),
            };
            // With the dot it opens nothing but folders.
            let open = File::open(dir.join("."))?;
            let held = PathBuf::from(format!("/proc/self/fd/{}", open.as_raw_fd()));
            let base = if held.is_dir() { &held } else { dir };
            let meta = std::fs::symlink_metadata(base.join(name))?;
            let same = !meta.is_symlink() && self.verify_at(&open, dir, rel, &at, seen)?;
            (meta, same)
        };
        #[cfg(not(target_os = "linux"))]
        let (meta, same) = {
            let meta = std::fs::metadata(&at.abs)?;
            (meta, self.locate(rel, seen)? == at)
        };
        let rel = clean_rel(rel)?;
        Ok(same.then(|| to_info(rel, at.real, at.via, &meta)))
    }

    /// [`Provider::stat`] of the symlink `entry`, just listed in the folder
    /// `dir`; `rel` is its path.
    fn follow(&self, dir: &Located, entry: &OsStr, rel: &str, seen: &Seen) -> Result<FileInfo> {
        let mut at = Located {
            abs: dir.abs.clone(),
            canonical: dir.canonical.clone(),
            real: None,
            via: dir.via.clone(),
        };
        self.enter(&mut at, entry, dir.real.is_some(), seen)?;
        at.real = Some(self.real_rel(&at.canonical, seen)?);
        self.look(rel, at, seen)?.ok_or(Error::NotFound)
    }

    /// A program may just have saved the file anew: that happens once, not
    /// time after time.
    fn retry<T>(find: impl Fn() -> Result<Option<T>>) -> Result<T> {
        for _ in 0..5 {
            if let Some(found) = find()? {
                return Ok(found);
            }
        }
        Err(Error::NotFound)
    }

    /// The folder `rel`, to be read; `None` if the path changed meanwhile.
    ///
    /// The [`File`] has to be kept while reading: the entries are looked up
    /// through it, by the static (musl) build at least.
    fn try_read_dir(&self, rel: &str) -> Result<Option<(std::fs::ReadDir, Located, Option<File>)>> {
        let seen = Seen::default();
        let at = self.locate(rel, &seen)?;
        // Check first: opening a named pipe would block until somebody writes
        // to it.
        if !std::fs::metadata(&at.abs)?.is_dir() {
            return Err(Error::NotFound);
        }
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            let dir = File::open(&at.abs)?;
            if !self.verify_opened(&dir, rel, &at, &seen)? {
                return Ok(None);
            }
            // The one that is open, whatever is at its path by now.
            if let Ok(rd) = std::fs::read_dir(format!("/proc/self/fd/{}", dir.as_raw_fd())) {
                return Ok(Some((rd, at, Some(dir))));
            }
        }
        let rd = std::fs::read_dir(&at.abs)?;
        Ok((self.locate(rel, &seen)? == at).then_some((rd, at, None)))
    }

    /// [`Provider::open`]; `None` if the path changed meanwhile.
    fn try_open(&self, rel: &str) -> Result<Option<(File, FileInfo)>> {
        let seen = Seen::default();
        let at = self.locate(rel, &seen)?;
        // Check first: Windows refuses to open() a directory ("access
        // denied"), which would otherwise surface as a 500, and opening a
        // named pipe would block until somebody writes to it.
        let kind = std::fs::metadata(&at.abs)?.file_type();
        if kind.is_dir() {
            return Err(Error::IsDir);
        }
        if !kind.is_file() {
            return Err(Error::invalid("not a regular file"));
        }
        let f = File::open(&at.abs)?;
        if !self.verify_opened(&f, rel, &at, &seen)? {
            return Ok(None);
        }
        let meta = f.metadata()?;
        if meta.is_dir() {
            return Err(Error::IsDir);
        }
        Ok(Some((f, to_info(clean_rel(rel)?, at.real, at.via, &meta))))
    }
}

/// No file system holds a longer path. This is what Windows allows, in UTF-16
/// units, and as many bytes as the scanner takes; Linux stops at 4096 bytes.
const MAX_PATH: usize = 32_767;

/// Lexically normalizes a root-relative path: rejects control characters and
/// drive/root prefixes, drops `.`/empty segments, and collapses `..` against a
/// virtual root so it can never climb out. Returns the path without leading or
/// trailing slashes (`""` = the root). Permission checks MUST use this form,
/// never the raw request path, or `x/../Denied/` would dodge a folder deny.
pub fn clean_rel(rel: &str) -> Result<String> {
    if rel.chars().any(|c| (c as u32) < 0x20) {
        return Err(Error::PathEscape);
    }
    let rel = if cfg!(windows) {
        rel.replace('\\', "/")
    } else {
        rel.to_string()
    };
    let mut parts: Vec<&str> = Vec::new();
    for seg in rel.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            s => {
                if Path::new(s)
                    .components()
                    .any(|c| matches!(c, Component::Prefix(_) | Component::RootDir))
                {
                    return Err(Error::PathEscape);
                }
                parts.push(s);
            }
        }
    }
    let clean = parts.join("/");
    if clean.encode_utf16().count() > MAX_PATH {
        return Err(Error::NotFound);
    }
    Ok(clean)
}

fn lexical_clean(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// `rel` and `real` in the form of [`clean_rel`].
fn to_info(
    rel: String,
    real: Option<String>,
    via: Vec<String>,
    meta: &std::fs::Metadata,
) -> FileInfo {
    let is_dir = meta.is_dir();
    let shown = |p: String| {
        if is_dir {
            normalize_dir(&p)
        } else {
            p
        }
    };
    FileInfo {
        path: shown(rel),
        real: real.map(shown),
        via,
        is_dir,
        size: if is_dir { 0 } else { meta.len() as i64 },
        modified: time_of(meta.modified().ok()),
    }
}

fn time_of(t: Option<SystemTime>) -> Option<time::OffsetDateTime> {
    t.and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|d| i128::try_from(d.as_nanos()).ok())
        .and_then(|n| time::OffsetDateTime::from_unix_timestamp_nanos(n).ok())
}

/// For [`Provider::list_dir`].
fn in_order(mut items: Vec<FileInfo>) -> Vec<FileInfo> {
    items.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| natural_cmp(file_name(&a.path), file_name(&b.path)))
    });
    // Names that are not valid Unicode may look the same.
    items.dedup_by(|a, b| a.path == b.path);
    items
}

impl Provider for LocalProvider {
    fn kind(&self) -> &'static str {
        "local"
    }

    fn list_dir(&self, rel: &str) -> Result<Vec<FileInfo>> {
        let (rd, at, _open) = Self::retry(|| self.try_read_dir(rel))?;
        let base = clean_rel(rel)?;
        let base = base.as_str();
        let seen = Seen::default();
        let mut out: Vec<FileInfo> = Vec::new();
        let mut full = at.canonical.clone();
        let mut denied = None;
        for entry in rd.flatten() {
            answers();
            let meta = match entry.metadata() {
                Ok(meta) => meta,
                Err(e) => {
                    if e.kind() == std::io::ErrorKind::PermissionDenied {
                        denied = Some(e);
                    }
                    continue;
                }
            };
            let file = entry.file_name();
            full.push(&file);
            let private = is_private(&full);
            full.pop();
            if private {
                continue;
            }
            // Follow symlinks for the type, but skip ones escaping the root.
            let name = file.to_string_lossy();
            let below = |dir: &str| {
                let slash = if dir.is_empty() { "" } else { "/" };
                [dir, slash, &name].concat()
            };
            let child_rel = below(base);
            let info = if meta.file_type().is_symlink() {
                match self.follow(&at, &file, &child_rel, &seen) {
                    Ok(info) => info,
                    Err(_) => continue,
                }
            } else {
                to_info(
                    child_rel,
                    at.real.as_deref().map(below),
                    at.via.clone(),
                    &meta,
                )
            };
            out.push(info);
        }
        // Names alone may be read without the right to enter the folder; it is
        // not empty then.
        if let Some(e) = denied.filter(|_| out.is_empty()) {
            return Err(e.into());
        }
        Ok(in_order(out))
    }

    fn stat(&self, rel: &str) -> Result<FileInfo> {
        Self::retry(|| {
            let seen = Seen::default();
            self.look(rel, self.locate(rel, &seen)?, &seen)
        })
    }

    fn open(&self, rel: &str) -> Result<(Content, FileInfo)> {
        let (file, fi) = Self::retry(|| self.try_open(rel))?;
        Ok((Content::Local(hold(file)), fi))
    }

    fn link(&self, rel: &str) -> Result<Option<String>> {
        self.resolve(rel)?;
        Ok(None)
    }

    /// `None` for symlinks. The rest need no look of their own: that adds up
    /// for tens of thousands.
    fn entries(&self, rel: &str) -> Result<HashMap<String, Option<bool>>> {
        let dir = self.locate(rel, &Seen::default())?;
        let entry = |e: std::io::Result<std::fs::DirEntry>| {
            let e = e?;
            answers();
            let name = e.file_name();
            let kind = e.file_type().ok().filter(|_| name.to_str().is_some());
            let plain =
                |t: &std::fs::FileType| !t.is_symlink() && !is_private(&dir.canonical.join(&name));
            let is_dir = kind.filter(plain).map(|t| t.is_dir());
            Ok((name.to_string_lossy().into_owned(), is_dir))
        };
        std::fs::read_dir(&dir.abs)?.map(entry).collect()
    }

    fn local_path(&self, rel: &str) -> Result<Option<PathBuf>> {
        self.resolve(rel).map(Some)
    }

    fn real_path(&self, rel: &str) -> Result<Option<(PathBuf, bool)>> {
        let at = self.locate(rel, &Seen::default())?;
        Ok(Some((at.canonical, at.real.is_some())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    thread_local! {
        /// How many times this test has read a folder for its names.
        pub(super) static READ: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    fn tree() -> (tempfile::TempDir, LocalProvider) {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("root");
        std::fs::create_dir_all(root.join("a/b")).unwrap();
        std::fs::write(root.join("a/b/f.txt"), b"hello").unwrap();
        std::fs::write(root.join("top.txt"), b"x").unwrap();
        std::fs::create_dir_all(d.path().join("root-evil")).unwrap();
        std::fs::write(d.path().join("secret.txt"), b"s").unwrap();
        let p = LocalProvider::new(&root).unwrap();
        (d, p)
    }

    #[test]
    fn the_servers_own_files_are_private() {
        let d = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(d.path()).unwrap();
        for dir in ["keys", "db"] {
            std::fs::create_dir(root.join(dir)).unwrap();
        }
        let private = PrivatePaths::new(
            &d.path().join("db/site.db"),
            d.path(),
            &[
                d.path().join("thumbnails"),
                d.path().join("keys/master.key"),
            ],
        );
        std::fs::create_dir(root.join("library")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("library", root.join("link")).unwrap();
        for p in [
            "db/site.db",
            "db/site.db-wal",
            "db/site.db.bak-v4",
            // An earlier database, and an export.
            "filetag.db",
            "filetag-new.db",
            "thumbnails",
            "thumbnails/ab/x.png",
            "keys/master.key",
        ] {
            assert!(private.contains(&root.join(p)), "{p}");
        }
        for p in ["library", "library/a.txt", "keys", "db/other.db"] {
            assert!(!private.contains(&root.join(p)), "{p}");
        }
        // Where a link leads is what counts.
        #[cfg(unix)]
        assert!(!private.contains(&root.join("link")));
    }

    /// Kept on a bigger disk by a symlink, they are as private there.
    #[cfg(unix)]
    #[test]
    fn the_servers_own_files_are_private_where_links_lead() {
        use std::os::unix::fs::symlink;
        let d = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(d.path()).unwrap();
        for dir in ["data", "big", "key", "old"] {
            std::fs::create_dir(root.join(dir)).unwrap();
        }
        std::fs::write(root.join("big/k"), "").unwrap();
        for (to, link) in [
            // Neither of the folders exists yet.
            (root.join("big/new/backups"), "data/backups"),
            ("../big/thumbs".into(), "data/thumbnails"),
            // One link leads to the next.
            ("../key/second".into(), "data/master.key"),
            ("third".into(), "key/second"),
            (root.join("big/k"), "key/third"),
            ("../big/site.db".into(), "data/filetag.db"),
            ("../old/first.db".into(), "data/filetag.db.old-1"),
            ("around".into(), "data/around"),
        ] {
            symlink(to, root.join(link)).unwrap();
        }
        let data = d.path().join("data");
        let own = ["backups", "thumbnails", "master.key", "around"].map(|p| data.join(p));
        let private = PrivatePaths::new(&data.join("filetag.db"), &data, &own);
        for p in [
            "data/backups",
            "big/new/backups/filetag-1.db",
            "data/thumbnails",
            "big/thumbs/ab/x.png",
            "data/master.key",
            "key/second",
            "key/third",
            "big/k",
            "data/filetag.db",
            "data/filetag.db.bak-v4",
            "big/site.db",
            "big/site.db-wal",
            "data/filetag.db.old-1",
            "old/first.db",
        ] {
            assert!(private.contains(&root.join(p)), "{p}");
        }
        for p in ["big", "big/new", "big/film.mkv", "big/k2", "key", "old/x"] {
            assert!(!private.contains(&root.join(p)), "{p}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn opened_file_outside_root_is_refused() {
        // Simulates the race: whatever `resolve()` saw, the handle that was
        // actually opened is judged by where it really lives.
        let (d, p) = tree();
        let seen = Seen::default();
        let at = p.locate("top.txt", &seen).unwrap();
        let opened =
            |path: PathBuf| p.verify_opened(&File::open(path).unwrap(), "top.txt", &at, &seen);
        assert!(opened(p.root().join("top.txt")).unwrap());
        let outside = opened(d.path().join("secret.txt"));
        assert!(matches!(outside, Err(Error::PathEscape)));
        // `root-evil` shares the root's name as a string prefix: still outside.
        std::fs::write(d.path().join("root-evil/x"), b"x").unwrap();
        let sibling = opened(d.path().join("root-evil/x"));
        assert!(matches!(sibling, Err(Error::PathEscape)));
        // Inside, but not the one whose rules were looked up.
        assert!(!opened(p.root().join("a/b/f.txt")).unwrap());
    }

    /// The path is changed after the check, before the file is opened.
    #[cfg(unix)]
    #[test]
    fn a_path_swapped_for_a_link_is_noticed() {
        use std::os::unix::fs::symlink;
        let (_d, p) = tree();
        let (x, aside) = (p.root().join("x"), p.root().join("aside"));
        std::fs::create_dir(&x).unwrap();
        std::fs::write(x.join("f.txt"), b"hello").unwrap();
        let seen = Seen::default();
        let before = p.locate("x/f.txt", &seen).unwrap();
        std::fs::rename(&x, &aside).unwrap();
        symlink("a/b", &x).unwrap();
        let f = File::open(&before.abs).unwrap();
        assert!(!p.verify_opened(&f, "x/f.txt", &before, &seen).unwrap());
        // Without the help of the kernel, too: the file has been deleted.
        std::fs::remove_file(p.root().join("a/b/f.txt")).unwrap();
        std::fs::write(p.root().join("a/b/f.txt"), b"hello").unwrap();
        assert!(!p.verify_opened(&f, "x/f.txt", &before, &seen).unwrap());
        assert_eq!(p.open("x/f.txt").unwrap().1.real.unwrap(), "a/b/f.txt");
    }

    /// A program that saves a file puts a new one in its place.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_file_saved_meanwhile_can_be_opened() {
        let (_d, p) = tree();
        let path = p.root().join("top.txt");
        let stop = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|s| {
            s.spawn(|| {
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    let new = p.root().join("new");
                    std::fs::write(&new, b"x").unwrap();
                    std::fs::rename(&new, &path).unwrap();
                    std::thread::sleep(Duration::from_millis(1));
                }
            });
            let failed = (0..500).find_map(|_| p.open("top.txt").err());
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
            assert!(failed.is_none(), "{failed:?}");
        });
    }

    /// Somebody swaps a folder for a link time and again: `stat` never tells
    /// the size of a file elsewhere as if it were the one asked for.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_swapped_path_tells_nothing_about_another_file() {
        let (_d, p) = tree();
        let at = |rel: &str| p.root().join(rel);
        std::fs::create_dir(at("x")).unwrap();
        std::fs::write(at("x/f.txt"), b"mine").unwrap();
        std::os::unix::fs::symlink("a/b", at("link")).unwrap();
        let stop = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|s| {
            s.spawn(|| {
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    std::fs::rename(at("x"), at("aside")).unwrap();
                    std::fs::rename(at("link"), at("x")).unwrap();
                    std::fs::rename(at("x"), at("link")).unwrap();
                    std::fs::rename(at("aside"), at("x")).unwrap();
                }
            });
            let told = (0..20_000).filter_map(|_| p.stat("x/f.txt").ok());
            let mut told = told.map(|f| (f.size, f.real));
            let wrong = told.find(|(size, real)| match real.as_deref() {
                None | Some("x/f.txt") => *size != 4,
                _ => *size != 5,
            });
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
            assert_eq!(wrong, None);
        });
    }

    /// Links to files in a folder that is changing: it is read once, not again
    /// for each of them.
    #[cfg(unix)]
    #[test]
    fn many_links_take_one_look_at_the_folder() {
        let (_d, p) = tree();
        for i in 0..100 {
            std::fs::write(p.root().join(format!("a/{i}")), b"x").unwrap();
            let link = p.root().join(format!("a/b/{i}"));
            std::os::unix::fs::symlink(format!("../{i}"), link).unwrap();
        }
        let before = READ.get();
        let listed = p.list_dir("a/b").unwrap();
        assert_eq!(listed.iter().filter(|f| f.real.is_some()).count(), 100);
        // The root, `a` and `a/b`: for the way there, and for all the links.
        assert!(READ.get() - before <= 6, "{}", READ.get() - before);
    }

    #[test]
    fn traversal_is_neutralized_or_rejected() {
        let (_d, p) = tree();
        // `..` collapses against the virtual root, so it stays inside.
        assert_eq!(
            p.resolve("../../top.txt").unwrap(),
            p.root().join("top.txt")
        );
        assert!(matches!(p.stat("../secret.txt"), Err(Error::NotFound)));
        assert!(matches!(p.resolve("a/\0b"), Err(Error::PathEscape)));
        assert!(matches!(p.resolve("a/\nb"), Err(Error::PathEscape)));
    }

    #[cfg(unix)]
    #[test]
    fn symlink_escape_rejected() {
        let (d, p) = tree();
        std::os::unix::fs::symlink(d.path(), p.root().join("link")).unwrap();
        assert!(matches!(
            p.resolve("link/secret.txt"),
            Err(Error::PathEscape)
        ));
        assert!(matches!(
            p.resolve("link/nonexistent/x"),
            Err(Error::PathEscape)
        ));
        // listing skips the escaping symlink
        let names: Vec<_> = p
            .list_dir("")
            .unwrap()
            .into_iter()
            .map(|f| f.path)
            .collect();
        assert!(!names.iter().any(|n| n.starts_with("link")));
    }

    #[cfg(unix)]
    #[test]
    fn links_tell_where_they_lead() {
        use std::os::unix::fs::symlink;
        let (_d, p) = tree();
        let link = |to: &str, name: &str| symlink(to, p.root().join(name)).unwrap();
        link("a", "folder");
        link("folder/b/f.txt", "file"); // a link by way of another
        link(".", "loop");
        let real = |rel: &str| p.stat(rel).unwrap().real;
        assert_eq!(real("a/b/f.txt"), None);
        assert_eq!(real("folder").as_deref(), Some("a/"));
        assert_eq!(real("folder/b").as_deref(), Some("a/b/"));
        assert_eq!(real("file").as_deref(), Some("a/b/f.txt"));
        assert_eq!(real("loop").as_deref(), Some(""));
        assert_eq!(real("loop/loop/top.txt").as_deref(), Some("top.txt"));
        assert_eq!(p.open("file").unwrap().1.real, real("file"));
        // And where the other links on the way are.
        link("file", "again");
        link("../again", "a/up");
        symlink(p.root().join("folder/b"), p.root().join("whole")).unwrap();
        let via = |rel: &str| p.stat(rel).unwrap().via;
        for direct in ["a/b/f.txt", "folder", "folder/b", "loop"] {
            assert_eq!(via(direct), [""; 0], "{direct}");
        }
        assert_eq!(via("file"), ["folder/"]);
        assert_eq!(via("again"), ["file", "folder/"]);
        assert_eq!(via("folder/up"), ["a/up", "again", "file", "folder/"]);
        assert_eq!(via("whole/f.txt"), ["folder/"]);
        assert_eq!(via("loop/loop/top.txt"), ["loop/"]);
        assert_eq!(real("folder/up").as_deref(), Some("a/b/f.txt"));
        assert_eq!(p.open("again").unwrap().1.via, via("again"));
        for dir in ["", "a", "folder", "folder/b", "loop", "whole"] {
            for f in p.list_dir(dir).unwrap() {
                assert_eq!(p.stat(&f.path).unwrap(), f);
            }
        }
    }

    /// A link may lead out of the storage and back: no rule is about what is
    /// out there.
    #[cfg(unix)]
    #[test]
    fn links_outside_are_not_places_in_the_storage() {
        use std::os::unix::fs::symlink;
        let (d, p) = tree();
        symlink(p.root().join("a"), d.path().join("back")).unwrap();
        symlink("../back/b", p.root().join("out")).unwrap();
        let found = p.stat("out/f.txt").unwrap();
        assert_eq!(found.real.as_deref(), Some("a/b/f.txt"));
        assert_eq!(found.via, [""; 0]);
        // Without an end, there is nothing.
        symlink("round", p.root().join("round")).unwrap();
        symlink("round/x", p.root().join("to-round")).unwrap();
        assert!(p.stat("round").is_err());
        assert!(p.stat("to-round").is_err());
    }

    #[test]
    fn listing_and_path_format() {
        let (_d, p) = tree();
        let top = p.list_dir("").unwrap();
        assert_eq!(top[0].path, "a/");
        assert!(top[0].is_dir);
        assert_eq!(top[1].path, "top.txt");
        let inner = p.list_dir("a/b/").unwrap();
        assert_eq!(inner[0].path, "a/b/f.txt");
        assert_eq!(inner[0].size, 5);
        assert_eq!(p.stat("a/b").unwrap().path, "a/b/");
        assert_eq!(p.stat("x/../a/./b").unwrap().path, "a/b/");
        assert_eq!(p.list_dir("../a/b").unwrap()[0].path, "a/b/f.txt");
        assert_eq!(clean_rel("/../x/../../y/").unwrap(), "y");
        assert!(clean_rel(&"字".repeat(MAX_PATH)).is_ok());
        assert!(clean_rel(&"字".repeat(MAX_PATH + 1)).is_err());
        assert!(matches!(p.open("a/"), Err(Error::IsDir)));
        assert!(matches!(p.stat("nope"), Err(Error::NotFound)));
    }

    /// Windows runs this on a file system that ignores case, trailing dots and
    /// so on; everywhere, only the name as listed may work.
    #[test]
    fn only_the_listed_spelling_of_a_name_works() {
        let (_d, p) = tree();
        std::fs::create_dir(p.root().join("Secret Folder")).unwrap();
        std::fs::write(p.root().join("Secret Folder/x.txt"), b"x").unwrap();
        assert_eq!(
            p.stat("Secret Folder/x.txt").unwrap().path,
            "Secret Folder/x.txt"
        );
        for alias in [
            "secret folder/x.txt",
            "Secret Folder./x.txt",
            "Secret Folder /x.txt",
            "SECRET~1/x.txt",
            "Secret Folder/X.TXT",
            "Secret Folder/x.txt.",
            "Secret Folder/x.txt::$DATA",
        ] {
            assert!(p.stat(alias).is_err(), "{alias}");
            assert!(p.open(alias).is_err(), "{alias}");
        }
        assert!(p.list_dir("secret folder").is_err());
    }

    #[test]
    fn remembered_folders_follow_changes() {
        let (_d, p) = tree();
        let old = |rel: &str| {
            let dir = File::open(p.root().join(rel)).unwrap();
            // Old enough to be remembered. (Windows cannot set a folder's time
            // this way; there it is simply never remembered in this test.)
            let _ = dir.set_modified(SystemTime::now() - Duration::from_secs(60));
        };
        if cfg!(unix) {
            old("a/b");
        }
        assert!(p.stat("a/b/f.txt").is_ok());
        std::fs::write(p.root().join("a/b/new.txt"), b"n").unwrap();
        if cfg!(unix) {
            old("a/b"); // the time gives nothing away
        }
        assert!(p.stat("a/b/new.txt").is_ok());
        std::fs::remove_file(p.root().join("a/b/f.txt")).unwrap();
        assert!(matches!(p.stat("a/b/f.txt"), Err(Error::NotFound)));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn unusual_names_can_be_opened() {
        use std::os::unix::ffi::OsStrExt;
        let (_d, p) = tree();
        std::fs::write(p.root().join("back\\slash.txt"), b"1").unwrap();
        // "中文" in Big5, as unpacked from an old zip.
        let big5 = std::ffi::OsStr::from_bytes(b"\xa4\xa4\xa4\xe5.txt");
        std::fs::write(p.root().join(big5), b"22").unwrap();
        for f in p.list_dir("").unwrap().iter().filter(|f| !f.is_dir) {
            assert_eq!(&p.stat(&f.path).unwrap(), f);
            assert!(p.open(&f.path).is_ok());
        }
        assert_eq!(p.stat("back\\slash.txt").unwrap().size, 1);
        // Two that look the same: shown once, and neither is picked at random.
        let shown = big5.to_string_lossy();
        let before = p.list_dir("").unwrap().len();
        std::fs::write(
            p.root()
                .join(std::ffi::OsStr::from_bytes(b"\xa4\xa5\xa4\xe5.txt")),
            b"333",
        )
        .unwrap();
        assert_eq!(p.list_dir("").unwrap().len(), before);
        assert!(matches!(p.stat(&shown), Err(Error::Invalid(_))));
    }

    #[test]
    fn a_missing_root_is_reported_as_such() {
        let (d, p) = tree();
        std::fs::rename(p.root(), d.path().join("unplugged")).unwrap();
        assert!(matches!(p.list_dir(""), Err(Error::Conflict(_))));
        assert!(matches!(p.stat("a"), Err(Error::Conflict(_))));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn running_programs_are_private() {
        let p = LocalProvider::new("/").unwrap();
        for path in ["proc/self/environ", "sys/kernel", "dev/null"] {
            assert!(matches!(p.stat(path), Err(Error::NotFound)), "{path}");
            assert!(p.open(path).is_err(), "{path}");
        }
        let names = p.list_dir("").unwrap();
        assert!(names.iter().any(|f| f.path == "etc/"));
        assert!(!names.iter().any(|f| f.path == "proc/"));
    }
}
