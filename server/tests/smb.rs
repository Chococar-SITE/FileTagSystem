//! Storages on a NAS (SMB, §2.2). The NAS is a server in this process, by
//! others than the client that is tested. It has to have an address other
//! machines could use: this one's own are refused.

mod common;

use axum::http::{Method, StatusCode};
use common::*;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use smb_server::{
    Access, BackendCapabilities, Handle, LocalFsBackend, OpenAction, OpenOptions, Share,
    ShareBackend, ShutdownHandle, SmbError, SmbPath, SmbResult, SmbServer,
};
use std::collections::HashMap;
use std::io::{Cursor, Read};
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tokio::task::JoinHandle;

const PASS: &str = "nas 密碼";

/// The address this machine has for others.
fn address() -> IpAddr {
    let s = UdpSocket::bind("0.0.0.0:0").unwrap();
    s.connect("192.0.2.1:9").expect("no network");
    s.local_addr().unwrap().ip()
}

/// A folder that also answers to other spellings, as Windows and Samba do, and
/// takes its time for whatever is called `slow…` once it has been looked at, and
/// much more for `asleep…`. What is called `locked…` cannot be read then.
struct Lenient(LocalFsBackend, Mutex<HashMap<String, u32>>);

fn listed_name(asked: &SmbPath) -> SmbPath {
    let text = asked.display_backslash().replace("SECRET~1", "Secret");
    let text = text.replace("secret", "Secret");
    let units: Vec<u16> = text.trim_start_matches('\\').encode_utf16().collect();
    SmbPath::from_utf16(&units).unwrap()
}

#[async_trait::async_trait]
impl ShareBackend for Lenient {
    async fn open(
        &self,
        path: &SmbPath,
        opts: OpenOptions,
    ) -> SmbResult<(Box<dyn Handle>, OpenAction)> {
        let name = path.display_backslash();
        let secs = match () {
            _ if name.contains("slow") => 2,
            _ if name.contains("asleep") => 8,
            _ if name.contains("locked") => 1,
            _ => 0,
        };
        if secs > 0 {
            // For its size and its name, then to be read.
            let opened = {
                let mut opened = self.1.lock().unwrap();
                let n = opened.entry(name.clone()).or_default();
                *n += 1;
                *n
            };
            if opened == 3 && name.contains("locked") {
                return Err(SmbError::Sharing);
            }
            if opened == 3 {
                tokio::time::sleep(Duration::from_secs(secs)).await;
            }
        }
        self.0.open(&listed_name(path), opts).await
    }
    async fn unlink(&self, path: &SmbPath) -> SmbResult<()> {
        panic!("{path:?} deleted")
    }
    async fn rename(&self, from: &SmbPath, _: &SmbPath, _: bool) -> SmbResult<()> {
        panic!("{from:?} renamed")
    }
    fn capabilities(&self) -> BackendCapabilities {
        self.0.capabilities()
    }
}

struct Nas {
    addr: SocketAddr,
    stop: ShutdownHandle,
    task: JoinHandle<()>,
}

impl Nas {
    async fn start(root: &str, port: u16) -> Self {
        let folder = Lenient(LocalFsBackend::new(root).unwrap(), Default::default());
        // As the account's rights are, so nothing depends on them.
        let share = Share::new("media", folder).user("tags", Access::ReadWrite);
        let server = SmbServer::builder()
            .listen(SocketAddr::new(address(), port))
            .user("tags", PASS)
            .share(share)
            .build()
            .unwrap();
        let addr = server.bind().await.unwrap();
        Nas {
            addr,
            stop: server.shutdown_handle(),
            task: tokio::spawn(async move { server.serve().await.unwrap() }),
        }
    }

    async fn stop(self) {
        self.stop.shutdown();
        let _ = tokio::time::timeout(Duration::from_secs(1), self.task).await;
    }

    fn settings(&self) -> Value {
        json!({"host": self.addr.ip().to_string(), "port": self.addr.port(),
            "share": "media", "folder": "", "username": "tags", "domain": ""})
    }
}

/// The NAS has the test library and a few more items; it is storage `id`.
async fn with_nas() -> (Env, Client, Nas, i64) {
    with_nas_in(setup()).await
}

