//! Storage providers (§2.2). Every path argument goes through the provider's
//! single `resolve()` choke point (§7.3); callers must STILL enforce `read`
//! (or stronger) permission on top (§6.3).

use crate::error::{Error, Result};
use std::fs::File;
use std::path::{Component, Path, PathBuf};

/// A directory entry. `path` is root-relative, forward-slash, and directories
/// end with `/` (§4.0).
#[derive(Debug, Clone, PartialEq)]
pub struct FileInfo {
    pub path: String,
    pub is_dir: bool,
    pub size: i64,
    pub modified: Option<time::OffsetDateTime>,
}

/// The server's own files — database, backups, thumbnails, key files. If a
/// storage root happens to contain them (`/`, or the folder the server runs
/// in), they must stay out of reach: whoever may read that storage could
/// otherwise download the master key and every password hash.
#[derive(Debug, Default)]
pub struct PrivatePaths {
    /// Files and folders, with everything below.
    paths: Vec<PathBuf>,
    /// The database: also its `-wal`, `-shm` and `.bak-v*` siblings.
    db: Option<PathBuf>,
}

impl PrivatePaths {
    pub fn new(db: &Path, paths: &[PathBuf]) -> Self {
        // Resolve the parent, so files that do not exist yet are covered too.
        let real = |p: &Path| -> Option<PathBuf> {
            let name = p.file_name()?;
            let dir = p.parent().filter(|d| !d.as_os_str().is_empty());
            let dir = std::fs::canonicalize(dir.unwrap_or(Path::new("."))).ok()?;
            Some(dir.join(name))
        };
        PrivatePaths {
            paths: paths.iter().filter_map(|p| real(p)).collect(),
            db: real(db),
        }
    }

