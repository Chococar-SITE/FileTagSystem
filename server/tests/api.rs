//! End-to-end API tests through the real router (no network).

mod common;

use axum::http::{header, Method, StatusCode};
use common::*;
use serde_json::{json, Value};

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
    assert!(fac["fields"]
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
    assert_eq!(d, json!({"values": 2, "files": 1, "rules": 0}));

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
    // several ranges are not supported: the header is ignored
    let many = c
        .req(
            Method::GET,
            &format!("/api/files/{readme}/raw"),
            None,
            &[("range", "bytes=0-1,4-5")],
        )
        .await;
    assert_eq!((many.status, many.body.len()), (StatusCode::OK, 11));
    // legacy encodings, in files and in archive member names
    let big5 = |s: &str| encoding_rs::BIG5.encode(s).0.into_owned();
    let story = "這是一份以舊編碼儲存的說明文件。";
    std::fs::write(format!("{}/GameA/舊.txt", env.root), big5(story)).unwrap();
    let r = c
        .get(&format!(
            "/api/storages/{sid}/text?path=GameA/%E8%88%8A.txt"
        ))
        .await
        .json();
    assert_eq!(r["text"], story);

    let t = c.get(&format!("/api/files/{pic}/thumbnail")).await;
    assert_eq!(t.status, StatusCode::OK);
    assert_eq!(t.headers[header::CONTENT_TYPE], "image/jpeg");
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
        fac["fields"][0]["values"][0]["count"], 1,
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
    // replaying the old token (later than the retry window that tolerates
    // parallel refreshes) kills the family, including the new one
    env.db
        .write_sync(|c| {
            Ok(c.execute(
                "UPDATE refresh_tokens SET revoked_at='2026-01-01 00:00:00' WHERE revoked_at IS NOT NULL",
                [],
            )?)
        })
        .unwrap();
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

/// Assets of this version may be kept for good; whatever is answered in place
/// of one that does not exist (any more) may not.
#[tokio::test]
async fn only_real_assets_are_cached() {
    let env = setup_with(|c| {
        c.web_dist = c.data_dir.join("dist");
        std::fs::create_dir_all(&c.web_dist).unwrap();
        std::fs::write(c.web_dist.join("index.html"), "<!doctype html><p>app").unwrap();
        std::fs::write(c.web_dist.join("app-1234.js"), "x()").unwrap();
    });
    let mut c = Client::new(&env);
    for (path, lasting) in [
        ("/app-1234.js", true),
        ("/app-0000.js", false),
        ("/", false),
        ("/browse?p=a.b", false),
        ("/index.html", false),
    ] {
        let r = c.get(path).await;
        assert_eq!(r.status, StatusCode::OK, "{path}");
        let cache = r.headers[header::CACHE_CONTROL].to_str().unwrap();
        assert_eq!(cache.contains("immutable"), lasting, "{path}: {cache}");
        // Asked whether the copy is still good, neither: a 304 does not tell.
        let since = r.headers[header::LAST_MODIFIED].to_str().unwrap();
        let since = [("if-modified-since", since)];
        let r = c.req(Method::GET, path, None, &since).await;
        assert_eq!(r.status, StatusCode::NOT_MODIFIED, "{path}");
        assert_eq!(r.headers[header::CACHE_CONTROL], "no-cache", "{path}");
    }
}

/// Paths no file can have are "not found", not a server error.
#[tokio::test]
async fn impossible_paths_are_not_found() {
    let env = setup();
    let mut c = admin(&env).await;
    let sid = storage(&mut c, &env.root).await;
    for path in [
        "GameA/readme.txt/".to_string(),
        "GameA/readme.txt/x".to_string(),
        "x".repeat(5000),
    ] {
        for what in ["preview", "raw", "tags"] {
            let r = c
                .get(&format!("/api/storages/{sid}/{what}?path={path}"))
                .await;
            // A trailing slash is only spelling.
            let want = match path.as_str() {
                "GameA/readme.txt/" => StatusCode::OK,
                _ => StatusCode::NOT_FOUND,
            };
            assert_eq!(r.status, want, "{what} {path}");
        }
        let r = c
            .get(&format!("/api/files?storage_id={sid}&path={path}"))
            .await;
        assert!(r.status.is_client_error(), "{path}: {}", r.status);
    }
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
    // carol (via the group) can now read GameA/, and find her way there from
    // the storage root — which shows nothing else
    assert_eq!(
        c.get(&format!("/api/files?storage_id={sid}&path=GameA/"))
            .await
            .status,
        StatusCode::OK
    );
    let root = c
        .get(&format!("/api/files?storage_id={sid}&path="))
        .await
        .json();
    assert_eq!(root["can"]["read"], false);
    let seen: Vec<&str> = root["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["path"].as_str().unwrap())
        .collect();
    assert_eq!(seen, ["GameA/"]);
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
        a.post(
            "/api/auth/2fa/enable",
            json!({"code": "000000", "password": ADMIN_PASS})
        )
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

/// A cover is a folder's. By its number, too, neither a file nor the storage
/// itself gets one: nothing would show it, and the row would count as in use.
#[tokio::test]
async fn only_folders_have_covers() {
    let env = setup();
    let mut a = admin(&env).await;
    let sid = storage(&mut a, &env.root).await;
    a.post(&format!("/api/storages/{sid}/scan"), json!({}))
        .await;
    wait_scan(&mut a, sid).await;
    env.db
        .write_sync(|c| {
            let sql = "INSERT INTO files(storage_id,path,is_dir) VALUES (?,'',TRUE)
                       ON CONFLICT DO NOTHING";
            Ok(c.execute(sql, [sid])?)
        })
        .unwrap();
    let id_of = |path: &str| -> i64 {
        let sql = "SELECT id FROM files WHERE path=?";
        let id = env
            .db
            .read_sync(|c| Ok(c.query_row(sql, [path], |r| r.get(0))?));
        id.unwrap_or_else(|e| panic!("{path:?}: {e}"))
    };
    let picture = json!({"thumbnail_path": "GameA/art/pic.png"});
    for path in ["GameA/readme.txt", ""] {
        let uri = format!("/api/files/{}/thumbnail", id_of(path));
        let r = a.put(&uri, picture.clone()).await;
        let answer = (r.status, r.json()["error"].clone());
        let no = (StatusCode::BAD_REQUEST, json!("covers are set on folders"));
        assert_eq!(answer, no, "{path:?}");
    }
    let uri = format!("/api/files/{}/thumbnail", id_of("GameA/"));
    assert_eq!(a.put(&uri, picture).await.status, StatusCode::NO_CONTENT);
    let covered = env.db.read_sync(|c| {
        let mut st = c.prepare("SELECT path FROM files WHERE thumbnail_path IS NOT NULL")?;
        let rows = st.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<Vec<String>>>()?)
    });
    assert_eq!(covered.unwrap(), ["GameA/"]);
    let log = a.get("/api/audit?limit=50").await.json();
    let set = log.as_array().unwrap().iter();
    assert_eq!(set.filter(|e| e["action"] == "cover.set").count(), 1);
}

/// What is known about the last scan (and whether a cancelled one still waits
/// for a dead disk) holds until there really is another root.
#[tokio::test]
async fn only_another_root_makes_the_last_scan_forgotten() {
    let env = setup();
    let mut a = admin(&env).await;
    let sid = storage(&mut a, &env.root).await;
    let other = tempfile::tempdir().unwrap();
    std::fs::write(other.path().join("a"), b"").unwrap();
    let nowhere = json!({"root_path": other.path().join("no")});
    let other = json!({"root_path": other.path()});
    let (st, root) = (
        format!("/api/storages/{sid}"),
        format!("/api/storages/{sid}/root"),
    );
    for (url, there) in [(&st, other), (&root, json!({"root_path": env.root}))] {
        let r = a.post(&format!("{st}/scan"), json!({})).await;
        assert_eq!(r.status, StatusCode::ACCEPTED);
        assert_eq!(wait_scan(&mut a, sid).await["state"], "done");
        for url in [&st, &root] {
            let r = a.put(url, nowhere.clone()).await;
            assert_eq!(r.status, StatusCode::BAD_REQUEST);
        }
        a.put(&st, json!({"name": "renamed"})).await;
        assert_eq!(wait_scan(&mut a, sid).await["state"], "done");
        assert!(a.put(url, there).await.status.is_success());
        assert_eq!(wait_scan(&mut a, sid).await["state"], "idle");
    }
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

    // nor may they do any of what `admin` stands for
    assert_eq!(me["can_manage"], false);
    let new = json!({"name": "s", "type": "local", "root_path": env.root});
    assert_eq!(
        a.post("/api/storages", new).await.status,
        StatusCode::FORBIDDEN
    );
    let (sid, ft, v) = env
        .db
        .write_sync({
            let root = env.root.clone();
            move |c| {
                let sid = c.insert(
                    "INSERT INTO storage_providers(name,type,root_path) VALUES ('s','local',?)",
                    [&root],
                )?;
                let file = c.insert(
                    "INSERT INTO files(storage_id,path,is_dir) VALUES (?,'GameA/',TRUE)",
                    [sid],
                )?;
                let ft = c.insert("INSERT INTO field_types(name) VALUES ('f')", [])?;
                let sql = "INSERT INTO field_values(field_type_id,value,path) VALUES (?,'v','/1/')";
                let v = c.insert(sql, [ft])?;
                c.execute(
                    "INSERT INTO file_fields(file_id,field_type_id,field_value_id) VALUES (?,?,?)",
                    [file, ft, v],
                )?;
                Ok((sid, ft, v))
            }
        })
        .unwrap();
    let reads = [
        format!("/api/files?storage_id={sid}"),
        format!("/api/storages/{sid}/raw?path=GameA/readme.txt"),
        format!("/api/search/facets?storage_id={sid}"),
    ];
    for url in &reads {
        assert_eq!(a.get(url).await.status, StatusCode::FORBIDDEN, "{url}");
    }
    assert_eq!(a.get("/api/storages").await.json(), json!([]));
    assert_eq!(
        a.get("/api/search/facets").await.json()["fields"],
        json!([])
    );
    let search =
        format!("/api/search?filters[0][field_type_id]={ft}&filters[0][field_value_id]={v}");
    assert_eq!(a.get(&search).await.json()["results"], json!([]));
    // while rights given one by one do count
    env.db
        .write_sync(|c| {
            Ok(c.execute(
                "INSERT INTO permissions(principal_type,principal_id,resource_type,can_read)
                 VALUES ('user',1,'system',TRUE)",
                [],
            )?)
        })
        .unwrap();
    assert_eq!(a.get(&reads[0]).await.status, StatusCode::OK);
    let found = a.get(&search).await.json();
    assert_eq!(found["results"][0]["path"], "GameA/");
    let field = format!("/api/field-types/{ft}");
    assert_eq!(a.delete(&field).await.status, StatusCode::FORBIDDEN);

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
        a.post(
            "/api/auth/2fa/enable",
            json!({ "code": code, "password": ADMIN_PASS })
        )
        .await
        .status,
        StatusCode::OK
    );
    let me = a.get("/api/auth/me").await.json();
    assert_eq!(me["is_admin"], true);
    assert_eq!(me["admin_needs_2fa"], false);
    assert_eq!(me["can_manage"], true);
    assert_eq!(a.get("/api/users").await.status, StatusCode::OK);
    assert_eq!(a.delete(&field).await.status, StatusCode::NO_CONTENT);
}

/// A page that starts with a token issued earlier has to know when to renew it.
#[tokio::test]
async fn me_says_how_long_the_access_token_has_left() {
    let env = setup_with(|c| c.access_ttl = std::time::Duration::from_secs(60));
    let mut c = Client::new(&env);
    c.login("admin", ADMIN_PASS).await;
    let left = async |c: &mut Client| {
        let me = c.get("/api/auth/me").await.json();
        assert_eq!(me["access_ttl_secs"], 60);
        me["access_left_secs"].as_u64().expect("access_left_secs")
    };
    let new = left(&mut c).await;
    assert!((58..=60).contains(&new), "{new}");
    tokio::time::sleep(std::time::Duration::from_millis(2100)).await;
    let later = left(&mut c).await;
    assert!((new - 4..=new - 2).contains(&later), "{new} then {later}");
    // A new token starts over.
    assert_eq!(
        c.post("/api/auth/refresh", json!({})).await.status,
        StatusCode::NO_CONTENT
    );
    let renewed = left(&mut c).await;
    assert!((58..=60).contains(&renewed), "{renewed}");
}

/// Browsers keep copies and continue downloads that broke off, but never show
/// or put together what belongs to another version of the file.
#[tokio::test]
async fn copies_are_checked_against_the_version_on_disk() {
    let env = setup();
    let mut c = admin(&env).await;
    let sid = storage(&mut c, &env.root).await;
    let raw = format!("/api/storages/{sid}/raw?path=GameA/readme.txt");
    let whole = c.get(&raw).await;
    assert_eq!(whole.headers[header::CACHE_CONTROL], "private, no-cache");
    let etag = whole.headers[header::ETAG].to_str().unwrap().to_string();

    let known = format!("\"other\", W/{etag}");
    let known = [("if-none-match", known.as_str())];
    let r = c.req(Method::GET, &raw, None, &known).await;
    assert_eq!(
        (r.status, r.body.len()),
        (StatusCode::NOT_MODIFIED, 0),
        "the copy is good"
    );
    // What a 304 says replaces what the browser remembers.
    for h in [
        header::ETAG,
        header::CACHE_CONTROL,
        header::CONTENT_TYPE,
        header::CONTENT_SECURITY_POLICY,
        header::X_FRAME_OPTIONS,
    ] {
        assert_eq!(r.headers[&h], whole.headers[&h], "{h}");
    }

    let rest = |version: &str| {
        [
            ("range", "bytes=6-".to_string()),
            ("if-range", version.into()),
        ]
    };
    let mut ask = async |headers: [(&str, String); 2]| {
        let headers = headers.each_ref().map(|(k, v)| (*k, v.as_str()));
        let r = c.req(Method::GET, &raw, None, &headers).await;
        (r.status.as_u16(), String::from_utf8(r.body).unwrap())
    };
    assert_eq!(ask(rest(&etag)).await, (206, "world".into()));
    for other in ["\"abc\"", "Wed, 21 Oct 2026 07:28:00 GMT"] {
        assert_eq!(ask(rest(other)).await, (200, "hello world".into()));
    }
    std::fs::write(format!("{}/GameA/readme.txt", env.root), "HELLO WORLD").unwrap();
    assert_eq!(ask(rest(&etag)).await, (200, "HELLO WORLD".into()));

    // Thumbnails, of a folder too: asked for each time, sent when changed.
    for path in ["GameA/art/pic.png", "GameA/art/"] {
        let url = format!("/api/storages/{sid}/thumbnail?path={path}");
        std::fs::write(format!("{}/GameA/art/pic.png", env.root), png(40, 30)).unwrap();
        let r = c.get(&url).await;
        assert_eq!(r.headers[header::CACHE_CONTROL], "private, no-cache");
        let etag = r.headers[header::ETAG].to_str().unwrap().to_string();
        let known = [("if-none-match", etag.as_str())];
        let r = c.req(Method::GET, &url, None, &known).await;
        assert_eq!(r.status, StatusCode::NOT_MODIFIED);
        assert_eq!(r.headers[header::CACHE_CONTROL], "private, no-cache");
        std::fs::write(format!("{}/GameA/art/pic.png", env.root), png(30, 40)).unwrap();
        let r = c.req(Method::GET, &url, None, &known).await;
        assert_eq!(r.status, StatusCode::OK, "{path}");
        assert_eq!(image::load_from_memory(&r.body).unwrap().height(), 40);
    }
}

/// The list comes from the archive's index alone, and says if it is cut short.
#[tokio::test]
async fn long_and_damaged_archives_are_listed() {
    let env = setup();
    let mut c = admin(&env).await;
    let sid = storage(&mut c, &env.root).await;
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for i in 0..10_500 {
        let options = zip::write::SimpleFileOptions::default();
        zip.start_file(format!("{i}.txt"), options).unwrap();
    }
    let mut bytes = zip.finish().unwrap().into_inner();
    bytes[..4].fill(0); // of the first file's own header
    std::fs::write(format!("{}/many.zip", env.root), bytes).unwrap();
    for (path, listed, total) in [("many.zip", 10_000, 10_500), ("GameA/bundle.zip", 2, 2)] {
        let url = format!("/api/storages/{sid}/archive?path={path}");
        let list = c.get(&url).await.json();
        assert_eq!(list["entries"].as_array().unwrap().len(), listed);
        assert_eq!(list["total"], total);
    }
}

/// `.ts` is TypeScript, or what a TV recorder writes.
#[tokio::test]
async fn recordings_are_told_from_typescript() {
    let env = setup();
    let mut c = admin(&env).await;
    let sid = storage(&mut c, &env.root).await;
    let recording: Vec<u8> = (0..188 * 4)
        .map(|i| if i % 188 == 0 { b'G' } else { 7 })
        .collect();
    for (name, content, kind) in [
        ("a.TS", &recording[..], "video"),
        ("b.ts", b"Good: string = 'G'", "text"),
        ("c.ts", b"", "text"),
        ("d.txt", &recording[..], "text"),
    ] {
        std::fs::write(format!("{}/{name}", env.root), content).unwrap();
        let info = c
            .get(&format!("/api/storages/{sid}/preview?path={name}"))
            .await;
        assert_eq!(info.json()["kind"], kind, "{name}");
        let raw = c.get(&format!("/api/storages/{sid}/raw?path={name}")).await;
        assert_eq!(raw.body, content, "{name}");
        assert_eq!(
            raw.headers[header::CONTENT_TYPE].to_str().unwrap(),
            info.json()["mime"]
        );
    }
}

/// One request may not ask for so much that nobody else gets an answer.
#[tokio::test]
async fn lists_in_a_request_have_a_limit() {
    let env = setup();
    let mut c = admin(&env).await;
    let sid = storage(&mut c, &env.root).await;
    let mut field = async |name: &str, multi: bool| {
        let body = json!({"name": name, "allow_multi": multi});
        let ft = c.post("/api/field-types", body).await.json()["id"].clone();
        let mut refs = Vec::new();
        for i in 0..51 {
            let body = json!({"field_type_id": ft, "value": format!("{name} {i}")});
            let v = c.post("/api/field-values", body).await.json()["id"].clone();
            refs.push(json!({"field_type_id": ft, "field_value_id": v}));
        }
        refs
    };
    let (many, one) = (field("many", true).await, field("one", false).await);

    let targets = json!([{"storage_id": sid, "path": "GameA"}]);
    let batch = |what: Value| {
        let mut body = json!({"targets": targets});
        body.as_object_mut()
            .unwrap()
            .extend(what.as_object().unwrap().clone());
        body
    };
    let url = "/api/tags/batch";
    for too_many in [
        json!({"apply": many}),
        json!({"remove_values": many}),
        json!({"remove": (0..51).collect::<Vec<_>>()}),
        json!({"apply": many[..30], "remove_values": many[30..]}),
    ] {
        let r = c.post(url, batch(too_many)).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST);
        assert_eq!(r.json()["error"], "at most 50 changes per batch");
    }
    let r = c.post(url, batch(json!({"apply": many[..50]}))).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    // Repeats do not count. Of a single-choice field, the last one stays.
    let mut again: Vec<Value> = one[..2].iter().cycle().take(500).cloned().collect();
    again.push(one[0].clone());
    let r = c.post(url, batch(json!({"apply": again}))).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    let tags = c
        .get(&format!("/api/storages/{sid}/tags?path=GameA"))
        .await
        .json();
    let tags = tags.as_array().unwrap();
    assert_eq!(tags.len(), 51);
    let single = tags.iter().find(|t| t["field_type_name"] == "one");
    assert_eq!(single.unwrap()["value"], "one 0");

    let query = |refs: &mut dyn Iterator<Item = &Value>| {
        let pair = |(i, r): (usize, &Value)| {
            let (ft, v) = (&r["field_type_id"], &r["field_value_id"]);
            format!(
                "filters%5B{i}%5D%5Bfield_type_id%5D={ft}&filters%5B{i}%5D%5Bfield_value_id%5D={v}"
            )
        };
        refs.enumerate().map(pair).collect::<Vec<_>>().join("&")
    };
    for url in [
        "/api/search?",
        "/api/search/facets?",
        "/api/search/facets?inherit=1&",
    ] {
        let r = c
            .get(&format!("{url}{}", query(&mut many[..21].iter())))
            .await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{url}");
        assert_eq!(r.json()["error"], "at most 20 filters");
        let twenty = c
            .get(&format!("{url}{}", query(&mut many[..20].iter())))
            .await;
        assert_eq!(twenty.status, StatusCode::OK, "{url}");
        assert!(twenty.body.len() > 50, "{url}");
        let repeated = query(&mut many[..20].iter().cycle().take(500));
        let repeated = c.get(&format!("{url}{repeated}")).await;
        assert_eq!(repeated.json(), twenty.json(), "{url}");
    }
}

