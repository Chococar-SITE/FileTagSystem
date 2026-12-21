//! End-to-end API tests through the real router (no network).

use axum::body::Body;
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{header, Method, Request, StatusCode};
use axum::Router;
use filetag_server::api::{router, AppState};
use filetag_server::config::Config;
use filetag_server::crypto::{generate_key, KeyRing};
use filetag_server::db::Db;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::Write;
use std::net::SocketAddr;
use tower::ServiceExt;

const ADMIN_PASS: &str = "admin-pass-123";

struct Env {
    _dir: tempfile::TempDir,
    app: Router,
    root: String,
}

fn png(w: u32, h: u32) -> Vec<u8> {
    let img = image::RgbImage::from_pixel(w, h, image::Rgb([1, 2, 3]));
    let mut out = Vec::new();
    image::DynamicImage::ImageRgb8(img)
        .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
        .unwrap();
    out
}

fn setup_with(f: impl FnOnce(&mut Config)) -> Env {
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
    let db = Db::open(&cfg.db_path).unwrap();
    let keys = KeyRing::new(&generate_key(), &[]).unwrap();
    let state = AppState::new(cfg, db, keys, b"0123456789abcdef0123456789abcdef").unwrap();
    state.bootstrap("admin", ADMIN_PASS).unwrap();
    let app = router(state).layer(MockConnectInfo(SocketAddr::from(([10, 0, 0, 1], 5555))));
    Env {
        root: root.to_string_lossy().into_owned(),
        app,
        _dir: dir,
    }
}

fn setup() -> Env {
    setup_with(|_| {})
}

struct Client {
    app: Router,
    cookies: HashMap<String, String>,
}

struct Resp {
    status: StatusCode,
    headers: axum::http::HeaderMap,
    body: Vec<u8>,
}

impl Resp {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }
}

impl Client {
    fn new(env: &Env) -> Self {
        Client {
            app: env.app.clone(),
            cookies: HashMap::new(),
        }
    }

    async fn req(
        &mut self,
        method: Method,
        uri: &str,
        body: Option<Value>,
        extra: &[(&str, &str)],
    ) -> Resp {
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
        let status = res.status();
        let headers = res.headers().clone();
        let body = res.into_body().collect().await.unwrap().to_bytes().to_vec();
        Resp {
            status,
            headers,
            body,
        }
    }

    async fn get(&mut self, uri: &str) -> Resp {
        self.req(Method::GET, uri, None, &[]).await
    }
    async fn post(&mut self, uri: &str, v: Value) -> Resp {
        self.req(Method::POST, uri, Some(v), &[]).await
    }
    async fn put(&mut self, uri: &str, v: Value) -> Resp {
        self.req(Method::PUT, uri, Some(v), &[]).await
    }
    async fn delete(&mut self, uri: &str) -> Resp {
        self.req(Method::DELETE, uri, None, &[]).await
    }
    async fn login(&mut self, user: &str, pass: &str) -> Resp {
        self.post(
            "/api/auth/login",
            json!({"username": user, "password": pass}),
        )
        .await
    }
}

async fn admin(env: &Env) -> Client {
    let mut c = Client::new(env);
    assert_eq!(c.login("admin", ADMIN_PASS).await.status, StatusCode::OK);
    c
}