    /// Is the canonical path `p` one of them?
    pub fn contains(&self, p: &Path) -> bool {
        let name = |p: &Path| p.file_name().map(|n| n.to_string_lossy().into_owned());
        self.paths.iter().any(|x| p.starts_with(x))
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

/// Whether the canonical path `p` belongs to the server itself.
pub fn is_private(p: &Path) -> bool {
    PRIVATE.get().is_some_and(|x| x.contains(p))
}

pub trait Provider: Send + Sync {
    fn kind(&self) -> &'static str;
    fn root(&self) -> &Path;
    /// Immediate children of a directory, directories first then by path.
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

/// Serves a local directory subtree.
pub struct LocalProvider {
    root: PathBuf,
    real_root: PathBuf,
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

    /// Validates a relative path and returns the absolute on-disk path.
    /// Layers: reject NUL/control chars and drive prefixes; normalize `..`
    /// lexically against a virtual `/`; require lexical containment; require
    /// symlink-resolved containment (of the path, or its deepest existing
    /// ancestor) so an in-root symlink cannot point outside.
    pub fn resolve(&self, rel: &str) -> Result<PathBuf> {
        let clean = clean_rel(rel)?;
        let parts: Vec<&str> = clean.split('/').filter(|s| !s.is_empty()).collect();
        let mut abs = self.root.clone();
        for p in &parts {
            abs.push(p);
        }
        if !abs.starts_with(&self.root) {
            return Err(Error::PathEscape);
        }
        match std::fs::canonicalize(&abs) {
            Ok(real) => {
                if !real.starts_with(&self.real_root) {
                    return Err(Error::PathEscape);
                }
                if is_private(&real) {
                    return Err(Error::NotFound);
                }
            }
            Err(_) => {
                let mut anc = abs.parent();
                while let Some(a) = anc {
                    if !a.starts_with(&self.root) {
                        break;
                    }
                    if let Ok(real) = std::fs::canonicalize(a) {
                        if !real.starts_with(&self.real_root) {
                            return Err(Error::PathEscape);
                        }
                        break;
                    }
                    anc = a.parent();
                }
            }
        }
        Ok(abs)
    }
}

impl LocalProvider {
    /// Closes the check-then-open race in `resolve()`: if a path component
    /// was swapped for a symlink after the check, the file actually opened
    /// lies outside the root. On Linux the kernel reports the opened file's
    /// real path (`/proc/self/fd`), so verify that; where it is unavailable
    /// (no procfs, other OSes) the `resolve()` checks stand alone.
    fn verify_opened(&self, f: &File) -> Result<()> {
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            if let Ok(real) = std::fs::read_link(format!("/proc/self/fd/{}", f.as_raw_fd())) {
                if !real.starts_with(&self.real_root) {
                    return Err(Error::PathEscape);
                }
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = f;
        Ok(())
    }
}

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
    Ok(parts.join("/"))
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

/// Normalizes a relative path for output: forward slashes, no leading slash,
/// directories with a trailing slash.
fn normalize_rel(rel: &str, is_dir: bool) -> String {
    let s = rel.replace('\\', "/");
    let s = s.trim_matches('/');
    if is_dir && !s.is_empty() {
        format!("{s}/")
    } else {
        s.to_string()
    }
}

fn to_info(rel: &str, meta: &std::fs::Metadata) -> FileInfo {
    let is_dir = meta.is_dir();
    FileInfo {
        path: normalize_rel(rel, is_dir),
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
        let abs = self.resolve(rel)?;
        let rd = std::fs::read_dir(&abs)?;
        let base = clean_rel(rel)?;
        let base = base.as_str();
        let real_dir = std::fs::canonicalize(&abs)?;
        let mut out = Vec::new();
        for entry in rd.flatten() {
            let Ok(meta) = entry.metadata() else { continue };
            if is_private(&real_dir.join(entry.file_name())) {
                continue;
            }
            // Follow symlinks for the type, but skip ones escaping the root.
            let name = entry.file_name().to_string_lossy().into_owned();
            let child_rel = if base.is_empty() {
                name
            } else {
                format!("{base}/{name}")
            };
            let meta = if meta.file_type().is_symlink() {
                match self
                    .resolve(&child_rel)
                    .and_then(|p| Ok(std::fs::metadata(p)?))
                {
                    Ok(m) => m,
                    Err(_) => continue,
                }
            } else {
                meta
            };
            out.push(to_info(&child_rel, &meta));
        }
        out.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| a.path.cmp(&b.path)));
        Ok(out)
    }

    fn stat(&self, rel: &str) -> Result<FileInfo> {
        let abs = self.resolve(rel)?;
        let meta = std::fs::metadata(abs)?;
        Ok(to_info(&clean_rel(rel)?, &meta))
    }

    fn open(&self, rel: &str) -> Result<(File, FileInfo)> {
        let abs = self.resolve(rel)?;
        // Check first: Windows refuses to open() a directory ("access
        // denied"), which would otherwise surface as a 500, and opening a
        // named pipe would block until somebody writes to it.
        let kind = std::fs::metadata(&abs)?.file_type();
        if kind.is_dir() {
            return Err(Error::IsDir);
        }
        if !kind.is_file() {
            return Err(Error::invalid("not a regular file"));
        }
        let f = File::open(abs)?;
        self.verify_opened(&f)?;
        let meta = f.metadata()?;
        if meta.is_dir() {
            return Err(Error::IsDir);
        }
        Ok((f, to_info(&clean_rel(rel)?, &meta)))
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
        std::fs::create_dir(root.join("keys")).unwrap();
        let private = PrivatePaths::new(
            &d.path().join("filetag.db"),
            &[
                d.path().join("thumbnails"),
                d.path().join("keys/master.key"),
            ],
        );
        for p in [
            "filetag.db",
            "filetag.db-wal",
            "filetag.db.bak-v4",
            "thumbnails",
            "thumbnails/ab/x.png",
            "keys/master.key",
        ] {
            assert!(private.contains(&root.join(p)), "{p}");
        }
        for p in ["library/a.txt", "sub/filetag.db", "keys", "thumbnails2"] {
            assert!(!private.contains(&root.join(p)), "{p}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn opened_file_outside_root_is_refused() {
        // Simulates the race: whatever `resolve()` saw, the handle that was
        // actually opened is judged by where it really lives.
        let (d, p) = tree();
        let inside = File::open(p.root().join("top.txt")).unwrap();
        assert!(p.verify_opened(&inside).is_ok());
        let outside = File::open(d.path().join("secret.txt")).unwrap();
        assert!(matches!(p.verify_opened(&outside), Err(Error::PathEscape)));
        // `root-evil` shares the root's name as a string prefix: still outside.
        std::fs::write(d.path().join("root-evil/x"), b"x").unwrap();
        let sibling = File::open(d.path().join("root-evil/x")).unwrap();
        assert!(matches!(p.verify_opened(&sibling), Err(Error::PathEscape)));
    }

    #[test]
    fn traversal_is_neutralized_or_rejected() {
        let (_d, p) = tree();
        // `..` collapses against the virtual root, so it stays inside.
        assert_eq!(
            p.resolve("../../secret.txt").unwrap(),
            p.root().join("secret.txt")
        );
        assert!(p.stat("../secret.txt").is_err());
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
        assert!(matches!(p.open("a/"), Err(Error::IsDir)));
        assert!(matches!(p.stat("nope"), Err(Error::NotFound)));
    }
}
