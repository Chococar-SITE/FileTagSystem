//! Background upkeep, run by `main` every few minutes: scheduled rescans of
//! storages that ask for them (`scan.rescan_hours`).

use crate::catalog;
use crate::db::Db;
use crate::ingest::Jobs;
use chrono::{DateTime, Utc};
use std::time::Duration;

const TICK: Duration = Duration::from_secs(5 * 60);

/// Runs forever; spawn it once.
pub async fn run(db: Db, jobs: Jobs) {
    let mut tick = tokio::time::interval(TICK);
    loop {
        tick.tick().await;
        let (db2, jobs2) = (db.clone(), jobs.clone());
        let res =
            tokio::task::spawn_blocking(move || start_due_scans(&db2, &jobs2, Utc::now())).await;
        match res {
            Ok(Ok(n)) if n > 0 => tracing::info!("scheduled rescans started: {n}"),
            Ok(Err(e)) => tracing::warn!("scheduled rescans: {e}"),
            Err(e) => tracing::warn!("scheduled rescans task: {e}"),
            _ => {}
        }
    }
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