async fn storage(c: &mut Client, root: &str) -> i64 {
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

#[tokio::test]
async fn end_to_end_tagging_flow() {
    let env = setup();
    let mut c = Client::new(&env);
    assert_eq!(c.get("/api/auth/me").await.status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        c.login("admin", "wrong").await.status,
        StatusCode::UNAUTHORIZED
    );
    let r = c.login("admin", ADMIN_PASS).await;
    assert_eq!(r.status, StatusCode::OK);
    let set_cookie: Vec<_> = r
        .headers
        .get_all(header::SET_COOKIE)
        .iter()
        .map(|v| v.to_str().unwrap().to_string())
        .collect();
    assert!(set_cookie
        .iter()
        .all(|c| c.contains("HttpOnly") && c.contains("SameSite=Strict")));
    assert_eq!(
        c.get("/api/auth/me").await.json()["user"]["username"],
        "admin"
    );

    let sid = storage(&mut c, &env.root).await;
    let l = c
        .get(&format!("/api/files?storage_id={sid}&path="))
        .await
        .json();
    let entries = l["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0]["path"], "GameA/");
    assert!(entries[0]["id"].is_null());

    // vocabulary: 作品 (tree) + 角色 (multi)
    let work = c
        .post(
            "/api/field-types",
            json!({"name": "作品", "description": "作品名稱，上層為種類"}),
        )
        .await
        .json()["id"]
        .as_i64()
        .unwrap();
    let chara = c
        .post(
            "/api/field-types",
            json!({"name": "角色", "allow_multi": true}),
        )
        .await
        .json()["id"]
        .as_i64()
        .unwrap();
    assert_eq!(
        c.post("/api/field-types", json!({"name": "作品"}))
            .await
            .status,
        StatusCode::CONFLICT
    );
    let game = c
        .post(
            "/api/field-values",
            json!({"field_type_id": work, "value": "手機遊戲"}),
        )
        .await
        .json()["id"]
        .as_i64()
        .unwrap();
    let ark = c
        .post(
            "/api/field-values",
            json!({"field_type_id": work, "parent_id": game, "value": "明日方舟"}),
        )
        .await
        .json()["id"]
        .as_i64()
        .unwrap();
    let kal = c
        .post(
            "/api/field-values",
            json!({"field_type_id": chara, "value": "凱爾希"}),
        )
        .await
        .json()["id"]
        .as_i64()
        .unwrap();
    let ami = c
        .post(
            "/api/field-values",
            json!({"field_type_id": chara, "value": "阿米婭"}),
        )
        .await
        .json()["id"]
        .as_i64()
        .unwrap();

    // tag GameA/ by path (lazy materialize)
    let r = c
        .post(
            &format!("/api/storages/{sid}/tags"),
            json!({"path": "GameA", "field_type_id": work, "field_value_id": ark}),
        )
        .await;
    assert_eq!(
        r.status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&r.body)
    );
    let folder = r.json()["file_id"].as_i64().unwrap();
    // wrong field type for a value is rejected
    let r = c
        .post(
            &format!("/api/storages/{sid}/tags"),
            json!({"path": "GameA/", "field_type_id": chara, "field_value_id": ark}),
        )
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    // batch: two characters on GameA/
    let r = c.post("/api/tags/batch", json!({"targets": [{"storage_id": sid, "path": "GameA/"}],
        "apply": [{"field_type_id": chara, "field_value_id": kal}, {"field_type_id": chara, "field_value_id": ami}]})).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);

    // listing shows tags; inherited ones show on children via by-path lookup
    let l = c
        .get(&format!("/api/files?storage_id={sid}&path="))
        .await
        .json();
    let tags = l["entries"][0]["tags"].as_array().unwrap();
    assert_eq!(tags.len(), 3, "both multi values are kept: {tags:?}");
    let inner = c
        .get(&format!("/api/files?storage_id={sid}&path=GameA/"))
        .await
        .json();
    let readme = inner["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["path"] == "GameA/readme.txt")
        .unwrap()
        .clone();
    assert!(readme["tags"]
        .as_array()
        .unwrap()
        .iter()
        .all(|t| t["inherited"] == true));
    let eff = c
        .get(&format!("/api/storages/{sid}/tags?path=GameA/art/pic.png"))
        .await
        .json();
    let w = eff
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["field_type_id"] == work)
        .unwrap();
    assert_eq!(w["breadcrumb"], json!(["手機遊戲", "明日方舟"]));
    assert_eq!(w["source_path"], "GameA/");

    // remove one value of the multi field
    assert_eq!(
        c.delete(&format!(
            "/api/files/{folder}/fields/{chara}?value_id={kal}"
        ))
        .await
        .status,
        StatusCode::NO_CONTENT
    );
    let f = c.get(&format!("/api/files/{folder}/fields")).await.json();
    assert_eq!(f.as_array().unwrap().len(), 2);

    // search: fuzzy on the parent value finds the folder, with its tags
    let s = c
        .get(&format!(
            "/api/search?filters[0][field_type_id]={work}&filters[0][field_value_id]={game}"
        ))
        .await;
    assert_eq!(s.status, StatusCode::OK);
    let s = s.json();
    assert_eq!(s["results"][0]["path"], "GameA/");
    assert_eq!(s["results"][0]["tags"].as_array().unwrap().len(), 2);
    // value lookup across fields shows field + breadcrumb
    let hits = c
        .get("/api/field-values/search?q=%E6%98%8E%E6%97%A5%E6%96%B9")
        .await
        .json(); // 明日方
    assert_eq!(hits[0]["field_type_name"], "作品");
    assert_eq!(hits[0]["breadcrumb"], json!(["手機遊戲", "明日方舟"]));
    // facets with no filters
    let fac = c.get("/api/search/facets").await.json();
    assert!(fac
        .as_array()
        .unwrap()
        .iter()
        .any(|f| f["field_type_name"] == "角色"));
    // tree with counts
    let tree = c.get(&format!("/api/field-types/{work}/tree")).await.json();
    assert_eq!(tree[0]["value"], "手機遊戲");
    assert_eq!(tree[0]["subtree"], 1);
    assert_eq!(tree[0]["children"][0]["direct"], 1);

    // renaming a multi field keeps allow_multi (the React UI used to flip it off)
    let r = c
        .put(
            &format!("/api/field-types/{chara}"),
            json!({"name": "人物"}),
        )
        .await
        .json();
    assert_eq!(r["allow_multi"], true);

    // dry-run delete reports impact without deleting
    let d = c
        .delete(&format!("/api/field-values/{game}?dry_run=1"))
        .await
        .json();
    assert_eq!(d, json!({"values": 2, "files": 1}));

    // audit trail
    let a = c.get("/api/audit").await;
    let text = String::from_utf8_lossy(&a.body);
    assert!(text.contains("\"login\"") && text.contains("tag.apply") && text.contains("tag.batch"));
}

