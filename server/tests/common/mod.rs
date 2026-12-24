//! Shared harness: an in-process server over a temp library, and a client
//! that keeps cookies.
#![allow(dead_code)]

pub mod authenticator;

use axum::body::Body;
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{header, Method, Request, StatusCode};
use axum::Router;
use filetag_server::api::{router, AppState};
use filetag_server::auth::policy;
use filetag_server::clock::{self, Duration, OffsetDateTime};
use filetag_server::config::Config;
use filetag_server::crypto::{generate_key, KeyRing};
use filetag_server::db::Db;
use filetag_server::disk::Disks;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::Write;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tower::ServiceExt;

pub const ADMIN_PASS: &str = "admin-pass-123";

pub struct Env {
    pub _dir: tempfile::TempDir,
    /// Direct access, for arranging and inspecting state.
    pub db: Db,
    pub state: AppState,
    pub app: Router,
    pub root: String,
}

pub fn png(w: u32, h: u32) -> Vec<u8> {
    let img = image::RgbImage::from_pixel(w, h, image::Rgb([1, 2, 3]));
    let mut out = Vec::new();
    image::DynamicImage::ImageRgb8(img)
        .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
        .unwrap();
    out
}

pub fn setup_with(f: impl FnOnce(&mut Config)) -> Env {
    setup_state(f, |_| {})
}

/// Also changes the state before the server starts.
pub fn setup_state(f: impl FnOnce(&mut Config), g: impl FnOnce(&mut AppState)) -> Env {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("library");
    std::fs::create_dir_all(root.join("GameA/art")).unwrap();
    std::fs::create_dir_all(root.join("GameB")).unwrap();
    std::fs::write(root.join("GameA/readme.txt"), b"hello world").unwrap();
    std::fs::write(root.join("GameA/art/pic.png"), png(600, 300)).unwrap();
    let zf = std::fs::File::create(root.join("GameA/bundle.zip")).unwrap();
    let mut zw = zip::ZipWriter::new(zf);
    zw.start_file("inside/hello.txt", zip::write::SimpleFileOptions::default())
        .unwrap();
    zw.write_all(b"hi from zip").unwrap();
    zw.start_file("../evil.txt", zip::write::SimpleFileOptions::default())
        .unwrap();
    zw.finish().unwrap();

    let mut cfg = Config::for_tests(dir.path());
    f(&mut cfg);
    let db = filetag_server::db::open_for_test(dir.path());
    let handle = db.clone();
    let keys = KeyRing::new(&generate_key(), &[]).unwrap();
    let mut state = AppState::new(cfg, db, keys, b"0123456789abcdef0123456789abcdef").unwrap();
    g(&mut state);
    state.bootstrap("admin", "", ADMIN_PASS).unwrap();
    let app = router(state.clone()).layer(MockConnectInfo(SocketAddr::from(([10, 0, 0, 1], 5555))));
    Env {
        db: handle,
        state,
        root: root.to_string_lossy().into_owned(),
        app,
        _dir: dir,
    }
}

pub fn setup() -> Env {
    setup_with(|_| {})
}

pub struct Client {
    pub app: Router,
    pub cookies: HashMap<String, String>,
}

pub struct Resp {
    pub status: StatusCode,
    pub headers: axum::http::HeaderMap,
    pub body: Vec<u8>,
}

impl Resp {
    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }
}

impl Client {
    pub fn new(env: &Env) -> Self {
        Client {
            app: env.app.clone(),
            cookies: HashMap::new(),
        }
    }

    pub async fn req(
        &mut self,
        method: Method,
        uri: &str,
        body: Option<Value>,
        extra: &[(&str, &str)],
    ) -> Resp {
        let res = self.open(method, uri, body, extra).await;
        let status = res.status();
        let headers = res.headers().clone();
        let body = res.into_body().collect().await.unwrap().to_bytes().to_vec();
        Resp {
            status,
            headers,
            body,
        }
    }

    /// The response with its body still to be read.
    pub async fn open(
        &mut self,
        method: Method,
        uri: &str,
        body: Option<Value>,
        extra: &[(&str, &str)],
    ) -> axum::response::Response {
        let mut b = Request::builder().method(method).uri(uri);
        if !self.cookies.is_empty() {
            let c = self
                .cookies
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join("; ");
            b = b.header(header::COOKIE, c);
        }
        for (k, v) in extra {
            b = b.header(*k, *v);
        }
        let req = match body {
            Some(v) => b
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(v.to_string()))
                .unwrap(),
            None => b.body(Body::empty()).unwrap(),
        };
        let res = self.app.clone().oneshot(req).await.unwrap();
        for sc in res.headers().get_all(header::SET_COOKIE) {
            let s = sc.to_str().unwrap();
            let (nv, attrs) = s.split_once(';').unwrap_or((s, ""));
            let (n, v) = nv.split_once('=').unwrap();
            if attrs.contains("Max-Age=0") || v.is_empty() {
                self.cookies.remove(n);
            } else {
                self.cookies.insert(n.to_string(), v.to_string());
            }
        }
        res
    }

    pub async fn get(&mut self, uri: &str) -> Resp {
        self.req(Method::GET, uri, None, &[]).await
    }
    pub async fn post(&mut self, uri: &str, v: Value) -> Resp {
        self.req(Method::POST, uri, Some(v), &[]).await
    }
    pub async fn put(&mut self, uri: &str, v: Value) -> Resp {
        self.req(Method::PUT, uri, Some(v), &[]).await
    }
    pub async fn delete(&mut self, uri: &str) -> Resp {
        self.req(Method::DELETE, uri, None, &[]).await
    }
    pub async fn login(&mut self, user: &str, pass: &str) -> Resp {
        self.post(
            "/api/auth/login",
            json!({"username": user, "password": pass}),
        )
        .await
    }
}

