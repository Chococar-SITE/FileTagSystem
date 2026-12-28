//! Failures around the server — unreadable folders, unmounted disks, panics,
//! interrupted upgrades — must not damage what it remembers.

mod common;

use axum::http::StatusCode;
use common::*;
use filetag_server::config::SCAN_MAX_ITEMS;
use filetag_server::db::Db;
use filetag_server::ingest::{run_scan, Jobs};
use filetag_shared::ScanSettings;
use serde_json::json;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI64};

fn open(dir: &Path) -> Db {
    let db = filetag_server::db::open_for_test(dir);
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
        false,
        SCAN_MAX_ITEMS,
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

/// What the server may not read is no empty folder, nor a damaged picture.
#[cfg(unix)]
#[tokio::test]
async fn what_may_not_be_read_says_so() {
    use std::os::unix::fs::PermissionsExt;
    let env = setup();
    let root = Path::new(&env.root);
    let mode = |of: &str, m| {
        std::fs::set_permissions(root.join(of), std::fs::Permissions::from_mode(m)).unwrap()
    };
    std::fs::create_dir(root.join("shut")).unwrap();
    std::fs::write(root.join("shut/a.txt"), b"x").unwrap();
    std::fs::write(root.join("secret.jpg"), b"x").unwrap();
    let mut a = admin(&env).await;
    let sid = storage(&mut a, &env.root).await;
    mode("shut", 0o644);
    mode("secret.jpg", 0o000);
    let ignored = std::fs::read(root.join("secret.jpg")).is_ok();
    let list = a
        .get(&format!("/api/files?storage_id={sid}&path=shut"))
        .await;
    let preview = format!("/api/storages/{sid}/preview?path=secret.jpg");
    let preview = a.get(&preview).await;
    mode("shut", 0o755);
    if ignored {
        eprintln!("SKIP: running with privileges that ignore permissions");
        return;
    }
    let why = json!("the server has no permission to read this");
    for r in [list, preview] {
        assert_eq!(
            (r.status, &r.json()["error"]),
            (StatusCode::FORBIDDEN, &why)
        );
    }
}

/// Paths may be long: a full batch of them still fits. More is refused in words.
#[tokio::test]
async fn a_full_batch_of_long_paths() {
    let env = setup();
    let mut a = admin(&env).await;
    let sid = storage(&mut a, &env.root).await;
    let batch = |n: usize, long: usize| {
        let path = "長".repeat(long);
        let targets = vec![json!({"storage_id": sid, "path": path}); n];
        json!({"targets": targets, "apply": [{"field_type_id": 1, "field_value_id": 1}]})
    };
    let r = a.post("/api/tags/batch", batch(2000, 300)).await;
    assert_ne!(r.json()["error"], "too much at once");
    let r = a.post("/api/tags/batch", batch(2000, 1300)).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert_eq!(r.json()["error"], "too much at once");
    let nonsense = json!({"targets": vec![json!({"a": 0}); 1000], "apply": []});
    let r = a.post("/api/tags/batch", nonsense).await;
    assert_eq!(r.json()["error"], "invalid request body");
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
    // PostgreSQL remembers paths of up to 2600 bytes; `d/` is two of them.
    let depth = if db.is_postgres() { 1300 } else { budget / 2 };
    let n = std::thread::Builder::new()
        .stack_size(512 * 1024)
        .spawn(move || scan(&db, &root).unwrap())
        .unwrap()
        .join()
        .unwrap();
    assert_eq!(n as usize, depth);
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
        .read_sync(|c| Ok(c.query_row("SELECT min(name) FROM field_types", [], |r| r.get(0))?))
        .unwrap();
    assert_eq!(names, "ok", "the interrupted change was rolled back");
}

/// The first schema with data in it upgrades to the current one — even when an
/// earlier attempt left its backup behind — and a database from a newer
/// program is refused.
#[test]
fn upgrades_can_be_retried_and_downgrades_are_refused() {
    let d = tempfile::tempdir().unwrap();
    // The backup's name begins with the whole name of the database: that is
    // how it is known to be private (`PrivatePaths`).
    let path = d.path().join("site.sqlite");
    let raw = |p: &Path| rusqlite::Connection::open(p).unwrap();
    raw(&path)
        .execute_batch(&format!(
            "{}
             INSERT INTO users(id,username,email,password_hash) VALUES (1,'ann','a@x','h');
             INSERT INTO storage_providers(id,name,type,root_path) VALUES (1,'s','local','/r');
             INSERT INTO files(id,storage_id,path,path_status) VALUES (1,1,'a.txt','missing');
             INSERT INTO field_types(id,name,allow_multi) VALUES (1,'f',0);
             INSERT INTO field_values(id,field_type_id,value,path) VALUES (1,1,'凱爾希','/1/');
             INSERT INTO file_fields(file_id,field_type_id,field_value_id) VALUES (1,1,1);
             PRAGMA user_version=1;",
            include_str!("../src/db/migrations/0001_init.sql")
        ))
        .unwrap();
    let backup = d.path().join("site.sqlite.bak-v1");
    std::fs::write(&backup, b"partial").unwrap();

    let db = Db::open(&path).expect("a stale backup is replaced");
    let (users, tagged, found): (i64, i64, i64) = db
        .read_sync(|c| {
            Ok(c.query_row(
                "SELECT (SELECT count(*) FROM users WHERE session_epoch=0),
                        (SELECT count(*) FROM file_fields),
                        (SELECT count(*) FROM field_value_fts WHERE text MATCH '凱爾希')",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?)
        })
        .unwrap();
    assert_eq!((users, tagged, found), (1, 1, 1));
    drop(db);
    let version = |p: &Path| -> i64 {
        raw(p)
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap()
    };
    assert_eq!(version(&backup), 1, "the backup is the old database");

    let newer = version(&path) + 1;
    raw(&path)
        .execute_batch(&format!("PRAGMA user_version={newer}"))
        .unwrap();
    let err = Db::open(&path).err().expect("refused").to_string();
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

/// Until PostgreSQL has looked at a table that has grown, a search may take
/// seconds instead of milliseconds.
#[tokio::test]
async fn postgres_looks_at_a_big_scan_at_once() {
    let d = tempfile::tempdir().unwrap();
    let db = open(d.path());
    if !db.is_postgres() {
        return;
    }
    let root = d.path().join("lib");
    std::fs::create_dir(&root).unwrap();
    for i in 0..10_000 {
        std::fs::File::create(root.join(i.to_string())).unwrap();
    }
    let jobs = Jobs::default();
    let settings = ScanSettings::default();
    jobs.start(db.clone(), 1, root, String::new(), settings)
        .unwrap();
    while jobs.is_running(1) {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    let rows: i64 = db
        .read_sync(|c| {
            let sql = "SELECT CAST(reltuples AS BIGINT) FROM pg_class WHERE relname='files'";
            Ok(c.query_row(sql, [], |r| r.get(0))?)
        })
        .unwrap();
    assert_eq!(rows, 10_000);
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

/// However often a dead disk is asked for something, all others go on. It is
/// refused at once itself, until it answers again.
#[tokio::test(flavor = "multi_thread")]
async fn a_disk_that_hangs_is_left_alone() {
    let (env, mut a, sid, other) = two_disks().await;
    let bob = json!({"username": "bob", "email": "", "password": "password-1"});
    assert_eq!(a.post("/api/users", bob).await.status, StatusCode::CREATED);
    let mut b = Client::new(&env);
    b.login("bob", "password-1").await;

    let (hanging, dead) = std::sync::mpsc::channel::<()>();
    let dead = std::sync::Arc::new(std::sync::Mutex::new(dead));
    let mut viewers = tokio::task::JoinSet::new();
    for i in 0..80 {
        let (st, dead) = (env.state.clone(), dead.clone());
        let work = async move {
            let look = st.files(sid, move |_| Ok(dead.lock().unwrap().recv().is_ok()));
            if i < 40 {
                // They have closed the page.
                let left = tokio::time::timeout(std::time::Duration::from_millis(50), look);
                assert!(left.await.is_err());
                None
            } else {
                Some(look.await.map_err(|e| e.0.to_string()))
            }
        };
        viewers.spawn(work);
    }
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let (dead_list, other_list) = (
        format!("/api/files?storage_id={sid}"),
        format!("/api/files?storage_id={other}"),
    );
    assert_eq!(at_once(&mut a, &other_list).await.status, StatusCode::OK);

    // Nobody is kept waiting for ever, also those who never got a place.
    for viewer in viewers.join_all().await.into_iter().flatten() {
        assert_eq!(viewer, Err(filetag_shared::NOT_ANSWERING.to_string()));
    }
    let thumb = format!("/api/storages/{sid}/thumbnail?path=GameA/art/pic.png");
    for url in [&dead_list, &thumb] {
        let r = at_once(&mut a, url).await;
        assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{url}");
        assert_eq!(r.json()["error"], filetag_shared::NOT_ANSWERING);
        // Whether it hangs is not everyone's business.
        let r = at_once(&mut b, url).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{url}");
    }
    assert_eq!(at_once(&mut a, &other_list).await.status, StatusCode::OK);

    drop(hanging);
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    for url in [&dead_list, &thumb] {
        assert_eq!(a.get(url).await.status, StatusCode::OK, "{url}");
    }
}

/// Moved to another place, a storage does not wait for the one it left.
#[tokio::test(flavor = "multi_thread")]
async fn a_storage_can_leave_a_disk_that_hangs() {
    let (env, mut a, sid, _) = two_disks().await;
    let (st, (release, dead)) = (env.state.clone(), std::sync::mpsc::channel::<()>());
    let hung = st.files(sid, move |_| Ok(dead.recv().is_ok()));
    assert!(hung.await.is_err());
    let list = format!("/api/files?storage_id={sid}");
    let hangs = at_once(&mut a, &list).await;
    assert_eq!(hangs.status, StatusCode::SERVICE_UNAVAILABLE);
    let root = json!({"root_path": env._dir.path().join("other")});
    let url = format!("/api/storages/{sid}/root");
    assert_eq!(a.put(&url, root).await.status, StatusCode::NO_CONTENT);
    assert_eq!(at_once(&mut a, &list).await.status, StatusCode::OK);
    drop(release);
}

/// Work on many items takes its time; the disk answers all the while.
#[tokio::test(flavor = "multi_thread")]
async fn a_slow_disk_does_not_hang() {
    let (env, mut a, sid, _) = two_disks().await;
    let st = env.state.clone();
    let long = tokio::spawn(async move {
        let looks = st.files(sid, |prov| {
            for _ in 0..12 {
                std::thread::sleep(std::time::Duration::from_millis(250));
                prov.stat("GameA/readme.txt")?;
            }
            Ok(())
        });
        looks.await.is_ok()
    });
    tokio::time::sleep(std::time::Duration::from_millis(2500)).await;
    let list = format!("/api/files?storage_id={sid}");
    assert_eq!(at_once(&mut a, &list).await.status, StatusCode::OK);
    assert!(long.await.unwrap());
}

/// A picture that cannot be read holds up no thumbnails but those of its disk.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn pictures_on_a_disk_that_hangs_hold_up_no_others() {
    let (env, mut a, sid, other) = two_disks().await;
    let pic = Path::new(&env.root).join("GameA/art/pic.png");
    let lease = hold_up(&pic);
    let url = format!("/api/storages/{sid}/thumbnail?path=GameA/art/pic.png");
    let mut viewers = tokio::task::JoinSet::new();
    for _ in 0..6 {
        let (app, cookies) = (a.app.clone(), a.cookies.clone());
        let (mut c, url) = (Client { app, cookies }, url.clone());
        viewers.spawn(async move { c.get(&url).await.status });
    }
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let healthy = format!("/api/storages/{other}/thumbnail?path=pic.png");
    assert_eq!(at_once(&mut a, &healthy).await.status, StatusCode::OK);
    for status in viewers.join_all().await {
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    }
    drop(lease);
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(a.get(&url).await.status, StatusCode::OK);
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
    let url = format!("/api/files?storage_id={sid}&path=pipe.txt");
    let r = tokio::time::timeout(std::time::Duration::from_secs(5), a.get(&url))
        .await
        .expect("answers at once");
    assert_eq!(r.status, StatusCode::NOT_FOUND);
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

/// A value may have more descendants than SQLite allows bound parameters.
#[test]
fn large_vocabularies_can_be_searched() {
    use filetag_server::{search, tags};
    use filetag_shared::{SearchFilter, SearchQuery};
    let d = tempfile::tempdir().unwrap();
    let db = open(d.path());
    let n = 33_000i64;
    db.write_tx_sync(|c| {
        c.execute_batch(
            "INSERT INTO field_types(id,name,allow_multi) VALUES (1,'t',TRUE);
             INSERT INTO field_values(id,field_type_id,value,path) VALUES (1,1,'root','/1/');
             INSERT INTO files(id,storage_id,path) VALUES (1,1,'a.txt');",
        )?;
        let mut v = c.prepare(
            "INSERT INTO field_values(id,field_type_id,parent_id,value,path) VALUES (?1,1,1,'v',?2)",
        )?;
        let mut a = c.prepare("INSERT INTO file_fields(file_id,field_type_id,field_value_id) VALUES (1,1,?)")?;
        for i in 2..n {
            v.execute(filetag_server::db::params![i, format!("/1/{i}/")])?;
            if i % 2 == 0 {
                a.execute([i])?;
            }
        }
        Ok(())
    })
    .unwrap();
    db.read_sync(|c| {
        let f = [SearchFilter {
            field_type_id: 1,
            field_value_id: 1,
            strict: false,
        }];
        for inherit in [false, true] {
            let q = SearchQuery {
                filters: f.to_vec(),
                inherit,
                ..Default::default()
            };
            let (found, _) = search::search(c, &q, &mut |_, _| true)?;
            assert_eq!(found.len(), 1);
        }
        let facets = search::facets(c, &SearchQuery::default(), 5, &mut |_, _| true)?;
        assert_eq!(facets.fields[0].values[0].count, 1);
        assert_eq!(tags::unused_values(c, 1)?.len() as i64, (n - 2) / 2);
        Ok(())
    })
    .unwrap();
}

/// Decoding a big picture takes hundreds of MiB, so only a few may be in the
/// works at once — also those whose viewers have scrolled on.
#[tokio::test]
async fn a_thumbnail_is_finished_for_a_viewer_who_has_left() {
    let one = || std::sync::Arc::new(tokio::sync::Semaphore::new(1));
    let env = setup_state(|_| {}, |s| s.thumb_slots = one());
    let slots = env.state.thumb_slots.clone();
    std::fs::write(Path::new(&env.root).join("big.png"), png(3000, 3000)).unwrap();
    let mut c = admin(&env).await;
    let url = format!(
        "/api/storages/{}/thumbnail?path=big.png",
        storage(&mut c, &env.root).await
    );
    // Leaves a little later each time, until it is while the work goes on.
    let ms = std::time::Duration::from_millis;
    let mut patience = ms(1);
    while slots.available_permits() == 1 {
        let left = tokio::time::timeout(patience, c.get(&url)).await;
        assert!(left.is_err(), "the work never outlives the request");
        patience = patience * 5 / 4 + ms(1);
    }
    while slots.available_permits() == 0 {
        tokio::time::sleep(ms(1)).await;
    }
    // and it was not made in vain
    let kept = std::fs::read_dir(env.state.cfg.data_dir.join("thumbnails")).unwrap();
    assert_eq!(kept.count(), 1);
}

/// Many ask for one picture at once: nobody gets half of the file that another
/// request is just writing.
#[tokio::test(flavor = "multi_thread")]
async fn thumbnails_are_never_half_written() {
    let env = setup();
    let mut c = admin(&env).await;
    let sid = storage(&mut c, &env.root).await;
    for round in 0..20 {
        let name = format!("{round}.png");
        std::fs::write(Path::new(&env.root).join(&name), png(40, 30)).unwrap();
        let mut tries = tokio::task::JoinSet::new();
        for _ in 0..12 {
            let mut c = Client {
                app: c.app.clone(),
                cookies: c.cookies.clone(),
            };
            let url = format!("/api/storages/{sid}/thumbnail?path={name}");
            tries.spawn(async move { c.get(&url).await });
        }
        for r in tries.join_all().await {
            assert_eq!(r.status, StatusCode::OK);
            let img = image::load_from_memory(&r.body).expect("a whole picture");
            assert_eq!((img.width(), img.height()), (40, 30));
        }
    }
}

/// A database in trouble is an error of ours: answering "not signed in" would
/// send everybody to the login page, which cannot work either.
#[tokio::test]
async fn a_broken_database_signs_nobody_out() {
    let env = setup();
    let mut c = admin(&env).await;
    let rename = |sql: &'static str| env.db.write_sync(|c| Ok(c.execute_batch(sql)?)).unwrap();
    rename("ALTER TABLE user_sessions RENAME TO out_of_order");
    let r = c.get("/api/auth/me").await;
    assert_eq!(r.status, StatusCode::INTERNAL_SERVER_ERROR);
    rename("ALTER TABLE out_of_order RENAME TO user_sessions");
    assert_eq!(c.get("/api/auth/me").await.status, StatusCode::OK);
}

/// PostgreSQL cannot store the character NUL, and SQLite's search ends at it:
/// it is refused at the door.
#[tokio::test]
async fn nul_characters_are_refused() {
    let env = setup();
    let mut c = admin(&env).await;
    for body in [
        json!({"name": "a\0b"}),
        json!({"name": "a", "description": "\0"}),
    ] {
        let r = c.post("/api/field-types", body).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST);
    }
    let r = c.login("a\0b", "x").await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let r = c.get("/api/field-values/search?q=abc%00def").await;
    assert_eq!((r.status, r.json()), (StatusCode::OK, json!([])));
}

/// Only what is gone from the disk is missing: not what the scan passes over
/// because a link leads there, but also what it never saw.
#[cfg(unix)]
#[test]
fn a_scan_looks_twice_before_calling_something_missing() {
    use std::os::unix::fs::symlink;
    let d = tempfile::tempdir().unwrap();
    let root = d.path().join("lib");
    for dir in ["Pub", "dup", "Moved/sub"] {
        std::fs::create_dir_all(root.join(dir)).unwrap();
    }
    for f in [
        "Pub/1.txt",
        "Pub/2.txt",
        "Pub/3",
        "dup/real.txt",
        "Moved/sub/x",
    ] {
        std::fs::write(root.join(f), b"x").unwrap();
    }
    symlink("Pub", root.join("link")).unwrap();
    let db = open(d.path());
    scan(&db, &root).unwrap();
    // Remembered because they were tagged, or a scan of the link's folder.
    db.write_sync(|c| {
        Ok(c.execute_batch(
            "INSERT INTO files(storage_id,path,is_dir) VALUES (1,'link/1.txt',FALSE),(1,'link/2.txt',FALSE),
               (1,'fresh.txt',FALSE),(1,'fresh/',TRUE),(1,'fresh/a',FALSE),(1,'',TRUE)",
        )?)
    })
    .unwrap();
    std::fs::write(root.join("fresh2.txt"), b"x").unwrap();
    std::fs::remove_file(root.join("Pub/1.txt")).unwrap();
    symlink("../dup/real.txt", root.join("Pub/1.txt")).unwrap();
    std::fs::remove_file(root.join("Pub/2.txt")).unwrap();
    symlink(d.path().join("elsewhere"), root.join("Pub/2.txt")).unwrap();
    std::fs::remove_file(root.join("Pub/3")).unwrap();
    std::fs::create_dir(root.join("Pub/3")).unwrap();
    std::fs::rename(root.join("Moved"), root.join("New")).unwrap();
    scan(&db, &root).unwrap();
    assert_eq!(
        missing(&db),
        [
            "Moved/",
            "Moved/sub/",
            "Moved/sub/x",
            "Pub/2.txt",
            "Pub/3",
            "fresh.txt",
            "fresh/",
            "fresh/a",
            "link/2.txt"
        ]
    );
}

/// The same goes for tagged items that no scan has seen yet.
#[test]
fn an_unmounted_disk_loses_no_tagged_items() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().join("lib");
    std::fs::create_dir(&root).unwrap();
    let db = open(d.path());
    let add = |path: &str| {
        db.write_sync(|c| {
            let sql = "INSERT INTO files(storage_id,path,is_dir) VALUES (1,?,TRUE)";
            Ok(c.execute(sql, [path])?)
        })
        .unwrap()
    };
    add(""); // the storage itself is there
    assert_eq!(scan(&db, &root).unwrap(), 0);
    add("tagged/");
    assert!(scan(&db, &root).is_err());
    assert_eq!(missing(&db), Vec::<String>::new());
}

/// Nor does one that is unmounted while it is being scanned. (Windows lists a
/// folder with all that a scan asks for, so none of this one would be missed.)
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_disk_that_goes_away_during_a_scan_loses_nothing() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().join("lib");
    std::fs::create_dir(&root).unwrap();
    // More than are saved at a time.
    for i in 0..1500 {
        std::fs::write(root.join(i.to_string()), b"").unwrap();
    }
    let db = open(d.path());
    assert_eq!(scan(&db, &root).unwrap(), 1500);
    let jobs = Jobs::default();
    db.write_sync(|_| {
        // Halfway, it waits for its turn to write.
        let settings = ScanSettings::default();
        jobs.start(db.clone(), 1, root.clone(), String::new(), settings)?;
        while jobs.status(1).processed < 999 {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        std::fs::remove_dir_all(&root)?;
        std::fs::create_dir(&root)?;
        Ok(())
    })
    .unwrap();
    while jobs.is_running(1) {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    let st = jobs.status(1);
    let why = "the storage folder is empty; nothing was marked missing";
    assert_eq!(
        (st.state.as_str(), st.error.as_deref()),
        ("error", Some(why))
    );
    assert_eq!(missing(&db), Vec::<String>::new());

    // With nothing left to lose, an empty folder is just that.
    db.write_sync(|c| Ok(c.execute("UPDATE files SET path_status='missing'", [])?))
        .unwrap();
    assert_eq!(scan(&db, &root).unwrap(), 0);
}

/// What is scanned, tagged or lies above it exists, whatever was the case before.
#[tokio::test]
async fn returned_items_are_no_longer_missing() {
    let env = setup();
    let mut a = admin(&env).await;
    let sid = storage(&mut a, &env.root).await;
    let ft = a.post("/api/field-types", json!({"name": "k"})).await;
    let ft = ft.json()["id"].clone();
    let value = json!({"field_type_id": ft, "value": "v"});
    let v = a.post("/api/field-values", value).await.json()["id"].clone();
    env.db
        .write_sync(|c| {
            for (path, dir) in [
                ("", true),
                ("GameA/", true),
                ("GameA/art", false),
                ("GameA/art/", true),
                ("GameA/art/pic.png", false),
                ("GameA/readme.txt", false),
                ("GameA/bundle.zip", false),
                ("GameB/", true),
            ] {
                c.execute(
                    "INSERT INTO files(storage_id,path,is_dir,path_status) VALUES (?,?,?,'missing')",
                    filetag_server::db::params![sid, path, dir],
                )?;
            }
            Ok(())
        })
        .unwrap();
    // Twice in one request, which PostgreSQL is particular about.
    let target = json!({"storage_id": sid, "path": "GameA/readme.txt"});
    let body = json!({"targets": [target, target],
        "apply": [{"field_type_id": ft, "field_value_id": v}]});
    let r = a.post("/api/tags/batch", body).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    let all = [
        "",
        "GameA/",
        "GameA/art",
        "GameA/art/",
        "GameA/art/pic.png",
        "GameA/bundle.zip",
        "GameB/",
    ];
    assert_eq!(missing(&env.db), all);
    let r = a
        .post(
            &format!("/api/storages/{sid}/scan"),
            json!({"path": "GameA/art"}),
        )
        .await;
    assert_eq!(r.status, StatusCode::ACCEPTED);
    while env.state.jobs.is_running(sid) {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let left = ["GameA/art", "GameA/bundle.zip", "GameB/"];
    assert_eq!(missing(&env.db), left);
}

/// The walk passes over links, what lies below them, and excluded names. If
/// such an item was missing, a scan notices all the same that it is there.
#[cfg(unix)]
#[test]
fn what_a_scan_passes_over_is_found_again() {
    use std::os::unix::fs::symlink;
    let d = tempfile::tempdir().unwrap();
    let root = d.path().join("lib");
    for dir in ["Real", "New/node_modules"] {
        std::fs::create_dir_all(root.join(dir)).unwrap();
    }
    for f in ["Real/b.txt", "New/node_modules/n.txt"] {
        std::fs::write(root.join(f), b"x").unwrap();
    }
    symlink("../Real/b.txt", root.join("New/ln.txt")).unwrap();
    symlink("../Real", root.join("New/lnd")).unwrap();
    let db = open(d.path());
    // As after their folder was relinked to where it is now.
    db.write_sync(|c| {
        for path in [
            "New/ln.txt",
            "New/lnd",
            "New/lnd/b.txt",
            "New/lnd/gone.txt",
            "New/node_modules/gone.txt",
            "New/node_modules/n.txt",
        ] {
            c.execute(
                "INSERT INTO files(storage_id,path,is_dir,path_status) VALUES (1,?,FALSE,'missing')",
                [path],
            )?;
        }
        Ok(())
    })
    .unwrap();
    scan(&db, &root).unwrap();
    let left = ["New/lnd", "New/lnd/gone.txt", "New/node_modules/gone.txt"];
    assert_eq!(
        missing(&db),
        left,
        "a folder, not a file; and two not there"
    );

    // Where the links lead is away for a while.
    std::fs::rename(root.join("Real"), d.path().join("away")).unwrap();
    scan(&db, &root).unwrap();
    for path in ["New/ln.txt", "New/lnd/b.txt", "Real/", "Real/b.txt"] {
        assert!(missing(&db).iter().any(|m| m == path), "{path}");
    }
    std::fs::rename(d.path().join("away"), root.join("Real")).unwrap();
    scan(&db, &root).unwrap();
    assert_eq!(missing(&db), left);
}

/// The walk of a folder behind a link would begin where that leads, and remember
/// what is there as if nothing could be denied.
#[cfg(unix)]
#[test]
fn a_folder_behind_a_link_is_not_scanned() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().join("lib");
    std::fs::create_dir_all(root.join("Real/sub")).unwrap();
    std::fs::write(root.join("Real/sub/a.txt"), b"x").unwrap();
    std::os::unix::fs::symlink("Real", root.join("link")).unwrap();
    let db = open(d.path());
    let below = |prefix: &str| {
        run_scan(
            &db,
            1,
            root.clone(),
            prefix,
            &ScanSettings::default(),
            &AtomicBool::new(false),
            &AtomicI64::new(0),
            false,
            SCAN_MAX_ITEMS,
        )
    };
    for prefix in ["link/", "link/sub/"] {
        let e = below(prefix).unwrap_err().to_string();
        assert!(e.contains("scan the real folder"), "{prefix}: {e}");
    }
    let count = || -> i64 {
        let sql = "SELECT count(*) FROM files";
        db.read_sync(|c| Ok(c.query_row(sql, [], |r| r.get(0))?))
            .unwrap()
    };
    assert_eq!(count(), 0);
    // The storage itself may well be a link.
    std::os::unix::fs::symlink("lib", d.path().join("alias")).unwrap();
    assert_eq!(scan(&db, &d.path().join("alias")).unwrap(), 3);
    assert_eq!(below("Real/").unwrap().items, 2);
}

/// Somebody who can write to the disk swaps a folder for a link time and again
/// while it is scanned: what the link leads to is never remembered under the
/// folder's name, where rules for the real place would not apply.
#[cfg(target_os = "linux")]
#[test]
fn a_folder_swapped_for_a_link_during_a_scan_is_not_followed() {
    use std::os::unix::fs::symlink;
    use std::sync::atomic::Ordering;
    let d = tempfile::tempdir().unwrap();
    let root = d.path().join("lib");
    for dir in ["lib/Inbox/d/sub", "lib/Private/sub", "outside/sub"] {
        std::fs::create_dir_all(d.path().join(dir)).unwrap();
    }
    for file in [
        "lib/Inbox/d/own.txt",
        "lib/Inbox/d/sub/own.txt",
        "lib/Private/secret.txt",
        "lib/Private/sub/secret.txt",
        "outside/secret.txt",
        "outside/sub/secret.txt",
    ] {
        std::fs::write(d.path().join(file), b"x").unwrap();
    }
    // The folder is the last of a batch: the others are saved between finding
    // it and reading it, which takes a while.
    for i in 0..998 {
        std::fs::write(root.join(format!("Inbox/a{i:03}")), b"").unwrap();
    }
    let at = |rel: &str| d.path().join(rel);
    symlink("../Private", at("in")).unwrap();
    symlink(at("outside"), at("out")).unwrap();
    let db = open(d.path());
    let stop = AtomicBool::new(false);
    std::thread::scope(|s| {
        s.spawn(|| {
            let mut link = "in";
            while !stop.load(Ordering::Relaxed) {
                std::fs::rename(at("lib/Inbox/d"), at("aside")).unwrap();
                std::fs::rename(at(link), at("lib/Inbox/d")).unwrap();
                std::thread::yield_now();
                std::fs::rename(at("lib/Inbox/d"), at(link)).unwrap();
                std::fs::rename(at("aside"), at("lib/Inbox/d")).unwrap();
                std::thread::yield_now();
                link = if link == "in" { "out" } else { "in" };
            }
        });
        let (settings, off) = (ScanSettings::default(), AtomicBool::new(false));
        for _ in 0..120 {
            // It may well fail: the folder is not there half of the time.
            let _ = scan(&db, &root);
            let count = AtomicI64::new(0);
            let _ = run_scan(
                &db,
                1,
                root.clone(),
                "Inbox/d/",
                &settings,
                &off,
                &count,
                false,
                SCAN_MAX_ITEMS,
            );
        }
        stop.store(true, Ordering::Relaxed);
    });
    let led_away: Vec<String> = db
        .read_sync(|c| {
            let sql = "SELECT path FROM files WHERE path LIKE 'Inbox/%secret%'";
            let mut st = c.prepare(sql)?;
            let rows = st.query_map([], |r| r.get(0))?;
            Ok(rows.collect::<Result<_, _>>()?)
        })
        .unwrap();
    assert_eq!(led_away, [""; 0]);
}

/// Whoever may tag one folder can ask for any path below it. Finding out what
/// is there must not take a look at each of thousands of folders that are not.
#[cfg(unix)]
#[test]
fn a_deep_path_that_leads_nowhere_costs_little() {
    use filetag_server::error::{Error, Result};
    use filetag_server::storage::{stat_permitted, Content, FileInfo, LocalProvider, Provider};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Counting(LocalProvider, AtomicUsize);
    impl Provider for Counting {
        fn kind(&self) -> &'static str {
            self.0.kind()
        }
        fn list_dir(&self, rel: &str) -> Result<Vec<FileInfo>> {
            self.0.list_dir(rel)
        }
        fn stat(&self, rel: &str) -> Result<FileInfo> {
            self.1.fetch_add(1, Ordering::Relaxed);
            self.0.stat(rel)
        }
        fn open(&self, rel: &str) -> Result<(Content, FileInfo)> {
            self.0.open(rel)
        }
        fn link(&self, rel: &str) -> Result<Option<String>> {
            self.0.link(rel)
        }
    }

    let d = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(d.path().join("Real/a")).unwrap();
    std::os::unix::fs::symlink("Real", d.path().join("link")).unwrap();
    let prov = Counting(LocalProvider::new(d.path()).unwrap(), AtomicUsize::new(0));
    let deep = "/x".repeat(5000);
    for (above, real) in [("", None), ("Real/a", None), ("link/a", Some("Real/a"))] {
        let path = format!("{above}{deep}");
        let path = path.trim_start_matches('/');
        prov.1.store(0, Ordering::Relaxed);
        let found = stat_permitted(&prov, path, |fi| {
            assert_eq!((fi.path.as_str(), real.is_some()), (path, true));
            assert_eq!(fi.real, real.map(|r| format!("{r}{deep}")));
            false
        });
        match real {
            // Not even that there is nothing, where a rule may forbid it.
            Some(_) => assert!(matches!(found, Err(Error::Forbidden(_)))),
            None => assert!(matches!(found, Err(Error::NotFound))),
        }
        let looks = prov.1.load(Ordering::Relaxed);
        assert!(looks < 20, "{above}: {looks}");
    }
}

/// Paths no disk can hold, and links that lead to themselves: not there.
#[tokio::test]
async fn overlong_paths_and_circular_links_are_not_found() {
    let env = setup();
    let mut c = admin(&env).await;
    let sid = storage(&mut c, &env.root).await;
    let tags = format!("/api/storages/{sid}/tags");
    let tag = |path: &str| json!({"path": path, "field_type_id": 1, "field_value_id": 1});
    let r = c.post(&tags, tag(&"x/".repeat(100_000))).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("self", format!("{}/self", env.root)).unwrap();
        for path in ["self", "self/x"] {
            assert_eq!(c.post(&tags, tag(path)).await.status, 404, "{path}");
            for url in [
                format!("/api/files?storage_id={sid}&path={path}"),
                format!("{tags}?path={path}"),
                format!("/api/storages/{sid}/raw?path={path}"),
            ] {
                assert_eq!(c.get(&url).await.status, 404, "{url}");
            }
        }
    }
}

/// Where a missing item went, among present ones of the same name and size: not
/// to a copy that had been there all along, unless there is nothing else.
#[test]
fn a_moved_item_is_told_from_an_older_copy() {
    let written_by = [
        "UPDATE files SET path_status='ok'",
        // earlier versions: whole seconds, when the row was written
        "UPDATE files SET created_at=replace(substr(created_at, 1, 19), 'T', ' ')",
        "UPDATE files SET created_at=NULL",
        "UPDATE files SET created_at='?', last_scanned='2026-01-02 03:04'",
        "UPDATE files SET last_scanned=NULL",
    ];
    for old_rows in written_by {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("lib");
        let new = |dir: &str, files: &[&str]| {
            std::fs::create_dir_all(root.join(dir)).unwrap();
            for f in files {
                std::fs::write(root.join(dir).join(f), f).unwrap();
            }
        };
        for dir in ["show/spring", "backup/spring"] {
            new(dir, &["a", "bb", "ccc"]);
        }
        for dir in ["one/pics", "backup/one/pics", "was/here"] {
            new(dir, &["pic.png"]);
        }
        new("two", &[]);
        let db = open(d.path());
        scan(&db, &root).unwrap();
        let candidate = |path: &str| {
            let list =
                db.read_sync(|c| filetag_server::relink::missing_items(c, 1, &|_| true, false));
            let items = list.unwrap().items;
            let item = items.into_iter().find(|i| i.file.path == path);
            item.expect(path).candidate
        };
        // The copy was scanned while the original was still there.
        new("now", &["here.txt"]);
        new("was", &["here.txt"]);
        scan(&db, &root).unwrap();
        std::fs::remove_file(root.join("was/here.txt")).unwrap();

        db.write_sync(|c| Ok(c.execute(old_rows, [])?)).unwrap();
        let mv = |from: &str, to: &str| std::fs::rename(root.join(from), root.join(to)).unwrap();
        mv("show/spring", "show/spring special");
        mv("one/pics/pic.png", "two/pic.png");
        scan(&db, &root).unwrap();
        for _ in 0..2 {
            for (path, now) in [
                ("show/spring/", "show/spring special/"),
                ("show/spring/a", "show/spring special/a"),
                ("one/pics/pic.png", "two/pic.png"),
                ("was/here.txt", "now/here.txt"),
            ] {
                let found = candidate(path).expect(path);
                assert!(found == now || old_rows.contains('?'), "{path}: {old_rows}");
            }
            scan(&db, &root).unwrap(); // tells nothing new
        }
    }
}

/// What an archive says about itself is not to be relied on: memory reserved
/// for that much would run out, and with it goes the whole server.
#[cfg(unix)]
#[tokio::test]
async fn an_archive_cannot_claim_more_than_it_has() {
    use std::io::{Cursor, Write};
    use std::os::unix::fs::FileExt;
    use zip::write::SimpleFileOptions;
    let env = setup();
    let mut a = admin(&env).await;
    let sid = storage(&mut a, &env.root).await;
    let path = |name: &str| Path::new(&env.root).join(name);

    /// The zip64 end of an archive: the record at `at`, then where it is.
    fn end(at: u64, extra: u64, count: u64, size: u64, start: u64) -> (Vec<u8>, Vec<u8>) {
        let mut record = b"PK\x06\x06".to_vec();
        record.extend((44 + extra).to_le_bytes());
        record.extend([45, 0, 45, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        for n in [count, count, size, start] {
            record.extend(n.to_le_bytes());
        }
        let mut tail = b"PK\x06\x07\0\0\0\0".to_vec();
        tail.extend(at.to_le_bytes());
        tail.extend([1, 0, 0, 0]);
        tail.extend(b"PK\x05\x06\0\0\0\0");
        tail.extend([0xff; 12]);
        tail.extend([0, 0]);
        (record, tail)
    }
    // Files with a hole, so they take up next to nothing.
    let (many, long) = (10_000_000_000, 300_000_000_000);
    for (name, at, extra, count, start) in [
        ("entries.zip", 47 * many, 0, many, many),
        ("record.zip", 1000, long, 1, 0),
    ] {
        let (record, tail) = end(at, extra, count, count * 46, start);
        let f = std::fs::File::create(path(name)).unwrap();
        f.write_all_at(&record, at).unwrap();
        f.write_all_at(&tail, at + 56 + extra).unwrap();
        let url = format!("/api/storages/{sid}/archive?path={name}");
        let r = a.get(&url).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{name}");
        assert_eq!(r.json()["error"], "archive too large to list", "{name}");
    }

    // Honest ones, of all kinds.
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for name in ["a.txt", "b/c.txt"] {
        zip.start_file(name, SimpleFileOptions::default()).unwrap();
        zip.write_all(b"hello").unwrap();
    }
    let plain = zip.finish().unwrap().into_inner();
    let ends = plain.len() - 22;
    let u32_at = |i: usize| u32::from_le_bytes(plain[i..i + 4].try_into().unwrap()) as u64;
    let (size, start) = (u32_at(ends + 12), u32_at(ends + 16));
    let (record, tail) = end(ends as u64, 0, 2, size, start);
    let zip64 = [&plain[..ends], &record, &tail].concat();
    let mut commented = plain.clone();
    commented[ends + 20] = 5;
    commented.extend(b"PK\x06\x06!");
    let mut encrypted = plain.clone();
    encrypted[start as usize + 8] |= 1;
    let program = b"#!/bin/sh\nexit\n".repeat(1000);
    for (name, bytes) in [
        ("plain.zip", plain.clone()),
        ("zip64.zip", zip64.clone()),
        ("commented.zip", commented),
        ("encrypted.zip", encrypted),
        ("extracts-itself.zip", [&program, &plain[..]].concat()),
        ("zip64-extracts-itself.zip", [&program, &zip64[..]].concat()),
    ] {
        std::fs::write(path(name), bytes).unwrap();
        let url = format!("/api/storages/{sid}/archive?path={name}");
        let list = a.get(&url).await.json();
        assert_eq!(list["total"], 2, "{name}");
        assert_eq!(list["entries"][1]["name"], "b/c.txt", "{name}");
        assert_eq!(list["entries"][1]["size"], 5, "{name}");
    }
}

/// A ZIP file that is only its index: of `count` files, each with this name and
/// these extra fields.
fn index_only(count: usize, name: impl Fn(usize) -> Vec<u8>, extra: &[u8]) -> Vec<u8> {
    let mut out = b"nothing in here".to_vec();
    let start = out.len() as u32;
    for i in 0..count {
        let name = name(i);
        let mut header = [0; 46];
        header[..4].copy_from_slice(b"PK\x01\x02");
        header[28..30].copy_from_slice(&(name.len() as u16).to_le_bytes());
        header[30..32].copy_from_slice(&(extra.len() as u16).to_le_bytes());
        out.extend(header);
        out.extend(name);
        out.extend(extra);
    }
    let size = out.len() as u32 - start;
    out.extend(b"PK\x05\x06\0\0\0\0");
    out.extend([count as u16; 2].map(u16::to_le_bytes).concat());
    out.extend([size, start].map(u32::to_le_bytes).concat());
    out.extend([0, 0]);
    out
}

/// A list of what is in an archive takes only so much memory, whatever the
/// archive is made of. Large ones are still listed.
#[tokio::test]
async fn an_archive_cannot_fill_the_memory() {
    let env = setup();
    let mut a = admin(&env).await;
    let sid = storage(&mut a, &env.root).await;
    let mut list = async |bytes: Vec<u8>| {
        std::fs::write(Path::new(&env.root).join("a.zip"), bytes).unwrap();
        let url = format!("/api/storages/{sid}/archive?path=a.zip");
        a.get(&url).await
    };
    let numbered = |i: usize| format!("folder/{i}.txt").into_bytes();

    // Each empty extra field takes 4 bytes there, and many times that here.
    let r = list(index_only(40, numbered, &[0; 64_000])).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert_eq!(r.json()["error"], "archive too large to list");
    // As zip programs write them: times, owner, and one more.
    let usual = [
        &b"UT\x05\0\x03\0\0\0\0"[..],
        b"ux\x0b\0\x01\x04\0\0\0\0\x04\0\0\0\0",
        b"xx\0\0",
    ];
    let r = list(index_only(65_000, numbered, &usual.concat())).await;
    assert_eq!(r.json()["total"], 65_000);
    assert_eq!(r.json()["entries"].as_array().unwrap().len(), 10_000);
    assert_eq!(r.json()["entries"][9_999]["name"], "folder/9999.txt");

    // Long names are cut, but not inside a character.
    let r = list(index_only(1, |_| "字".repeat(1001).into_bytes(), &[])).await;
    assert_eq!(r.json()["entries"][0]["name"], "字".repeat(1000) + "…");
    let r = list(index_only(1, |_| "字".repeat(1000).into_bytes(), &[])).await;
    assert_eq!(r.json()["entries"][0]["name"], "字".repeat(1000));
    // And so is the list, by what it takes as JSON.
    for (long, listed) in [("x", 2097), ("\x01", 349)] {
        let name = |i: usize| format!("{i:03}{}", long.repeat(997)).into_bytes();
        let r = list(index_only(10_000, name, &[])).await;
        assert!(r.body.len() < 3 << 20, "{}", r.body.len());
        assert_eq!(r.json()["total"], 10_000);
        let entries = r.json()["entries"].as_array().unwrap().len();
        assert!(entries.abs_diff(listed) < 10, "{entries}");
    }
}

/// Only a few archives are looked into at a time, on each disk by itself.
#[tokio::test(flavor = "multi_thread")]
async fn archives_wait_for_each_other() {
    let (env, mut a, sid, other) = two_disks().await;
    let zip = Path::new(&env.root).join("GameA/bundle.zip");
    std::fs::copy(zip, env._dir.path().join("other/bundle.zip")).unwrap();
    let disk = env.state.disks.at(&env.root);
    let busy = (disk.listing().await.unwrap(), disk.listing().await.unwrap());
    let here = format!("/api/storages/{sid}/archive?path=GameA/bundle.zip");
    let there = format!("/api/storages/{other}/archive?path=bundle.zip");
    let moment = std::time::Duration::from_millis(500);
    let waits = tokio::time::timeout(moment, a.get(&here)).await;
    assert!(waits.is_err());
    assert_eq!(at_once(&mut a, &there).await.json()["total"], 2);
    drop(busy);
    assert_eq!(at_once(&mut a, &here).await.json()["total"], 2);
}

/// Somebody else deletes what a request is about while it waits its turn to
/// write: it is not there, which is no failure of the server.
#[tokio::test]
async fn deleted_while_somebody_refers_to_it() {
    let env = setup();
    let mut a = admin(&env).await;
    let ft = json!({"name": "角色", "allow_multi": true});
    let ft = a.post("/api/field-types", ft).await.json()["id"].clone();
    let value = json!({"field_type_id": ft, "value": "a"});
    let value = a.post("/api/field-values", value).await.json()["id"].clone();
    let sid = storage(&mut a, &env.root).await;
    let tag = json!({"field_type_id": ft, "field_value_id": value});
    let rule = json!({"principal_type": "user", "principal_id": 1, "resource_type": "file",
        "storage_id": sid, "path": "GameB", "grant": {"read": true}, "is_deny": false});
    let target = json!([{"storage_id": sid, "path": "GameB"}]);
    let batch = json!({"targets": target, "apply": [tag]});
    let by_path = format!("/api/storages/{sid}/tags");
    let path = json!({"path": "GameB", "field_type_id": ft, "field_value_id": value});
    for (url, body, delete) in [
        (&*by_path, path, "DELETE FROM storage_providers"),
        ("/api/tags/batch", batch, "DELETE FROM storage_providers"),
        ("/api/permissions", rule, "DELETE FROM storage_providers"),
        ("/api/groups", json!({"name": "g"}), "DELETE FROM users"),
    ] {
        let (db, (held, holding)) = (env.db.clone(), std::sync::mpsc::channel());
        let other = std::thread::spawn(move || {
            db.write_sync(|c| {
                held.send(()).unwrap();
                std::thread::sleep(std::time::Duration::from_millis(500));
                Ok(c.execute(delete, [])?)
            })
        });
        holding.recv().unwrap();
        let r = a.post(url, body).await;
        other.join().unwrap().unwrap();
        let answer = (r.status, r.json()["error"].clone());
        assert_eq!(answer, (StatusCode::NOT_FOUND, json!("not found")), "{url}");
        // For the next one.
        env.db
            .write_sync(|c| {
                let sql = "INSERT INTO storage_providers(id,name,type,root_path)
                           VALUES (?1,'main','local',?2) ON CONFLICT DO NOTHING";
                let root = env.root.clone();
                Ok(c.execute(sql, filetag_server::db::params![sid, root])?)
            })
            .unwrap();
    }
}

/// A search looks at every name, whoever asks. Those of one user do not take
/// all the connections that read: the others, and what else that user asks,
/// are answered meanwhile.
#[tokio::test]
async fn searches_leave_the_database_to_others() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    let env = setup();
    let mut a = admin(&env).await;
    let sid = storage(&mut a, &env.root).await;
    let bob = json!({"username": "bob", "password": "password-1"});
    assert_eq!(a.post("/api/users", bob).await.status, StatusCode::CREATED);
    let mut bob = Client::new(&env);
    bob.login("bob", "password-1").await;
    // Long names, with every word in each of them: all are compared, to the end.
    let rest = format!("{} abcdefghijklmnopqrstuvwxyz.txt", "-".repeat(200));
    env.db
        .write_tx_sync(|c| {
            c.execute_many(
                &format!("INSERT INTO files(storage_id,path,is_dir) VALUES ({sid},?,FALSE)"),
                (0..200_000).map(|i| [format!("GameA/{i} {rest}")]),
            )?;
            Ok(())
        })
        .unwrap();
    let words: Vec<String> = ('a'..='y')
        .map(|c| format!("{c}{}", (c as u8 + 1) as char))
        .collect();
    let url = format!("/api/search?name={}", filetag_shared::enc(&words.join(" ")));
    let done = Arc::new(AtomicUsize::new(0));
    let searches: Vec<_> = (0..5)
        .map(|_| {
            let (url, done) = (url.clone(), done.clone());
            let mut bob = Client {
                app: bob.app.clone(),
                cookies: bob.cookies.clone(),
            };
            tokio::spawn(async move {
                let r = bob.get(&url).await;
                done.fetch_add(1, Ordering::SeqCst);
                r.status
            })
        })
        .collect();
    // By now they are all waiting for the database, or for their turn.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    for who in [&mut a, &mut bob] {
        let r = who.get("/api/auth/me").await;
        assert_eq!(r.status, StatusCode::OK);
        assert_eq!(done.load(Ordering::SeqCst), 0, "before any search ended");
    }
    // The rest had to wait for a turn: too long, if this machine is slow.
    for search in searches {
        let status = search.await.unwrap();
        let waited = status == StatusCode::TOO_MANY_REQUESTS;
        assert!(status == StatusCode::OK || waited, "{status}");
    }
}
