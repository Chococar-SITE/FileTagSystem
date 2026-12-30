//! Scan ingestion (§3.4, §7.1). The scanner library walks the tree and hands
//! over records without touching the DB; this module — the sole writer —
//! upserts them in batches *while the walk is running* (memory stays flat on
//! big disks, and a cancel takes effect immediately), then flags rows not seen
//! as `missing`, scoped to the scanned folder (rule 9) so a partial rescan never
//! misflags rows outside it.

use crate::catalog;
use crate::db::{params, params_from_iter, Connection, Db, Param};
use crate::error::{Error, Result};
use crate::relink;
use crate::storage::{Place, Provider};
use crate::tags::RuleRun;
use filetag_scanner::ndjson::FileRecord;
use filetag_scanner::scan::{walk, ScanOptions, WalkReport};
use filetag_shared::paths::{ancestor_paths, file_name, parent_dir};
use filetag_shared::{ScanSettings, ScanStatus};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const BATCH: usize = 1000;

/// So many items make a tenth of a second for [`Db::count_files`] worth it.
const BIG_SCAN: i64 = 10_000;

/// Fixed-width UTC timestamps so string comparison orders correctly.
pub fn ts() -> String {
    crate::clock::rfc3339_micros(crate::clock::now())
}

/// Streams records into `files` for one storage. Paths from the scanner are
/// relative to the scanned folder; `prefix` (that folder, `""` = root, with a
/// trailing `/` otherwise) maps them back to storage-relative paths.
pub struct Ingestor<'a> {
    db: &'a Db,
    storage_id: i64,
    prefix: String,
    scan_start: String,
    buf: Vec<FileRecord>,
    done: i64,
    /// Of these, how many could not be stored.
    left_out: usize,
    settings: ScanSettings,
    cancel: &'a AtomicBool,
    /// Tags what is new.
    rules: RuleRun,
}

/// Whether the settings keep `path` (storage-relative) out of scans — such
/// rows still exist on disk, so the sweep must not call them missing.
pub fn excluded_by(settings: &ScanSettings, path: &str) -> bool {
    let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    segs.iter().any(|seg| {
        (settings.skip_hidden && seg.starts_with('.'))
            || settings.exclude.iter().any(|x| {
                if cfg!(windows) {
                    x.eq_ignore_ascii_case(seg)
                } else {
                    x == seg
                }
            })
    }) || settings
        .max_depth
        .is_some_and(|d| segs.len() as u32 > d + 1)
}

/// One transaction, unless the scan was cancelled: by the time it is its turn
/// to write, the storage may have another folder, or be gone.
fn write<T>(db: &Db, cancel: &AtomicBool, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
    db.write_tx_sync(|tx| {
        if cancel.load(Ordering::Relaxed) {
            return Err(Error::conflict("cancelled"));
        }
        f(tx)
    })
}

impl<'a> Ingestor<'a> {
    pub fn new(db: &'a Db, storage_id: i64, prefix: &str) -> Self {
        static NEVER: AtomicBool = AtomicBool::new(false);
        Self::with_settings(
            db,
            storage_id,
            prefix,
            ScanSettings {
                exclude: Vec::new(),
                ..ScanSettings::default()
            },
            &NEVER,
        )
    }

    pub fn with_settings(
        db: &'a Db,
        storage_id: i64,
        prefix: &str,
        settings: ScanSettings,
        cancel: &'a AtomicBool,
    ) -> Self {
        Ingestor {
            db,
            storage_id,
            prefix: prefix.to_string(),
            scan_start: ts(),
            buf: Vec::with_capacity(BATCH),
            done: 0,
            left_out: 0,
            settings,
            cancel,
            rules: RuleRun::default(),
        }
    }

    pub fn processed(&self) -> i64 {
        self.done + self.buf.len() as i64
    }

    pub fn push(&mut self, r: FileRecord) -> Result<()> {
        self.buf.push(r);
        if self.buf.len() >= BATCH {
            self.flush()?;
        }
        Ok(())
    }

