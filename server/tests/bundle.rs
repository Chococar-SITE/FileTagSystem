//! Folders and selections downloaded as one ZIP (§9.10): what is in it, for
//! whom, and how long.

mod common;

use axum::http::{Method, StatusCode};
use common::*;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{Cursor, Read};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

const NOTE: &str = "沒有下載到的項目.txt";

struct World {
    env: Env,
    admin: Client,
    bob: Client,
    sid: i64,
}

/// Bob may read the storage, except `GameA/art/`.
async fn world() -> World {
    let env = setup();
    let mut a = admin(&env).await;
    let sid = storage(&mut a, &env.root).await;
    let bob = json!({"username": "bob", "password": "password-1"});
    let bob = a.post("/api/users", bob).await.json()["id"].clone();
    for (place, deny) in [
        (
            json!({"resource_type": "storage", "resource_id": sid}),
            false,
        ),
        (
            json!({"resource_type": "file", "storage_id": sid, "path": "GameA/art"}),
            true,
        ),
    ] {
        let mut rule = json!({"principal_type": "user", "principal_id": bob,
            "grant": {"read": true}, "is_deny": deny});
        let rule_ = rule.as_object_mut().unwrap();
        rule_.extend(place.as_object().unwrap().clone());
        let r = a.post("/api/permissions", rule).await;
        assert_eq!(r.status, StatusCode::CREATED);
    }
    let mut bob = Client::new(&env);
    bob.login("bob", "password-1").await;
    World {
        env,
        admin: a,
        bob,
        sid,
    }
}

async fn prepare(c: &mut Client, sid: i64, paths: &[&str]) -> Resp {
    let what = json!({"paths": paths, "utc_offset": 480});
    c.post(&format!("/api/storages/{sid}/zip"), what).await
}

fn url(r: &Resp) -> String {
    assert_eq!(r.status, StatusCode::OK, "{}", r.json());
    r.json()["url"].as_str().unwrap().to_string()
}

type Contents = BTreeMap<String, Vec<u8>>;

fn unpack(archive: Vec<u8>) -> Contents {
    let mut zip = zip::ZipArchive::new(Cursor::new(archive)).unwrap();
    let mut all = Contents::new();
    for i in 0..zip.len() {
        let mut e = zip.by_index(i).unwrap();
        let mut data = Vec::new();
        e.read_to_end(&mut data).unwrap();
        // Nothing may lead out of where one unpacks to, on any system.
        let name = String::from_utf8(e.name_raw().to_vec()).unwrap();
        assert!(!name.starts_with('/') && !name.contains(['\\', ':']));
        assert!(name.split('/').all(|part| !part.ends_with('.')), "{name}");
        assert!(all.insert(name.clone(), data).is_none(), "twice: {name}");
    }
    all
}

async fn download(c: &mut Client, sid: i64, paths: &[&str]) -> Contents {
    let url = url(&prepare(c, sid, paths).await);
    let r = c.get(&url).await;
    assert_eq!(r.status, StatusCode::OK);
    unpack(r.body)
}

fn names(contents: &Contents) -> Vec<&str> {
    contents.keys().map(String::as_str).collect()
}

#[tokio::test]
async fn a_folder_as_one_archive() {
    let mut w = world().await;
    std::fs::create_dir(Path::new(&w.env.root).join("GameA/空")).unwrap();
    let file = std::fs::File::options()
        .write(true)
        .open(Path::new(&w.env.root).join("GameA/readme.txt"))
        .unwrap();
    let time = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    file.set_modified(time).unwrap();

    let url = url(&prepare(&mut w.admin, w.sid, &["GameA/"]).await);
    let r = w.admin.get(&url).await;
    let header = |name: &str| r.headers[name].to_str().unwrap();
    assert_eq!(header("content-type"), "application/zip");
    let name = "attachment; filename=\"GameA.zip\"; filename*=UTF-8''GameA.zip";
    assert_eq!(header("content-disposition"), name);
    let mut zip = zip::ZipArchive::new(Cursor::new(&r.body)).unwrap();
    // 2023-11-14 22:13:20 UTC, in the user's time zone.
    let at = (zip.by_name("GameA/readme.txt").unwrap())
        .last_modified()
        .unwrap();
    assert_eq!(at.to_string(), "2023-11-15 06:13:20");

    let all = unpack(r.body);
    let there = [
        "GameA/",
        "GameA/art/",
        "GameA/art/pic.png",
        "GameA/bundle.zip",
        "GameA/readme.txt",
        "GameA/空/",
    ];
    assert_eq!(names(&all), there);
    assert_eq!(all["GameA/readme.txt"], b"hello world");
    assert_eq!(all["GameA/art/pic.png"], png(600, 300));

    // For one download only.
    assert_eq!(w.admin.get(&url).await.status, StatusCode::NOT_FOUND);

    // Several items, and everything.
    let some = download(&mut w.admin, w.sid, &["GameA/art", "GameA/readme.txt"]).await;
    assert_eq!(names(&some), ["art/", "art/pic.png", "readme.txt"]);
    let all = download(&mut w.admin, w.sid, &[""]).await;
    assert!(all.contains_key("main/GameA/readme.txt") && all.contains_key("main/GameB/"));
}

