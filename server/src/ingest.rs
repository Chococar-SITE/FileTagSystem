//! Scan ingestion (§3.4, §7.1). The scanner library walks the tree and returns
//! records without touching the DB; this module — the sole writer — upserts
//! them in batches and then flags rows not seen as `missing`, scoped to the
//! scanned prefix (rule 9) so a partial rescan never misflags rows outside it.

use crate::db::Db;
use crate::error::{Error, Result};
use chrono::{SecondsFormat, Utc};
use filetag_scanner::ndjson::FileRecord;
use filetag_scanner::scan::{scan_records, ScanOptions};
use filetag_shared::ScanStatus;
use rusqlite::params;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

const BATCH: usize = 1000;

fn ts() -> String {
    // Fixed-width UTC timestamps so string comparison orders correctly.
    Utc::now().to_rfc3339_opts(SecondsFormat::Micros, true)
}

/// Upserts records for `storage_id` (paths prefixed with `prefix`), then runs
/// the scoped missing-sweep. Commits every [`BATCH`] rows so other writers can
/// interleave. Returns the number of records processed.
pub fn ingest(
    db: &Db,
    storage_id: i64,
    prefix: &str,
    records: &[FileRecord],
    cancel: &AtomicBool,
    progress: &AtomicI64,
) -> Result<i64> {
    let scan_start = ts();
    let mut done = 0i64;
    for chunk in records.chunks(BATCH) {
        if cancel.load(Ordering::Relaxed) {
            return Err(Error::conflict("cancelled"));
        }
        db.write_sync(|c| {
            let tx = c.transaction()?;
            {
                let mut st = tx.prepare_cached(
                    "INSERT INTO files(storage_id, path, is_dir, size_bytes, modified_at_fs, created_at_fs, last_scanned, path_status)
                     VALUES (?,?,?,?,?,?,?, 'ok')
                     ON CONFLICT(storage_id, path) DO UPDATE SET
                       is_dir=excluded.is_dir, size_bytes=excluded.size_bytes,
                       modified_at_fs=excluded.modified_at_fs, created_at_fs=excluded.created_at_fs,
                       last_scanned=excluded.last_scanned, path_status='ok'",
                )?;
                for r in chunk {
                    st.execute(params![
                        storage_id,
                        format!("{prefix}{}", r.path),
                        r.is_dir,
                        r.size_bytes.map(|s| s as i64),
                        r.modified_at_fs.map(|t| t.to_rfc3339()),
                        r.created_at_fs.map(|t| t.to_rfc3339()),
                        scan_start,
                    ])?;
                }
            }
            tx.commit()?;
            Ok(())
        })?;
        done += chunk.len() as i64;
        progress.store(done, Ordering::Relaxed);
    }
    // Rows never scanned (last_scanned NULL — tag-only) are left alone.
    db.write_sync(|c| {
        c.execute(
            "UPDATE files SET path_status='missing'
             WHERE storage_id=? AND last_scanned IS NOT NULL AND last_scanned < ?
               AND substr(path, 1, length(?)) = ?",
            params![storage_id, scan_start, prefix, prefix],
        )?;
        Ok(())
    })?;
    Ok(done)
}

struct Job {
    status: ScanStatus,
    cancel: Arc<AtomicBool>,
    progress: Arc<AtomicI64>,
}

/// At most one running scan per storage.
#[derive(Default, Clone)]
pub struct Jobs {
    inner: Arc<Mutex<HashMap<i64, Job>>>,
}