    /// Commits the buffered records (one transaction; the write lock is
    /// released between batches so other writers can interleave).
    pub fn flush(&mut self) -> Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let (sid, prefix, start) = (self.storage_id, &self.prefix, &self.scan_start);
        let (batch, rules) = (&self.buf, &mut self.rules);
        let left_out = write(self.db, self.cancel, |tx| {
            let paths = batch.iter().map(|r| (r, format!("{prefix}{}", r.path)));
            let (fits, too_long): (Vec<_>, Vec<_>) = paths.partition(|(_, path)| tx.fits(path));
            for (_, path) in &too_long {
                tracing::warn!("too long for PostgreSQL, left out: {path:?}");
            }
            let rows = fits.iter().map(|(r, path)| {
                [
                    sid.value(),
                    path.value(),
                    r.is_dir.value(),
                    r.size_bytes.map(|s| s as i64).value(),
                    r.modified_at_fs.map(crate::clock::rfc3339).value(),
                    r.created_at_fs.map(crate::clock::rfc3339).value(),
                    start.value(),
                ]
            });
            tx.execute_many(
                "INSERT INTO files(storage_id, path, is_dir, size_bytes, modified_at_fs, created_at_fs, last_scanned, created_at, path_status)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?7,'ok')
                 ON CONFLICT(storage_id, path) DO UPDATE SET
                   is_dir=excluded.is_dir, size_bytes=excluded.size_bytes,
                   modified_at_fs=excluded.modified_at_fs, created_at_fs=excluded.created_at_fs,
                   last_scanned=excluded.last_scanned, path_status='ok'",
                rows.map(params_from_iter),
            )?;
            // At once: a cancelled scan would leave them known, but not tagged.
            let paths: Vec<&str> = fits.iter().map(|(_, path)| &**path).collect();
            rules.tag_found(tx, sid, start, &paths)?;
            Ok(too_long.len())
        })?;
        self.done += self.buf.len() as i64;
        self.left_out += left_out;
        self.buf.clear();
        Ok(())
    }

    /// Flushes, then has another look at the rows under `prefix` that this scan
    /// did not see: the walk passes over links and excluded names, and rows made
    /// for a tag were never scanned. Those that `wrong` returns change between
    /// `missing` and `ok`. Only call after a COMPLETE walk — after a cancel the
    /// unseen rows are merely unvisited. `unread` (relative to the scanned
    /// folder) lists places the walk could not look into: nothing at or below
    /// them becomes missing, since a failed read is no evidence that anything is
    /// gone. The scanned folder itself, which the scanner does not emit, is
    /// there, and so are those above it.
    pub fn finish(
        mut self,
        unread: &[String],
        wrong: impl FnOnce(Vec<Known>) -> Result<Vec<Known>>,
    ) -> Result<Scanned> {
        self.flush()?;
        let (sid, prefix, start) = (
            self.storage_id,
            self.prefix.clone(),
            self.scan_start.clone(),
        );
        let settings = self.settings.clone();
        let unread: Vec<String> = unread.iter().map(|p| format!("{prefix}{p}")).collect();
        let unknown = |path: &str| {
            unread
                .iter()
                .any(|u| path == u || u.is_empty() || (u.ends_with('/') && path.starts_with(u)))
        };
        // Seen rows carry exactly `start`; a later time is from when the clock
        // was ahead.
        let unseen = |c: &Connection| -> Result<Vec<Known>> {
            let mut st = c.prepare(
                "SELECT id, path, path_status = 'missing' FROM files
                 WHERE storage_id=? AND (last_scanned IS NULL OR last_scanned <> ?)
                   AND substr(path, 1, length(?)) = ? AND path <> ?",
            )?;
            let rows = st.query_map(params![sid, start, prefix, prefix, prefix], |r| {
                Ok(Known {
                    id: r.get(0)?,
                    path: r.get(1)?,
                    missing: r.get(2)?,
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        };
        let mut rows = self.db.read_sync(unseen)?;
        rows.retain(|r| r.missing || !(excluded_by(&settings, &r.path) || unknown(&r.path)));
        // This touches the disk, so not while holding a connection.
        let wrong: HashSet<Known> = wrong(rows)?.into_iter().collect();
        write(self.db, self.cancel, |tx| {
            if !wrong.is_empty() {
                correct(tx, unseen(tx)?, &wrong)?;
            }
            if prefix.is_empty() {
                catalog::mark_scanned(tx, sid, &ts())?;
            } else {
                tx.execute(
                    "UPDATE files SET path_status='ok' WHERE storage_id=? AND path_status='missing'
                       AND is_dir AND substr(CAST(? AS TEXT), 1, length(path)) = path",
                    params![sid, prefix],
                )?;
            }
            Ok(())
        })?;
        Ok(Scanned {
            items: self.done - self.left_out as i64,
            unread: unread.len() + self.left_out,
        })
    }
}

/// A remembered item, and whether it is flagged as `missing`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Known {
    pub id: i64,
    pub path: String,
    pub missing: bool,
}

/// The missing items at and below the folder `dir`.
pub fn missing_in(c: &Connection, storage_id: i64, dir: &str) -> Result<Vec<Known>> {
    let mut st = c.prepare(
        "SELECT id, path FROM files
         WHERE storage_id=? AND path_status='missing' AND substr(path, 1, length(?)) = ?",
    )?;
    let rows = st.query_map(params![storage_id, dir, dir], |r| {
        Ok(Known {
            id: r.get(0)?,
            path: r.get(1)?,
            missing: true,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Those of the `missing` items that are there after all.
pub fn found(prov: &dyn Provider, missing: Vec<Known>) -> Result<HashSet<Known>> {
    let found = wrong(prov, missing, &AtomicBool::new(false))?;
    Ok(found.into_iter().collect())
}

/// Changes those of `rows` that are `wrong` between `missing` and `ok`. `rows`
/// are as they are now: some may have been moved since they were looked for.
pub fn correct(c: &Connection, mut rows: Vec<Known>, wrong: &HashSet<Known>) -> Result<()> {
    rows.retain(|r| wrong.contains(r));
    for (missing, status) in [(false, "missing"), (true, "ok")] {
        let ids = rows.iter().filter(|r| r.missing == missing).map(|r| r.id);
        c.execute(
            "UPDATE files SET path_status=? WHERE id IN (SELECT value FROM json_each(?))",
            params![status, catalog::id_list(&ids.collect::<Vec<_>>())],
        )?;
    }
    Ok(())
}

const EMPTY: &str = "the storage folder is empty; nothing was marked missing";

/// Which of `rows` are flagged wrongly: as missing though they are there, or the
/// reverse. A row whose folder cannot be read is right for all one can tell.
fn wrong(prov: &dyn Provider, mut rows: Vec<Known>, cancel: &AtomicBool) -> Result<Vec<Known>> {
    // Folder by folder, each one after those above it.
    rows.sort_by_cached_key(|r| parent_dir(&r.path));
    let mut out = Vec::new();
    let mut gone: HashSet<&str> = HashSet::new();
    for rows in rows.chunk_by(|a, b| parent_dir(&a.path) == parent_dir(&b.path)) {
        let dir = parent_dir(&rows[0].path);
        let entries = match ancestor_paths(&dir).any(|d| gone.contains(d)) {
            true => Err(Error::NotFound),
            false => prov.entries(&dir),
        };
        for row in rows {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::conflict("cancelled"));
            }
            // Asking the disk for each name that is not listed would not do: it
            // may answer to another spelling, and settling that takes reading
            // the whole folder again.
            let listed = match &entries {
                Ok(entries) => entries.get(file_name(&row.path)),
                Err(Error::NotFound | Error::PathEscape) => None,
                Err(_) => continue,
            };
            // Or a file is now a folder, or the reverse.
            let there = match listed {
                None => false,
                Some(Some(is_dir)) => *is_dir == row.path.ends_with('/'),
                Some(None) => match prov.stat(&row.path) {
                    Ok(fi) => fi.path == row.path,
                    Err(Error::NotFound | Error::PathEscape) => false,
                    Err(_) => continue,
                },
            };
            if !there && row.path.ends_with('/') {
                gone.insert(&row.path);
            }
            if there == row.missing {
                out.push(row.clone());
            }
        }
    }
    // The storage itself may be gone.
    prov.stat("")?;
    // A disk that was unmounted meanwhile leaves an empty folder behind.
    if out.iter().any(|r| !r.missing) && prov.entries("")?.is_empty() {
        return Err(Error::conflict(EMPTY));
    }
    Ok(out)
}

/// Fails unless none of the remembered `items` (path by id) is there any more,
/// as far as the disk can tell.
pub fn confirm_gone(prov: &dyn Provider, items: HashMap<i64, String>) -> Result<()> {
    let known = items.into_iter().map(|(id, path)| Known {
        id,
        path,
        missing: false,
    });
    let known: Vec<_> = known.collect();
    let n = known.len();
    if wrong(prov, known, &AtomicBool::new(false))?.len() == n {
        return Ok(());
    }
    Err(Error::conflict(
        "the item is there again, or cannot be checked; scan the storage again",
    ))
}

/// Why a folder is not scanned.
pub const BEHIND_LINK: &str = "this folder is reached through a link; scan the real folder";

/// Why a scan stopped early.
pub const TOO_MANY: &str = "more items than one scan takes; nothing was marked missing";
const TOO_MANY_FOLDERS: &str =
    "more folders than a scan can keep track of; nothing was marked missing";
/// Bytes of path that the items of a scan may have, for each that it takes:
/// with long ones, fewer would fill the database as well.
const PATH_BYTES: usize = 512;
/// Bytes of the paths that the scan of another machine keeps for later: the
/// folders it has yet to read, and those it could not. Enough for 500 000
/// folders in one, which is as many as a NAS may list.
const PENDING: usize = 128 << 20;

/// What a completed scan covered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Scanned {
    pub items: i64,
    /// Places that could not be read.
    pub unread: usize,
}

/// Does the storage remember items the settings would not hide?
fn has_known_items(db: &Db, storage_id: i64, settings: &ScanSettings) -> Result<bool> {
    db.read_sync(|c| {
        let mut st = c.prepare(
            "SELECT path FROM files WHERE storage_id=? AND path <> '' AND path_status <> 'missing'",
        )?;
        let mut rows = st.query([storage_id])?;
        while let Some(r) = rows.next()? {
            if !excluded_by(settings, &r.get::<_, String>(0)?) {
                return Ok(true);
            }
        }
        Ok(false)
    })
}

/// [`walk`] for a storage on another machine, below the folder `prefix`. Fails
/// if that machine cannot be reached, or names more folders than `pending`
/// bytes hold: it may say whatever it likes.
fn walk_remote(
    prov: &dyn Provider,
    prefix: &str,
    settings: &ScanSettings,
    pending: usize,
    mut visit: impl FnMut(FileRecord) -> bool,
) -> Result<WalkReport> {
    let mut report = WalkReport::default();
    let mut todo = vec![String::new()];
    // Bytes of the paths in `todo` and `report.unread`.
    let mut kept = 0;
    while let Some(dir) = todo.pop() {
        let items = match prov.list_dir(&format!("{prefix}{dir}")) {
            Ok(items) => items,
            Err(e) => {
                prov.stat("")?;
                tracing::warn!("cannot read {prefix}{dir}: {e}");
                report.unread.push(dir);
                continue;
            }
        };
        kept -= dir.len();
        for fi in items {
            let path = fi.path[prefix.len()..].to_string();
            if excluded_by(settings, &path) {
                continue;
            }
            let record = FileRecord {
                path: path.clone(),
                is_dir: fi.is_dir,
                size_bytes: (!fi.is_dir).then_some(fi.size as u64),
                modified_at_fs: fi.modified,
                created_at_fs: None,
            };
            if !visit(record) {
                return Ok(report);
            }
            if fi.is_dir {
                kept += path.len();
                if kept > pending {
                    return Err(Error::invalid(TOO_MANY_FOLDERS));
                }
                todo.push(path);
            }
        }
    }
    report.completed = true;
    Ok(report)
}

/// Walks the folder `prefix` of the storage at `place` and ingests as it goes,
/// up to `max_items`. `require_2fa` is the policy for administrators, who may
/// have made rules.
#[allow(clippy::too_many_arguments)]
pub fn run_scan(
    db: &Db,
    storage_id: i64,
    place: impl Into<Place>,
    prefix: &str,
    settings: &ScanSettings,
    cancel: &AtomicBool,
    progress: &AtomicI64,
    require_2fa: bool,
    max_items: usize,
) -> Result<Scanned> {
    // Depth is relative to the storage root, so shrink it for a subfolder.
    let depth = prefix.matches('/').count() as u32;
    let max_depth = settings.max_depth.map(|d| d.saturating_sub(depth));
    if settings.max_depth.is_some_and(|d| d < depth) {
        return Err(Error::invalid(
            "folder is deeper than the storage's max depth",
        ));
    }

    let mut ing = Ingestor::with_settings(db, storage_id, prefix, settings.clone(), cancel);
    ing.rules = RuleRun::new(require_2fa, None);
    let mut failure: Option<Error> = None;
    let mut room = max_items.saturating_mul(PATH_BYTES);
    // A number too large to count to is no limit, not one below zero.
    let most = i64::try_from(max_items).unwrap_or(i64::MAX);
    let visit = |r: FileRecord| {
        if cancel.load(Ordering::Relaxed) {
            return false;
        }
        let fits = room.checked_sub(r.path.len());
        let Some(left) = fits.filter(|_| ing.processed() < most) else {
            failure = Some(Error::invalid(TOO_MANY));
            return false;
        };
        room = left;
        if let Err(e) = ing.push(r) {
            failure = Some(e);
            return false;
        }
        progress.store(ing.processed(), Ordering::Relaxed);
        true
    };
    let prov = place.into().open()?;
    let local = prov.real_path(prefix)?;
    let report = if let Some((root, linked)) = local.clone() {
        // The walk starts where the link leads, and would remember names that
        // may be denied there. A NAS follows none.
        if linked {
            return Err(Error::invalid(BEHIND_LINK));
        }
        let mut opts = ScanOptions::new(root);
        // Nor where one leads that takes the folder's place just now.
        opts.exact_root = true;
        opts.skip = crate::storage::is_private;
        opts.skip_hidden = settings.skip_hidden;
        opts.exclude = settings.exclude.clone();
        opts.max_depth = max_depth;
        walk(&opts, visit).map_err(|e| {
            // It names the folder on the server, which is not everyone's business.
            tracing::warn!("scan of storage {storage_id}: {e}");
            Error::invalid(if prefix.is_empty() {
                "the storage's folder is not available"
            } else {
                "the folder cannot be read"
            })
        })?
    } else {
        let below = ScanSettings {
            max_depth,
            ..settings.clone()
        };
        walk_remote(&*prov, prefix, &below, PENDING, visit)?
    };
    if let Some(e) = failure {
        return Err(e);
    }
    if !report.completed || cancel.load(Ordering::Relaxed) {
        // Keep what was saved, but never sweep after a partial walk.
        return Err(Error::conflict("cancelled"));
    }
    if report.unread.iter().any(String::is_empty) {
        return Err(Error::invalid("the folder cannot be read"));
    }
    // An unmounted disk leaves an empty folder where the library was. Better
    // to stop than to declare every single item missing.
    if prefix.is_empty() && ing.processed() == 0 && has_known_items(db, storage_id, settings)? {
        return Err(Error::invalid(EMPTY));
    }
    let start = ing.scan_start.clone();
    let scanned = ing.finish(&report.unread, |rows| wrong(&*prov, rows, cancel))?;
    if local.is_some() {
        drop_linked(db, storage_id, &*prov, prefix, &start, settings, cancel)?;
    }
    progress.store(scanned.items, Ordering::Relaxed);
    Ok(scanned)
}

/// Lets go of what earlier scans found at and below the folder `prefix`, if it
/// is behind a link by now, or they began behind one: rules could not tell what
/// is denied where that leads. The scan that began at `start` passed over it.
fn drop_linked(
    db: &Db,
    storage_id: i64,
    prov: &dyn Provider,
    prefix: &str,
    start: &str,
    settings: &ScanSettings,
    cancel: &AtomicBool,
) -> Result<()> {
    let passed_over = |c: &Connection| -> Result<Vec<(i64, String)>> {
        let mut st = c.prepare(
            "SELECT id, path FROM files
             WHERE storage_id=? AND last_scanned <> ? AND path_status='ok'
               AND substr(path, 1, length(?)) = ? AND path <> ?",
        )?;
        let rows = st.query_map(params![storage_id, start, prefix, prefix, prefix], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    };
    let mut rows = db.read_sync(passed_over)?;
    rows.retain(|(_, path)| !excluded_by(settings, path));
    let is_linked = |path: &str| prov.stat(path).is_ok_and(|fi| fi.real.is_some());
    // One look for each folder will do for what is in it, but for links.
    let mut dirs: HashMap<String, bool> = HashMap::new();
    let mut linked = HashSet::new();
    for (id, path) in rows {
        if cancel.load(Ordering::Relaxed) {
            return Err(Error::conflict("cancelled"));
        }
        let dir = parent_dir(&path);
        let below = *dirs.entry(dir).or_insert_with_key(|dir| is_linked(dir));
        if below || is_linked(&path) {
            linked.insert((id, path));
        }
    }
    if linked.is_empty() {
        return Ok(());
    }
    write(db, cancel, |tx| {
        // Some may have been moved meanwhile.
        let rows = passed_over(tx)?.into_iter().filter(|r| linked.contains(r));
        relink::pass_over(tx, &rows.map(|(id, _)| id).collect::<Vec<_>>())
    })
}

struct Job {
    status: ScanStatus,
    cancel: Arc<AtomicBool>,
    progress: Arc<AtomicI64>,
    /// How the last scan of the whole storage ended, if not well.
    gave_up: Option<GaveUp>,
}

/// A scan of the whole storage that failed or was cancelled.
#[derive(Clone, Copy)]
struct GaveUp {
    at: Instant,
    /// It stopped because there was too much.
    too_large: bool,
}

impl Job {
    /// The scan is over, as `status` says. One of a folder says nothing about
    /// the rest: what the last scan of the whole storage came to stays.
    fn over(&mut self) {
        if self.status.path.is_empty() {
            let why = self.status.error.as_deref();
            self.gave_up = (self.status.state != "done").then(|| GaveUp {
                at: Instant::now(),
                too_large: [TOO_MANY, TOO_MANY_FOLDERS].map(Some).contains(&why),
            });
        }
    }

    /// Cancelled, but its thread is still there: it may wait for a dead disk.
    fn hangs(&self) -> bool {
        self.status.state == "cancelled" && Arc::strong_count(&self.cancel) > 1
    }
}

/// At most one running scan per storage.
#[derive(Clone)]
pub struct Jobs {
    inner: Arc<Mutex<HashMap<i64, Job>>>,
    /// `REQUIRE_ADMIN_2FA`
    require_2fa: bool,
    /// `SCAN_MAX_ITEMS`
    max_items: usize,
}

impl Default for Jobs {
    fn default() -> Self {
        Jobs::new(false, crate::config::SCAN_MAX_ITEMS)
    }
}

impl Jobs {
    pub fn new(require_2fa: bool, max_items: usize) -> Self {
        Jobs {
            inner: Arc::default(),
            require_2fa,
            max_items,
        }
    }

    /// The table is only ever changed by single assignments, so it is still
    /// sound after another thread panicked while holding the lock.
    fn jobs(&self) -> std::sync::MutexGuard<'_, HashMap<i64, Job>> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Starts a background scan of folder `prefix` (`""` = whole storage).
    pub fn start(
        &self,
        db: Db,
        storage_id: i64,
        place: impl Into<Place>,
        prefix: String,
        settings: ScanSettings,
    ) -> Result<()> {
        let place = place.into();
        let cancel = Arc::new(AtomicBool::new(false));
        let progress = Arc::new(AtomicI64::new(0));
        {
            let mut g = self.jobs();
            let gave_up = match g.get(&storage_id) {
                Some(j) if j.status.state == "scanning" => {
                    return Err(Error::conflict("a scan is already running"));
                }
                // Each that waits for a dead disk keeps a thread.
                Some(j) if j.hangs() => {
                    return Err(Error::conflict("the cancelled scan has not ended yet"));
                }
                // A scan of the whole storage finds out anew.
                Some(j) if !prefix.is_empty() => j.gave_up,
                _ => None,
            };
            g.insert(
                storage_id,
                Job {
                    status: ScanStatus {
                        state: "scanning".into(),
                        processed: 0,
                        phase: "scanning".into(),
                        error: None,
                        started_at: Some(ts()),
                        path: prefix.clone(),
                        unread: 0,
                    },
                    cancel: cancel.clone(),
                    progress: progress.clone(),
                    gave_up,
                },
            );
        }
        let mut ending = Ending {
            jobs: self.clone(),
            storage_id,
            cancel: cancel.clone(),
            result: Err(Error::internal("scan panicked")),
        };
        tokio::task::spawn_blocking(move || {
            ending.result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                run_scan(
                    &db,
                    storage_id,
                    place,
                    &prefix,
                    &settings,
                    &cancel,
                    &progress,
                    ending.jobs.require_2fa,
                    ending.jobs.max_items,
                )
            }))
            .unwrap_or_else(|_| Err(Error::internal("scan panicked")));
            let _ = db.tidy();
            if progress.load(Ordering::Relaxed) >= BIG_SCAN {
                if let Err(e) = db.count_files() {
                    tracing::warn!("PostgreSQL cannot look at its data: {e}");
                }
            }
            let failed = ending.result.as_ref().err().map(Error::to_string);
            drop(ending);
            if let Some(e) = failed.filter(|_| !cancel.load(Ordering::Relaxed)) {
                tracing::warn!("scan of storage {storage_id} failed: {e}");
            }
        });
        Ok(())
    }

    /// Records how the scan with this `cancel` flag ended, unless it no longer
    /// counts: it was cancelled, or its storage forgotten.
    fn finish(&self, id: i64, result: Result<Scanned>, cancel: &Arc<AtomicBool>) {
        {
            let mut g = self.jobs();
            let current =
                |j: &&mut Job| j.status.state == "scanning" && Arc::ptr_eq(&j.cancel, cancel);
            if let Some(j) = g.get_mut(&id).filter(current) {
                j.status.processed = j.progress.load(Ordering::Relaxed);
                match result {
                    // The server is stopping.
                    _ if cancel.load(Ordering::Relaxed) => {
                        j.status.state = "cancelled".into();
                        j.status.phase = "cancelled".into();
                    }
                    Ok(done) => {
                        j.status.processed = done.items;
                        j.status.unread = done.unread;
                        j.status.state = "done".into();
                        j.status.phase = "done".into();
                    }
                    Err(e) => {
                        j.status.state = "error".into();
                        j.status.phase = "error".into();
                        j.status.error = Some(match e {
                            Error::Invalid(m) | Error::Conflict(m) => m,
                            _ => "scan failed".into(),
                        });
                    }
                }
                j.over();
            }
        }
    }

    pub fn status(&self, id: i64) -> ScanStatus {
        let g = self.jobs();
        match g.get(&id) {
            Some(j) => {
                let mut s = j.status.clone();
                if s.state == "scanning" {
                    s.processed = j.progress.load(Ordering::Relaxed);
                }
                s
            }
            None => ScanStatus {
                state: "idle".into(),
                ..Default::default()
            },
        }
    }

    pub fn is_running(&self, id: i64) -> bool {
        self.jobs()
            .get(&id)
            .is_some_and(|j| j.status.state == "scanning")
    }

    /// Does the thread of a cancelled scan still wait, perhaps for a dead disk?
    pub fn hangs(&self, id: i64) -> bool {
        self.jobs().get(&id).is_some_and(Job::hangs)
    }

    pub fn any_running(&self) -> bool {
        self.jobs().values().any(|j| j.status.state == "scanning")
    }

    /// Did the last scan of the whole storage fail, or get cancelled, less
    /// than `wait` ago? (Completed ones are recorded in the database.)
    pub fn gave_up_within(&self, id: i64, wait: Duration) -> bool {
        let gave_up = self.jobs().get(&id).and_then(|j| j.gave_up);
        gave_up.is_some_and(|g| g.at.elapsed() < wait)
    }

    /// Did the last scan of the whole storage stop because there was too much?
    pub fn too_large(&self, id: i64) -> bool {
        let gave_up = self.jobs().get(&id).and_then(|j| j.gave_up);
        gave_up.is_some_and(|g| g.too_large)
    }

    /// Drops what is known about scans of a storage that is deleted, or gets
    /// another folder. One that has only just begun ends, too.
    pub fn forget(&self, id: i64) {
        if let Some(j) = self.jobs().remove(&id) {
            j.cancel.store(true, Ordering::Relaxed);
        }
    }

    /// The scan is over at once: its thread may wait for a dead network disk
    /// forever, and changes nothing should it wake up.
    pub fn cancel(&self, id: i64) -> bool {
        let mut g = self.jobs();
        match g.get_mut(&id) {
            Some(j) if j.status.state == "scanning" => {
                j.cancel.store(true, Ordering::Relaxed);
                j.status.processed = j.progress.load(Ordering::Relaxed);
                j.status.state = "cancelled".into();
                j.status.phase = "cancelled".into();
                j.over();
                true
            }
            _ => false,
        }
    }

    pub fn cancel_all(&self) {
        for j in self.jobs().values() {
            j.cancel.store(true, Ordering::Relaxed);
        }
    }
}

/// Tells [`Jobs`] how a scan ended when it is dropped, so whatever becomes of
/// its thread: a storage that stays "scanning" takes no other scan until the
/// next restart.
struct Ending {
    jobs: Jobs,
    storage_id: i64,
    cancel: Arc<AtomicBool>,
    result: Result<Scanned>,
}

impl Drop for Ending {
    fn drop(&mut self) {
        // No log here: another panic while one is under way ends the program.
        let result = std::mem::replace(&mut self.result, Err(Error::NotFound));
        self.jobs.finish(self.storage_id, result, &self.cancel);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::test_db;

    fn rec(p: &str, dir: bool) -> FileRecord {
        FileRecord {
            path: p.into(),
            is_dir: dir,
            size_bytes: if dir { None } else { Some(3) },
            modified_at_fs: None,
            created_at_fs: None,
        }
    }

    const MANY: usize = crate::config::SCAN_MAX_ITEMS;

    fn status(db: &Db, path: &str) -> String {
        db.read_sync(|c| {
            Ok(
                c.query_row("SELECT path_status FROM files WHERE path=?", [path], |r| {
                    r.get(0)
                })?,
            )
        })
        .unwrap()
    }

    #[test]
    fn ingest_upserts_and_scopes_missing_sweep() {
        let (_d, db) = test_db();
        db.write_sync(|c| {
            c.execute_batch(
                "INSERT INTO storage_providers(id,name,type,root_path) VALUES (1,'s','local','/r');
                 INSERT INTO files(storage_id,path,is_dir) VALUES (1,'tagonly/',TRUE);",
            )?;
            Ok(())
        })
        .unwrap();
        let mut ing = Ingestor::new(&db, 1, "");
        for r in [
            rec("a/", true),
            rec("a/x.txt", false),
            rec("b/", true),
            rec("b/y.txt", false),
        ] {
            ing.push(r).unwrap();
        }
        // Of the rows this scan did not see, only what is really gone counts.
        let there = |rows: Vec<Known>| {
            assert_eq!(
                rows.iter().map(|r| &r.path).collect::<Vec<_>>(),
                ["tagonly/"]
            );
            Ok(Vec::new())
        };
        assert_eq!(ing.finish(&[], there).unwrap().items, 4);
        let last: Option<String> = db
            .read_sync(|c| {
                Ok(c.query_row(
                    "SELECT last_scan_at FROM storage_providers WHERE id=1",
                    [],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        assert!(last.is_some(), "full scan records completion");
        let gone = |mut rows: Vec<Known>| {
            rows.retain(|r| !r.missing);
            Ok(rows)
        };
        std::thread::sleep(std::time::Duration::from_millis(2));
        // Rescan only "a/" with nothing inside: a/x.txt → missing, but neither
        // "a/" itself (not emitted for the scan root) nor anything outside.
        Ingestor::new(&db, 1, "a/").finish(&[], gone).unwrap();
        assert_eq!(status(&db, "a/x.txt"), "missing");
        assert_eq!(status(&db, "a/"), "ok");
        assert_eq!(status(&db, "b/y.txt"), "ok");
        assert_eq!(status(&db, "tagonly/"), "ok");

        // Places the walk could not read keep their status: a folder with
        // everything below it, and a single entry — but not lookalikes.
        db.write_sync(|c| Ok(c.execute("UPDATE files SET path_status='ok'", [])?))
            .unwrap();
        let mut ing = Ingestor::new(&db, 1, "");
        for r in [rec("a/", true), rec("ab.txt", false), rec("c.txt", false)] {
            ing.push(r).unwrap();
        }
        ing.finish(&[], gone).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(2));
        Ingestor::new(&db, 1, "")
            .finish(&["a/".into(), "c.txt".into()], gone)
            .unwrap();
        for (path, want) in [
            ("a/", "ok"),
            ("c.txt", "ok"),
            ("ab.txt", "missing"),
            ("b/", "missing"),
            ("tagonly/", "missing"),
        ] {
            assert_eq!(status(&db, path), want, "{path}");
        }
    }

    #[test]
    fn run_scan_streams_cancels_without_sweep_and_scopes_subfolders() {
        let (dir, db) = test_db();
        let root = dir.path().join("lib");
        for d in ["A/deep", "B", "node_modules/x"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        for f in ["A/1.txt", "A/deep/2.txt", "B/3.txt", "node_modules/x/4.js"] {
            std::fs::write(root.join(f), b"x").unwrap();
        }
        db.write_sync(|c| {
            Ok(c.execute(
                "INSERT INTO storage_providers(id,name,type,root_path) VALUES (1,'s','local','/r')",
                [],
            )?)
        })
        .unwrap();
        let settings = ScanSettings::default();
        let (no, p) = (AtomicBool::new(false), AtomicI64::new(0));
        let n = run_scan(&db, 1, root.clone(), "", &settings, &no, &p, false, MANY).unwrap();
        assert_eq!(n.items, 6, "node_modules excluded by default");
        // A pre-cancelled rescan ingests nothing and sweeps nothing.
        std::thread::sleep(std::time::Duration::from_millis(2));
        let yes = AtomicBool::new(true);
        assert!(run_scan(&db, 1, root.clone(), "", &settings, &yes, &p, false, MANY).is_err());
        assert_eq!(status(&db, "B/3.txt"), "ok");
        // Subfolder scan maps paths back and respects depth relative to root.
        std::fs::remove_file(root.join("A/deep/2.txt")).unwrap();
        let n = run_scan(&db, 1, root.clone(), "A/", &settings, &no, &p, false, MANY).unwrap();
        assert_eq!(n.items, 2);
        assert_eq!(status(&db, "A/deep/2.txt"), "missing");
        assert_eq!(status(&db, "B/3.txt"), "ok");
        // A clock that was ahead during the last scan does not hide a deletion.
        db.write_sync(|c| {
            Ok(c.execute(
                "UPDATE files SET last_scanned='2999-01-01T00:00:00.000000Z'",
                [],
            )?)
        })
        .unwrap();
        std::fs::remove_file(root.join("A/1.txt")).unwrap();
        run_scan(&db, 1, root.clone(), "", &settings, &no, &p, false, MANY).unwrap();
        assert_eq!(status(&db, "A/1.txt"), "missing");
        assert_eq!(status(&db, "B/3.txt"), "ok");
        // Excluding a folder after it was indexed does not make it "missing".
        let no_b = ScanSettings {
            exclude: vec!["B".into()],
            ..ScanSettings::default()
        };
        std::thread::sleep(std::time::Duration::from_millis(2));
        run_scan(&db, 1, root.clone(), "", &no_b, &no, &p, false, MANY).unwrap();
        assert_eq!(status(&db, "B/3.txt"), "ok");
        assert_eq!(status(&db, "B/"), "ok");
        assert!(excluded_by(&no_b, "x/B/y.txt"));
        assert!(!excluded_by(&no_b, "Bee/y.txt"));
        assert!(excluded_by(
            &ScanSettings {
                max_depth: Some(0),
                ..ScanSettings::default()
            },
            "a/b.txt"
        ));
        let shallow = ScanSettings {
            max_depth: Some(0),
            ..ScanSettings::default()
        };
        let deep = run_scan(
            &db,
            1,
            root.clone(),
            "A/deep/",
            &shallow,
            &no,
            &p,
            false,
            MANY,
        );
        assert!(deep.is_err());
    }

    /// A storage may be larger than a scan takes. What was found is kept, and
    /// nothing is missing for not having been reached.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_scan_takes_only_so_many_items() {
        let (dir, db) = test_db();
        let root = dir.path().join("lib");
        std::fs::create_dir_all(root.join("A")).unwrap();
        for f in ["A/1.txt", "A/2.txt", "3.txt"] {
            std::fs::write(root.join(f), b"x").unwrap();
        }
        db.write_sync(|c| {
            Ok(c.execute(
                "INSERT INTO storage_providers(id,name,type,root_path) VALUES (1,'s','local','/r')",
                [],
            )?)
        })
        .unwrap();
        let settings = ScanSettings::default();
        let (no, p) = (AtomicBool::new(false), AtomicI64::new(0));
        let scan = |max| {
            std::thread::sleep(Duration::from_millis(2));
            run_scan(&db, 1, root.clone(), "", &settings, &no, &p, false, max)
        };
        assert_eq!(scan(4).unwrap().items, 4, "as many as there are");
        std::fs::remove_file(root.join("3.txt")).unwrap();
        for f in ["A/4.txt", "A/5.txt"] {
            std::fs::write(root.join(f), b"x").unwrap();
        }
        let e = scan(4).unwrap_err();
        assert!(matches!(&e, Error::Invalid(m) if m == TOO_MANY), "{e}");
        assert_eq!(status(&db, "3.txt"), "ok");
        assert_eq!(scan(5).unwrap().items, 5);
        assert_eq!(status(&db, "3.txt"), "missing");

        // By itself, such a scan is not tried again: each would leave more.
        let jobs = Jobs::new(false, 4);
        let start = || jobs.start(db.clone(), 1, root.clone(), "".into(), settings.clone());
        start().unwrap();
        while jobs.is_running(1) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(jobs.status(1).error.as_deref(), Some(TOO_MANY));
        assert!(jobs.too_large(1));
        std::fs::remove_file(root.join("A/5.txt")).unwrap();
        start().unwrap();
        while jobs.is_running(1) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(jobs.status(1).state, "done");
        assert!(!jobs.too_large(1));

        // Nor does a scan take names that are much longer than names are: 16
        // items here, with more than 512 bytes of path each on average.
        if cfg!(unix) {
            let deep = root.join("a".repeat(250)).join("b".repeat(250));
            std::fs::create_dir_all(&deep).unwrap();
            for i in 0..10 {
                std::fs::write(deep.join(format!("{i}{}", "c".repeat(249))), b"x").unwrap();
            }
            let e = scan(16).unwrap_err();
            assert!(matches!(&e, Error::Invalid(m) if m == TOO_MANY), "{e}");
            assert_eq!(scan(17).unwrap().items, 16);
        }
    }

    /// A machine that makes up folders: each has `width` more, all the way down.
    struct Endless {
        width: usize,
        /// Those in the folders of its own folder cannot be read.
        locked: bool,
    }

    impl Provider for Endless {
        fn kind(&self) -> &'static str {
            "smb"
        }
        fn list_dir(&self, rel: &str) -> Result<Vec<crate::storage::FileInfo>> {
            if self.locked && rel.matches('/').count() >= 2 {
                return Err(Error::forbidden());
            }
            let folder = |i| crate::storage::FileInfo {
                path: format!("{rel}{i:0100}/"),
                is_dir: true,
                size: 0,
                modified: None,
                real: None,
                via: Vec::new(),
            };
            Ok((0..self.width).map(folder).collect())
        }
        fn stat(&self, rel: &str) -> Result<crate::storage::FileInfo> {
            Ok(crate::storage::FileInfo {
                path: rel.into(),
                is_dir: true,
                size: 0,
                modified: None,
                real: None,
                via: Vec::new(),
            })
        }
        fn open(&self, _: &str) -> Result<(crate::storage::Content, crate::storage::FileInfo)> {
            Err(Error::NotFound)
        }
        fn link(&self, _: &str) -> Result<Option<String>> {
            Ok(None)
        }
    }

    /// What another machine says is there may have no end. The scan stops
    /// before the names it keeps for later take too much memory.
    #[test]
    fn a_remote_walk_keeps_only_so_many_folders() {
        let settings = ScanSettings::default();
        for locked in [false, true] {
            let endless = Endless { width: 50, locked };
            let mut seen = 0;
            let count = |_| {
                seen += 1;
                seen < 5_000
            };
            let e = walk_remote(&endless, "", &settings, 64 << 10, count).unwrap_err();
            assert!(
                matches!(&e, Error::Invalid(m) if m == TOO_MANY_FOLDERS),
                "{e}"
            );
            assert!(seen < 1_000, "{seen}");
        }
        // Folders that have an end are all found.
        let shallow = ScanSettings {
            max_depth: Some(1),
            ..settings
        };
        let endless = Endless {
            width: 50,
            locked: false,
        };
        let mut seen = 0;
        let count = |_| {
            seen += 1;
            true
        };
        let report = walk_remote(&endless, "", &shallow, 64 << 10, count).unwrap();
        assert!(report.completed);
        assert_eq!(seen, 50 + 50 * 50);
    }

    /// A scan that waits (here for the database, elsewhere for a dead network
    /// disk) is over as soon as it is cancelled, and changes nothing later.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_cancelled_scan_that_hangs_is_over() {
        let (dir, db) = test_db();
        let (old, new) = (dir.path().join("old"), dir.path().join("new"));
        for (root, files) in [(&old, 0..1500), (&new, 2000..2001)] {
            std::fs::create_dir(root).unwrap();
            for i in files {
                std::fs::write(root.join(i.to_string()), b"").unwrap();
            }
        }
        db.write_sync(|c| {
            Ok(c.execute(
                "INSERT INTO storage_providers(id,name,type,root_path) VALUES (1,'s','local','/r')",
                [],
            )?)
        })
        .unwrap();
        let jobs = Jobs::default();
        let start = |root: &std::path::PathBuf| {
            jobs.start(db.clone(), 1, root.clone(), "".into(), Default::default())
        };
        let flag = db
            .write_sync(|_| {
                start(&old)?;
                while jobs.status(1).processed < BATCH as i64 - 1 {
                    std::thread::sleep(Duration::from_millis(5));
                }
                let flag = jobs.jobs()[&1].cancel.clone();
                assert!(jobs.cancel(1));
                assert_eq!(jobs.status(1).state, "cancelled");
                assert!(!jobs.is_running(1) && !jobs.any_running());
                assert!(jobs.hangs(1) && jobs.gave_up_within(1, Duration::from_secs(60)));
                assert!(!jobs.cancel(1), "there is nothing left to cancel");
                // Its thread is still there, and must not get company...
                assert!(start(&old).is_err());
                // ...except when the storage gets another folder.
                jobs.forget(1);
                start(&new)?;
                Ok(flag)
            })
            .unwrap();
        while jobs.is_running(1) || Arc::strong_count(&flag) > 1 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(jobs.status(1).state, "done");
        assert!(!jobs.hangs(1));
        let paths: Vec<String> = db
            .read_sync(|c| {
                let mut st = c.prepare("SELECT path FROM files")?;
                let rows = st.query_map([], |r| r.get(0))?;
                Ok(rows.collect::<rusqlite::Result<_>>()?)
            })
            .unwrap();
        assert_eq!(paths, ["2000"]);
    }
}