/// Asking only for the headers takes nothing: the address is still good for
/// the one download.
#[tokio::test]
async fn looking_first_uses_nothing_up() {
    let mut w = world().await;
    let url = url(&prepare(&mut w.admin, w.sid, &["GameA/"]).await);
    // Not for somebody else's.
    let r = w.bob.req(Method::HEAD, &url, None, &[]).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    for _ in 0..2 {
        let r = w.admin.req(Method::HEAD, &url, None, &[]).await;
        assert_eq!(r.status, StatusCode::OK);
        let header = |name: &str| r.headers[name].to_str().unwrap();
        assert_eq!(header("content-type"), "application/zip");
        assert!(header("content-disposition").contains("GameA.zip"));
        assert!(r.body.is_empty());
    }
    let r = w.admin.get(&url).await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(unpack(r.body).contains_key("GameA/readme.txt"));
    // Used up by now, whatever is asked for.
    let r = w.admin.req(Method::HEAD, &url, None, &[]).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn only_what_one_may_read() {
    let mut w = world().await;
    #[cfg(unix)]
    {
        let root = Path::new(&w.env.root);
        std::os::unix::fs::symlink("../GameA/art", root.join("GameB/link")).unwrap();
        std::os::unix::fs::symlink("../GameA/art/pic.png", root.join("GameB/pic.png")).unwrap();
        std::os::unix::fs::symlink("../../secret", root.join("GameB/outside")).unwrap();
        std::fs::write(root.join("../secret"), "s").unwrap();
    }
    // Nor does anything say that something is missing.
    let all = download(&mut w.bob, w.sid, &[""]).await;
    let there = [
        "main/",
        "main/GameA/",
        "main/GameA/bundle.zip",
        "main/GameA/readme.txt",
        "main/GameB/",
    ];
    assert_eq!(names(&all), there);

    for path in ["GameA/art", "GameA/art/pic.png", "GameA/art/none"] {
        for paths in [&[path][..], &["GameA/readme.txt", path]] {
            let r = prepare(&mut w.bob, w.sid, paths).await;
            let odd = paths.len() > 1 && path != "GameA/art";
            // Not even whether it is there.
            let status = if odd {
                StatusCode::BAD_REQUEST
            } else {
                StatusCode::FORBIDDEN
            };
            assert_eq!(r.status, status, "{paths:?}");
        }
    }
    let nobody = &mut Client::new(&w.env);
    let r = prepare(nobody, w.sid, &["GameA"]).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    // The address alone opens nothing.
    let url = url(&prepare(&mut w.admin, w.sid, &["GameA"]).await);
    assert_eq!(w.bob.get(&url).await.status, StatusCode::NOT_FOUND);
    assert_eq!(nobody.get(&url).await.status, StatusCode::UNAUTHORIZED);
    assert_eq!(w.admin.get(&url).await.status, StatusCode::OK);

    for (paths, why) in [
        (json!([]), "no targets"),
        (json!(["none"]), "path not found"),
        (
            json!(["GameA", "GameA/art"]),
            "the items must be in one folder",
        ),
        (json!(["", "GameA"]), "the items must be in one folder"),
        (json!(vec!["GameA"; 2001]), "at most 2000 targets per batch"),
    ] {
        let url = format!("/api/storages/{}/zip", w.sid);
        let r = w.admin.post(&url, json!({ "paths": paths })).await;
        let answer = (r.status, r.json()["error"].clone());
        assert_eq!(answer, (StatusCode::BAD_REQUEST, Value::from(why)));
    }
}

/// Bob's only right is on a folder deep inside: he sees the way there.
#[tokio::test]
async fn the_way_to_something_readable() {
    let mut w = world().await;
    let carol = json!({"username": "carol", "password": "password-1"});
    let carol = w.admin.post("/api/users", carol).await.json()["id"].clone();
    let rule = json!({"principal_type": "user", "principal_id": carol, "grant": {"read": true},
        "resource_type": "file", "storage_id": w.sid, "path": "GameA/art"});
    w.admin.post("/api/permissions", rule).await;
    let mut carol = Client::new(&w.env);
    carol.login("carol", "password-1").await;
    let all = download(&mut carol, w.sid, &["GameA"]).await;
    assert_eq!(names(&all), ["GameA/", "GameA/art/", "GameA/art/pic.png"]);
}

#[cfg(unix)]
#[tokio::test]
async fn odd_names_links_and_what_cannot_be_read() {
    use std::os::unix::fs::symlink;
    let mut w = world().await;
    let odd = Path::new(&w.env.root).join("odd");
    std::fs::create_dir(&odd).unwrap();
    for name in ["..\\..\\up", "C:x", "...", "a?", "a_", "尾 ", NOTE] {
        std::fs::write(odd.join(name), name).unwrap();
    }
    let pipe = odd.join("pipe");
    let made = std::process::Command::new("mkfifo").arg(&pipe).status();
    assert!(made.unwrap().success());
    symlink("..", odd.join("back")).unwrap();
    symlink("../GameA", odd.join("one")).unwrap();
    symlink("../GameA", odd.join("two")).unwrap();

    let all = download(&mut w.admin, w.sid, &["odd"]).await;
    let mut there = vec![
        "odd/",
        "odd/.._.._up",
        "odd/C_x",
        "odd/___",
        "odd/a_",
        "odd/2_a_",
        "odd/尾_",
        "odd/沒有下載到的項目.txt",
        "odd/back/",
        "odd/one/",
        "odd/one/art/",
        "odd/one/art/pic.png",
        "odd/one/bundle.zip",
        "odd/one/readme.txt",
        "odd/two/",
        NOTE,
    ];
    there.sort();
    assert_eq!(names(&all), there);
    assert_eq!(all["odd/a_"], b"a?");
    assert_eq!(all["odd/2_a_"], b"a_");
    let note = String::from_utf8(all[NOTE].clone()).unwrap();
    let missed: Vec<&str> = note.lines().skip(2).collect();
    let missed_ = [
        "odd/back/：指向其他資料夾的連結，沒有重複收錄",
        "odd/two/：指向其他資料夾的連結，沒有重複收錄",
        "odd/pipe：無法讀取",
    ];
    assert_eq!(missed, missed_, "{note}");

    // The note takes no name that is in use.
    let some = download(&mut w.admin, w.sid, &["odd/pipe", &format!("odd/{NOTE}")]).await;
    assert_eq!(names(&some), [&format!("_{NOTE}"), NOTE]);
}

/// More than fits between the server and a reader who does not read.
fn large(root: &str) {
    for name in ["1", "2", "3"] {
        std::fs::write(Path::new(root).join("GameB").join(name), vec![7; 2 << 20]).unwrap();
    }
}

#[tokio::test]
async fn a_few_at_a_time() {
    let mut w = world().await;
    large(&w.env.root);
    let busy = "your other ZIP downloads are still running";
    let mut open = Vec::new();
    for _ in 0..2 {
        let url = url(&prepare(&mut w.bob, w.sid, &["GameB"]).await);
        let mut r = w.bob.open(Method::GET, &url, None, &[]).await;
        r.body_mut().frame().await.unwrap().unwrap();
        open.push(r);
    }
    let r = prepare(&mut w.bob, w.sid, &["GameB"]).await;
    let answer = (r.status, r.json()["error"].clone());
    assert_eq!(answer, (StatusCode::CONFLICT, busy.into()));
    // Prepared ones count as well.
    for _ in 0..2 {
        assert_eq!(prepare(&mut w.admin, w.sid, &["GameB"]).await.status, 200);
    }
    let mut carol = Client::new(&w.env);
    let user = json!({"username": "carol", "password": "password-1"});
    let id = w.admin.post("/api/users", user).await.json()["id"].clone();
    let rule = json!({"principal_type": "user", "principal_id": id, "grant": {"read": true},
        "resource_type": "storage", "resource_id": w.sid});
    w.admin.post("/api/permissions", rule).await;
    carol.login("carol", "password-1").await;
    let r = prepare(&mut carol, w.sid, &["GameB"]).await;
    let full = "the server is sending as many ZIP downloads as it can, try later";
    let answer = (r.status, r.json()["error"].clone());
    assert_eq!(answer, (StatusCode::CONFLICT, full.into()));

    // The server stops when the browser goes away.
    open.pop();
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(20)).await;
        if prepare(&mut carol, w.sid, &["GameB"]).await.status == 200 {
            return;
        }
    }
    panic!("the place is still taken");
}