async fn with_nas_in(env: Env) -> (Env, Client, Nas, i64) {
    let root = PathBuf::from(&env.root);
    std::fs::create_dir_all(root.join("Secret")).unwrap();
    std::fs::write(root.join("Secret/plan.txt"), b"hidden").unwrap();
    std::fs::write(root.join("GameB/「夜」 100%.txt"), b"night").unwrap();
    let nas = Nas::start(&env.root, 0).await;
    let mut a = admin(&env).await;
    let r = a.post("/api/storages", new_storage(nas.settings())).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json());
    let id = r.json()["id"].as_i64().unwrap();
    (env, a, nas, id)
}

fn new_storage(smb: Value) -> Value {
    json!({"name": "nas", "type": "smb", "smb": smb, "password": PASS})
}

/// The status of the scan once it is over.
async fn scan(c: &mut Client, id: i64) -> Value {
    scan_folder(c, id, "").await
}

async fn scan_folder(c: &mut Client, id: i64, path: &str) -> Value {
    let r = c
        .post(&format!("/api/storages/{id}/scan"), json!({"path": path}))
        .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.json());
    loop {
        let s = c.get(&format!("/api/storages/{id}/status")).await.json();
        if s["state"] != "scanning" {
            return s;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn missing(c: &mut Client, id: i64) -> usize {
    let r = c.get(&format!("/api/storages/{id}/missing")).await.json();
    r["items"].as_array().unwrap().len()
}

#[tokio::test(flavor = "multi_thread")]
async fn used_like_a_local_one() {
    let (env, mut a, nas, id) = with_nas().await;
    let get = |what: &str, path: &str| format!("/api/storages/{id}/{what}?path={path}");

    let r = a.get(&format!("/api/files?storage_id={id}")).await.json();
    let names = r["entries"].as_array().unwrap().iter();
    let names: Vec<_> = names.map(|i| i["path"].as_str().unwrap()).collect();
    assert_eq!(names, ["GameA/", "GameB/", "Secret/"]);

    let s = scan(&mut a, id).await;
    assert_eq!((&s["state"], &s["unread"]), (&json!("done"), &json!(0)));
    assert_eq!(s["processed"], 9);
    let s = scan_folder(&mut a, id, "GameA").await;
    assert_eq!(
        (&s["state"], &s["path"]),
        (&json!("done"), &json!("GameA/"))
    );

    // What is read arrives whole, in parts, and as something else.
    let r = a
        .get(&get("text", "GameB/「夜」 100%25.txt").replace(' ', "%20"))
        .await;
    assert_eq!(r.json()["text"], "night");
    let picture = png(600, 300);
    assert_eq!(a.get(&get("raw", "GameA/art/pic.png")).await.body, picture);
    let part = [("range", "bytes=10-19")];
    let r = a
        .req(Method::GET, &get("raw", "GameA/art/pic.png"), None, &part)
        .await;
    assert_eq!(r.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(r.body, picture[10..20]);
    let r = a.get(&get("archive", "GameA/bundle.zip")).await;
    assert_eq!(r.json()["total"], 2);
    let r = a.get(&get("thumbnail", "GameA/art/pic.png")).await;
    assert_eq!(r.status, StatusCode::OK);

    // Tags and what happened to the items.
    let r = a.post("/api/field-types", json!({"name": "作品"})).await;
    let field = r.json()["id"].clone();
    let value = json!({"field_type_id": field, "value": "A"});
    let value = a.post("/api/field-values", value).await.json()["id"].clone();
    let tag = json!({"path": "GameA/", "field_type_id": field, "field_value_id": value});
    let r = a.post(&format!("/api/storages/{id}/tags"), tag).await;
    assert!(r.status.is_success(), "{}", r.json());
    std::fs::remove_dir_all(format!("{}/GameB", env.root)).unwrap();
    assert_eq!(scan(&mut a, id).await["state"], "done");
    assert_eq!(missing(&mut a, id).await, 2);

    // An empty share is one whose disk is gone: nothing more is missing, and
    // what is stays remembered.
    for item in std::fs::read_dir(&env.root).unwrap() {
        std::fs::remove_dir_all(item.unwrap().path()).unwrap();
    }
    let s = scan(&mut a, id).await;
    let why = "the storage folder is empty; nothing was marked missing";
    assert_eq!((&s["state"], &s["error"]), (&json!("error"), &json!(why)));
    assert_eq!(missing(&mut a, id).await, 2);
    let r = a.get(&format!("/api/storages/{id}/missing")).await.json();
    let folder = &r["items"].as_array().unwrap()[0]["file"];
    assert_eq!(folder["path"], "GameB/");
    let forget = json!({"ids": [folder["id"]], "below": true});
    let url = format!("/api/storages/{id}/missing/forget");
    let r = a.post(&url, forget).await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.json());
    nas.stop().await;
}

/// Other programs draw videos and PDFs, and only from this machine. As covers
/// they would take away the picture that the folder has.
#[tokio::test(flavor = "multi_thread")]
async fn only_pictures_are_covers_there() {
    let (env, mut a, nas, id) = with_nas().await;
    for name in ["trailer.mp4", "leaflet.pdf"] {
        std::fs::write(format!("{}/GameA/{name}", env.root), "x").unwrap();
    }
    scan(&mut a, id).await;
    let list = a.get(&format!("/api/files?storage_id={id}")).await.json();
    let mut list = list["entries"].as_array().unwrap().iter();
    let folder = &list.find(|i| i["path"] == "GameA/").unwrap()["id"];
    let by_id = format!("/api/files/{folder}/thumbnail");
    let by_path = format!("/api/storages/{id}/cover");
    for (name, status) in [
        ("trailer.mp4", StatusCode::BAD_REQUEST),
        ("leaflet.pdf", StatusCode::BAD_REQUEST),
        ("art/pic.png", StatusCode::NO_CONTENT),
    ] {
        let image = format!("GameA/{name}");
        let r = a
            .put(&by_path, json!({"folder": "GameA/", "image": image}))
            .await;
        assert_eq!(r.status, status, "{name}");
        let r = a.put(&by_id, json!({"thumbnail_path": image})).await;
        assert_eq!(r.status, status, "{name}");
    }
    nas.stop().await;
}

/// All of it as one archive (§9.10): right in content and time, without what
/// one may not read, and with a word on a file that some program has locked. If
/// the NAS goes away, be it in the last file, the download fails.
#[tokio::test(flavor = "multi_thread")]
async fn downloaded_as_a_zip() {
    let (env, mut a, nas, id) = with_nas().await;
    let root = PathBuf::from(&env.root);
    let changed = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let mut readme = std::fs::File::options();
    let readme = readme.write(true).open(root.join("GameA/readme.txt"));
    readme.unwrap().set_modified(changed).unwrap();
    std::fs::write(root.join("locked.txt"), b"in use").unwrap();
    std::fs::write(root.join("large"), vec![7; 8 << 20]).unwrap();
    let bob = json!({"username": "bob", "email": "", "password": "password-1"});
    let bob = a.post("/api/users", bob).await.json()["id"].clone();
    let all = json!({"principal_type": "user", "principal_id": bob, "grant": {"read": true},
        "resource_type": "storage", "resource_id": id});
    let but = json!({"principal_type": "user", "principal_id": bob, "grant": {"read": true},
        "resource_type": "file", "storage_id": id, "path": "Secret/plan.txt", "is_deny": true});
    for rule in [all, but] {
        let r = a.post("/api/permissions", rule).await;
        assert_eq!(r.status, StatusCode::CREATED, "{}", r.json());
    }
    let mut b = Client::new(&env);
    b.login("bob", "password-1").await;
    let mut ready = Vec::new();
    for path in ["", "large"] {
        let what = json!({"paths": [path], "utc_offset": 480});
        let r = b.post(&format!("/api/storages/{id}/zip"), what).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.json());
        ready.push(r.json()["url"].as_str().unwrap().to_string());
    }

    let mut zip = zip::ZipArchive::new(Cursor::new(b.get(&ready[0]).await.body)).unwrap();
    let mut names: Vec<_> = zip.file_names().map(|n| n.unwrap().into_owned()).collect();
    names.sort();
    let there = [
        "nas/",
        "nas/GameA/",
        "nas/GameA/art/",
        "nas/GameA/art/pic.png",
        "nas/GameA/bundle.zip",
        "nas/GameA/readme.txt",
        "nas/GameB/",
        "nas/GameB/「夜」 100%.txt",
        "nas/Secret/",
        "nas/large",
        "沒有下載到的項目.txt",
    ];
    assert_eq!(names, there);
    let mut content = |name: &str| {
        let (mut data, mut file) = (Vec::new(), zip.by_name(name).unwrap());
        file.read_to_end(&mut data).unwrap();
        (data, file.last_modified().unwrap().to_string())
    };
    let readme = (b"hello world".to_vec(), "2023-11-15 06:13:20".to_string());
    assert_eq!(content("nas/GameA/readme.txt"), readme);
    assert_eq!(content("nas/GameA/art/pic.png").0, png(600, 300));
    assert_eq!(content("nas/large").0, vec![7; 8 << 20]);
    let note = String::from_utf8(content("沒有下載到的項目.txt").0).unwrap();
    let missed: Vec<_> = note.lines().skip(2).collect();
    assert_eq!(missed, ["nas/locked.txt：無法讀取"]);

    let r = b.open(Method::GET, &ready[1], None, &[]).await;
    let mut body = r.into_body();
    body.frame().await.unwrap().unwrap();
    nas.stop().await;
    let rest = tokio::time::timeout(Duration::from_secs(30), body.collect()).await;
    assert!(rest.expect("does not wait for ever").is_err());
}

/// Work on many items takes its time; the NAS answers all the while.
#[tokio::test(flavor = "multi_thread")]
async fn a_slow_nas_does_not_hang() {
    let disks = filetag_server::disk::Disks::new(Duration::from_secs(2));
    let env = setup_state(|_| {}, |s| s.disks = std::sync::Arc::new(disks));
    let (env, mut a, nas, id) = with_nas_in(env).await;
    let st = env.state.clone();
    let long = tokio::spawn(async move {
        let looks = st.files(id, |prov| {
            for _ in 0..12 {
                std::thread::sleep(Duration::from_millis(250));
                prov.stat("GameA/readme.txt")?;
            }
            Ok(())
        });
        looks.await.is_ok()
    });
    tokio::time::sleep(Duration::from_millis(2500)).await;
    let r = a.get(&format!("/api/files?storage_id={id}")).await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(long.await.unwrap());
    nas.stop().await;
}

/// The spelling the folder lists is the only one, and links lead nowhere, not
/// even those only the NAS knows of, if they lead back to a folder above:
/// otherwise a rule against a folder could be got around.
#[tokio::test(flavor = "multi_thread")]
async fn other_names_and_links_are_not_found() {
    let (env, mut a, nas, id) = with_nas().await;
    #[cfg(unix)]
    std::os::unix::fs::symlink(".", PathBuf::from(&env.root).join("round")).unwrap();
    let bob = json!({"username": "bob", "email": "", "password": "password-1"});
    let bob = a.post("/api/users", bob).await.json()["id"].clone();
    for (rule, deny) in [
        (
            json!({"resource_type": "storage", "resource_id": id}),
            false,
        ),
        (
            json!({"resource_type": "file", "storage_id": id, "path": "Secret"}),
            true,
        ),
    ] {
        let mut rule = rule;
        rule["principal_type"] = json!("user");
        rule["principal_id"] = bob.clone();
        rule["grant"] = json!({"read": true});
        rule["is_deny"] = json!(deny);
        let r = a.post("/api/permissions", rule).await;
        assert_eq!(r.status, StatusCode::CREATED, "{}", r.json());
    }
    let mut b = Client::new(&env);
    b.login("bob", "password-1").await;
    // The administrator may see it all, and does so under one name only.
    let raw = |path: &str| format!("/api/storages/{id}/raw?path={path}");
    assert_eq!(a.get(&raw("Secret/plan.txt")).await.body, b"hidden");
    for path in [
        "secret/plan.txt",
        "SECRET~1/plan.txt",
        "round/Secret/plan.txt",
    ] {
        assert_eq!(
            a.get(&raw(path)).await.status,
            StatusCode::NOT_FOUND,
            "{path}"
        );
        assert_eq!(
            b.get(&raw(path)).await.status,
            StatusCode::NOT_FOUND,
            "{path}"
        );
    }
    for path in [
        "Secret/plan.txt",
        "GameA/../Secret/plan.txt",
        "Secret/nothing",
    ] {
        assert_eq!(
            b.get(&raw(path)).await.status,
            StatusCode::FORBIDDEN,
            "{path}"
        );
    }
    assert_eq!(b.get(&raw("GameA/readme.txt")).await.body, b"hello world");
    let r = b.get(&format!("/api/files?storage_id={id}")).await;
    assert!(!String::from_utf8_lossy(&r.body).contains("Secret"));
    nas.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_account_stays_with_the_system_administrators() {
    let (env, mut a, nas, id) = with_nas().await;
    let url = format!("/api/storages/{id}");
    let folder = |folder: &str| {
        let mut s = nas.settings();
        s["folder"] = json!(folder);
        s
    };
    // The password stays the same for the same account on the same NAS only.
    let r = a.put(&url, json!({"smb": folder("GameA")})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json());
    assert!(r.json()["root_path"]
        .as_str()
        .unwrap()
        .ends_with("/media/GameA"));
    let r = a.get(&format!("/api/files?storage_id={id}")).await.json();
    assert_eq!(r["entries"].as_array().unwrap().len(), 3);
    for (key, value) in [
        ("host", json!("192.0.2.7")),
        ("port", json!(4455)),
        ("username", json!("other")),
        ("domain", json!("OTHER")),
    ] {
        let mut s = folder("GameA");
        s[key] = value;
        let r = a.put(&url, json!({"smb": s})).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{key}");
        assert_eq!(r.json()["error"], "enter the password of the NAS account");
    }
    let r = a
        .put(&url, json!({"smb": folder("GameA"), "password": "x"}))
        .await;
    assert_eq!(
        r.json()["error"],
        "the NAS refused the account or its password"
    );

    // Someone who manages this storage only.
    let eve = json!({"username": "eve", "email": "", "password": "password-1"});
    let eve = a.post("/api/users", eve).await.json()["id"].clone();
    let rule = json!({"principal_type": "user", "principal_id": eve, "resource_type": "storage",
        "resource_id": id, "grant": {"read": true, "manage": true, "admin": true}});
    a.post("/api/permissions", rule).await;
    let mut e = Client::new(&env);
    e.login("eve", "password-1").await;
    let st = &e.get("/api/storages").await.json()[0];
    assert!(st["root_path"].as_str().unwrap().starts_with("smb://"));
    assert_eq!(st["smb"], Value::Null);
    assert_eq!(
        a.get("/api/storages").await.json()[0]["smb"],
        folder("GameA")
    );
    for smb in [folder("GameA"), folder("")] {
        let r = e.put(&url, json!({"smb": smb})).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN);
    }
    assert_eq!(
        e.put(&url, json!({"name": "new"})).await.status,
        StatusCode::OK
    );
    let r = e.post("/api/storages", new_storage(nas.settings())).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    // Neither kind becomes the other.
    let r = a.put(&url, json!({"root_path": env.root})).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);

    // The password is nowhere to be read.
    let audit = a.get("/api/audit?limit=200").await.body;
    let kept: String = env
        .db
        .read_sync(|c| Ok(c.query_row("SELECT config FROM storage_providers", [], |r| r.get(0))?))
        .unwrap();
    let list = a.get("/api/storages").await.body;
    for text in [&audit[..], kept.as_bytes(), &list] {
        assert!(!String::from_utf8_lossy(text).contains(PASS));
    }
    assert!(kept.contains("\"password\""));
    assert!(!String::from_utf8_lossy(&list).contains("password"));
    nas.stop().await;
}