/// Nothing is called that, so there is no need to look for it for minutes.
#[tokio::test]
async fn looking_for_a_very_long_name_takes_no_time() {
    let env = setup();
    let mut c = admin(&env).await;
    let body = json!({"name": "field"});
    let ft = c.post("/api/field-types", body).await.json()["id"]
        .as_i64()
        .unwrap();
    env.db
        .write_tx_sync(move |c| {
            for i in 0..2000 {
                let name = format!("{}{i}", "a".repeat(190));
                filetag_server::tags::create_value(c, ft, None, &name)?;
            }
            Ok(())
        })
        .unwrap();
    let start = std::time::Instant::now();
    for (len, found) in [(190, 50), (20_000, 0)] {
        let url = format!("/api/field-values/search?q={}", "a".repeat(len));
        let hits = c.get(&url).await.json();
        assert_eq!(hits.as_array().unwrap().len(), found, "{len}");
    }
    assert!(start.elapsed().as_secs() < 5, "{:?}", start.elapsed());
}

/// A deleted folder can be forgotten together with what was in it: the missing
/// items below it and nothing else, and never while it is there again.
#[tokio::test]
async fn forgetting_a_folder_with_what_is_below() {
    let env = setup();
    let lib = std::path::Path::new(&env.root);
    for f in ["A_/1.txt", "A_/Sub/2.txt", "AB/3.txt", "A_2/4.txt"] {
        std::fs::create_dir_all(lib.join(f).parent().unwrap()).unwrap();
        std::fs::write(lib.join(f), f).unwrap();
    }
    let mut a = admin(&env).await;
    let sid = storage(&mut a, &env.root).await;
    let scan = format!("/api/storages/{sid}/scan");
    a.post(&scan, json!({})).await;
    wait_scan(&mut a, sid).await;
    let topic = a.post("/api/field-types", json!({"name": "主題"})).await;
    let topic = topic.json()["id"].clone();
    let v = json!({"field_type_id": topic, "value": "v"});
    let v = a.post("/api/field-values", v).await.json()["id"].clone();
    let body = json!({"targets": [{"storage_id": sid, "path": "A_/Sub/2.txt"}],
        "apply": [{"field_type_id": topic, "field_value_id": v}]});
    let r = a.post("/api/tags/batch", body).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    for d in ["A_", "AB", "A_2"] {
        std::fs::remove_dir_all(lib.join(d)).unwrap();
    }
    a.post(&scan, json!({})).await;
    wait_scan(&mut a, sid).await;
    let list = a.get(&format!("/api/storages/{sid}/missing")).await.json();
    assert_eq!(list["total"], 8);
    let mut items = list["items"].as_array().unwrap().iter();
    let folder = items.find(|i| i["file"]["path"] == "A_/").unwrap();
    let id = folder["file"]["id"].clone();
    let forget = format!("/api/storages/{sid}/missing/forget");
    let all = json!({"ids": [id], "below": true});

    let ask = json!({"ids": [id], "below": true, "dry_run": true});
    let r = a.post(&forget, ask).await;
    assert_eq!((r.status, &r.json()["count"]), (StatusCode::OK, &json!(4)));
    // Back since the last scan: whatever is remembered about it stays.
    std::fs::create_dir_all(lib.join("A_/Sub")).unwrap();
    let r = a.post(&forget, all.clone()).await;
    assert_eq!(r.status, StatusCode::CONFLICT);
    std::fs::remove_dir_all(lib.join("A_")).unwrap();
    // Nor can one tell without the disk.
    let away = lib.with_extension("away");
    std::fs::rename(lib, &away).unwrap();
    let r = a.post(&forget, all.clone()).await;
    assert_eq!(r.status, StatusCode::CONFLICT);
    // Where it was mounted there is an empty folder.
    std::fs::create_dir(lib).unwrap();
    let r = a.post(&forget, all.clone()).await;
    assert_eq!(r.status, StatusCode::CONFLICT);
    std::fs::remove_dir(lib).unwrap();
    std::fs::rename(&away, lib).unwrap();
    let count = format!("/api/storages/{sid}/missing?count=1");
    assert_eq!(a.get(&count).await.json()["total"], 8);

    let r = a.post(&forget, all).await;
    assert_eq!((r.status, &r.json()["count"]), (StatusCode::OK, &json!(4)));
    let list = a.get(&format!("/api/storages/{sid}/missing")).await.json();
    let left = list["items"].as_array().unwrap().iter();
    let left: Vec<_> = left.map(|i| i["file"]["path"].as_str().unwrap()).collect();
    assert_eq!(left, ["AB/", "AB/3.txt", "A_2/", "A_2/4.txt"]);
    // Without the new field only the item itself goes.
    let mut items = list["items"].as_array().unwrap().iter();
    let folder = items.find(|i| i["file"]["path"] == "AB/").unwrap();
    let r = a
        .post(&forget, json!({"ids": [folder["file"]["id"]]}))
        .await;
    assert_eq!(r.json()["count"], 1);
    assert_eq!(a.get(&count).await.json()["total"], 3);
}