pub async fn admin(env: &Env) -> Client {
    let mut c = Client::new(env);
    assert_eq!(c.login("admin", ADMIN_PASS).await.status, StatusCode::OK);
    c
}

pub async fn storage(c: &mut Client, root: &str) -> i64 {
    let r = c
        .post(
            "/api/storages",
            json!({"name": "main", "type": "local", "root_path": root}),
        )
        .await;
    assert_eq!(
        r.status,
        StatusCode::CREATED,
        "{}",
        String::from_utf8_lossy(&r.body)
    );
    r.json()["id"].as_i64().unwrap()
}

/// A POST the way a browser sends it from a page at `origin`.
pub async fn post_from(c: &mut Client, origin: &str, uri: &str, v: Value) -> Resp {
    let host = origin.split_once("://").unwrap().1;
    let from = [("host", host), ("origin", origin)];
    c.req(Method::POST, uri, Some(v), &from).await
}

/// Adds a passkey to the account that `c` is signed in with.
pub async fn add_passkey(
    c: &mut Client,
    password: &str,
    a: &mut authenticator::Authenticator,
) -> Resp {
    let (from, ask) = (a.origin.clone(), json!({ "password": password }));
    let options = post_from(c, &from, "/api/auth/passkeys/start", ask).await;
    assert_eq!(options.status, StatusCode::OK, "{}", options.json());
    let made = a.create(&options.json());
    post_from(c, &from, "/api/auth/passkeys", made).await
}

pub async fn passkey_login(c: &mut Client, a: &authenticator::Authenticator) -> Resp {
    let options = post_from(c, &a.origin, "/api/auth/passkey/start", json!({})).await;
    assert_eq!(options.status, StatusCode::OK, "{}", options.json());
    let signed = a.get(&options.json());
    post_from(c, &a.origin, "/api/auth/passkey/login", signed).await
}

/// As in an installation from before administrators needed a passkey: the first
/// one they make does not bring that into force.
pub fn passkeys_optional(env: &Env) {
    env.db
        .write_sync(|c| policy::set_state(c, policy::State::Off))
        .unwrap();
}

/// Has the administrator make a passkey at `https://files.example`, which brings
/// it into force, and signs in with it.
pub async fn admin_by_passkey(env: &Env) -> (Client, authenticator::Authenticator) {
    let mut device = authenticator::Authenticator::new("https://files.example", -7);
    let r = add_passkey(&mut admin(env).await, ADMIN_PASS, &mut device).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json());
    let mut c = Client::new(env);
    let r = passkey_login(&mut c, &device).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json());
    (c, device)
}

/// Has all sessions that have proven a passkey do so at `when`.
pub fn proof_at(env: &Env, when: OffsetDateTime) {
    let sql = "UPDATE user_sessions SET passkey_at=? WHERE passkey_at IS NOT NULL";
    env.db
        .write_sync(|c| Ok(c.execute(sql, [clock::sqlite(when)])?))
        .unwrap();
}

/// Too long ago for important changes.
pub fn age_proof(env: &Env) {
    proof_at(env, clock::now() - Duration::minutes(6));
}

/// The current code for a base32 TOTP secret.
pub fn totp(secret: &str) -> String {
    totp_rs::Builder::new()
        .with_algorithm(totp_rs::Algorithm::SHA1)
        .with_digits(6)
        .with_step_duration(30)
        .with_secret(totp_rs::Secret::try_from_base32(secret).unwrap())
        .build()
        .unwrap()
        .generate_current()
        .to_string()
}

/// Two storages, `env.root` and `other`; a disk that is silent for two seconds
/// counts as hanging.
pub async fn two_disks() -> (Env, Client, i64, i64) {
    let patience = Duration::from_secs(2);
    let env = setup_state(
        |_| {},
        |s| {
            s.disks = Arc::new(Disks::new(patience));
            s.thumb_slots = Arc::new(tokio::sync::Semaphore::new(1));
        },
    );
    let other = env._dir.path().join("other");
    std::fs::create_dir(&other).unwrap();
    std::fs::write(other.join("pic.png"), png(600, 300)).unwrap();
    let mut a = admin(&env).await;
    let sid = storage(&mut a, &env.root).await;
    let other = json!({"name": "other", "type": "local", "root_path": other});
    let other = a.post("/api/storages", other).await.json()["id"].as_i64();
    (env, a, sid, other.unwrap())
}

/// The answer, which must not take long.
pub async fn at_once(c: &mut Client, url: &str) -> Resp {
    let answer = tokio::time::timeout(Duration::from_millis(1500), c.get(url));
    answer.await.expect("answers at once")
}

/// Opening the file hangs until the answer is dropped, as on a disk that does
/// not answer: whoever has a lease on it is asked to give that back first.
#[cfg(target_os = "linux")]
pub fn hold_up(path: &std::path::Path) -> std::fs::File {
    use std::os::fd::AsRawFd;
    let lease = std::fs::File::options().write(true).open(path).unwrap();
    // SAFETY: neither touches any memory. The kernel asks for the lease back
    // with a signal, which would end this program.
    let leased = unsafe {
        libc::signal(libc::SIGIO, libc::SIG_IGN);
        libc::fcntl(lease.as_raw_fd(), libc::F_SETLEASE, libc::F_WRLCK)
    };
    assert_eq!(leased, 0, "{}", std::io::Error::last_os_error());
    lease
}