/// This machine and what a cloud provider tells its machines.
#[tokio::test(flavor = "multi_thread")]
async fn addresses_that_are_no_nas() {
    let env = setup();
    let mut a = admin(&env).await;
    for host in [
        "127.0.0.1",
        "127.8.8.8",
        "localhost",
        "0.0.0.0",
        "::1",
        "[::1]",
        "::ffff:127.0.0.1",
        "169.254.169.254",
        // The same as one number. Windows takes that for a name nobody has.
        #[cfg(not(windows))]
        "2852039166",
        "fe80::1",
        "fd00:ec2::254",
        "fd20:ce::254",
        "100.100.100.200",
    ] {
        let smb = json!({"host": host, "port": 445, "share": "s", "username": "u"});
        let r = a.post("/api/storages", new_storage(smb)).await;
        assert_eq!(r.status, StatusCode::CONFLICT, "{host}");
        let e = r.json()["error"].clone();
        assert_eq!(e, "this address may not be used for a storage", "{host}");
    }
    assert_eq!(a.get("/api/storages").await.json(), json!([]));
}

/// Pictures the NAS is slow to hand over do not keep those of others waiting.
#[tokio::test(flavor = "multi_thread")]
async fn thumbnails_wait_for_their_own_storage_only() {
    let (env, mut a, nas, id) = with_nas().await;
    let local = storage(&mut a, &env.root).await;
    let slow: Vec<_> = (0..4)
        .map(|i| {
            std::fs::write(format!("{}/slow{i}.png", env.root), png(60, 30)).unwrap();
            let url = format!("/api/storages/{id}/thumbnail?path=slow{i}.png");
            let mut c = Client::new(&env);
            c.cookies = a.cookies.clone();
            tokio::spawn(async move { c.get(&url).await.status })
        })
        .collect();
    // They are being read by now.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let r = format!("/api/storages/{local}/thumbnail?path=GameA/art/pic.png");
    assert_eq!(a.get(&r).await.status, StatusCode::OK);
    assert!(!slow.iter().any(|t| t.is_finished()));
    for t in slow {
        assert_eq!(t.await.unwrap(), StatusCode::OK);
    }
    nas.stop().await;
}

