use crate::ndjson::FileRecord;
use std::collections::HashSet;
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use time::OffsetDateTime;

/// Says something on stderr, if anybody can still read it there: `eprintln!` is
/// a panic otherwise, and would end the scan.
macro_rules! warning {
    ($($what:tt)*) => {{
        let _ = writeln!(std::io::stderr(), "warning: {}", format_args!($($what)*));
    }};
}

/// Options for a single scan run.
pub struct ScanOptions {
    pub root: PathBuf,
    pub max_depth: Option<u32>,
    pub skip_hidden: bool,
    pub max_path_length: usize,
    pub follow_symlinks: bool,
    /// Entry names (files or directories) to skip entirely, e.g.
    /// `node_modules`, `.git`, `Thumbs.db`. Exact match; ASCII
    /// case-insensitive on Windows.
    pub exclude: Vec<String>,
    /// Decides by absolute (canonical) path what else to leave out.
    pub skip: fn(&Path) -> bool,
    /// `root` is given without symlinks and is meant as that very folder: if
    /// one leads there by now, the walk fails rather than start elsewhere.
    pub exact_root: bool,
}

impl ScanOptions {
    /// Defaults: unlimited depth, hidden entries included, no exclusions,
    /// symlinks not followed, Windows' extended path limit.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        ScanOptions {
            root: root.into(),
            max_depth: None,
            skip_hidden: false,
            max_path_length: 32767,
            follow_symlinks: false,
            exclude: Vec::new(),
            skip: |_| false,
            exact_root: false,
        }
    }

    fn excluded(&self, name: &str) -> bool {
        self.exclude.iter().any(|x| {
            if cfg!(windows) {
                x.eq_ignore_ascii_case(name)
            } else {
                x == name
            }
        })
    }
}

/// How a walk ended.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct WalkReport {
    /// `false` when `visit` asked to stop early.
    pub completed: bool,
    /// Relative paths that exist but could not be examined: folders that could
    /// not be listed (`a/b/`; `""` is the root itself) and entries whose
    /// metadata could not be read. Nothing is known about them or anything
    /// below, so a caller must not conclude that their contents are gone.
    pub unread: Vec<String>,
}

/// One folder being walked: its remaining entries, and the canonical path of
/// the followed symlink that led here, if any.
struct Frame {
    entries: std::vec::IntoIter<std::fs::DirEntry>,
    /// Its path, by way of followed links.
    path: PathBuf,
    /// The same without symlinks.
    real: PathBuf,
    /// The open folder that the entries are looked up in, where there can be
    /// one (see [`open_folder`]).
    held: Option<File>,
    depth: u32,
    link: Option<PathBuf>,
}

/// A folder to read.
struct Place<'a> {
    /// Its path, by way of followed links.
    path: &'a Path,
    /// The same without symlinks.
    real: &'a Path,
    /// Its entry in the open folder above. `None` for the root, for a followed
    /// link, and where that folder is not held open.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    entry: Option<&'a Path>,
}

/// Walks `opts.root`, handing each record to `visit` as soon as it is read
/// (directory before its contents), so callers can stream results instead of
/// holding a whole disk in memory. `visit` returns `false` to stop early.
/// `Err` only when the root itself is unusable; anything unreadable below it
/// is skipped with a warning on stderr and listed in the report.
///
/// Uses an explicit stack: a tree may be thousands of folders deep, and
/// overflowing the thread's stack would abort the whole process.
pub fn walk(
    opts: &ScanOptions,
    mut visit: impl FnMut(FileRecord) -> bool,
) -> Result<WalkReport, String> {
    let root = opts
        .root
        .canonicalize()
        .map_err(|e| format!("cannot canonicalize root {:?}: {e}", opts.root))?;
    if !root.is_dir() {
        return Err(format!("root {:?} is not a directory", opts.root));
    }
    if opts.exact_root && root != opts.root {
        return Err(format!("root {:?} is behind a symbolic link", opts.root));
    }
    let mut report = WalkReport::default();
    // Folders reached through followed links (and the root), to detect loops.
    let mut visited: HashSet<PathBuf> = HashSet::from([root.clone()]);
    let top = Place {
        path: &root,
        real: &root,
        entry: None,
    };
    let (entries, held) = read_sorted(&top, "", &mut report.unread);
    let mut stack = vec![Frame {
        entries,
        path: root.clone(),
        real: root.clone(),
        held,
        depth: 0,
        link: None,
    }];
    while let Some(top) = stack.last_mut() {
        let depth = top.depth;
        let Some(entry) = top.entries.next() else {
            if let Some(canon) = stack.pop().and_then(|f| f.link) {
                visited.remove(&canon);
            }
            continue;
        };
        let found = examine(&root, &top.path, &entry, opts, &visited, &mut report.unread);
        let Some(item) = found else {
            continue;
        };
        let (path, is_dir) = (item.record.path.clone(), item.record.is_dir);
        if !visit(item.record) {
            return Ok(report);
        }
        if is_dir && opts.max_depth.is_none_or(|max| depth < max) {
            if let Some(canon) = &item.link {
                visited.insert(canon.clone());
            }
            let real = match &item.link {
                Some(canon) => canon.clone(),
                None => top.real.join(entry.file_name()),
            };
            let listed = entry.path();
            let place = Place {
                path: &item.real_path,
                real: &real,
                entry: (top.held.is_some() && item.link.is_none()).then_some(&*listed),
            };
            let (entries, held) = read_sorted(&place, &path, &mut report.unread);
            // Nothing more is looked up in it. Not one handle for each folder
            // on the way: a tree may be thousands deep.
            if top.entries.len() == 0 {
                top.held = None;
            }
            stack.push(Frame {
                entries,
                path: item.real_path,
                real,
                held,
                depth: depth + 1,
                link: item.link,
            });
        }
    }
    report.completed = true;
    Ok(report)
}

