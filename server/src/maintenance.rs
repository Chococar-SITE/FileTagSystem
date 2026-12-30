//! Background upkeep, run by `main`: scheduled rescans of storages that ask
//! for them (every tick), thumbnail-cache eviction (hourly), and a daily purge
//! of expired refresh tokens and old audit entries, SQLite upkeep, and a
//! database snapshot (the last `BACKUP_KEEP` are kept).

use crate::catalog;
use crate::clock::{self, OffsetDateTime};
use crate::config::Config;
use crate::db::Db;
use crate::ingest::Jobs;
use crate::storage::Shares;
use crate::thumbnail::NONE_FOR;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use std::time::{Instant, SystemTime};
use tokio::task::spawn_blocking;

const TICK: Duration = Duration::from_secs(5 * 60);
const HOUR: Duration = Duration::from_secs(3600);

/// Runs forever; spawn it once.
pub async fn run(db: Db, jobs: Jobs, shares: Arc<Shares>, cfg: Arc<Config>) {
    let mut tick = tokio::time::interval(TICK);
    let (mut last_evict, mut last_purge, mut last_backup) =
        (None::<Instant>, None::<Instant>, None::<Instant>);
    loop {
        tick.tick().await;
        let (db2, jobs2, shares2) = (db.clone(), jobs.clone(), shares.clone());
        apart("scheduled rescans", move || {
            let n = start_due_scans(&db2, &jobs2, &shares2, clock::now())?;
            if n > 0 {
                tracing::info!("scheduled rescans started: {n}");
            }
            Ok(())
        })
        .await;
        if last_evict.is_none_or(|t| t.elapsed() >= HOUR) {
            last_evict = Some(Instant::now());
            let dir = cfg.data_dir.join("thumbnails");
            let cap = cfg.thumb_cache_mb.saturating_mul(1 << 20);
            apart("thumbnail cache", move || {
                let n = evict_thumbnails(&dir, cap);
                if n > 0 {
                    tracing::info!("thumbnail cache: evicted {n} files");
                }
                Ok(())
            })
            .await;
        }
        if last_purge.is_none_or(|t| t.elapsed() >= 24 * HOUR) {
            last_purge = Some(Instant::now());
            let (db2, days) = (db.clone(), cfg.audit_retention_days);
            apart("purge", move || {
                let (t, a) = purge(&db2, days, clock::now())?;
                tracing::info!("purge: {t} expired refresh tokens, {a} old audit entries");
                Ok(())
            })
            .await;
        }
        if cfg.backup_keep > 0 && last_backup.is_none_or(|t| t.elapsed() >= HOUR) {
            last_backup = Some(Instant::now());
            let (db2, dir, keep) = (db.clone(), cfg.data_dir.join("backups"), cfg.backup_keep);
            apart("backup", move || {
                if backup_due(&dir) {
                    let p = backup(&db2, &dir, keep, clock::now())?;
                    tracing::info!("backup: wrote {}", p.display());
                }
                Ok(())
            })
            .await;
        }
    }
}

/// Does one piece of the upkeep on another thread, and writes there what the
/// log is to say of it: a panic in either is the end of this piece, and not of
/// all upkeep until the next restart.
async fn apart(
    what: &'static str,
    piece: impl FnOnce() -> crate::error::Result<()> + Send + 'static,
) {
    let piece = move || {
        if let Err(e) = piece() {
            tracing::warn!("{what}: {e}");
        }
    };
    if let Err(e) = spawn_blocking(piece).await {
        let _ = spawn_blocking(move || tracing::warn!("{what}: {e}")).await;
    }
}

fn is_snapshot(p: &Path, ext: &str) -> bool {
    p.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with("filetag-") && n.ends_with(ext))
}