/// It fails at once, or in time, and only for those who need that storage.
#[tokio::test(flavor = "multi_thread")]
async fn a_nas_that_is_off_or_hangs() {
    let (env, mut a, nas, id) = with_nas().await;
    let local = storage(&mut a, &env.root).await;
    assert_eq!(scan(&mut a, id).await["state"], "done");
    let port = nas.addr.port();
    let raw = format!("/api/storages/{id}/raw?path=GameA/readme.txt");

    // It was restarted: the old connection is gone, a new one is made.
    nas.stop().await;
    let nas = Nas::start(&env.root, port).await;
    assert_eq!(a.get(&raw).await.body, b"hello world");

    // It accepts a connection and says nothing more.
    nas.stop().await;
    let silent = std::net::TcpListener::bind((address(), port)).unwrap();
    let asked = Instant::now();
    let waiting: Vec<_> = (0..100)
        .map(|_| {
            let (mut c, raw) = (Client::new(&env), raw.clone());
            c.cookies = a.cookies.clone();
            tokio::spawn(async move { c.get(&raw).await })
        })
        .collect();
    tokio::time::sleep(Duration::from_millis(500)).await;
    let other = format!("/api/storages/{local}/raw?path=GameA/readme.txt");
    let other = tokio::time::timeout(Duration::from_secs(5), a.get(&other)).await;
    assert_eq!(
        other.expect("the other storage answers").status,
        StatusCode::OK
    );
    for r in waiting {
        let r = r.await.unwrap();
        assert_eq!(r.status, StatusCode::CONFLICT);
        assert_eq!(r.json()["error"], "the NAS cannot be reached");
    }
    assert!(
        asked.elapsed() < Duration::from_secs(30),
        "{:?}",
        asked.elapsed()
    );

    // What cannot be looked at is not missing.
    drop(silent);
    let r = a.post(&format!("/api/storages/{id}/scan"), json!({})).await;
    assert_eq!(r.status, StatusCode::CONFLICT);
    let place = env.state.place(id).await.ok().unwrap().0;
    let start = env
        .state
        .jobs
        .start(env.db.clone(), id, place, String::new(), Default::default());
    start.unwrap();
    while env.state.jobs.is_running(id) {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let s = env.state.jobs.status(id);
    assert_eq!(s.error.as_deref(), Some("the NAS cannot be reached"));
    let flagged: i64 = env
        .db
        .read_sync(|c| {
            let sql = "SELECT COUNT(*) FROM files WHERE path_status='missing'";
            Ok(c.query_row(sql, [], |r| r.get(0))?)
        })
        .unwrap();
    assert_eq!(flagged, 0);
}

/// Somebody wants many files the NAS has to wake a disk for. It answers one
/// after another, so the last ones wait too long although it is never silent.
#[tokio::test(flavor = "multi_thread")]
async fn slow_files_do_not_stop_the_storage() {
    let (env, mut a, nas, id) = with_nas().await;
    let url = format!("/api/storages/{id}");
    let slow: Vec<_> = (0..6)
        .map(|i| {
            std::fs::write(format!("{}/asleep{i}.txt", env.root), b"late").unwrap();
            let url = format!("{url}/raw?path=asleep{i}.txt");
            let mut c = Client::new(&env);
            c.cookies = a.cookies.clone();
            tokio::spawn(async move { c.get(&url).await })
        })
        .collect();
    let mut given_up = 0;
    for r in slow {
        let r = r.await.unwrap();
        if r.status != StatusCode::OK {
            assert_eq!(r.json()["error"], "the NAS cannot be reached");
            given_up += 1;
        }
    }
    assert!(given_up > 0);
    // Saving the settings tries again at once.
    let same = json!({"smb": nas.settings(), "password": PASS});
    let r = a.put(&url, same).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json());
    let r = a.get(&format!("{url}/raw?path=GameA/readme.txt")).await;
    assert_eq!(r.body, b"hello world");
    nas.stop().await;
}