#[tokio::test]
async fn preview_raw_range_text_thumbnail_archive() {
    let env = setup();
    let mut c = admin(&env).await;
    let sid = storage(&mut c, &env.root).await;
    let ft = c
        .post(
            "/api/field-types",
            json!({"name": "k", "allow_multi": true}),
        )
        .await
        .json()["id"]
        .as_i64()
        .unwrap();
    let fv = c
        .post(
            "/api/field-values",
            json!({"field_type_id": ft, "value": "v"}),
        )
        .await
        .json()["id"]
        .as_i64()
        .unwrap();
    async fn tag(c: &mut Client, sid: i64, ft: i64, fv: i64, p: &str) -> i64 {
        c.post(
            &format!("/api/storages/{sid}/tags"),
            json!({"path": p, "field_type_id": ft, "field_value_id": fv}),
        )
        .await
        .json()["file_id"]
            .as_i64()
            .unwrap()
    }
    let readme = tag(&mut c, sid, ft, fv, "GameA/readme.txt").await;
    let pic = tag(&mut c, sid, ft, fv, "GameA/art/pic.png").await;
    let zip = tag(&mut c, sid, ft, fv, "GameA/bundle.zip").await;

    assert_eq!(
        c.get(&format!("/api/files/{readme}/preview")).await.json()["kind"],
        "text"
    );
    let raw = c.get(&format!("/api/files/{readme}/raw")).await;
    assert_eq!(raw.body, b"hello world");
    assert!(raw.headers[header::CONTENT_SECURITY_POLICY]
        .to_str()
        .unwrap()
        .contains("sandbox"));
    let part = c
        .req(
            Method::GET,
            &format!("/api/files/{readme}/raw"),
            None,
            &[("range", "bytes=6-")],
        )
        .await;
    assert_eq!(part.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(part.body, b"world");
    assert_eq!(part.headers[header::CONTENT_RANGE], "bytes 6-10/11");
    let bad = c
        .req(
            Method::GET,
            &format!("/api/files/{readme}/raw"),
            None,
            &[("range", "bytes=50-")],
        )
        .await;
    assert_eq!(bad.status, StatusCode::RANGE_NOT_SATISFIABLE);
    // compression: JSON is gzip-encoded on request; file bytes never are
    let gz = [("accept-encoding", "gzip")];
    let meta = c
        .req(
            Method::GET,
            &format!("/api/files/{readme}/preview"),
            None,
            &gz,
        )
        .await;
    assert_eq!(meta.headers[header::CONTENT_ENCODING], "gzip");
    let raw_gz = c
        .req(Method::GET, &format!("/api/files/{readme}/raw"), None, &gz)
        .await;
    assert!(raw_gz.headers.get(header::CONTENT_ENCODING).is_none());
    assert_eq!(raw_gz.body, b"hello world");
    assert_eq!(
        c.get(&format!("/api/files/{readme}/text")).await.json()["text"],
        "hello world"
    );

    let t = c.get(&format!("/api/files/{pic}/thumbnail")).await;
    assert_eq!(t.status, StatusCode::OK);
    assert_eq!(t.headers[header::CONTENT_TYPE], "image/png");
    // folder cover falls back to its first image; by-path works for unindexed items
    let cover = c
        .get(&format!("/api/storages/{sid}/thumbnail?path=GameA/art/"))
        .await;
    assert_eq!(cover.status, StatusCode::OK);
    assert_eq!(
        c.get(&format!("/api/storages/{sid}/thumbnail?path=GameB/"))
            .await
            .status,
        StatusCode::NOT_FOUND
    );

    let a = c.get(&format!("/api/files/{zip}/archive")).await.json();
    let names: Vec<_> = a["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["name"].as_str().unwrap().to_string())
        .collect();
    assert!(names.contains(&"inside/hello.txt".to_string()));
    assert!(
        names.contains(&"evil.txt".to_string()),
        "zip-slip names are normalized: {names:?}"
    );

    // by-path variants work for unindexed files and refuse folders
    let r = c
        .get(&format!(
            "/api/storages/{sid}/preview?path=GameA/art/pic.png"
        ))
        .await
        .json();
    assert_eq!(r["kind"], "image");
    assert_eq!(
        c.get(&format!("/api/storages/{sid}/raw?path=GameA/readme.txt"))
            .await
            .body,
        b"hello world"
    );
    assert_eq!(
        c.get(&format!("/api/storages/{sid}/raw?path=GameA/"))
            .await
            .status,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        c.get(&format!(
            "/api/storages/{sid}/text?path=GameA/x/../readme.txt"
        ))
        .await
        .json()["text"],
        "hello world"
    );

    // traversal through the API is neutralized
    let r = c
        .get(&format!("/api/files?storage_id={sid}&path=../../"))
        .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.json()["entries"][0]["path"], "GameA/");
}

#[tokio::test]
async fn permissions_and_vocab_admin() {
    let env = setup();
    let mut a = admin(&env).await;
    let sid = storage(&mut a, &env.root).await;
    let r = a
        .post(
            "/api/users",
            json!({"username": "bob", "email": "b@x.io", "password": "bobpass12"}),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED);
    let bob_id = r.json()["id"].as_i64().unwrap();

    let mut bob = Client::new(&env);
    assert_eq!(bob.login("bob", "bobpass12").await.status, StatusCode::OK);
    assert_eq!(
        bob.post("/api/storages", json!({"name": "x", "root_path": "/tmp"}))
            .await
            .status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(bob.get("/api/users").await.status, StatusCode::FORBIDDEN);
    assert_eq!(
        bob.post("/api/field-types", json!({"name": "x"}))
            .await
            .status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        bob.get(&format!("/api/files?storage_id={sid}&path="))
            .await
            .status,
        StatusCode::FORBIDDEN
    );
    assert!(bob
        .get("/api/storages")
        .await
        .json()
        .as_array()
        .unwrap()
        .is_empty());

    // grant bob read on the storage, then deny GameA/ specifically
    let r = a
        .post(
            "/api/permissions",
            json!({"principal_type": "user", "principal_id": bob_id,
        "resource_type": "storage", "resource_id": sid, "grant": {"read": true}}),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED);
    assert_eq!(
        bob.get(&format!("/api/files?storage_id={sid}&path="))
            .await
            .status,
        StatusCode::OK
    );
    let ft = a
        .post("/api/field-types", json!({"name": "k"}))
        .await
        .json()["id"]
        .as_i64()
        .unwrap();
    let fv = a
        .post(
            "/api/field-values",
            json!({"field_type_id": ft, "value": "v"}),
        )
        .await
        .json()["id"]
        .as_i64()
        .unwrap();
    let ga = a
        .post(
            &format!("/api/storages/{sid}/tags"),
            json!({"path": "GameA/", "field_type_id": ft, "field_value_id": fv}),
        )
        .await
        .json()["file_id"]
        .as_i64()
        .unwrap();
    a.post(
        &format!("/api/storages/{sid}/tags"),
        json!({"path": "GameB/", "field_type_id": ft, "field_value_id": fv}),
    )
    .await;
    a.post(
        "/api/permissions",
        json!({"principal_type": "user", "principal_id": bob_id,
        "resource_type": "file", "resource_id": ga, "grant": {"read": true}, "is_deny": true}),
    )
    .await;
    assert_eq!(
        bob.get(&format!("/api/files?storage_id={sid}&path=GameA/"))
            .await
            .status,
        StatusCode::FORBIDDEN
    );
    // `..` tricks are normalized before the permission check
    assert_eq!(
        bob.get(&format!("/api/files?storage_id={sid}&path=GameB/../GameA/"))
            .await
            .status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        bob.get(&format!(
            "/api/storages/{sid}/tags?path=GameB/../GameA/readme.txt"
        ))
        .await
        .status,
        StatusCode::FORBIDDEN
    );
    // search results drop the denied folder even though the storage is readable
    let s = bob.get(&format!("/api/search?storage_id={sid}&filters[0][field_type_id]={ft}&filters[0][field_value_id]={fv}")).await.json();
    let paths: Vec<_> = s["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["path"].clone())
        .collect();
    assert_eq!(paths, vec![json!("GameB/")]);
    // ...and so do facet counts (GameA/ carries the same value but is denied)
    let fac = bob
        .get(&format!("/api/search/facets?storage_id={sid}"))
        .await
        .json();
    assert_eq!(
        fac[0]["values"][0]["count"], 1,
        "denied items must not be counted: {fac}"
    );
    // bob cannot tag (read only) and cannot grant
    assert_eq!(
        bob.post(
            &format!("/api/storages/{sid}/tags"),
            json!({"path": "GameB/", "field_type_id": ft, "field_value_id": fv})
        )
        .await
        .status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        bob.post(
            "/api/permissions",
            json!({"principal_type": "user", "principal_id": bob_id,
        "resource_type": "system", "grant": {"admin": true}})
        )
        .await
        .status,
        StatusCode::FORBIDDEN
    );
    // deactivated users lose access immediately
    assert_eq!(
        a.put(&format!("/api/users/{bob_id}"), json!({"is_active": false}))
            .await
            .status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        bob.get("/api/auth/me").await.status,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn refresh_rotation_and_replay() {
    let env = setup();
    let mut c = admin(&env).await;
    let old = c.cookies["ft_refresh"].clone();
    assert_eq!(
        c.post("/api/auth/refresh", json!({})).await.status,
        StatusCode::NO_CONTENT
    );
    let new = c.cookies["ft_refresh"].clone();
    assert_ne!(old, new);
    // replaying the old token kills the family, including the new one
    let mut thief = Client::new(&env);
    thief.cookies.insert("ft_refresh".into(), old);
    assert_eq!(
        thief.post("/api/auth/refresh", json!({})).await.status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        c.post("/api/auth/refresh", json!({})).await.status,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn rate_limit_lockout_csrf_and_headers() {
    let env = setup_with(|c| {
        c.api_rate_per_sec = 0.001;
        c.api_rate_burst = 2.0;
    });
    let mut c = Client::new(&env);
    let mut got = Vec::new();
    for _ in 0..3 {
        got.push(c.get("/api/auth/me").await.status);
    }
    assert_eq!(
        got,
        vec![
            StatusCode::UNAUTHORIZED,
            StatusCode::UNAUTHORIZED,
            StatusCode::TOO_MANY_REQUESTS
        ]
    );
    // Media requests use their own (10×) bucket, so a page full of
    // thumbnails does not starve the API (and vice versa).
    let media = c.get("/api/storages/1/thumbnail?path=x.png").await.status;
    assert_eq!(media, StatusCode::UNAUTHORIZED, "media bucket is separate");
    let h = c.get("/api/health").await;
    assert_eq!(h.status, StatusCode::OK);
    assert_eq!(h.headers["x-content-type-options"], "nosniff");
    assert_eq!(h.headers["cross-origin-resource-policy"], "same-origin");
    assert_eq!(h.headers["cross-origin-opener-policy"], "same-origin");
    assert!(h.headers.get("strict-transport-security").is_none());
    assert_eq!(h.headers["x-frame-options"], "DENY");

    let env = setup();
    let mut c = Client::new(&env);
    for _ in 0..5 {
        assert_eq!(
            c.login("admin", "nope").await.status,
            StatusCode::UNAUTHORIZED
        );
    }
    // locked even with the right password now
    assert_eq!(
        c.login("admin", ADMIN_PASS).await.status,
        StatusCode::TOO_MANY_REQUESTS
    );

    let env = setup();
    let mut c = admin(&env).await;
    let r = c
        .req(
            Method::POST,
            "/api/field-types",
            Some(json!({"name": "x"})),
            &[("origin", "https://evil.example"), ("host", "app.local")],
        )
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let r = c
        .req(
            Method::POST,
            "/api/field-types",
            Some(json!({"name": "x"})),
            &[("origin", "http://app.local"), ("host", "app.local")],
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED);
    // malformed body → generic 400, unknown route → JSON 404
    let r = c
        .req(
            Method::POST,
            "/api/field-types",
            None,
            &[("content-type", "application/json")],
        )
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert_eq!(c.get("/api/nope").await.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn account_and_admin_management() {
    let env = setup();
    let mut a = admin(&env).await;
    let sid = storage(&mut a, &env.root).await;
    let me = a.get("/api/auth/me").await.json();
    assert_eq!(me["is_admin"], true);
    assert_eq!(me["twofa_enabled"], false);

    // users: weak password refused, then create
    assert_eq!(
        a.post(
            "/api/users",
            json!({"username": "carol", "password": "short"})
        )
        .await
        .status,
        StatusCode::BAD_REQUEST
    );
    let carol = a
        .post(
            "/api/users",
            json!({"username": "carol", "email": "c@x.io", "password": "carolpass1"}),
        )
        .await
        .json()["id"]
        .as_i64()
        .unwrap();
    let mut c = Client::new(&env);
    assert_eq!(c.login("carol", "carolpass1").await.status, StatusCode::OK);
    assert_eq!(c.get("/api/auth/me").await.json()["is_admin"], false);
    assert_eq!(
        c.get("/api/permissions").await.status,
        StatusCode::FORBIDDEN
    );

    // groups + members
    let g = a
        .post("/api/groups", json!({"name": "editors"}))
        .await
        .json()["id"]
        .as_i64()
        .unwrap();
    assert_eq!(
        a.post(
            &format!("/api/groups/{g}/members"),
            json!({"user_id": carol})
        )
        .await
        .status,
        StatusCode::NO_CONTENT
    );
    let members = a.get(&format!("/api/groups/{g}/members")).await.json();
    assert_eq!(members[0]["username"], "carol");

    // grant the group read on a folder BY PATH (materializes it), list with labels
    let r = a
        .post(
            "/api/permissions",
            json!({"principal_type": "group", "principal_id": g,
        "resource_type": "file", "storage_id": sid, "path": "GameA", "grant": {"read": true}}),
        )
        .await;
    assert_eq!(
        r.status,
        StatusCode::CREATED,
        "{}",
        String::from_utf8_lossy(&r.body)
    );
    let perm_id = r.json()["id"].as_i64().unwrap();
    assert_eq!(
        a.post(
            "/api/permissions",
            json!({"principal_type": "user", "principal_id": 999,
        "resource_type": "system", "grant": {"read": true}})
        )
        .await
        .status,
        StatusCode::BAD_REQUEST
    );
    let list = a.get("/api/permissions").await.json();
    let row = list
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == perm_id)
        .unwrap()
        .clone();
    assert_eq!(row["principal_name"], "editors");
    assert_eq!(row["resource_label"], "main:GameA/");
    assert_eq!(row["grant"]["read"], true);
    // carol (via the group) can now read GameA/ but not the storage root
    assert_eq!(
        c.get(&format!("/api/files?storage_id={sid}&path=GameA/"))
            .await
            .status,
        StatusCode::OK
    );
    assert_eq!(
        c.get(&format!("/api/files?storage_id={sid}&path="))
            .await
            .status,
        StatusCode::FORBIDDEN
    );
    let eff = a
        .get(&format!(
            "/api/permissions/effective?user_id={carol}&resource_type=file&resource_id={}",
            row["resource_id"]
        ))
        .await
        .json();
    assert_eq!(eff["effective"]["read"], true);
    assert_eq!(eff["effective"]["write_meta"], false);
    let eff2 = a.get(&format!("/api/permissions/effective?user_id={carol}&resource_type=file&storage_id={sid}&path=GameA/art/pic.png")).await.json();
    assert_eq!(eff2["effective"]["read"], true, "inherited from GameA/");
    // removing her from the group takes the access away
    assert_eq!(
        a.delete(&format!("/api/groups/{g}/members/{carol}"))
            .await
            .status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        c.get(&format!("/api/files?storage_id={sid}&path=GameA/"))
            .await
            .status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        a.delete(&format!("/api/permissions/{perm_id}"))
            .await
            .status,
        StatusCode::NO_CONTENT
    );

    // self-service password change: wrong current refused; success keeps this
    // session, ends the other one
    let mut c2 = Client::new(&env);
    c2.login("carol", "carolpass1").await;
    let r = c
        .post(
            "/api/auth/password",
            json!({"current": "nope-nope", "new": "carolpass2"}),
        )
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        c.post(
            "/api/auth/password",
            json!({"current": "carolpass1", "new": "carolpass2"})
        )
        .await
        .status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(c.get("/api/auth/me").await.status, StatusCode::OK);
    assert_eq!(
        c.post("/api/auth/refresh", json!({})).await.status,
        StatusCode::NO_CONTENT
    );
    // the other session's still-unexpired access token is dead at once
    assert_eq!(
        c2.get("/api/auth/me").await.status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        c2.post("/api/auth/refresh", json!({})).await.status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        Client::new(&env).login("carol", "carolpass1").await.status,
        StatusCode::UNAUTHORIZED
    );

    // admin reset + deactivate; cannot deactivate self
    assert_eq!(
        a.put(
            &format!("/api/users/{carol}"),
            json!({"password": "resetpass9"})
        )
        .await
        .status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(c.get("/api/auth/me").await.status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        c.post("/api/auth/refresh", json!({})).await.status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        Client::new(&env).login("carol", "resetpass9").await.status,
        StatusCode::OK
    );
    let admin_id = me["user"]["id"].as_i64().unwrap();
    assert_eq!(
        a.put(
            &format!("/api/users/{admin_id}"),
            json!({"is_active": false})
        )
        .await
        .status,
        StatusCode::BAD_REQUEST
    );

    // 2FA via API, reflected in /me
    let setup = a.post("/api/auth/2fa/setup", json!({})).await.json();
    assert!(setup["otpauth_url"]
        .as_str()
        .unwrap()
        .starts_with("otpauth://"));
    assert_eq!(
        a.post("/api/auth/2fa/enable", json!({"code": "000000"}))
            .await
            .status,
        StatusCode::BAD_REQUEST
    );

    let audit = String::from_utf8_lossy(&a.get("/api/audit?limit=200").await.body).to_string();
    for action in [
        "user.create",
        "group.change",
        "perm.grant",
        "perm.revoke",
        "user.password",
        "user.update",
    ] {
        assert!(audit.contains(action), "audit missing {action}");
    }
}

async fn wait_scan(c: &mut Client, sid: i64) -> Value {
    for _ in 0..200 {
        let s = c.get(&format!("/api/storages/{sid}/status")).await.json();
        if s["state"] != "scanning" {
            return s;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("scan did not finish");
}

#[tokio::test]
async fn storage_lifecycle_scan_missing_relink_cover() {
    let env = setup();
    let mut a = admin(&env).await;
    // validation: root must be an existing absolute folder
    let r = a
        .post(
            "/api/storages",
            json!({"name": "x", "root_path": "relative/dir"}),
        )
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let r = a
        .post(
            "/api/storages",
            json!({"name": "x", "root_path": format!("{}/nope", env.root)}),
        )
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let st = a
        .post("/api/storages", json!({"name": "lib", "root_path": env.root, "scan": {"exclude": ["art"], "rescan_hours": 24}}))
        .await
        .json();
    let sid = st["id"].as_i64().unwrap();
    assert_eq!(st["scan"]["exclude"], json!(["art"]));
    assert!(st["last_scan_at"].is_null());
    assert_eq!(
        a.put(
            &format!("/api/storages/{sid}"),
            json!({"scan": {"exclude": ["a/b"]}})
        )
        .await
        .status,
        StatusCode::BAD_REQUEST
    );

    // full scan honours the exclusion and records completion
    assert_eq!(
        a.post(&format!("/api/storages/{sid}/scan"), json!({}))
            .await
            .status,
        StatusCode::ACCEPTED
    );
    let s = wait_scan(&mut a, sid).await;
    assert_eq!(s["state"], "done", "{s}");
    let st = a.get("/api/storages").await.json();
    assert!(st[0]["last_scan_at"].is_string());
    let inner = a
        .get(&format!("/api/files?storage_id={sid}&path=GameA/"))
        .await
        .json();
    let art = inner["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["path"] == "GameA/art/")
        .unwrap()
        .clone();
    assert!(art["id"].is_null(), "excluded folder was not indexed");

    // tag + cover, then "move" GameA → GameC on disk and rescan
    let ft = a
        .post("/api/field-types", json!({"name": "k"}))
        .await
        .json()["id"]
        .as_i64()
        .unwrap();
    let fv = a
        .post(
            "/api/field-values",
            json!({"field_type_id": ft, "value": "v"}),
        )
        .await
        .json()["id"]
        .as_i64()
        .unwrap();
    let ga = a
        .post(
            &format!("/api/storages/{sid}/tags"),
            json!({"path": "GameA/", "field_type_id": ft, "field_value_id": fv}),
        )
        .await
        .json()["file_id"]
        .as_i64()
        .unwrap();
    let r = a
        .put(
            &format!("/api/storages/{sid}/cover"),
            json!({"folder": "GameA", "image": "GameA/readme.txt"}),
        )
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "cover must be an image");
    let r = a
        .put(
            &format!("/api/storages/{sid}/cover"),
            json!({"folder": "GameA", "image": "GameA/art/pic.png"}),
        )
        .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    let top = a
        .get(&format!("/api/files?storage_id={sid}&path="))
        .await
        .json();
    assert!(top["entries"][0]["thumbnail_path"]
        .as_str()
        .unwrap()
        .starts_with("file:"));

    std::fs::rename(format!("{}/GameA", env.root), format!("{}/GameC", env.root)).unwrap();
    // folder-scoped scan of the root folder is the same as a full scan here
    a.post(&format!("/api/storages/{sid}/scan"), json!({}))
        .await;
    wait_scan(&mut a, sid).await;
    let m = a.get(&format!("/api/storages/{sid}/missing")).await.json();
    assert!(m["total"].as_i64().unwrap() >= 2);
    let first = &m["items"][0];
    assert_eq!(first["file"]["path"], "GameA/", "tagged rows first: {m}");
    assert_eq!(first["candidate"], "GameC/");
    assert_eq!(first["tags"][0]["value"], "v");

    // relink keeps the tags and the cover; then forget the unused leftovers
    let r = a
        .post(&format!("/api/files/{ga}/relink"), json!({"path": "GameC"}))
        .await;
    assert_eq!(
        r.status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&r.body)
    );
    wait_scan(&mut a, sid).await;
    let eff = a
        .get(&format!("/api/storages/{sid}/tags?path=GameC/readme.txt"))
        .await
        .json();
    assert_eq!(eff[0]["value"], "v");
    assert_eq!(eff[0]["source_path"], "GameC/");
    let top = a
        .get(&format!("/api/files?storage_id={sid}&path="))
        .await
        .json();
    let gc = top["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["path"] == "GameC/")
        .unwrap()
        .clone();
    assert!(gc["thumbnail_path"].as_str().unwrap().starts_with("file:"));
    let f = a
        .post(
            &format!("/api/storages/{sid}/missing/forget"),
            json!({"all_unused": true}),
        )
        .await
        .json();
    assert!(f["count"].as_i64().unwrap() >= 0);
    assert_eq!(
        a.get(&format!("/api/storages/{sid}/missing")).await.json()["total"],
        0
    );

    // subfolder scan: only that folder is touched
    let r = a
        .post(
            &format!("/api/storages/{sid}/scan"),
            json!({"path": "GameC/readme.txt"}),
        )
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "files can't be scanned");
    let r = a
        .post(
            &format!("/api/storages/{sid}/scan"),
            json!({"path": "GameB"}),
        )
        .await;
    assert_eq!(r.status, StatusCode::ACCEPTED);
    assert_eq!(r.json()["path"], "GameB/");
    wait_scan(&mut a, sid).await;

    // delete: dry run first, then for real
    let d = a
        .delete(&format!("/api/storages/{sid}?dry_run=1"))
        .await
        .json();
    assert_eq!(d["tagged"], 1);
    assert!(d["files"].as_i64().unwrap() > 1);
    assert_eq!(
        a.delete(&format!("/api/storages/{sid}")).await.status,
        StatusCode::NO_CONTENT
    );
    assert!(a
        .get("/api/storages")
        .await
        .json()
        .as_array()
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn signed_in_devices_list_and_sign_out() {
    let env = setup();
    let mut a = Client::new(&env);
    let r = a
        .req(
            Method::POST,
            "/api/auth/login",
            Some(json!({"username": "admin", "password": ADMIN_PASS})),
            &[("user-agent", "Laptop/1.0")],
        )
        .await;
    assert_eq!(r.status, StatusCode::OK);
    let mut b = admin(&env).await;

    let list = a.get("/api/auth/sessions").await.json();
    let list = list.as_array().unwrap();
    assert_eq!(list.len(), 2);
    let mine = list.iter().find(|s| s["current"] == true).unwrap();
    assert_eq!(mine["user_agent"], "Laptop/1.0");
    assert_eq!(mine["ip"], "10.0.0.1");
    let other = list.iter().find(|s| s["current"] == false).unwrap();
    let other_id = other["id"].as_str().unwrap().to_string();

    // sign the other device out: its unexpired access token dies at once
    assert_eq!(
        a.delete(&format!("/api/auth/sessions/{other_id}"))
            .await
            .status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(b.get("/api/auth/me").await.status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        b.post("/api/auth/refresh", json!({})).await.status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(a.get("/api/auth/me").await.status, StatusCode::OK);
    // unknown / not-yours ids are not found
    assert_eq!(
        a.delete("/api/auth/sessions/nope").await.status,
        StatusCode::NOT_FOUND
    );

    // "sign out everywhere else" keeps only this device
    let mut c = admin(&env).await;
    let r = a
        .post("/api/auth/sessions/revoke-others", json!({}))
        .await
        .json();
    assert_eq!(r["count"], 1);
    assert_eq!(c.get("/api/auth/me").await.status, StatusCode::UNAUTHORIZED);
    let list = a.get("/api/auth/sessions").await.json();
    assert_eq!(list.as_array().unwrap().len(), 1);
    // logout ends this session too
    assert_eq!(
        a.post("/api/auth/logout", json!({})).await.status,
        StatusCode::NO_CONTENT
    );
}

#[tokio::test]
async fn admin_rights_need_2fa_when_required() {
    let env = setup_with(|cfg| cfg.require_admin_2fa = true);
    let mut a = admin(&env).await;
    let me = a.get("/api/auth/me").await.json();
    assert_eq!(me["is_admin"], false);
    assert_eq!(me["admin_needs_2fa"], true);
    assert_eq!(a.get("/api/users").await.status, StatusCode::FORBIDDEN);
    let grant = json!({"principal_type": "user", "principal_id": 1,
        "resource_type": "system", "grant": {"read": true}});
    assert_eq!(
        a.post("/api/permissions", grant.clone()).await.status,
        StatusCode::FORBIDDEN
    );

    // enabling 2FA (still allowed without admin) unlocks the rights
    let setup = a.post("/api/auth/2fa/setup", json!({})).await.json();
    let secret = setup["secret"].as_str().unwrap();
    let code = totp_rs::Builder::new()
        .with_algorithm(totp_rs::Algorithm::SHA1)
        .with_digits(6)
        .with_step_duration(30)
        .with_secret(totp_rs::Secret::try_from_base32(secret).unwrap())
        .build()
        .unwrap()
        .generate_current()
        .to_string();
    assert_eq!(
        a.post("/api/auth/2fa/enable", json!({ "code": code }))
            .await
            .status,
        StatusCode::OK
    );
    let me = a.get("/api/auth/me").await.json();
    assert_eq!(me["is_admin"], true);
    assert_eq!(me["admin_needs_2fa"], false);
    assert_eq!(a.get("/api/users").await.status, StatusCode::OK);
}