#[tokio::test]
async fn it_ends_with_the_right_to_it() {
    let mut running = Vec::new();
    for change in ["signed out", "another storage", "another database"] {
        let mut w = world().await;
        large(&w.env.root);
        // A right that is left when the storage is gone, with its denials.
        let bob = w.bob.get("/api/auth/me").await.json()["user"]["id"].clone();
        let rule = json!({"principal_type": "user", "principal_id": bob,
            "grant": {"read": true}, "resource_type": "system"});
        let r = w.admin.post("/api/permissions", rule).await;
        assert_eq!(r.status, StatusCode::CREATED);
        let url = url(&prepare(&mut w.bob, w.sid, &["GameB"]).await);
        let mut r = w.bob.open(Method::GET, &url, None, &[]).await;
        r.body_mut().frame().await.unwrap().unwrap();
        match change {
            "signed out" => drop(w.bob.post("/api/auth/logout", json!({})).await),
            "another storage" => {
                let r = w.admin.delete(&format!("/api/storages/{}", w.sid)).await;
                assert_eq!(r.status, StatusCode::NO_CONTENT);
                // On SQLite with the same number.
                storage(&mut w.admin, &format!("{}/GameA", w.env.root)).await;
            }
            _ => w.env.db.replace_with(|_| Ok(())).unwrap(),
        }
        running.push((change, r, w));
    }
    tokio::time::sleep(Duration::from_secs(6)).await;
    for (change, r, _w) in running {
        // The connection breaks: half an archive must not look like a whole one.
        assert!(r.into_body().collect().await.is_err(), "{change}");
    }
}