/// A folder that takes many answers of the NAS to list (each holds some 300
/// names of this length), with names in other scripts. All of it arrives, and
/// what is in it can be opened.
#[tokio::test(flavor = "multi_thread")]
async fn a_large_folder_is_listed_whole() {
    let (env, mut a, nas, id) = with_nas().await;
    let many = PathBuf::from(&env.root).join("GameA/many");
    std::fs::create_dir(&many).unwrap();
    let name = |n: usize| {
        format!(
            "{n:04} 第{n}話「夜の果て」 — ночь 🌙 {}.txt",
            "長".repeat(30)
        )
    };
    for n in 0..2500 {
        std::fs::write(many.join(name(n)), n.to_string()).unwrap();
    }
    let url = format!("/api/files?storage_id={id}&path=GameA/many/");
    let r = a.get(&url).await.json();
    let listed = r["entries"].as_array().unwrap().iter();
    let listed: Vec<_> = listed.map(|i| i["path"].as_str().unwrap()).collect();
    let all: Vec<_> = (0..2500)
        .map(|n| format!("GameA/many/{}", name(n)))
        .collect();
    assert_eq!(listed, all);
    let last = all[2499].replace(' ', "%20");
    let r = a.get(&format!("/api/storages/{id}/text?path={last}")).await;
    assert_eq!(r.json()["text"], "2499");
    let s = scan(&mut a, id).await;
    assert_eq!((&s["state"], &s["unread"]), (&json!("done"), &json!(0)));
    assert_eq!(s["processed"], 9 + 1 + 2500);
    nas.stop().await;
}