/// Opens a folder that was just found to be one, and makes sure it still is:
/// whoever can write there may have put a symlink in its place since, or in
/// that of a folder above, to have what is elsewhere listed under this path.
///
/// Linux reads the opened folder itself (`/proc/self/fd`), whatever is at its
/// path by now, and opens its entries through it, too. Elsewhere we look again
/// once it is open, which only somebody who swaps it back in time could get
/// around.
fn open_folder(at: &Place) -> std::io::Result<(std::fs::ReadDir, Option<File>)> {
    let changed = || std::io::Error::other("a symbolic link has taken its place");
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::MetadataExt;
        // With the dot it opens nothing but folders: a named pipe would block.
        let dir = File::open(at.entry.unwrap_or(at.path).join("."))?;
        let held = PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()));
        if let Ok(entries) = std::fs::read_dir(&held) {
            let id = |m: std::fs::Metadata| (m.dev(), m.ino());
            let opened = id(dir.metadata()?);
            let same = match at.entry {
                // Only the name itself can have changed in the open folder.
                Some(entry) => {
                    let now = std::fs::symlink_metadata(entry)?;
                    now.is_dir() && id(now) == opened
                }
                // Where the kernel says it is. On a disk that ignores case it
                // may spell a name differently: then by looking again.
                None => {
                    std::fs::read_link(&held).is_ok_and(|now| now == at.real)
                        || (id(std::fs::metadata(at.real)?) == opened
                            && at.path.canonicalize()? == at.real)
                }
            };
            return match same {
                true => Ok((entries, Some(dir))),
                false => Err(changed()),
            };
        }
    }
    // Extended-length form on Windows, as the canonical root is.
    #[cfg(windows)]
    let path = &crate::windows::to_extended_path(at.path);
    #[cfg(not(windows))]
    let path = at.path;
    let entries = std::fs::read_dir(path)?;
    if path.canonicalize()? != at.real {
        return Err(changed());
    }
    Ok((entries, None))
}

/// The folder's entries sorted by name (deterministic order), and the folder
/// held open for them, if any. A folder that cannot be listed, even partly, is
/// added to `unread`.
fn read_sorted(
    at: &Place,
    rel: &str,
    unread: &mut Vec<String>,
) -> (std::vec::IntoIter<std::fs::DirEntry>, Option<File>) {
    let dir = at.path;
    let mut out: Vec<std::fs::DirEntry> = Vec::new();
    let mut held = None;
    match open_folder(at) {
        Ok((entries, open)) => {
            held = open;
            let mut partial = false;
            for e in entries {
                match e {
                    Ok(e) => out.push(e),
                    Err(e) => {
                        warning!("error reading entry in {dir:?}: {e}");
                        partial = true;
                    }
                }
            }
            if partial {
                unread.push(rel.to_string());
            }
        }
        Err(e) => {
            warning!("cannot read directory {dir:?}: {e}");
            unread.push(rel.to_string());
        }
    }
    out.sort_by_key(|e| e.file_name());
    (out.into_iter(), held)
}

/// Scan `opts.root` and return every record, sorted by path (directories
/// before their contents) for deterministic output. `Err` when the root is
/// unusable.
pub fn scan_records(opts: &ScanOptions) -> Result<Vec<FileRecord>, String> {
    let mut records: Vec<FileRecord> = Vec::new();
    let report = walk(opts, |r| {
        records.push(r);
        true
    })?;
    // Not to be mistaken for an empty folder.
    if report.unread.iter().any(String::is_empty) {
        return Err(format!("root {:?} cannot be read", opts.root));
    }
    records.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(records)
}