/// Is the newest snapshot a day old (or is there none)? Judged by the files,
/// not by uptime: a server that keeps restarting would otherwise replace a
/// week of history with copies from the last few minutes.
pub fn backup_due(dir: &Path) -> bool {
    // Without those from the future: written while the clock was ahead, they
    // would hide how old the others are until it has caught up.
    let age = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| is_snapshot(&e.path(), ".db"))
        .filter_map(|e| e.metadata().ok()?.modified().ok()?.elapsed().ok())
        .min();
    age.is_none_or(|age| age >= 24 * HOUR)
}

/// Writes a consistent snapshot of the live database to
/// `dir/filetag-<stamp>.db` with `VACUUM INTO` (from a reading
/// connection of its own, so nobody waits for it), owner-only on Unix, then
/// keeps it and the newest of the others, `keep` in all.
pub fn backup(
    db: &Db,
    dir: &Path,
    keep: usize,
    now: OffsetDateTime,
) -> crate::error::Result<std::path::PathBuf> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    let files = || -> std::io::Result<Vec<_>> {
        let entries = std::fs::read_dir(dir)?.flatten();
        Ok(entries.map(|e| e.path()).collect())
    };
    // Left behind if the server was killed while writing one. First: the space
    // may be needed.
    let parts = [".db.tmp", ".db.tmp-journal", ".db.tmp-wal", ".db.tmp-shm"];
    for tmp in files()? {
        if parts.iter().any(|end| is_snapshot(&tmp, end)) {
            let _ = std::fs::remove_file(tmp);
        }
    }
    let path = dir.join(format!("filetag-{}.db", clock::file_stamp(now)));
    db.read_apart(|c| crate::db::snapshot(c, &path))?;
    let mut snaps = files()?;
    snaps.retain(|p| is_snapshot(p, ".db") && *p != path);
    snaps.sort(); // stamps sort chronologically
    let excess = snaps.len().saturating_sub(keep.saturating_sub(1));
    for old in &snaps[..excess] {
        let _ = std::fs::remove_file(old);
    }
    Ok(path)
}

/// Deletes refresh tokens past their expiry (replay detection only matters
/// while a token could still be used) and audit entries older than
/// `retention_days` (0 keeps them forever); then lets SQLite tidy up.
pub fn purge(
    db: &Db,
    retention_days: u32,
    now: OffsetDateTime,
) -> crate::error::Result<(usize, usize)> {
    let res = db.write_sync(|c| {
        let tokens = c.execute(
            "DELETE FROM refresh_tokens WHERE expires_at < ?",
            [clock::rfc3339(now)],
        )?;
        // A session whose every refresh token is gone can never come back.
        c.execute(
            "DELETE FROM user_sessions WHERE id NOT IN (SELECT family_id FROM refresh_tokens)",
            [],
        )?;
        // So many days that the calendar does not go back that far: nothing
        // is that old. (Subtracting them would be a panic, each day anew.)
        let cutoff = now.checked_sub(clock::Duration::days(i64::from(retention_days)));
        let audit = match cutoff.filter(|_| retention_days > 0) {
            Some(cutoff) => c.execute(
                "DELETE FROM audit_log WHERE created_at < ?",
                [clock::sqlite(cutoff)],
            )?,
            None => 0,
        };
        Ok((tokens, audit))
    })?;
    db.tidy()?;
    Ok(res)
}

/// Keeps the thumbnail cache under `cap` bytes by deleting the least recently
/// used files (oldest mtime; cache hits refresh it) down to 80 % of the cap.
/// Empty ones say that there is no thumbnail; after a day it is tried again.
pub fn evict_thumbnails(dir: &Path, cap: u64) -> usize {
    let mut files: Vec<(SystemTime, u64, std::path::PathBuf)> = Vec::new();
    let Ok(shards) = std::fs::read_dir(dir) else {
        return 0;
    };
    for shard in shards.flatten() {
        let Ok(entries) = std::fs::read_dir(shard.path()) else {
            continue;
        };
        for e in entries.flatten() {
            if let Ok(m) = e.metadata() {
                let modified = m.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                if m.is_file() && m.len() == 0 {
                    if modified.elapsed().is_ok_and(|age| age > NONE_FOR) {
                        let _ = std::fs::remove_file(e.path());
                    }
                } else if m.is_file() {
                    files.push((modified, m.len(), e.path()));
                }
            }
        }
    }
    let mut total: u64 = files.iter().map(|f| f.1).sum();
    if total <= cap {
        return 0;
    }
    files.sort_by_key(|f| f.0);
    let target = cap / 10 * 8;
    let mut removed = 0;
    for (_, size, path) in files {
        if total <= target {
            break;
        }
        if std::fs::remove_file(&path).is_ok() {
            total -= size;
            removed += 1;
        }
    }
    removed
}