/// A NAS may say that it holds any number of items. A scan takes so many and
/// stops; nothing is missing for not having been reached.
#[tokio::test(flavor = "multi_thread")]
async fn a_nas_with_more_than_a_scan_takes() {
    let env = setup_with(|c| c.scan_max_items = 9);
    let (env, mut a, nas, id) = with_nas_in(env).await;
    let s = scan(&mut a, id).await;
    assert_eq!((&s["state"], &s["processed"]), (&json!("done"), &json!(9)));
    let root = PathBuf::from(&env.root);
    std::fs::remove_dir_all(root.join("GameB")).unwrap();
    for i in 0..4 {
        std::fs::write(root.join(format!("GameA/{i}.txt")), b"").unwrap();
    }
    let s = scan(&mut a, id).await;
    let why = "more items than one scan takes; nothing was marked missing";
    assert_eq!((&s["state"], &s["error"]), (&json!("error"), &json!(why)));
    assert_eq!(missing(&mut a, id).await, 0);
    // Nor is it tried again by itself.
    assert!(env.state.jobs.too_large(id));
    nas.stop().await;
}

/// Nothing is missing because the NAS went away during a scan, and that scan
/// is forgotten once the settings lead elsewhere.
#[tokio::test(flavor = "multi_thread")]
async fn a_nas_that_goes_away_during_a_scan() {
    let (env, mut a, nas, id) = with_nas().await;
    assert_eq!(scan(&mut a, id).await["state"], "done");
    let root = PathBuf::from(&env.root);
    std::fs::remove_dir_all(root.join("GameB")).unwrap();
    std::fs::create_dir(root.join("slow")).unwrap();
    let url = format!("/api/storages/{id}");
    let r = a.post(&format!("{url}/scan"), json!({})).await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.json());
    // It has listed the storage's own folder and waits for the next one.
    while env.state.jobs.status(id).processed == 0 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    nas.stop().await;
    while env.state.jobs.is_running(id) {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let s = a.get(&format!("{url}/status")).await.json();
    let why = "the NAS cannot be reached";
    assert_eq!((&s["state"], &s["error"]), (&json!("error"), &json!(why)));
    assert_eq!(missing(&mut a, id).await, 0);

    let hour = Duration::from_secs(3600);
    assert!(env.state.jobs.gave_up_within(id, hour));
    let nas = Nas::start(&env.root, 0).await;
    let moved = json!({"smb": nas.settings(), "password": PASS});
    let r = a.put(&url, moved).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json());
    // A scheduled one may start again.
    assert!(!env.state.jobs.gave_up_within(id, hour));
    let s = a.get(&format!("{url}/status")).await.json();
    assert_eq!(s["state"], "idle");
    nas.stop().await;
}