/// Perform a full scan of `opts.root`, emitting NDJSON lines to `out`.
/// Entries are collected and sorted before emission for deterministic output.
/// Each line also names `root`, if given: it tells several scans apart.
/// `Err` when the root is unusable or the output cannot be written.
pub fn scan_and_emit<W: Write>(
    opts: &ScanOptions,
    root: Option<&str>,
    out: &mut W,
) -> Result<(), String> {
    for record in scan_records(opts)? {
        writeln!(out, "{}", record.to_json_line(root))
            .map_err(|e| format!("failed to write output: {e}"))?;
    }
    out.flush()
        .map_err(|e| format!("failed to write output: {e}"))
}

/// An entry worth reporting.
struct Item {
    record: FileRecord,
    /// Where to read it from (extended-length form on Windows).
    real_path: PathBuf,
    /// Canonical target, when it is a followed symlink.
    link: Option<PathBuf>,
}

/// Turns an entry of the folder `dir` into a record; `None` when it is skipped
/// (hidden, excluded, unfollowed link, unreadable …). Unreadable ones go to
/// `unread`.
fn examine(
    root: &Path,
    dir: &Path,
    entry: &std::fs::DirEntry,
    opts: &ScanOptions,
    visited: &HashSet<PathBuf>,
    unread: &mut Vec<String>,
) -> Option<Item> {
    // Not `entry.path()`: that may be in the open folder (see [`open_folder`]).
    let entry_path = dir.join(entry.file_name());

    // Names are kept verbatim so that paths still resolve on disk (§3.2): a
    // full-width slash (U+FF0F) or, except on Windows, a backslash is an
    // ordinary character. Bytes that are not valid Unicode show as U+FFFD.
    let file_name = entry.file_name().to_string_lossy().into_owned();

    // Skip hidden files/dirs when requested
    if opts.skip_hidden && file_name.starts_with('.') {
        return None;
    }

    // Skip excluded names (and, for directories, everything inside)
    if opts.excluded(&file_name) || (opts.skip)(&entry_path) {
        return None;
    }

    // Reserved device names (CON, NUL, aux.c …) cannot be opened reliably on
    // Windows; elsewhere they are ordinary names.
    if cfg!(windows) && is_windows_reserved_name(&file_name) {
        warning!("skipping Windows reserved name {entry_path:?}");
        return None;
    }

    // Get metadata — of the link itself, not its target
    let symlink_meta = match entry.metadata() {
        Ok(m) => m,
        // Deleted between listing and now: simply not there any more.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            warning!("cannot read metadata for {entry_path:?}: {e}");
            // File or folder? Unknown, so keep both spellings.
            if let Some(p) = build_relative_path(root, &entry_path, false) {
                unread.push(format!("{p}/"));
                unread.push(p);
            }
            return None;
        }
    };

    // Decide whether to follow this symlink
    let (meta, link) = if symlink_meta.file_type().is_symlink() {
        if !opts.follow_symlinks {
            return None;
        }
        match entry_path.canonicalize() {
            Ok(canon) => {
                if visited.contains(&canon) {
                    warning!("symlink loop detected at {entry_path:?}, skipping");
                    return None;
                }
                match std::fs::metadata(&entry_path) {
                    Ok(m) => (m, Some(canon)),
                    Err(e) => {
                        warning!("cannot follow symlink {entry_path:?}: {e}");
                        return None;
                    }
                }
            }
            Err(e) => {
                warning!("cannot canonicalize symlink {entry_path:?}: {e}");
                return None;
            }
        }
    } else {
        (symlink_meta, None)
    };

    let is_dir = meta.is_dir();
    let Some(relative) = build_relative_path(root, &entry_path, is_dir) else {
        warning!("cannot build relative path for {entry_path:?}, skipping");
        return None;
    };

    // Enforce max_path_length on the relative path (in bytes)
    if relative.len() > opts.max_path_length {
        warning!(
            "path too long ({} bytes), skipping: {relative}",
            relative.len()
        );
        return None;
    }

    // Apply Windows long-path prefix when building the real path to open
    #[cfg(windows)]
    let real_path = crate::windows::to_extended_path(&entry_path);
    #[cfg(not(windows))]
    let real_path = entry_path;

    Some(Item {
        record: FileRecord {
            path: relative,
            is_dir,
            size_bytes: if is_dir { None } else { Some(meta.len()) },
            modified_at_fs: system_time_to_utc(meta.modified().ok()),
            created_at_fs: get_created_at(&meta),
        },
        real_path,
        link,
    })
}