/// A folder may have moved to where no scan has been yet. What is in it is
/// there as soon as it is relinked, whether or not a scan can start.
#[tokio::test]
async fn a_relinked_folder_is_there_with_what_is_in_it() {
    let env = setup();
    let lib = std::path::Path::new(&env.root);
    std::fs::create_dir_all(lib.join("W/Alb/Sub")).unwrap();
    for f in ["W/Alb/1.txt", "W/Alb/2.txt", "W/Alb/Sub/3.txt"] {
        std::fs::write(lib.join(f), f).unwrap();
    }
    let mut a = admin(&env).await;
    let sid = storage(&mut a, &env.root).await;
    let scan = format!("/api/storages/{sid}/scan");
    a.post(&scan, json!({})).await;
    wait_scan(&mut a, sid).await;
    std::fs::create_dir(lib.join("V")).unwrap();
    std::fs::rename(lib.join("W/Alb"), lib.join("V/Album")).unwrap();
    std::fs::remove_file(lib.join("V/Album/2.txt")).unwrap();
    a.post(&scan, json!({"path": "W/"})).await;
    wait_scan(&mut a, sid).await;
    // Too deep for a scan from now on.
    let r = a
        .put(
            &format!("/api/storages/{sid}"),
            json!({"scan": {"max_depth": 0}}),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK);
    let missing = format!("/api/storages/{sid}/missing");
    let list = a.get(&missing).await.json();
    assert_eq!(list["total"], 5);
    let mut items = list["items"].as_array().unwrap().iter();
    let folder = items.find(|i| i["file"]["path"] == "W/Alb/").unwrap();
    let r = a
        .post(
            &format!("/api/files/{}/relink", folder["file"]["id"]),
            json!({"path": "V/Album/"}),
        )
        .await;
    assert_eq!(r.json()["count"], 5);
    let list = a.get(&missing).await.json();
    let left = list["items"].as_array().unwrap().iter();
    let left: Vec<_> = left.map(|i| i["file"]["path"].as_str().unwrap()).collect();
    assert_eq!(left, ["V/Album/2.txt"]);
}

