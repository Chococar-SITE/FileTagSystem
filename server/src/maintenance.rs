//! Background upkeep, run by `main`: scheduled rescans of storages that ask
//! for them (every tick), thumbnail-cache eviction (hourly), and a daily purge
//! of expired refresh tokens and old audit entries plus SQLite upkeep.

use crate::catalog;
use crate::config::Config;
use crate::db::Db;
use crate::ingest::Jobs;
use chrono::{DateTime, Utc};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use std::time::{Instant, SystemTime};

const TICK: Duration = Duration::from_secs(5 * 60);

/// Runs forever; spawn it once.
pub async fn run(db: Db, jobs: Jobs, cfg: Arc<Config>) {
    let mut tick = tokio::time::interval(TICK);
    let (mut last_evict, mut last_purge): (Option<Instant>, Option<Instant>) = (None, None);
    loop {
        tick.tick().await;
        let (db2, jobs2) = (db.clone(), jobs.clone());
        match tokio::task::spawn_blocking(move || start_due_scans(&db2, &jobs2, Utc::now())).await {
            Ok(Ok(n)) if n > 0 => tracing::info!("scheduled rescans started: {n}"),
            Ok(Err(e)) => tracing::warn!("scheduled rescans: {e}"),
            Err(e) => tracing::warn!("scheduled rescans task: {e}"),
            _ => {}
        }
        if last_evict.is_none_or(|t| t.elapsed() >= Duration::from_secs(3600)) {
            last_evict = Some(Instant::now());
            let dir = cfg.data_dir.join("thumbnails");
            let cap = cfg.thumb_cache_mb.saturating_mul(1 << 20);
            match tokio::task::spawn_blocking(move || evict_thumbnails(&dir, cap)).await {
                Ok(n) if n > 0 => tracing::info!("thumbnail cache: evicted {n} files"),
                _ => {}
            }
        }
        if last_purge.is_none_or(|t| t.elapsed() >= Duration::from_secs(24 * 3600)) {
            last_purge = Some(Instant::now());
            let (db2, days) = (db.clone(), cfg.audit_retention_days);
            match tokio::task::spawn_blocking(move || purge(&db2, days, Utc::now())).await {
                Ok(Ok((t, a))) => {
                    tracing::info!("purge: {t} expired refresh tokens, {a} old audit entries")
                }
                Ok(Err(e)) => tracing::warn!("purge: {e}"),
                Err(e) => tracing::warn!("purge task: {e}"),
            }
        }
    }
}

/// Deletes refresh tokens past their expiry (replay detection only matters
/// while a token could still be used) and audit entries older than
/// `retention_days` (0 keeps them forever); then lets SQLite tidy up.
pub fn purge(
    db: &Db,
    retention_days: u32,
    now: DateTime<Utc>,
) -> crate::error::Result<(usize, usize)> {
    let res = db.write_sync(|c| {
        let tokens = c.execute(
            "DELETE FROM refresh_tokens WHERE expires_at < ?",
            [now.to_rfc3339()],
        )?;
        let audit = if retention_days > 0 {
            let cutoff = (now - chrono::Duration::days(i64::from(retention_days)))
                .format("%Y-%m-%d %H:%M:%S")
                .to_string();
            c.execute("DELETE FROM audit_log WHERE created_at < ?", [cutoff])?
        } else {
            0
        };
        c.execute_batch("PRAGMA optimize;")?;
        Ok((tokens, audit))
    })?;
    db.checkpoint()?;
    Ok(res)
}

/// Keeps the thumbnail cache under `cap` bytes by deleting the least recently
/// used files (oldest mtime; cache hits refresh it) down to 80 % of the cap.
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
                if m.is_file() {
                    files.push((
                        m.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                        m.len(),
                        e.path(),
                    ));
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
/// last completed full scan (or that was never scanned). Returns how many.
pub fn start_due_scans(db: &Db, jobs: &Jobs, now: DateTime<Utc>) -> crate::error::Result<usize> {
    let storages = db.read_sync(catalog::list_storages)?;
    let mut started = 0;
    for st in storages {
        let Some(hours) = st.scan.rescan_hours else {
            continue;
        };
        let due = match st
            .last_scan_at
            .as_deref()
            .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
        {
            Some(last) => {
                now.signed_duration_since(last) >= chrono::Duration::hours(i64::from(hours))
            }
            None => true,
        };
        if !due || jobs.is_running(st.id) {
            continue;
        }
        let root = db.read_sync(|c| catalog::provider(c, st.id)?.local_path(""));
        match root {
            Ok(root) => {
                if jobs
                    .start(db.clone(), st.id, root, String::new(), st.scan.clone())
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
    }

    #[test]
    fn purge_expired_tokens_and_old_audit() {
        let (_d, db) = test_db();
        let now = Utc::now();
        db.write_sync(|c| {
            c.execute_batch("INSERT INTO users(id,username,email,password_hash) VALUES (1,'u','u@x','h');")?;
            let past = (now - chrono::Duration::days(1)).to_rfc3339();
            let future = (now + chrono::Duration::days(1)).to_rfc3339();
            for (h, exp) in [("a", &past), ("b", &future)] {
                c.execute(
                    "INSERT INTO refresh_tokens(user_id,token_hash,family_id,expires_at) VALUES (1,?,'f',?)",
                    rusqlite::params![h, exp],
                )?;
            }
            c.execute_batch(
                "INSERT INTO audit_log(action, created_at) VALUES ('old', '2000-01-01 00:00:00');
                 INSERT INTO audit_log(action) VALUES ('new');",
            )?;
            Ok(())
        })
        .unwrap();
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
            let two_h = (Utc::now() - chrono::Duration::hours(2)).to_rfc3339();
            c.execute(
                "UPDATE storage_providers SET last_scan_at=? WHERE name='daily'",
                [two_h],
            )?;
            Ok(())
        })
        .unwrap();
        let jobs = Jobs::default();
        assert_eq!(start_due_scans(&db, &jobs, Utc::now()).unwrap(), 1); // only "hourly"
        assert!(jobs.is_running(2) || jobs.status(2).state == "done");
        assert_eq!(jobs.status(1).state, "idle");
        assert_eq!(jobs.status(3).state, "idle");
    }
}