/// Starts a full scan for every storage whose interval has elapsed since its
/// last completed full scan (or that was never scanned, or only while the clock
/// was ahead). Returns how many.
pub fn start_due_scans(
    db: &Db,
    jobs: &Jobs,
    shares: &Shares,
    now: OffsetDateTime,
) -> crate::error::Result<usize> {
    let storages = db.read_sync(catalog::list_storages)?;
    let mut started = 0;
    for st in storages {
        let Some(hours) = st.scan.rescan_hours else {
            continue;
        };
        let due = match st.last_scan_at.as_deref().and_then(clock::parse) {
            Some(last) => last > now || now - last >= clock::Duration::hours(i64::from(hours)),
            None => true,
        };
        // A failed or cancelled scan waits for its next turn; without this it
        // would be started again on every tick.
        let interval = HOUR * hours;
        if !due || jobs.is_running(st.id) || jobs.gave_up_within(st.id, interval) {
            continue;
        }
        // One that found too much waits for somebody to ask: what it found
        // stays, and a storage that makes up new names would fill the database.
        if jobs.too_large(st.id) {
            continue;
        }
        // Not looked at here: if the folder is gone, the scan reports it, where
        // people look, and is not tried again on every tick; and a dead disk
        // would stop all upkeep, of other storages too.
        let place = db
            .read_sync(|c| catalog::get_source(c, st.id))
            .and_then(|source| shares.place(st.id, &source));
        match place {
            Ok(place) => {
                if jobs
                    .start(db.clone(), st.id, place, String::new(), st.scan.clone())
                    .is_ok()
                {
                    started += 1;
                }
            }
            Err(e) => tracing::warn!("scheduled scan of storage {}: {e}", st.id),
        }
    }
    Ok(started)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::{generate_key, KeyRing};

    #[test]
    fn eviction_drops_least_recently_used_to_80_percent() {
        let d = tempfile::tempdir().unwrap();
        let shard = d.path().join("ab");
        std::fs::create_dir_all(&shard).unwrap();
        let base = SystemTime::now() - Duration::from_secs(1000);
        for i in 0..10u64 {
            let p = shard.join(format!("{i}.png"));
            std::fs::write(&p, vec![0u8; 100]).unwrap();
            let f = std::fs::File::options().write(true).open(&p).unwrap();
            f.set_modified(base + Duration::from_secs(i * 10)).unwrap();
        }
        assert_eq!(evict_thumbnails(d.path(), 2000), 0, "under the cap");
        assert_eq!(evict_thumbnails(d.path(), 500), 6, "down to 400 bytes");
        assert!(
            !shard.join("0.png").exists() && shard.join("9.png").exists(),
            "oldest go first"
        );
        // Empty: there is no thumbnail. For a day.
        for (name, hours) in [("new", 23), ("old", 25)] {
            let f = std::fs::File::create(shard.join(name)).unwrap();
            f.set_modified(SystemTime::now() - hours * HOUR).unwrap();
        }
        assert_eq!(evict_thumbnails(d.path(), 2000), 0);
        assert!(shard.join("new").exists() && !shard.join("old").exists());
    }

    #[test]
    fn backups_are_consistent_private_and_rotated() {
        let (d, db) = test_db();
        db.write_sync(|c| {
            c.execute_batch(
                "INSERT INTO users(id,username,email,password_hash) VALUES (1,'u','u@x','h');",
            )?;
            Ok(())
        })
        .unwrap();
        let dir = d.path().join("backups");
        let t0 = clock::now();
        let mut written = Vec::new();
        for i in 0..4 {
            written.push(backup(&db, &dir, 2, t0 + clock::Duration::seconds(i)).unwrap());
        }
        let mut left: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        left.sort();
        assert_eq!(left, written[2..].to_vec()); // only the newest two survive
        let snap = rusqlite::Connection::open(&written[3]).unwrap();
        let n: i64 = snap
            .query_row("SELECT COUNT(*) FROM users", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&written[3]).unwrap().permissions().mode();
            assert_eq!(mode & 0o077, 0);
        }
        // A restart right after a backup does not write (and rotate) again.
        assert!(!backup_due(&dir));
        let day_old = SystemTime::now() - 25 * HOUR;
        for p in &written[2..] {
            std::fs::File::options()
                .write(true)
                .open(p)
                .unwrap()
                .set_modified(day_old)
                .unwrap();
        }
        assert!(backup_due(&dir));
        assert!(backup_due(&d.path().join("none-yet")));
    }

    /// Snapshots stamped while the clock was ahead neither make every check
    /// write another copy nor push out the one just written.
    #[test]
    fn a_clock_that_was_ahead_does_not_wear_out_the_backups() {
        let (d, db) = test_db();
        let dir = d.path().join("backups");
        std::fs::create_dir_all(&dir).unwrap();
        let (now, real_now) = (clock::now(), SystemTime::now());
        let ahead = dir.join("filetag-29990101-000000.db");
        let by_hand = dir.join("filetag-before-upgrade.db");
        for (p, modified) in [
            (&ahead, real_now + 8 * HOUR),
            (&by_hand, real_now - 48 * HOUR),
        ] {
            let f = std::fs::File::create(p).unwrap();
            f.set_modified(modified).unwrap();
        }
        assert!(backup_due(&dir), "the newest real one is two days old");
        let new = backup(&db, &dir, 3, now).unwrap();
        assert!(!backup_due(&dir), "there is one from just now");
        assert!(new.exists() && ahead.exists() && by_hand.exists());

        let newer = backup(&db, &dir, 1, now + clock::Duration::seconds(1)).unwrap();
        let left: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(left, [newer]);
    }

    /// Writing one may take minutes. The connections that read are counted: one
    /// is left for other requests when searches have the rest.
    #[test]
    fn a_backup_takes_no_connection_from_the_requests() {
        use std::sync::{mpsc, Barrier};
        let (d, db) = test_db();
        let all = Barrier::new(crate::db::READERS + 1);
        let (done, waiting) = mpsc::channel();
        std::thread::scope(|s| {
            let readers = [(); crate::db::READERS].map(|_| {
                let (free, held) = mpsc::channel::<()>();
                let (db, all) = (&db, &all);
                s.spawn(move || {
                    db.read_sync(|_| {
                        all.wait();
                        let _ = held.recv();
                        Ok(())
                    })
                });
                free
            });
            all.wait();
            let dir = d.path().join("backups");
            s.spawn(|| done.send(backup(&db, &{ dir }, 1, clock::now()).is_ok()));
            let written = waiting.recv_timeout(Duration::from_secs(10));
            drop(readers);
            assert_eq!(written, Ok(true));
        });
    }

    /// A full disk, say. What is left of the attempt would keep it full.
    #[test]
    fn a_failed_backup_leaves_nothing_behind() {
        let (d, db) = test_db();
        let dir = d.path().join("backups");
        let now = clock::now();
        // Not to be replaced by a file.
        let taken = dir.join(format!("filetag-{}.db", clock::file_stamp(now)));
        std::fs::create_dir_all(taken.join("x")).unwrap();
        for end in [".tmp", ".tmp-journal", ".tmp-wal", ".tmp-shm"] {
            std::fs::write(dir.join(format!("filetag-killed.db{end}")), b"x").unwrap();
        }
        assert!(backup(&db, &dir, 2, now).is_err());
        let left: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(left, [taken]);
    }

    #[test]
    fn purge_expired_tokens_and_old_audit() {
        let (_d, db) = test_db();
        let now = clock::now();
        db.write_sync(|c| {
            c.execute_batch("INSERT INTO users(id,username,email,password_hash) VALUES (1,'u','u@x','h');")?;
            let past = clock::rfc3339(now - clock::Duration::days(1));
            let future = clock::rfc3339(now + clock::Duration::days(1));
            for (h, exp) in [("a", &past), ("b", &future)] {
                c.execute(
                    "INSERT INTO refresh_tokens(user_id,token_hash,family_id,expires_at) VALUES (1,?,'f',?)",
                    crate::db::params![h, exp],
                )?;
            }
            c.execute_batch(
                "INSERT INTO audit_log(action, created_at) VALUES ('old', '2000-01-01 00:00:00');
                 INSERT INTO audit_log(action) VALUES ('new');",
            )?;
            Ok(())
        })
        .unwrap();
        // So many days that the calendar has no date that far back: nothing is
        // that old, and the rest of the upkeep is still done.
        for days in [4_000_000, 5_000_000, u32::MAX] {
            assert_eq!(purge(&db, days, now).unwrap(), (1, 0), "{days}");
            db.write_sync(|c| {
                let sql = "INSERT INTO refresh_tokens(user_id,token_hash,family_id,expires_at) VALUES (1,?,'f',?)";
                let past = clock::rfc3339(now - clock::Duration::days(1));
                Ok(c.execute(sql, crate::db::params![format!("a{days}"), past])?)
            })
            .unwrap();
        }
        assert_eq!(purge(&db, 365, now).unwrap(), (1, 1));
        assert_eq!(purge(&db, 0, now).unwrap(), (0, 0), "0 keeps audit forever");
    }
    use crate::db::test_db;
    use filetag_shared::ScanSettings;

    #[tokio::test]
    async fn only_due_storages_are_scanned() {
        let (dir, db) = test_db();
        let root = dir.path().join("lib");
        std::fs::create_dir_all(&root).unwrap();
        let r = root.to_str().unwrap().to_string();
        db.write_sync(|c| {
            for (name, hours) in [("manual", None), ("hourly", Some(1)), ("daily", Some(24))] {
                let id = catalog::create_storage(c, name, "local", &r)?;
                catalog::set_scan_settings(
                    c,
                    id,
                    &ScanSettings {
                        rescan_hours: hours,
                        ..ScanSettings::default()
                    },
                )?;
            }
            // "daily" finished a scan 2 hours ago → not due yet.
            let two_h = clock::rfc3339(clock::now() - clock::Duration::hours(2));
            c.execute(
                "UPDATE storage_providers SET last_scan_at=? WHERE name='daily'",
                [two_h],
            )?;
            Ok(())
        })
        .unwrap();
        let shares = Shares::new(KeyRing::new(&generate_key(), &[]).unwrap());
        let jobs = Jobs::default();
        assert_eq!(
            start_due_scans(&db, &jobs, &shares, clock::now()).unwrap(),
            1
        ); // only "hourly"
        assert!(jobs.is_running(2) || jobs.status(2).state == "done");
        assert_eq!(jobs.status(1).state, "idle");
        assert_eq!(jobs.status(3).state, "idle");

        // A failing scan is not retried on every tick.
        std::fs::remove_dir(&root).unwrap();
        let jobs = Jobs::default();
        db.write_sync(|c| Ok(c.execute("UPDATE storage_providers SET last_scan_at=NULL", [])?))
            .unwrap();
        assert_eq!(
            start_due_scans(&db, &jobs, &shares, clock::now()).unwrap(),
            2
        );
        while jobs.is_running(2) || jobs.is_running(3) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(jobs.status(2).state, "error");
        assert_eq!(
            start_due_scans(&db, &jobs, &shares, clock::now()).unwrap(),
            0
        );

        // A scan recorded while the clock was ahead does not put off the next.
        let ahead = clock::rfc3339(clock::now() + clock::Duration::hours(8));
        db.write_sync(|c| Ok(c.execute("UPDATE storage_providers SET last_scan_at=?", [ahead])?))
            .unwrap();
        assert_eq!(
            start_due_scans(&db, &Jobs::default(), &shares, clock::now()).unwrap(),
            2
        );
    }

    /// What is known about the last scan of the whole storage is not forgotten
    /// when somebody scans a folder of it (relinking one does that, too).
    #[tokio::test]
    async fn a_scan_of_a_folder_does_not_bring_back_the_scheduled_one() {
        let (dir, db) = test_db();
        let root = dir.path().join("lib");
        std::fs::create_dir_all(root.join("A")).unwrap();
        for f in ["1.txt", "2.txt", "3.txt", "A/4.txt", "A/5.txt"] {
            std::fs::write(root.join(f), b"x").unwrap();
        }
        let hourly = ScanSettings {
            rescan_hours: Some(1),
            ..ScanSettings::default()
        };
        db.write_sync(|c| {
            let id = catalog::create_storage(c, "s", "local", root.to_str().unwrap())?;
            catalog::set_scan_settings(c, id, &hourly)
        })
        .unwrap();
        let shares = Shares::new(KeyRing::new(&generate_key(), &[]).unwrap());
        let due = |jobs: &Jobs| start_due_scans(&db, jobs, &shares, clock::now()).unwrap();
        let folder = |jobs: &Jobs| {
            let (db, settings) = (db.clone(), hourly.clone());
            jobs.start(db, 1, root.clone(), "A/".into(), settings)
        };
        async fn over(jobs: &Jobs) {
            while jobs.is_running(1) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }

        // Too large: not tried again until somebody asks for the whole of it.
        let jobs = Jobs::new(false, 4);
        assert_eq!(due(&jobs), 1);
        over(&jobs).await;
        assert!(jobs.too_large(1), "{:?}", jobs.status(1));
        assert_eq!(due(&jobs), 0);
        folder(&jobs).unwrap();
        over(&jobs).await;
        assert_eq!(jobs.status(1).state, "done");
        assert_eq!(jobs.status(1).path, "A/");
        assert!(jobs.too_large(1), "still");
        assert_eq!(due(&jobs), 0);
        // Not the storage it was any more: nothing is known about it.
        jobs.forget(1);
        assert!(!jobs.too_large(1));

        // Failed: tried again after the interval, and no sooner because a scan
        // of a folder was started, whether it ended or was cancelled.
        let (jobs, away) = (Jobs::default(), dir.path().join("away"));
        std::fs::rename(&root, &away).unwrap();
        assert_eq!(due(&jobs), 1);
        over(&jobs).await;
        assert_eq!(jobs.status(1).state, "error");
        std::fs::rename(&away, &root).unwrap();
        for cancelled in [false, true] {
            folder(&jobs).unwrap();
            if cancelled {
                jobs.cancel(1);
            }
            over(&jobs).await;
            while jobs.hangs(1) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            assert!(jobs.gave_up_within(1, HOUR), "{:?}", jobs.status(1));
            assert_eq!(due(&jobs), 0);
        }
        assert!(!jobs.gave_up_within(1, Duration::ZERO));
        // A scan of the whole storage is what says how it is now.
        let whole = jobs.start(db.clone(), 1, root.clone(), String::new(), hourly.clone());
        whole.unwrap();
        over(&jobs).await;
        assert_eq!(jobs.status(1).state, "done");
        assert!(!jobs.gave_up_within(1, HOUR));
    }
}