/// Build the relative path string from root to entry, using forward slashes.
/// Directories get a trailing `/`. Files do not.
/// The root itself is never emitted.
fn build_relative_path(root: &Path, entry_path: &Path, is_dir: bool) -> Option<String> {
    let parts: Vec<_> = entry_path
        .strip_prefix(root)
        .ok()?
        .components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect();
    let mut path = parts.join("/");
    if is_dir {
        path.push('/');
    }
    Some(path)
}

/// Convert `SystemTime` to a UTC timestamp, returning `None` when it cannot
/// be represented (pre-epoch or absurd far-future mtimes must not panic).
fn system_time_to_utc(t: Option<SystemTime>) -> Option<OffsetDateTime> {
    let d = t?.duration_since(SystemTime::UNIX_EPOCH).ok()?;
    OffsetDateTime::from_unix_timestamp_nanos(i128::try_from(d.as_nanos()).ok()?).ok()
}

/// Get the birth/created time. On Linux this is typically unavailable → null.
fn get_created_at(meta: &std::fs::Metadata) -> Option<OffsetDateTime> {
    #[cfg(windows)]
    {
        system_time_to_utc(meta.created().ok())
    }
    #[cfg(not(windows))]
    {
        // On Linux, `created()` returns Err on ext4/most filesystems.
        // Per spec (§3.2): store null, do not error.
        system_time_to_utc(meta.created().ok())
    }
}

