//! Storage providers (§2.2). Every path argument goes through the provider's
//! single `resolve()` choke point (§7.3); callers must STILL enforce `read`
//! (or stronger) permission on top (§6.3).

use crate::error::{Error, Result};
use filetag_shared::paths::{file_name, natural_cmp, normalize_dir};
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs::File;
use std::hash::{BuildHasher, RandomState};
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
    /// The database: also its `-wal`, `-shm` and `.bak-v*` siblings.
    db: Option<PathBuf>,
}

impl PrivatePaths {
    pub fn new(db: &Path, data_dir: &Path, paths: &[PathBuf]) -> Self {
        // Resolve the parent, so files that do not exist yet are covered too.
        let real = |p: &Path| -> Option<PathBuf> {
            let name = p.file_name()?;
            let dir = p.parent().filter(|d| !d.as_os_str().is_empty());
            let dir = std::fs::canonicalize(dir.unwrap_or(Path::new("."))).ok()?;
            Some(dir.join(name))
        };
        PrivatePaths {
            paths: paths.iter().filter_map(|p| real(p)).collect(),
            data_dir: std::fs::canonicalize(data_dir).ok(),
            db: real(db),
        }
    }

    /// Is the canonical path `p` one of them?
    pub fn contains(&self, p: &Path) -> bool {
        let name = |p: &Path| p.file_name().map(|n| n.to_string_lossy().into_owned());
        let kind = |p: &Path| std::fs::symlink_metadata(p).map(|m| m.file_type());
        self.paths.iter().any(|x| p.starts_with(x))
            || self.data_dir.as_deref().is_some_and(|dir| {
                p.parent() == Some(dir) && !kind(p).is_ok_and(|k| k.is_dir() || k.is_symlink())
            })
            || self.db.as_deref().is_some_and(|db| {
                p.parent() == db.parent()
                    && matches!((name(p), name(db)), (Some(p), Some(db)) if p.starts_with(&db))
            })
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
    fn root(&self) -> &Path;
    /// Immediate children of a directory, directories first, then by name
    /// with numbers in numeric order.
    fn list_dir(&self, rel: &str) -> Result<Vec<FileInfo>>;
    fn stat(&self, rel: &str) -> Result<FileInfo>;
    /// Opens a regular file for reading (seekable, so HTTP Range works).
    fn open(&self, rel: &str) -> Result<(File, FileInfo)>;
    /// `Some(url)` for sources that redirect (cloud 302); `None` to proxy.
    fn link(&self, rel: &str) -> Result<Option<String>>;
    /// The validated on-disk path, for sources the local scanner can walk.
    fn local_path(&self, _rel: &str) -> Result<PathBuf> {
        Err(Error::invalid(
            "this storage type cannot be scanned locally",
        ))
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
        Err(_) => {
            // The last folder that is there. Below one that is not, there is
            // nothing either, so this takes a few looks however deep `rel` is.
            let ends: Vec<usize> = rel.match_indices('/').map(|(i, _)| i).collect();
            let there = ends.partition_point(|&i| prov.stat(&rel[..i]).is_ok());
            let real = there.checked_sub(1).and_then(|last| {
                let (dir, below) = rel.split_at(ends[last] + 1);
                let real = normalize_dir(&prov.stat(dir).ok()?.real?);
                Some(format!("{real}{below}"))
            });
            real.is_none()
                || may(&FileInfo {
                    path: rel.to_string(),
                    is_dir: false,
                    size: 0,
                    modified: None,
                    real,
                })
        }
    };
    if ok {
        found
    } else {
        Err(Error::forbidden())
    }
}

/// [`Provider::open`] for someone who only `may` read certain items. What was
/// known of the path before may no longer be so: it can have been swapped for a
/// link since. This decides on the file that is really open.
pub fn open_permitted(
    prov: &dyn Provider,
    rel: &str,
    may: impl Fn(&FileInfo) -> bool,
) -> Result<(File, FileInfo)> {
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
}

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

    /// Validates a relative path and returns the absolute on-disk path of an
    /// existing item. Layers: reject NUL/control chars and drive prefixes;
    /// normalize `..` lexically against a virtual `/`; then walk down one name
    /// at a time. Each name must be spelled exactly as the folder lists it (see
    /// [`entry_named`]), and a symlink must lead to a place inside the root.
    pub fn resolve(&self, rel: &str) -> Result<PathBuf> {
        Ok(self.locate(rel)?.abs)
    }

