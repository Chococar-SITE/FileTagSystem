//! Failures around the server — unreadable folders, unmounted disks, panics,
//! interrupted upgrades — must not damage what it remembers.

mod common;

use axum::http::StatusCode;
use common::*;
use filetag_server::db::Db;
use filetag_server::ingest::{run_scan, Jobs};
use filetag_shared::ScanSettings;
use serde_json::json;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI64};

fn open(dir: &Path) -> Db {
    let db = Db::open(&dir.join("t.db")).unwrap();
    db.write_sync(|c| {
        Ok(c.execute_batch(
            "INSERT INTO storage_providers(id,name,type,root_path) VALUES (1,'s','local','/r')",
        )?)
    })
    .unwrap();
    db
}

fn scan(db: &Db, root: &Path) -> filetag_server::error::Result<i64> {
    // stamps have microsecond resolution; make each scan strictly later
    std::thread::sleep(std::time::Duration::from_millis(2));
    run_scan(
        db,
        1,
        root.to_path_buf(),
        "",
        &ScanSettings::default(),
        &AtomicBool::new(false),
        &AtomicI64::new(0),
    )
    .map(|s| s.items)
}

fn missing(db: &Db) -> Vec<String> {
    db.read_sync(|c| {
        let mut st =
            c.prepare("SELECT path FROM files WHERE path_status='missing' ORDER BY path")?;
        let rows = st.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<Result<_, _>>()?)
    })
    .unwrap()
}

/// A folder that cannot be read right now says nothing about its contents.
#[cfg(unix)]
#[test]
fn unreadable_folder_is_not_reported_missing() {
    use std::os::unix::fs::PermissionsExt;
    let d = tempfile::tempdir().unwrap();
    let root = d.path().join("lib");
    std::fs::create_dir_all(root.join("private/deep")).unwrap();
    std::fs::write(root.join("private/deep/a.txt"), b"x").unwrap();
    std::fs::write(root.join("gone.txt"), b"x").unwrap();
    let db = open(d.path());
    assert_eq!(scan(&db, &root).unwrap(), 4);

    std::fs::remove_file(root.join("gone.txt")).unwrap();
    std::fs::set_permissions(root.join("private"), std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read_dir(root.join("private")).is_ok() {
        // running as root: permissions do not apply, so simulate nothing
        eprintln!("SKIP: running with privileges that ignore permissions");
        return;
    }
    let r = scan(&db, &root);
    std::fs::set_permissions(root.join("private"), std::fs::Permissions::from_mode(0o755)).unwrap();
    r.unwrap();
    assert_eq!(missing(&db), ["gone.txt"]);
}

/// An unmounted disk leaves an empty mount point behind.
#[test]
fn empty_root_does_not_mark_the_library_missing() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().join("lib");
    std::fs::create_dir_all(root.join("a")).unwrap();
    std::fs::write(root.join("a/x.txt"), b"x").unwrap();
    let db = open(d.path());
    scan(&db, &root).unwrap();
    std::fs::rename(&root, d.path().join("unplugged")).unwrap();
    std::fs::create_dir(&root).unwrap();
    assert!(scan(&db, &root).is_err());
    assert_eq!(missing(&db), Vec::<String>::new());
    // a storage that never held anything is fine
    let fresh = tempfile::tempdir().unwrap();
    let db2 = open(fresh.path());
    assert_eq!(scan(&db2, &root).unwrap(), 0);
}

#[cfg(target_os = "linux")] // PATH_MAX is far smaller elsewhere
/// Very deep trees must not exhaust the stack (a crash takes the server down).
#[test]
fn deep_trees_are_walked() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().join("lib");
    let mut p = root.clone();
    let budget = 3900 - root.as_os_str().len();
    for _ in 0..budget / 2 {
        p.push("d");
    }
    std::fs::create_dir_all(&p).unwrap();
    let db = open(d.path());
    let n = std::thread::Builder::new()
        .stack_size(512 * 1024)
        .spawn(move || scan(&db, &root).unwrap())
        .unwrap()
        .join()
        .unwrap();
    assert_eq!(n as usize, budget / 2);
}

/// One panicking request must not leave the database unwritable.
#[test]
fn a_panic_does_not_disable_writes() {
    let d = tempfile::tempdir().unwrap();
    let db = open(d.path());
    let db2 = db.clone();
    let r = std::thread::spawn(move || {
        db2.write_tx_sync::<()>(|c| {
            c.execute("INSERT INTO field_types(name) VALUES ('half-done')", [])?;
            panic!("bug");
        })
    })
    .join();
    assert!(r.is_err());
    db.write_sync(|c| Ok(c.execute("INSERT INTO field_types(name) VALUES ('ok')", [])?))
        .unwrap();
    let names: String = db
        .read_sync(|c| {
            Ok(
                c.query_row("SELECT group_concat(name) FROM field_types", [], |r| {
                    r.get(0)
                })?,
            )
        })
        .unwrap();
    assert_eq!(names, "ok", "the interrupted change was rolled back");
}