impl Jobs {
    /// Starts a background scan of `root` into `storage_id`.
    pub fn start(&self, db: Db, storage_id: i64, root: PathBuf) -> Result<()> {
        let cancel = Arc::new(AtomicBool::new(false));
        let progress = Arc::new(AtomicI64::new(0));
        {
            let mut g = self
                .inner
                .lock()
                .map_err(|_| Error::internal("jobs poisoned"))?;
            if g.get(&storage_id)
                .is_some_and(|j| j.status.state == "scanning")
            {
                return Err(Error::conflict("a scan is already running"));
            }
            g.insert(
                storage_id,
                Job {
                    status: ScanStatus {
                        state: "scanning".into(),
                        processed: 0,
                        phase: "walking".into(),
                        error: None,
                        started_at: Some(ts()),
                    },
                    cancel: cancel.clone(),
                    progress: progress.clone(),
                },
            );
        }
        let jobs = self.clone();
        tokio::task::spawn_blocking(move || {
            let opts = ScanOptions {
                root,
                max_depth: None,
                skip_hidden: false,
                max_path_length: 32767,
                follow_symlinks: false,
            };
            let result = scan_records(&opts)
                .map_err(Error::invalid)
                .and_then(|records| {
                    jobs.set_phase(storage_id, "ingesting");
                    ingest(&db, storage_id, "", &records, &cancel, &progress)
                });
            let _ = db.checkpoint();
            jobs.finish(storage_id, result, cancel.load(Ordering::Relaxed));
        });
        Ok(())
    }

    fn set_phase(&self, id: i64, phase: &str) {
        if let Ok(mut g) = self.inner.lock() {
            if let Some(j) = g.get_mut(&id) {
                j.status.phase = phase.into();
            }
        }
    }

    fn finish(&self, id: i64, result: Result<i64>, cancelled: bool) {
        if let Ok(mut g) = self.inner.lock() {
            if let Some(j) = g.get_mut(&id) {
                j.status.processed = j.progress.load(Ordering::Relaxed);
                match result {
                    _ if cancelled => {
                        j.status.state = "cancelled".into();
                        j.status.phase = "cancelled".into();
                    }
                    Ok(n) => {
                        j.status.processed = n;
                        j.status.state = "done".into();
                        j.status.phase = "done".into();
                    }
                    Err(e) => {
                        tracing::warn!("scan of storage {id} failed: {e}");
                        j.status.state = "error".into();
                        j.status.phase = "error".into();
                        j.status.error = Some("scan failed".into());
                    }
                }
            }
        }
    }

    pub fn status(&self, id: i64) -> ScanStatus {
        let g = self.inner.lock().expect("jobs poisoned");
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

    pub fn cancel(&self, id: i64) -> bool {
        let g = self.inner.lock().expect("jobs poisoned");
        match g.get(&id) {
            Some(j) if j.status.state == "scanning" => {
                j.cancel.store(true, Ordering::Relaxed);
                true
            }
            _ => false,
        }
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

    #[test]
    fn ingest_upserts_and_scopes_missing_sweep() {
        let (_d, db) = test_db();
        db.write_sync(|c| {
            c.execute_batch(
                "INSERT INTO storage_providers(id,name,type,root_path) VALUES (1,'s','local','/r');
                 INSERT INTO files(storage_id,path,is_dir) VALUES (1,'tagonly/',1);",
            )?;
            Ok(())
        })
        .unwrap();
        let (no, p) = (AtomicBool::new(false), AtomicI64::new(0));
        let n = ingest(
            &db,
            1,
            "",
            &[
                rec("a/", true),
                rec("a/x.txt", false),
                rec("b/", true),
                rec("b/y.txt", false),
            ],
            &no,
            &p,
        )
        .unwrap();
        assert_eq!(n, 4);
        std::thread::sleep(std::time::Duration::from_millis(2));
        // rescan only "a/": b/* must NOT be flagged; a/x.txt vanished → missing
        ingest(&db, 1, "a/", &[], &no, &p).unwrap();
        let status = |path: &str| -> String {
            db.read_sync(|c| {
                Ok(
                    c.query_row("SELECT path_status FROM files WHERE path=?", [path], |r| {
                        r.get(0)
                    })?,
                )
            })
            .unwrap()
        };
        assert_eq!(status("a/x.txt"), "missing");
        assert_eq!(status("b/y.txt"), "ok");
        assert_eq!(status("tagonly/"), "ok");
    }
}