/// The same if the browser is gone before the answer: a page is easily reloaded
/// while the folder is looked through.
#[tokio::test(flavor = "multi_thread")]
async fn relinking_goes_on_without_the_browser() {
    let env = setup();
    let lib = std::path::Path::new(&env.root);
    std::fs::create_dir_all(lib.join("W/Alb")).unwrap();
    for i in 0..3000 {
        std::fs::write(lib.join(format!("W/Alb/{i}.txt")), "").unwrap();
    }
    let mut a = admin(&env).await;
    let sid = storage(&mut a, &env.root).await;
    let scan = format!("/api/storages/{sid}/scan");
    a.post(&scan, json!({})).await;
    wait_scan(&mut a, sid).await;
    std::fs::create_dir(lib.join("V")).unwrap();
    std::fs::rename(lib.join("W/Alb"), lib.join("V/Album")).unwrap();
    a.post(&scan, json!({"path": "W/"})).await;
    wait_scan(&mut a, sid).await;
    let count = |of: &str| -> i64 {
        let sql = format!("SELECT COUNT(*) FROM files WHERE {of}");
        env.db
            .read_sync(|c| Ok(c.query_row(&sql, [], |r| r.get(0))?))
            .unwrap()
    };
    let id: i64 = env
        .db
        .read_sync(|c| {
            Ok(c.query_row("SELECT id FROM files WHERE path='W/Alb/'", [], |r| r.get(0))?)
        })
        .unwrap();
    let relink = format!("/api/files/{id}/relink");
    tokio::select! {
        biased;
        r = a.post(&relink, json!({"path": "V/Album/"})) => {
            assert_eq!(r.status, StatusCode::OK, "too quick to be left");
        }
        _ = async {
            while count("path='V/Album/'") == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        } => {}
    }
    for _ in 0..400 {
        if count("path_status='missing'") == 0 {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("{} are still missing", count("path_status='missing'"));
}