    /// [`resolve`](Self::resolve), and where the item really is.
    fn locate(&self, rel: &str) -> Result<Located> {
        let clean = clean_rel(rel)?;
        if !self.root.is_dir() {
            return Err(Error::conflict("the storage's folder is not available"));
        }
        let mut abs = self.root.clone();
        let mut canonical = self.real_root.clone();
        let mut linked = false;
        for name in clean.split('/').filter(|s| !s.is_empty()) {
            let entry = entry_named(&abs, name)?;
            abs.push(&entry);
            if std::fs::symlink_metadata(&abs)?.file_type().is_symlink() {
                linked = true;
                canonical = std::fs::canonicalize(&abs)?;
                if !canonical.starts_with(&self.real_root) {
                    return Err(Error::PathEscape);
                }
            } else {
                canonical.push(&entry);
            }
            if is_private(&canonical) {
                return Err(Error::NotFound);
            }
        }
        let real = linked.then(|| self.real_rel(&canonical)).transpose()?;
        Ok(Located {
            abs,
            canonical,
            real,
        })
    }

    /// The names in a folder, as they are shown.
    pub fn names(&self, rel: &str) -> Result<HashSet<String>> {
        std::fs::read_dir(self.resolve(rel)?)?
            .map(|e| Ok(e?.file_name().to_string_lossy().into_owned()))
            .collect()
    }