/// Somebody who reads slowly, or not at all for a while, takes nothing of the
/// disk from the others, and gets the whole archive, also if a file elsewhere
/// on the disk hangs meanwhile.
#[tokio::test(flavor = "multi_thread")]
async fn a_slow_reader_holds_up_nobody() {
    let (env, mut a, sid, _) = two_disks().await;
    large(&env.root);
    let url = url(&prepare(&mut a, sid, &["GameB"]).await);
    let mut body = a.open(Method::GET, &url, None, &[]).await.into_body();
    let first = body.frame().await.unwrap().unwrap();
    let mut archive = first.into_data().unwrap().to_vec();
    tokio::time::sleep(Duration::from_millis(2500)).await;
    // That was the reader's silence, not the disk's.
    let list = format!("/api/files?storage_id={sid}");
    assert_eq!(at_once(&mut a, &list).await.status, StatusCode::OK);

    // All 16 places are there for others.
    let (release, dead) = mpsc::channel::<()>();
    let (dead, there) = (Arc::new(Mutex::new(dead)), Arc::new(AtomicUsize::new(0)));
    for _ in 0..16 {
        let (st, dead, there) = (env.state.clone(), dead.clone(), there.clone());
        tokio::spawn(async move {
            let hang = move |_: &dyn filetag_server::storage::Provider| {
                there.fetch_add(1, Ordering::Relaxed);
                Ok(dead.lock().unwrap().recv().is_ok())
            };
            st.files(sid, hang).await.is_ok()
        });
    }
    // Each has to ask the database first.
    let all_there = async {
        while there.load(Ordering::Relaxed) < 16 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    let all_there = tokio::time::timeout(Duration::from_secs(10), all_there).await;
    assert!(all_there.is_ok(), "only {there:?}");
    while let Some(frame) = body.frame().await {
        archive.extend(frame.unwrap().into_data().unwrap());
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    let hangs = at_once(&mut a, &list).await.status;
    assert_eq!(hangs, StatusCode::SERVICE_UNAVAILABLE);
    drop(release);
    let all = unpack(archive);
    assert_eq!(names(&all), ["GameB/", "GameB/1", "GameB/2", "GameB/3"]);
    assert!(all.values().skip(1).all(|data| data.len() == 2 << 20));
}

/// A disk that hangs in the middle of an archive breaks the connection, is
/// known to hang, and keeps none of the places for archives.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn a_disk_that_hangs_ends_its_archives() {
    let (env, mut a, sid, other) = two_disks().await;
    large(&env.root);
    let lease = hold_up(&Path::new(&env.root).join("GameB/2"));
    let mut open = Vec::new();
    for _ in 0..2 {
        let url = url(&prepare(&mut a, sid, &["GameB"]).await);
        open.push(a.open(Method::GET, &url, None, &[]).await.into_body());
    }
    let list = format!("/api/files?storage_id={sid}");
    assert_eq!(at_once(&mut a, &list).await.status, StatusCode::OK);
    for body in open {
        let ended = tokio::time::timeout(Duration::from_secs(5), body.collect());
        assert!(ended.await.expect("does not wait for ever").is_err());
    }
    let hangs = StatusCode::SERVICE_UNAVAILABLE;
    assert_eq!(at_once(&mut a, &list).await.status, hangs);
    assert_eq!(prepare(&mut a, sid, &["GameB"]).await.status, hangs);
    // Both places are free again.
    for _ in 0..2 {
        let r = prepare(&mut a, other, &["pic.png"]).await;
        assert_eq!(r.status, StatusCode::OK);
    }
    drop(lease);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(at_once(&mut a, &list).await.status, StatusCode::OK);
}