/// Returns true if `name` (case-insensitive, without extension) is a Windows
/// reserved device name: CON, PRN, AUX, NUL, COM1–COM9, LPT1–LPT9.
///
/// This function is pure/portable and is used for unit tests on all platforms.
pub fn is_windows_reserved_name(name: &str) -> bool {
    // Whatever comes after the first dot makes no difference: `NUL.tar.gz`.
    let stem = name.split('.').next().unwrap_or_default();
    let upper = stem.to_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    // ─── Unit tests: portable helpers ────────────────────────────────────────

    #[test]
    fn test_reserved_name_basic() {
        assert!(is_windows_reserved_name("CON"));
        assert!(is_windows_reserved_name("con"));
        assert!(is_windows_reserved_name("Con"));
        assert!(is_windows_reserved_name("PRN"));
        assert!(is_windows_reserved_name("AUX"));
        assert!(is_windows_reserved_name("NUL"));
        assert!(is_windows_reserved_name("COM1"));
        assert!(is_windows_reserved_name("COM9"));
        assert!(is_windows_reserved_name("LPT1"));
        assert!(is_windows_reserved_name("LPT9"));
    }

    #[test]
    fn test_reserved_name_with_extension() {
        // e.g. "CON.txt" is also reserved on Windows
        assert!(is_windows_reserved_name("CON.txt"));
        assert!(is_windows_reserved_name("nul.log"));
        assert!(is_windows_reserved_name("COM3.dat"));
        assert!(is_windows_reserved_name("nul.tar.gz"));
    }

    #[test]
    fn test_not_reserved() {
        assert!(!is_windows_reserved_name("CONSOLE"));
        assert!(!is_windows_reserved_name("connect"));
        assert!(!is_windows_reserved_name("LPT10"));
        assert!(!is_windows_reserved_name("COM10"));
        assert!(!is_windows_reserved_name("readme"));
        assert!(!is_windows_reserved_name(".con"));
        assert!(!is_windows_reserved_name(""));
    }

    #[test]
    fn test_fullwidth_slash_kept_verbatim() {
        let recs = run_scan(
            |tmp| {
                fs::write(tmp.path().join("作品／角色.txt"), b"x").unwrap();
            },
            None,
            false,
            false,
        );
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].path, "作品／角色.txt");
    }

    #[test]
    fn test_exclude_and_early_stop() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join("node_modules/x")).unwrap();
        fs::create_dir_all(tmp.path().join("keep")).unwrap();
        fs::write(tmp.path().join("keep/a.txt"), b"a").unwrap();
        fs::write(tmp.path().join("keep/b.txt"), b"b").unwrap();
        let mut opts = ScanOptions::new(tmp.path());
        opts.exclude = vec!["node_modules".into()];
        let all = scan_records(&opts).unwrap();
        assert!(all.iter().all(|r| !r.path.starts_with("node_modules")));
        assert_eq!(all.len(), 3);
        let mut seen = 0;
        let done = walk(&opts, |_| {
            seen += 1;
            seen < 2
        })
        .unwrap();
        assert!(!done.completed);
        assert_eq!(seen, 2);
        assert!(walk(&ScanOptions::new(tmp.path().join("keep/a.txt")), |_| true).is_err());
    }

    // ─── Integration tests: actual filesystem scanning ────────────────────────

    /// Build a temp tree and return (temp_dir, records).
    fn run_scan(
        build: impl FnOnce(&TempDir),
        max_depth: Option<u32>,
        skip_hidden: bool,
        follow_symlinks: bool,
    ) -> Vec<FileRecord> {
        let tmp = TempDir::new().unwrap();
        build(&tmp);

        let opts = ScanOptions {
            root: tmp.path().to_path_buf(),
            max_depth,
            skip_hidden,
            max_path_length: 32767,
            follow_symlinks,
            exclude: Vec::new(),
            skip: |_| false,
            exact_root: false,
        };

        let mut buf: Vec<u8> = Vec::new();
        scan_and_emit(&opts, None, &mut buf).unwrap();

        let output = String::from_utf8(buf).unwrap();
        output
            .lines()
            .filter(|l| !l.is_empty())
            .map(|l| serde_json::from_str::<FileRecord>(l).expect("valid JSON line"))
            .collect()
    }

    #[test]
    fn test_dirs_end_with_slash_files_do_not() {
        let records = run_scan(
            |tmp| {
                fs::create_dir(tmp.path().join("subdir")).unwrap();
                fs::write(tmp.path().join("subdir/file.txt"), b"hello").unwrap();
                fs::write(tmp.path().join("top.txt"), b"top").unwrap();
            },
            None,
            false,
            false,
        );

        let dirs: Vec<_> = records.iter().filter(|r| r.is_dir).collect();
        let files: Vec<_> = records.iter().filter(|r| !r.is_dir).collect();

        assert!(!dirs.is_empty(), "expected at least one directory record");
        for d in &dirs {
            assert!(
                d.path.ends_with('/'),
                "directory path must end with '/': {}",
                d.path
            );
        }
        for f in &files {
            assert!(
                !f.path.ends_with('/'),
                "file path must NOT end with '/': {}",
                f.path
            );
        }
    }

    #[test]
    fn test_file_has_size_dir_has_null() {
        let records = run_scan(
            |tmp| {
                fs::create_dir(tmp.path().join("d")).unwrap();
                fs::write(tmp.path().join("d/data.bin"), b"12345").unwrap();
            },
            None,
            false,
            false,
        );

        for r in &records {
            if r.is_dir {
                assert_eq!(
                    r.size_bytes, None,
                    "directory size_bytes must be null: {}",
                    r.path
                );
            } else {
                assert!(
                    r.size_bytes.is_some(),
                    "file size_bytes must be non-null: {}",
                    r.path
                );
                assert_eq!(r.size_bytes, Some(5), "unexpected size for data.bin");
            }
        }
    }

    #[test]
    fn test_relative_paths_no_leading_slash() {
        let records = run_scan(
            |tmp| {
                fs::create_dir(tmp.path().join("a")).unwrap();
                fs::create_dir(tmp.path().join("a/b")).unwrap();
                fs::write(tmp.path().join("a/b/c.txt"), b"c").unwrap();
            },
            None,
            false,
            false,
        );

        for r in &records {
            assert!(
                !r.path.starts_with('/'),
                "path must not start with '/': {}",
                r.path
            );
            assert!(
                !r.path.contains('\\'),
                "path must use forward slashes only: {}",
                r.path
            );
        }

        let paths: Vec<&str> = records.iter().map(|r| r.path.as_str()).collect();
        assert!(paths.contains(&"a/"), "expected 'a/'");
        assert!(paths.contains(&"a/b/"), "expected 'a/b/'");
        assert!(paths.contains(&"a/b/c.txt"), "expected 'a/b/c.txt'");
    }

    #[test]
    fn test_root_itself_not_emitted() {
        let records = run_scan(
            |tmp| {
                fs::write(tmp.path().join("file.txt"), b"x").unwrap();
            },
            None,
            false,
            false,
        );

        for r in &records {
            assert_ne!(r.path, "", "root itself must not be emitted as empty path");
            assert_ne!(r.path, "/", "root itself must not be emitted as '/'");
        }
    }

    #[test]
    fn test_skip_hidden() {
        let records = run_scan(
            |tmp| {
                fs::write(tmp.path().join(".hidden_file"), b"h").unwrap();
                fs::create_dir(tmp.path().join(".hidden_dir")).unwrap();
                fs::write(tmp.path().join("visible.txt"), b"v").unwrap();
            },
            None,
            true, // skip_hidden = true
            false,
        );

        for r in &records {
            let name = r.path.trim_end_matches('/');
            let base = name.rsplit('/').next().unwrap_or(name);
            assert!(
                !base.starts_with('.'),
                "hidden entry must be skipped: {}",
                r.path
            );
        }

        let paths: Vec<&str> = records.iter().map(|r| r.path.as_str()).collect();
        assert!(
            paths.contains(&"visible.txt"),
            "visible.txt must be present"
        );
        assert_eq!(records.len(), 1, "only one record expected");
    }

    #[test]
    fn test_hidden_not_skipped_when_flag_off() {
        let records = run_scan(
            |tmp| {
                fs::write(tmp.path().join(".hidden"), b"h").unwrap();
                fs::write(tmp.path().join("visible.txt"), b"v").unwrap();
            },
            None,
            false, // skip_hidden = false
            false,
        );

        let paths: Vec<&str> = records.iter().map(|r| r.path.as_str()).collect();
        assert!(
            paths.contains(&".hidden"),
            ".hidden must appear when flag is off"
        );
    }

    #[test]
    fn test_max_depth_zero() {
        // depth 0 means only emit entries immediately inside root (depth 0 = root level)
        let records = run_scan(
            |tmp| {
                fs::create_dir(tmp.path().join("level1")).unwrap();
                fs::create_dir(tmp.path().join("level1/level2")).unwrap();
                fs::write(tmp.path().join("level1/level2/deep.txt"), b"d").unwrap();
                fs::write(tmp.path().join("top.txt"), b"t").unwrap();
            },
            Some(0),
            false,
            false,
        );

        // At max_depth=0 we enter root (depth=0) and emit its children,
        // but do NOT recurse into them (that would require depth=1).
        // So we expect "level1/" and "top.txt" but not "level1/level2/" etc.
        let paths: Vec<&str> = records.iter().map(|r| r.path.as_str()).collect();
        assert!(paths.contains(&"top.txt"));
        assert!(paths.contains(&"level1/"));
        assert!(
            !paths.contains(&"level1/level2/"),
            "level2 must not appear at max_depth=0"
        );
    }

    #[test]
    fn test_max_depth_one() {
        let records = run_scan(
            |tmp| {
                fs::create_dir(tmp.path().join("a")).unwrap();
                fs::create_dir(tmp.path().join("a/b")).unwrap();
                fs::write(tmp.path().join("a/b/c.txt"), b"x").unwrap();
                fs::write(tmp.path().join("a/file.txt"), b"y").unwrap();
            },
            Some(1),
            false,
            false,
        );

        let paths: Vec<&str> = records.iter().map(|r| r.path.as_str()).collect();
        assert!(paths.contains(&"a/"), "'a/' must be present");
        assert!(paths.contains(&"a/b/"), "'a/b/' must be present at depth=1");
        assert!(
            paths.contains(&"a/file.txt"),
            "'a/file.txt' must be present"
        );
        // depth=1 means: root scan at depth=0 emits a/, then recurse into a/ at depth=1.
        // At depth=1 we emit a/b/ and a/file.txt, but don't recurse into a/b/ (that's depth=2).
        assert!(
            !paths.contains(&"a/b/c.txt"),
            "c.txt must not appear at max_depth=1"
        );
    }

    #[test]
    fn test_deterministic_ordering() {
        let records1 = run_scan(
            |tmp| {
                fs::write(tmp.path().join("z.txt"), b"z").unwrap();
                fs::write(tmp.path().join("a.txt"), b"a").unwrap();
                fs::write(tmp.path().join("m.txt"), b"m").unwrap();
            },
            None,
            false,
            false,
        );

        let records2 = run_scan(
            |tmp| {
                fs::write(tmp.path().join("m.txt"), b"m").unwrap();
                fs::write(tmp.path().join("z.txt"), b"z").unwrap();
                fs::write(tmp.path().join("a.txt"), b"a").unwrap();
            },
            None,
            false,
            false,
        );

        let paths1: Vec<&str> = records1.iter().map(|r| r.path.as_str()).collect();
        let paths2: Vec<&str> = records2.iter().map(|r| r.path.as_str()).collect();
        assert_eq!(
            paths1, paths2,
            "output must be deterministic regardless of creation order"
        );
        assert_eq!(paths1, vec!["a.txt", "m.txt", "z.txt"]);
    }

    #[test]
    fn test_modified_at_present() {
        let records = run_scan(
            |tmp| {
                fs::write(tmp.path().join("file.txt"), b"data").unwrap();
            },
            None,
            false,
            false,
        );

        assert_eq!(records.len(), 1);
        assert!(
            records[0].modified_at_fs.is_some(),
            "modified_at_fs should be present for a regular file"
        );
    }

    #[test]
    fn unreadable_places_are_reported_not_fatal() {
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("good.txt"), b"ok").unwrap();
        fs::create_dir(tmp.path().join("later")).unwrap();
        // Removing a folder right after it was reported makes listing it fail
        // the way an unreadable one does — also when the tests run as root.
        let mut seen = Vec::new();
        let report = walk(&ScanOptions::new(tmp.path()), |r| {
            if r.path == "later/" {
                fs::remove_dir(tmp.path().join("later")).unwrap();
            }
            seen.push(r.path);
            true
        })
        .unwrap();
        assert!(report.completed);
        assert_eq!(seen, ["good.txt", "later/"]);
        assert_eq!(report.unread, ["later/"]);
    }

    #[test]
    fn skip_by_path_and_unusable_root() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("data/x")).unwrap();
        fs::create_dir_all(root.join("lib/data")).unwrap();
        let mut opts = ScanOptions::new(&root);
        opts.skip = |p| p.ends_with("data") && !p.ends_with("lib/data");
        let got: Vec<String> = scan_records(&opts)
            .unwrap()
            .into_iter()
            .map(|r| r.path)
            .collect();
        assert_eq!(
            got,
            ["lib/", "lib/data/"],
            "only that exact path is skipped"
        );
        assert!(
            scan_and_emit(&ScanOptions::new(root.join("nope")), None, &mut Vec::new()).is_err()
        );
    }

    #[test]
    fn test_deep_nested_structure() {
        let records = run_scan(
            |tmp| {
                // Create a/b/c/d/file.txt
                fs::create_dir_all(tmp.path().join("a/b/c/d")).unwrap();
                fs::write(tmp.path().join("a/b/c/d/file.txt"), b"deep").unwrap();
                fs::write(tmp.path().join("a/b/c/shallow.txt"), b"shallow").unwrap();
            },
            None,
            false,
            false,
        );

        let paths: Vec<&str> = records.iter().map(|r| r.path.as_str()).collect();
        assert!(paths.contains(&"a/"));
        assert!(paths.contains(&"a/b/"));
        assert!(paths.contains(&"a/b/c/"));
        assert!(paths.contains(&"a/b/c/d/"));
        assert!(paths.contains(&"a/b/c/d/file.txt"));
        assert!(paths.contains(&"a/b/c/shallow.txt"));
    }

    #[test]
    fn test_ndjson_output_format() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir(tmp.path().join("dir")).unwrap();
        fs::write(tmp.path().join("dir/file.txt"), b"hello").unwrap();

        let opts = ScanOptions {
            root: tmp.path().to_path_buf(),
            max_depth: None,
            skip_hidden: false,
            max_path_length: 32767,
            follow_symlinks: false,
            exclude: Vec::new(),
            skip: |_| false,
            exact_root: false,
        };

        let mut buf: Vec<u8> = Vec::new();
        scan_and_emit(&opts, None, &mut buf).unwrap();

        let output = String::from_utf8(buf).unwrap();
        for line in output.lines() {
            let v: serde_json::Value =
                serde_json::from_str(line).expect("each line must be valid JSON");
            assert!(v.get("path").is_some(), "record must have 'path'");
            assert!(v.get("is_dir").is_some(), "record must have 'is_dir'");
            assert!(
                v.get("size_bytes").is_some(),
                "record must have 'size_bytes'"
            );
            assert!(
                v.get("modified_at_fs").is_some(),
                "record must have 'modified_at_fs'"
            );
            assert!(
                v.get("created_at_fs").is_some(),
                "record must have 'created_at_fs'"
            );
        }
    }

    #[test]
    fn test_max_path_length_enforced() {
        // Build a nested path whose *relative* representation exceeds max_path_length.
        // We use directory nesting so no single filename component violates OS limits
        // (ext4 caps filenames at 255 bytes).
        // Structure: "aaaa…/" (40 chars dir) / "aaaa…/" (40 chars dir) / "file.txt"
        // Relative path = "aaaa…/aaaa…/file.txt" = 40 + 1 + 40 + 1 + 8 = 90 bytes.
        // We set max_path_length=50 so this nested path is rejected,
        // but "short.txt" (9 bytes) is accepted.
        let tmp = TempDir::new().unwrap();
        let seg = "a".repeat(40);
        fs::create_dir(tmp.path().join(&seg)).unwrap();
        fs::create_dir(tmp.path().join(&seg).join(&seg)).unwrap();
        fs::write(tmp.path().join(&seg).join(&seg).join("file.txt"), b"x").unwrap();
        fs::write(tmp.path().join("short.txt"), b"y").unwrap();

        let opts = ScanOptions {
            root: tmp.path().to_path_buf(),
            max_depth: None,
            skip_hidden: false,
            max_path_length: 50,
            follow_symlinks: false,
            exclude: Vec::new(),
            skip: |_| false,
            exact_root: false,
        };

        let mut buf: Vec<u8> = Vec::new();
        scan_and_emit(&opts, None, &mut buf).unwrap();

        let output = String::from_utf8(buf).unwrap();
        let paths: Vec<String> = output
            .lines()
            .filter_map(|l| {
                serde_json::from_str::<serde_json::Value>(l)
                    .ok()
                    .and_then(|v| v["path"].as_str().map(|s| s.to_owned()))
            })
            .collect();

        // Everything that was emitted must be within the limit.
        for p in &paths {
            assert!(p.len() <= 50, "path exceeds max_path_length: {p}");
        }
        // The short file at root level must appear.
        assert!(output.contains("short.txt"), "short.txt must be present");
        // The deeply nested file whose path is 90 bytes must NOT appear.
        let nested = format!("{seg}/{seg}/file.txt");
        assert!(
            !output.contains(&nested),
            "nested path exceeding limit must be absent"
        );
    }

    #[test]
    fn several_roots_can_be_told_apart() {
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("a.txt"), b"x").unwrap();
        let line = |root| {
            let mut buf = Vec::new();
            scan_and_emit(&ScanOptions::new(tmp.path()), root, &mut buf).unwrap();
            serde_json::from_slice::<serde_json::Value>(&buf).unwrap()
        };
        let plain = line(None);
        assert_eq!(plain.get("root"), None);
        let mut named = line(Some("E:\\"));
        let root = named.as_object_mut().unwrap().remove("root");
        assert_eq!(root, Some("E:\\".into()));
        assert_eq!(named, plain);
    }

    /// Between finding a folder and reading it, somebody puts a symlink in its
    /// place, or in that of the folder above: what is elsewhere must not be
    /// listed under its name.
    #[cfg(unix)]
    #[test]
    fn a_folder_swapped_for_a_link_is_not_walked() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new().unwrap();
        let top = tmp.path().canonicalize().unwrap();
        let root = top.join("root");
        for dir in ["root/private/deep", "root/x", "root/y/deep", "outside"] {
            fs::create_dir_all(top.join(dir)).unwrap();
        }
        for file in [
            "root/private/deep/s.txt",
            "root/x/mine.txt",
            "root/y/deep/mine.txt",
            "outside/secret.txt",
        ] {
            fs::write(top.join(file), b"x").unwrap();
        }
        let mut seen = Vec::new();
        let report = walk(&ScanOptions::new(&root), |r| {
            if r.path == "x/" {
                fs::rename(root.join("x"), top.join("was-x")).unwrap();
                symlink(top.join("outside"), root.join("x")).unwrap();
            }
            if r.path == "y/deep/" {
                fs::rename(root.join("y"), top.join("was-y")).unwrap();
                symlink("private", root.join("y")).unwrap();
            }
            seen.push(r.path);
            true
        })
        .unwrap();
        assert!(report.completed);
        let own = ["private/", "private/deep/", "private/deep/s.txt", "x/"];
        assert_eq!(seen[..4], own);
        assert_eq!(seen[4..6], ["y/", "y/deep/"]);
        // The folder that was there may still be read, or be given up.
        match &seen[6..] {
            [] => assert_eq!(report.unread, ["x/", "y/deep/"]),
            rest => {
                assert_eq!(rest, ["y/deep/mine.txt"]);
                assert_eq!(report.unread, ["x/"]);
            }
        }
    }

    /// The server names a folder that no symlink leads to, and means that one.
    #[cfg(unix)]
    #[test]
    fn an_exact_root_is_not_reached_through_a_link() {
        let tmp = TempDir::new().unwrap();
        let top = tmp.path().canonicalize().unwrap();
        fs::create_dir_all(top.join("real/sub")).unwrap();
        std::os::unix::fs::symlink("real", top.join("link")).unwrap();
        let scan = |root: &str, exact_root| {
            let opts = ScanOptions {
                exact_root,
                ..ScanOptions::new(top.join(root))
            };
            scan_records(&opts).map(|found| found.len())
        };
        for root in ["link", "link/sub"] {
            assert!(scan(root, false).is_ok(), "{root}");
            let e = scan(root, true).unwrap_err();
            assert!(e.contains("symbolic link"), "{root}: {e}");
        }
        assert_eq!(scan("real", true), Ok(1));
        assert_eq!(scan("real/sub", true), Ok(0));
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_root_is_not_an_empty_one() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        let mode = |m| fs::set_permissions(tmp.path(), fs::Permissions::from_mode(m)).unwrap();
        mode(0o000);
        let result = scan_records(&ScanOptions::new(tmp.path()));
        let privileged = fs::read_dir(tmp.path()).is_ok();
        mode(0o700);
        if privileged {
            eprintln!("SKIP: running with privileges that ignore permissions");
            return;
        }
        assert!(result.unwrap_err().contains("cannot be read"));
    }
}