    /// The canonical path `real` relative to the root. A link may spell the
    /// names differently, too, so they must be the listed ones here as well.
    fn real_rel(&self, real: &Path) -> Result<String> {
        let inside = real.strip_prefix(&self.real_root);
        let mut at = self.real_root.clone();
        let mut names = Vec::new();
        for c in inside.map_err(|_| Error::PathEscape)?.components() {
            let name = c.as_os_str().to_string_lossy().into_owned();
            at.push(entry_named(&at, &name)?);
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
        let (mut plain, mut odd) = (HashSet::new(), Vec::new());
        for entry in std::fs::read_dir(dir)?.flatten() {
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

/// Recently read folders: their modification time then, and their names.
#[derive(Default)]
struct NameCache {
    dirs: HashMap<PathBuf, (SystemTime, u64, Arc<Names>)>,
    tick: u64,
}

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
fn entry_named(dir: &Path, name: &str) -> Result<OsString> {
    static CACHE: LazyLock<(RandomState, Mutex<NameCache>)> = LazyLock::new(Default::default);
    let (hasher, cache) = &*CACHE;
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
        // A folder changed just now may change again within the same tick of
        // its clock (2 s on FAT), which nobody could tell from its time.
        if m.elapsed().is_ok_and(|age| age > Duration::from_secs(3)) {
            cache().put(dir, m, names.clone());
        }
    }
    names.find(name, hasher).unwrap_or(Err(Error::NotFound))
}

impl LocalProvider {
    /// Is `f`, just opened, really the item found `at` the path `rel`? Between
    /// the two, a part of the path may have been swapped for a symlink. Linux
    /// tells where an opened file is (`/proc/self/fd`). Elsewhere we look again,
    /// which only somebody who swaps it back in time could get around.
    fn verify_opened(&self, f: &File, rel: &str, at: &Located) -> Result<bool> {
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            if let Ok(now) = std::fs::read_link(format!("/proc/self/fd/{}", f.as_raw_fd())) {
                if now == at.canonical {
                    return Ok(true);
                }
                if !now.starts_with(&self.real_root) {
                    return Err(Error::PathEscape);
                }
                if is_private(&now) {
                    return Err(Error::NotFound);
                }
                if self.real_rel(&now).is_ok() {
                    return Ok(false);
                }
                // No such name: deleted since, or on a drive that ignores
                // case, where the kernel may remember another spelling.
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let (opened, there) = (f.metadata()?, std::fs::metadata(&at.abs)?);
            if (opened.dev(), opened.ino()) != (there.dev(), there.ino()) {
                return Ok(false);
            }
        }
        #[cfg(not(unix))]
        let _ = f;
        Ok(self.locate(rel)? == *at)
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
        let at = self.locate(rel)?;
        // Check first: opening a named pipe would block until somebody writes
        // to it.
        if !std::fs::metadata(&at.abs)?.is_dir() {
            return Err(Error::NotFound);
        }
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            let dir = File::open(&at.abs)?;
            if !self.verify_opened(&dir, rel, &at)? {
                return Ok(None);
            }
            // The one that is open, whatever is at its path by now.
            if let Ok(rd) = std::fs::read_dir(format!("/proc/self/fd/{}", dir.as_raw_fd())) {
                return Ok(Some((rd, at, Some(dir))));
            }
        }
        let rd = std::fs::read_dir(&at.abs)?;
        Ok((self.locate(rel)? == at).then_some((rd, at, None)))
    }

    /// [`Provider::open`]; `None` if the path changed meanwhile.
    fn try_open(&self, rel: &str) -> Result<Option<(File, FileInfo)>> {
        let at = self.locate(rel)?;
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
        if !self.verify_opened(&f, rel, &at)? {
            return Ok(None);
        }
        let meta = f.metadata()?;
        if meta.is_dir() {
            return Err(Error::IsDir);
        }
        Ok(Some((f, to_info(clean_rel(rel)?, at.real, &meta))))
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
fn to_info(rel: String, real: Option<String>, meta: &std::fs::Metadata) -> FileInfo {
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
        is_dir,
        size: if is_dir { 0 } else { meta.len() as i64 },
        modified: meta
            .modified()
            .ok()
            .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
            .and_then(|d| i128::try_from(d.as_nanos()).ok())
            .and_then(|n| time::OffsetDateTime::from_unix_timestamp_nanos(n).ok()),
    }
}

impl Provider for LocalProvider {
    fn kind(&self) -> &'static str {
        "local"
    }

    fn root(&self) -> &Path {
        &self.root
    }

    fn list_dir(&self, rel: &str) -> Result<Vec<FileInfo>> {
        let (rd, at, _open) = Self::retry(|| self.try_read_dir(rel))?;
        let base = clean_rel(rel)?;
        let base = base.as_str();
        let mut out: Vec<FileInfo> = Vec::new();
        let mut full = at.canonical;
        for entry in rd.flatten() {
            let Ok(meta) = entry.metadata() else { continue };
            let name = entry.file_name();
            full.push(&name);
            let private = is_private(&full);
            full.pop();
            if private {
                continue;
            }
            // Follow symlinks for the type, but skip ones escaping the root.
            let name = name.to_string_lossy();
            let below = |dir: &str| {
                let slash = if dir.is_empty() { "" } else { "/" };
                [dir, slash, &name].concat()
            };
            let child_rel = below(base);
            let info = if meta.file_type().is_symlink() {
                match self.stat(&child_rel) {
                    Ok(info) => info,
                    Err(_) => continue,
                }
            } else {
                to_info(child_rel, at.real.as_deref().map(below), &meta)
            };
            out.push(info);
        }
        out.sort_by(|a, b| {
            b.is_dir
                .cmp(&a.is_dir)
                .then_with(|| natural_cmp(file_name(&a.path), file_name(&b.path)))
        });
        // Names that are not valid Unicode may look the same.
        out.dedup_by(|a, b| a.path == b.path);
        Ok(out)
    }

    fn stat(&self, rel: &str) -> Result<FileInfo> {
        let Located { abs, real, .. } = self.locate(rel)?;
        let meta = std::fs::metadata(abs)?;
        Ok(to_info(clean_rel(rel)?, real, &meta))
    }

    fn open(&self, rel: &str) -> Result<(File, FileInfo)> {
        Self::retry(|| self.try_open(rel))
    }

    fn link(&self, rel: &str) -> Result<Option<String>> {
        self.resolve(rel)?;
        Ok(None)
    }

    fn local_path(&self, rel: &str) -> Result<PathBuf> {
        self.resolve(rel)
    }
}

/// Builds a provider for a storage row.
pub fn build_provider(kind: &str, root: &str) -> Result<Box<dyn Provider>> {
    match kind {
        "local" => Ok(Box::new(LocalProvider::new(root)?)),
        other => Err(Error::invalid(format!(
            "unsupported storage type {other:?}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[cfg(target_os = "linux")]
    #[test]
    fn opened_file_outside_root_is_refused() {
        // Simulates the race: whatever `resolve()` saw, the handle that was
        // actually opened is judged by where it really lives.
        let (d, p) = tree();
        let at = p.locate("top.txt").unwrap();
        let opened = |path: PathBuf| p.verify_opened(&File::open(path).unwrap(), "top.txt", &at);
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
        let before = p.locate("x/f.txt").unwrap();
        std::fs::rename(&x, &aside).unwrap();
        symlink("a/b", &x).unwrap();
        let f = File::open(&before.abs).unwrap();
        assert!(!p.verify_opened(&f, "x/f.txt", &before).unwrap());
        // Without the help of the kernel, too: the file has been deleted.
        std::fs::remove_file(p.root().join("a/b/f.txt")).unwrap();
        std::fs::write(p.root().join("a/b/f.txt"), b"hello").unwrap();
        assert!(!p.verify_opened(&f, "x/f.txt", &before).unwrap());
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
        for dir in ["", "a", "folder", "folder/b", "loop"] {
            for f in p.list_dir(dir).unwrap() {
                assert_eq!(p.stat(&f.path).unwrap(), f);
            }
        }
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