/// A leftover backup from an earlier attempt must not block the next start,
/// and an older program must not touch a newer database.
#[test]
fn upgrades_can_be_retried_and_downgrades_are_refused() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("t.db");
    drop(Db::open(&path).unwrap());
    let set_version = |v: i64| {
        let c = rusqlite::Connection::open(&path).unwrap();
        c.execute_batch(&format!("PRAGMA user_version={v}"))
            .unwrap();
    };
    // Pretend the last migration is still pending and a first attempt died
    // right after writing its backup.
    let c = rusqlite::Connection::open(&path).unwrap();
    let latest: i64 = c
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    c.execute_batch("DROP TABLE user_sessions").unwrap();
    drop(c);
    set_version(latest - 1);
    std::fs::write(
        d.path().join(format!("t.db.bak-v{}", latest - 1)),
        b"partial",
    )
    .unwrap();
    drop(Db::open(&path).expect("a stale backup is replaced"));
    let bak =
        rusqlite::Connection::open(d.path().join(format!("t.db.bak-v{}", latest - 1))).unwrap();
    assert!(bak
        .query_row("SELECT count(*) FROM users", [], |r| r.get::<_, i64>(0))
        .is_ok());

    set_version(latest + 1);
    let err = Db::open(&path)
        .err()
        .expect("newer schema refused")
        .to_string();
    assert!(err.contains("newer"), "{err}");
}

/// A scan that dies must not block the storage for good.
#[tokio::test]
async fn a_failed_scan_releases_the_storage() {
    let d = tempfile::tempdir().unwrap();
    let db = open(d.path());
    let jobs = Jobs::default();
    for _ in 0..2 {
        jobs.start(
            db.clone(),
            1,
            d.path().join("does-not-exist"),
            String::new(),
            ScanSettings::default(),
        )
        .unwrap();
        while jobs.is_running(1) {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(jobs.status(1).state, "error");
    }
}

/// Storage calls that never return (a dead network mount) must not take the
/// database connections — and so sign-in and everything else — with them.
#[tokio::test(flavor = "multi_thread")]
async fn hung_storage_does_not_block_the_rest() {
    let env = setup();
    let mut a = admin(&env).await;
    let sid = storage(&mut a, &env.root).await;
    for _ in 0..16 {
        let st = env.state.clone();
        tokio::spawn(async move {
            let _ = st
                .files(sid, |_| {
                    std::thread::sleep(std::time::Duration::from_secs(4));
                    Ok(())
                })
                .await;
        });
    }
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let me = tokio::time::timeout(std::time::Duration::from_secs(2), a.get("/api/auth/me"))
        .await
        .expect("the API still answers");
    assert_eq!(me.status, StatusCode::OK);
}

/// Opening a named pipe would wait forever for a writer.
#[cfg(unix)]
#[tokio::test]
async fn special_files_are_not_opened() {
    let env = setup();
    let mut a = admin(&env).await;
    let sid = storage(&mut a, &env.root).await;
    let made = std::process::Command::new("mkfifo")
        .arg(format!("{}/pipe.txt", env.root))
        .status();
    if !made.is_ok_and(|s| s.success()) {
        eprintln!("SKIP: no mkfifo");
        return;
    }
    for what in ["text", "raw"] {
        let url = format!("/api/storages/{sid}/{what}?path=pipe.txt");
        let r = tokio::time::timeout(std::time::Duration::from_secs(5), a.get(&url))
            .await
            .expect("answers at once");
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{what}");
    }
}

/// Without rights on a folder, existing and invented names look the same.
#[tokio::test]
async fn names_in_a_denied_folder_cannot_be_probed() {
    let env = setup();
    let mut a = admin(&env).await;
    let sid = storage(&mut a, &env.root).await;
    let bob = a
        .post(
            "/api/users",
            json!({"username": "bob", "email": "", "password": "password-1"}),
        )
        .await
        .json()["id"]
        .as_i64()
        .unwrap();
    let rule = |extra: serde_json::Value| {
        let mut v = json!({"principal_type": "user", "principal_id": bob, "grant": {"read": true}});
        v.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        v
    };
    for r in [
        rule(json!({"resource_type": "storage", "resource_id": sid})),
        rule(json!({"resource_type": "file", "storage_id": sid, "path": "GameA", "is_deny": true})),
    ] {
        assert_eq!(
            a.post("/api/permissions", r).await.status,
            StatusCode::CREATED
        );
    }
    let mut b = Client::new(&env);
    b.login("bob", "password-1").await;
    for path in [
        "GameA/readme.txt",
        "GameA/nothing.txt",
        "GameA",
        "x/../GameA/art",
    ] {
        for what in ["preview", "raw", "text", "tags", "thumbnail"] {
            let url = format!("/api/storages/{sid}/{what}?path={path}");
            assert_eq!(b.get(&url).await.status, StatusCode::FORBIDDEN, "{url}");
        }
    }
    let r = b
        .get(&format!("/api/storages/{sid}/preview?path=nothing.txt"))
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "outside, 404 is honest");
}
