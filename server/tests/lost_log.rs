//! Every line of the log is a panic here. The program's own log does not do
//! that (`commands.rs`), but what runs in the background must not depend on it:
//! nobody would notice that it has ended.

use filetag_server::config::Config;
use filetag_server::crypto::{generate_key, KeyRing};
use filetag_server::db::Db;
use filetag_server::ingest::Jobs;
use filetag_server::storage::Shares;
use filetag_server::{catalog, maintenance};
use filetag_shared::ScanSettings;
use std::path::Path;
use std::sync::{Arc, Once};
use std::time::Duration;

/// A storage with two files, and from now on no line of the log without a panic.
fn setup(dir: &Path) -> Db {
    let root = dir.join("lib");
    std::fs::create_dir(&root).unwrap();
    for f in ["1.txt", "2.txt"] {
        std::fs::write(root.join(f), b"x").unwrap();
    }
    let db = filetag_server::db::open_for_test(dir);
    db.write_sync(|c| {
        let id = catalog::create_storage(c, "s", "local", root.to_str().unwrap())?;
        let hourly = ScanSettings {
            rescan_hours: Some(1),
            ..ScanSettings::default()
        };
        catalog::set_scan_settings(c, id, &hourly)
    })
    .unwrap();
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let lost = || -> std::io::Sink { panic!("nobody reads the log") };
        tracing_subscriber::fmt().with_writer(lost).init();
    });
    db
}

/// A scan that stays "scanning" keeps all others of its storage away.
#[tokio::test]
async fn a_failed_scan_is_over_without_the_log() {
    let dir = tempfile::tempdir().unwrap();
    let db = setup(dir.path());
    let jobs = Jobs::new(false, 1);
    for _ in 0..2 {
        let (db, root) = (db.clone(), dir.path().join("lib"));
        let started = jobs.start(db, 1, root, String::new(), ScanSettings::default());
        started.unwrap();
        for _ in 0..2000 {
            if !jobs.is_running(1) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let status = jobs.status(1);
        assert_eq!(status.state, "error");
        assert!(status.error.unwrap().starts_with("more items"));
    }
}

/// Neither what comes after a piece of the upkeep that has panicked is left
/// out, nor all of it from then on. The clock goes ahead by itself whenever
/// there is nothing to do.
#[tokio::test(start_paused = true)]
async fn upkeep_goes_on_without_the_log() {
    let dir = tempfile::tempdir().unwrap();
    let db = setup(dir.path());
    let (jobs, mut cfg) = (Jobs::default(), Config::for_tests(dir.path()));
    cfg.backup_keep = 1;
    let shares = Arc::new(Shares::new(KeyRing::new(&generate_key(), &[]).unwrap()));
    let upkeep = tokio::spawn(maintenance::run(
        db.clone(),
        jobs.clone(),
        shares,
        Arc::new(cfg),
    ));
    // Each of these begins with one of its ticks, 5 minutes apart.
    for tick in 1..=3 {
        let scanned = || {
            let one = "SELECT last_scan_at IS NOT NULL FROM storage_providers";
            db.read_sync(|c| Ok(c.query_row(one, [], |r| r.get::<_, bool>(0))?))
                .unwrap()
        };
        for _ in 0..400 {
            if scanned() || upkeep.is_finished() {
                break;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        assert!(!upkeep.is_finished(), "it has ended at tick {tick}");
        assert!(scanned(), "no scan at tick {tick}");
        while jobs.is_running(1) {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        let again = "UPDATE storage_providers SET last_scan_at=NULL";
        db.write_sync(|c| Ok(c.execute(again, [])?)).unwrap();
    }
    let backups = std::fs::read_dir(dir.path().join("backups")).unwrap();
    assert_eq!(backups.count(), 1);
    upkeep.abort();
}
