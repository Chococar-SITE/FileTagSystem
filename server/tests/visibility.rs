//! Who sees what: listings, searches and counts must agree with the rules,
//! and a right on one folder must be usable on its own.

mod common;

use axum::http::StatusCode;
use common::*;
use serde_json::{json, Value};

struct World {
    env: Env,
    admin: Client,
    bob: Client,
    bob_id: i64,
    sid: i64,
}

/// A library with `GameA/art/`, `GameB/` and a user "bob" without any rights.
async fn world() -> World {
    let env = setup();
    let mut a = admin(&env).await;
    let sid = storage(&mut a, &env.root).await;
    let bob_id = a
        .post(
            "/api/users",
            json!({"username": "bob", "password": "password-1"}),
        )
        .await
        .json()["id"]
        .as_i64()
        .unwrap();
    let mut bob = Client::new(&env);
    bob.login("bob", "password-1").await;
    World {
        env,
        admin: a,
        bob,
        bob_id,
        sid,
    }
}

impl World {
    async fn rule(&mut self, path: Option<&str>, deny: bool) {
        let mut v = json!({"principal_type": "user", "principal_id": self.bob_id,
            "grant": {"read": true}, "is_deny": deny});
        let extra = match path {
            Some(p) => json!({"resource_type": "file", "storage_id": self.sid, "path": p}),
            None => json!({"resource_type": "storage", "resource_id": self.sid}),
        };
        v.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let r = self.admin.post("/api/permissions", v).await;
        assert_eq!(r.status, StatusCode::CREATED);
    }

    /// Tags `path` with a value of a fresh field; returns (field, value).
    async fn tag(&mut self, path: &str) -> (i64, i64) {
        let n = path.replace('/', "_");
        let ft = self
            .admin
            .post("/api/field-types", json!({ "name": format!("f{n}") }))
            .await
            .json()["id"]
            .as_i64()
            .unwrap();
        let v = self
            .admin
            .post(
                "/api/field-values",
                json!({"field_type_id": ft, "value": format!("v{n}")}),
            )
            .await
            .json()["id"]
            .as_i64()
            .unwrap();
        let r = self
            .admin
            .post(
                &format!("/api/storages/{}/tags", self.sid),
                json!({"path": path, "field_type_id": ft, "field_value_id": v}),
            )
            .await;
        assert_eq!(r.status, StatusCode::OK);
        (ft, v)
    }

    async fn bob_lists(&mut self, dir: &str) -> Vec<String> {
        let r = self
            .bob
            .get(&format!("/api/files?storage_id={}&path={dir}", self.sid))
            .await;
        assert_eq!(r.status, StatusCode::OK, "{dir}");
        names(&r.json()["entries"])
    }
}

fn filter(ft: i64, v: i64) -> String {
    format!("filters%5B0%5D%5Bfield_type_id%5D={ft}&filters%5B0%5D%5Bfield_value_id%5D={v}")
}

fn names(list: &Value) -> Vec<String> {
    list.as_array()
        .unwrap()
        .iter()
        .map(|e| e["path"].as_str().unwrap().to_string())
        .collect()
}

/// A denied folder is not even named in its parent's listing.
#[tokio::test]
async fn denied_children_are_left_out_of_listings() {
    let mut w = world().await;
    w.tag("GameA/").await;
    w.rule(None, false).await;
    assert_eq!(w.bob_lists("").await, ["GameA/", "GameB/"]);
    w.rule(Some("GameA/"), true).await;
    assert_eq!(w.bob_lists("").await, ["GameB/"]);
}

/// "Let Bob read this one folder" works without any right on the storage: he
/// can walk to it, and sees nothing else on the way.
#[tokio::test]
async fn a_right_on_one_folder_is_reachable() {
    let mut w = world().await;
    assert_eq!(w.bob.get("/api/storages").await.json(), json!([]));
    w.tag("GameA/").await;
    let (ft, v) = w.tag("GameA/art/").await;
    w.rule(Some("GameA/art/"), false).await;

    let st = w.bob.get("/api/storages").await.json();
    assert_eq!(st[0]["id"], w.sid);
    assert_eq!(w.bob_lists("").await, ["GameA/"]);
    let r = w
        .bob
        .get(&format!("/api/files?storage_id={}&path=", w.sid))
        .await
        .json();
    let on_the_way = &r["entries"][0];
    assert_eq!(on_the_way["tags"], json!([]), "on the way: name only");
    assert_eq!(on_the_way["id"], json!(null));
    assert_eq!(on_the_way["modified_at_fs"], json!(null));
    assert_eq!(w.bob_lists("GameA/").await, ["GameA/art/"]);
    assert_eq!(w.bob_lists("GameA/art/").await, ["GameA/art/pic.png"]);
    for denied in ["GameB/", "GameB"] {
        let r = w
            .bob
            .get(&format!("/api/files?storage_id={}&path={denied}", w.sid))
            .await;
        assert_eq!(r.status, StatusCode::FORBIDDEN);
    }
    // search finds it, with and without naming the storage
    for scope in [String::new(), format!("&storage_id={}", w.sid)] {
        let r = w
            .bob
            .get(&format!("/api/search?{}{scope}", filter(ft, v)))
            .await;
        assert_eq!(r.status, StatusCode::OK, "{scope}");
        assert_eq!(names(&r.json()["results"]), ["GameA/art/"]);
        let facets = w
            .bob
            .get(&format!("/api/search/facets?x=1{scope}"))
            .await
            .json();
        assert_eq!(
            facets["fields"].as_array().unwrap().len(),
            1,
            "only his folder counts"
        );
    }
    // a denied folder inside does not open the way
    let mut w = world().await;
    w.rule(Some("GameA/art/"), true).await;
    assert_eq!(w.bob.get("/api/storages").await.json(), json!([]));
}

/// The listing tells the UI what the caller may do there.
#[tokio::test]
async fn listings_carry_the_callers_rights() {
    let mut w = world().await;
    w.rule(None, false).await;
    let url = format!("/api/files?storage_id={}&path=", w.sid);
    let can = w.bob.get(&url).await.json()["can"].clone();
    assert_eq!(
        (&can["read"], &can["write_meta"]),
        (&json!(true), &json!(false))
    );
    let can = w.admin.get(&url).await.json()["can"].clone();
    assert_eq!(
        (&can["manage"], &can["write_meta"]),
        (&json!(true), &json!(true))
    );
    assert_eq!(w.bob.get("/api/auth/me").await.json()["can_manage"], false);
    assert_eq!(w.admin.get("/api/auth/me").await.json()["can_manage"], true);
}

/// A folder's picture is the first image that can be shown: not one the caller
/// may not see, and not one the server cannot decode.
#[tokio::test]
async fn the_cover_is_the_first_image_that_can_be_shown() {
    let mut w = world().await;
    let dir = std::path::Path::new(&w.env.root).join("GameB");
    std::fs::write(dir.join("1.avif"), b"only browsers show these").unwrap();
    std::fs::write(dir.join("2.png"), png(300, 300)).unwrap();
    std::fs::write(dir.join("3.png"), png(20, 10)).unwrap();
    w.tag("GameB/2.png").await;
    w.rule(None, false).await;
    w.rule(Some("GameB/2.png"), true).await;
    let url = format!("/api/storages/{}/thumbnail?path=GameB/", w.sid);
    for (c, want) in [(&mut w.admin, (256, 256)), (&mut w.bob, (20, 10))] {
        let r = c.get(&url).await;
        assert_eq!(r.status, StatusCode::OK);
        let img = image::load_from_memory(&r.body).unwrap();
        assert_eq!((img.width(), img.height()), want);
    }
}

/// Missing items of a folder that is off limits are neither listed nor counted.
#[tokio::test]
async fn missing_items_respect_the_rules() {
    let mut w = world().await;
    let sid = w.sid;
    w.env
        .db
        .write_sync(|c| {
            for p in ["GameA/lost.txt", "GameB/lost.txt"] {
                c.execute(
                    "INSERT INTO files(storage_id,path,is_dir,path_status) VALUES (?,?,FALSE,'missing')",
                    filetag_server::db::params![sid, p],
                )?;
            }
            Ok(())
        })
        .unwrap();
    w.rule(None, false).await;
    w.rule(Some("GameA/"), true).await;
    let m = w
        .bob
        .get(&format!("/api/storages/{sid}/missing"))
        .await
        .json();
    assert_eq!(m["total"], 1);
    assert_eq!(m["items"][0]["file"]["path"], "GameB/lost.txt");
    let n = w
        .bob
        .get(&format!("/api/storages/{sid}/missing?count=1"))
        .await
        .json();
    assert_eq!((&n["total"], &n["items"]), (&json!(1), &json!([])));
}

/// Files that nobody tagged are found by name, but no hint of those that one
/// may not read: neither a name nor that there are more.
#[tokio::test]
async fn names_are_found_by_who_may_read_them() {
    let mut w = world().await;
    let sid = w.sid;
    let paths = [
        "GameA/Secret Plan.txt",
        "GameB/secret plan.txt",
        "GameB/secret 100%.txt",
        "GameB/計畫_É.txt",
        "GameB/plan/",
        "GameB/plan/notes.txt",
        "GameC/plan secret.txt",
        "GameB/σας.txt",
    ];
    let insert = "INSERT INTO files(storage_id,path,is_dir) VALUES (?,?,?)";
    w.env
        .db
        .write_sync(|c| {
            for p in paths {
                c.insert(
                    insert,
                    filetag_server::db::params![sid, p, p.ends_with('/')],
                )?;
            }
            // More than a search skips when they turn out to be hidden.
            c.execute_many(
                &format!("INSERT INTO files(storage_id,path,is_dir) VALUES ({sid},?,FALSE)"),
                (0..11_000).map(|i| [format!("GameA/{i}.png")]),
            )?;
            Ok(())
        })
        .unwrap();
    w.rule(Some("GameB/"), false).await;
    let url =
        |name: &str, more: &str| format!("/api/search?name={}{more}", filetag_shared::enc(name));
    for (name, all, readable) in [
        ("PLAN secret", vec![0, 1, 6], vec![1]),
        ("plan", vec![0, 1, 4, 6], vec![1, 4]),
        ("畫", vec![3], vec![3]),
        ("計畫_é", vec![3], vec![3]),
        ("%", vec![2], vec![2]),
        ("_", vec![3], vec![3]),
        ("\"\\'", vec![], vec![]),
        ("GameA", vec![], vec![]),
        ("ΣΑΣ σασ", vec![7], vec![7]),
    ] {
        for (who, want) in [(&mut w.admin, all), (&mut w.bob, readable)] {
            for more in ["", "&inherit=1", &format!("&storage_id={sid}")] {
                let r = who.get(&url(name, more)).await.json();
                let want: Vec<_> = want.iter().map(|i| paths[*i]).collect();
                assert_eq!(names(&r["results"]), want, "{name} {more}");
            }
        }
    }
    let r = w.bob.get(&url("secret plan", "&limit=1")).await.json();
    assert_eq!(names(&r["results"]), [paths[1]]);
    assert_eq!(r["next_cursor"], Value::Null, "GameC/ is not for bob");
    for more in ["", "&inherit=1"] {
        let r = w.bob.get(&url("png", more)).await.json();
        assert_eq!(r, json!({"results": [], "next_cursor": null}));
    }

    // Together with tags, which are counted for what bob may read.
    for path in &paths[..4] {
        std::fs::write(std::path::Path::new(&w.env.root).join(path), "").unwrap();
    }
    let (ft, v) = w.tag(paths[1]).await;
    for path in [paths[0], paths[2], paths[3]] {
        let body = json!({"path": path, "field_type_id": ft, "field_value_id": v});
        let r = w
            .admin
            .post(&format!("/api/storages/{sid}/tags"), body)
            .await;
        assert_eq!(r.status, StatusCode::OK);
    }
    let r = w
        .bob
        .get(&url("secret", &format!("&{}", filter(ft, v))))
        .await;
    assert_eq!(names(&r.json()["results"]), [paths[1], paths[2]]);
    for more in ["", "&inherit=1"] {
        let facets = url("secret", more).replace("search?", "search/facets?");
        let r = w.bob.get(&facets).await.json();
        assert_eq!(r["fields"][0]["values"][0]["count"], 2, "{r}");
    }

    for name in [&*"a".repeat(101), " "] {
        let r = w.bob.get(&url(name, "")).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{name:?}");
    }
    for name in [&*"舟".repeat(100), "a\0b"] {
        let r = w.bob.get(&url(name, "")).await;
        assert_eq!(names(&r.json()["results"]), [""; 0]);
    }
}

/// When everything on a page of hits is off limits, the search goes on to the
/// next page instead of reporting "nothing found".
#[tokio::test]
async fn searches_skip_past_unreadable_pages() {
    let mut w = world().await;
    let (ft, v) = w.tag("GameB/").await;
    let sid = w.sid;
    w.env
        .db
        .write_sync(|c| {
            for i in 0..30 {
                let p = if i < 25 {
                    format!("GameA/{i}.txt")
                } else {
                    format!("GameB/{i}.txt")
                };
                let id = c.insert(
                    "INSERT INTO files(storage_id,path,is_dir) VALUES (?,?,FALSE)",
                    filetag_server::db::params![sid, p],
                )?;
                c.execute(
                    "INSERT INTO file_fields(file_id,field_type_id,field_value_id) VALUES (?,?,?)",
                    [id, ft, v],
                )?;
            }
            Ok(())
        })
        .unwrap();
    w.rule(Some("GameB/"), false).await;
    let mut found = Vec::new();
    let mut cursor = 0;
    loop {
        let r = w
            .bob
            .get(&format!(
                "/api/search?{}&limit=5&cursor={cursor}",
                filter(ft, v)
            ))
            .await
            .json();
        let page = names(&r["results"]);
        assert!(!page.is_empty(), "no empty page while more may follow");
        found.extend(page);
        match r["next_cursor"].as_i64() {
            Some(c) => cursor = c,
            None => break,
        }
    }
    assert_eq!(found.len(), 6);
}

/// "There is more" is said only of what the caller may see: after more hidden
/// hits than one search goes through, it would tell how many those are.
#[tokio::test]
async fn a_search_does_not_tell_of_more_that_is_hidden() {
    let mut w = world().await;
    let (ft, v) = w.tag("GameB/").await;
    let sid = w.sid;
    let tag = |c: &filetag_server::db::Connection, under: &str| {
        c.execute(
            "INSERT INTO file_fields(file_id,field_type_id,field_value_id)
             SELECT id, ?, ? FROM files WHERE storage_id = ? AND substr(path, 1, 6) = ?
             ON CONFLICT DO NOTHING",
            filetag_server::db::params![ft, v, sid, under],
        )
    };
    w.env
        .db
        .write_sync(|c| {
            c.execute_many(
                &format!("INSERT INTO files(storage_id,path,is_dir) VALUES ({sid},?,FALSE)"),
                (0..10_600).map(|i| [format!("GameA/{i}.txt")]),
            )?;
            tag(c, "GameA/")?;
            Ok(())
        })
        .unwrap();
    let search = |more: &str| format!("/api/search?{}{more}", filter(ft, v));
    for more in [
        "",
        "&inherit=1",
        "&limit=500",
        &format!("&storage_id={sid}"),
    ] {
        let r = w.admin.get(&search(more)).await.json();
        assert!(r["next_cursor"].is_i64(), "{more}: there is more for admin");
    }
    // Nothing is for bob, ...
    for more in ["", "&inherit=1", "&limit=500"] {
        let r = w.bob.get(&search(more)).await.json();
        assert_eq!(r, json!({"results": [], "next_cursor": null}), "{more}");
    }
    // ... or one item before all that is hidden, ...
    w.rule(Some("GameB/"), false).await;
    for more in ["", "&inherit=1", &format!("&storage_id={sid}")] {
        let r = w.bob.get(&search(more)).await.json();
        assert_eq!(names(&r["results"]), ["GameB/"], "{more}");
        assert_eq!(r["next_cursor"], Value::Null, "{more}");
    }
    // ... or one after it as well, which is then found on the next page.
    w.env
        .db
        .write_sync(|c| {
            c.execute(
                "INSERT INTO files(storage_id,path,is_dir) VALUES (?,'GameB/last.txt',FALSE)",
                [sid],
            )?;
            tag(c, "GameB/")?;
            Ok(())
        })
        .unwrap();
    for more in ["", "&inherit=1"] {
        let r = w.bob.get(&search(more)).await.json();
        assert_eq!(names(&r["results"]), ["GameB/"], "{more}");
        let cursor = r["next_cursor"].as_i64().expect("more for bob");
        let next = format!("{more}&cursor={cursor}");
        let r = w.bob.get(&search(&next)).await.json();
        assert_eq!(names(&r["results"]), ["GameB/last.txt"], "{more}");
        assert_eq!(r["next_cursor"], Value::Null, "{more}");
    }
}

/// A scan elsewhere is no news to someone who may not see that place; a scan
/// of their own folder they can also stop.
#[tokio::test]
async fn scans_are_shown_and_stopped_by_who_may_see_and_manage_the_folder() {
    let mut w = world().await;
    let sid = w.sid;
    let rule = json!({"principal_type": "user", "principal_id": w.bob_id,
        "grant": {"read": true, "manage": true}, "resource_type": "file",
        "storage_id": sid, "path": "GameB/"});
    let r = w.admin.post("/api/permissions", rule).await;
    assert_eq!(r.status, StatusCode::CREATED);
    let scan = format!("/api/storages/{sid}/scan");
    let cancel = format!("{scan}/cancel");
    let status = format!("/api/storages/{sid}/status");
    let jobs = w.env.state.jobs.clone();
    let finished = async || {
        while jobs.is_running(sid) {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    };

    let r = w.admin.post(&scan, json!({"path": "GameA/art"})).await;
    assert_eq!(r.status, StatusCode::ACCEPTED);
    finished().await;
    assert_eq!(w.admin.get(&status).await.json()["path"], "GameA/art/");
    let st = w.bob.get(&status).await.json();
    assert_eq!((&st["state"], &st["path"]), (&json!("done"), &json!("")));
    assert_eq!(st["processed"], 0);
    assert_eq!(
        w.bob.post(&cancel, json!({})).await.status,
        StatusCode::FORBIDDEN
    );

    // He sees the root, but only as the way to his folder: of a scan of
    // everything he is not told how much there is.
    let r = w.admin.post(&scan, json!({})).await;
    assert_eq!(r.status, StatusCode::ACCEPTED);
    finished().await;
    let st = w.admin.get(&status).await.json();
    assert!(st["processed"].as_i64().unwrap() > 0 && st["started_at"].is_string());
    let hidden = json!({"state": "done", "phase": "done", "processed": 0, "path": "", "unread": 0});
    assert_eq!(w.bob.get(&status).await.json(), hidden);
    // Who may manage it is told, though not allowed to read it.
    let carol = json!({"username": "carol", "password": "password-1"});
    let carol = w.admin.post("/api/users", carol).await.json()["id"].clone();
    let rule = json!({"principal_type": "user", "principal_id": carol,
        "grant": {"manage": true}, "resource_type": "storage", "resource_id": sid});
    let r = w.admin.post("/api/permissions", rule).await;
    assert_eq!(r.status, StatusCode::CREATED);
    let rule = json!({"principal_type": "user", "principal_id": carol,
        "grant": {"read": true}, "resource_type": "file", "storage_id": sid, "path": "GameB/"});
    let r = w.admin.post("/api/permissions", rule).await;
    assert_eq!(r.status, StatusCode::CREATED);
    let mut c = Client::new(&w.env);
    c.login("carol", "password-1").await;
    assert_eq!(c.get(&status).await.json(), st);

    // Something to do for the scan, so that it is still running.
    for i in 0..3000 {
        std::fs::write(format!("{}/GameB/{i}", w.env.root), b"").unwrap();
    }
    let r = w.bob.post(&scan, json!({"path": "GameB"})).await;
    assert_eq!(r.status, StatusCode::ACCEPTED);
    assert_eq!(w.bob.get(&status).await.json()["path"], "GameB/");
    let r = w.bob.post(&cancel, json!({})).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    assert_eq!(w.bob.get(&status).await.json()["state"], "cancelled");
}

/// How often a value is used says something about items the caller may not
/// read, so only who manages the classification is told.
#[tokio::test]
async fn usage_counts_are_for_managers() {
    let mut w = world().await;
    let (ft, v) = w.tag("GameA/").await;
    let tree = format!("/api/field-types/{ft}/tree");
    let cleanup = [
        format!("/api/field-values/{v}/usage"),
        format!("/api/field-types/{ft}/unused"),
    ];
    for url in &cleanup {
        assert_eq!(w.bob.get(url).await.status, StatusCode::FORBIDDEN, "{url}");
        assert_eq!(w.admin.get(url).await.status, StatusCode::OK, "{url}");
    }
    let node = w.bob.get(&tree).await.json()[0].clone();
    assert_eq!(node["value"], "vGameA_");
    assert_eq!((node.get("direct"), node.get("subtree")), (None, None));
    let node = w.admin.get(&tree).await.json()[0].clone();
    assert_eq!((&node["direct"], &node["subtree"]), (&json!(1), &json!(1)));

    let r = json!({"principal_type": "user", "principal_id": w.bob_id,
        "resource_type": "system", "grant": {"manage": true}});
    let r = w.admin.post("/api/permissions", r).await;
    assert_eq!(r.status, StatusCode::CREATED);
    assert_eq!(w.bob.get(&cleanup[0]).await.json()["subtree"], 1);
    assert_eq!(w.bob.get(&tree).await.json()[0]["subtree"], 1);
}

/// A search still finds what the last scan did not, and says so.
#[tokio::test]
async fn searches_tell_missing_items_apart() {
    let mut w = world().await;
    let (ft, v) = w.tag("GameA/").await;
    let r = w
        .admin
        .post(
            &format!("/api/storages/{}/tags", w.sid),
            json!({"path": "GameB/", "field_type_id": ft, "field_value_id": v}),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK);
    w.env
        .db
        .write_sync(|c| {
            c.execute(
                "UPDATE files SET path_status='missing' WHERE path='GameA/'",
                [],
            )?;
            Ok(())
        })
        .unwrap();
    for inherit in ["", "&inherit=1"] {
        let url = format!("/api/search?{}{inherit}", filter(ft, v));
        let r = w.admin.get(&url).await.json();
        let found: Vec<_> = r["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| (r["path"].as_str().unwrap(), r.get("missing")))
            .collect();
        assert_eq!(found, [("GameA/", Some(&json!(true))), ("GameB/", None)]);
    }
}

/// A value that moves and gets a new name at once has to fit in where it goes,
/// not where it was.
#[tokio::test]
async fn a_value_is_renamed_for_its_new_place() {
    let mut w = world().await;
    let (ft, old) = w.tag("GameA/").await;
    let mut ids = Vec::new();
    for (parent, value) in [
        (None, "new"),
        (Some(old), "a"),
        (Some(old), "b"),
        (None, "a"),
    ] {
        let r = json!({"field_type_id": ft, "parent_id": parent, "value": value});
        let r = w.admin.post("/api/field-values", r).await;
        assert_eq!(r.status, StatusCode::CREATED);
        ids.push(r.json()["id"].as_i64().unwrap());
    }
    let (new, a) = (ids[0], ids[1]);
    let url = format!("/api/field-values/{a}");
    let mut put = async |parent: Option<i64>, value: &str| {
        let r = json!({"value": value, "reparent": true, "parent_id": parent});
        let r = w.admin.put(&url, r).await;
        (r.status, r.json())
    };
    // "b" is taken where it was, "a" where it goes.
    assert_eq!(put(None, "A").await.0, StatusCode::CONFLICT);
    assert_eq!(put(Some(new), " ").await.0, StatusCode::BAD_REQUEST);
    let (status, v) = put(Some(new), "b").await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!((&v["value"], &v["parent_id"]), (&json!("b"), &json!(new)));
    let (status, v) = put(None, "c").await;
    assert_eq!(status, StatusCode::OK, "{v}");
    // Staying where it is, it still gets its name.
    assert_eq!(put(None, "new").await.0, StatusCode::CONFLICT);
    assert_eq!(put(None, "d").await.1["value"], "d");
}

/// Nor does a chosen cover the caller may not see leave the folder without one.
#[tokio::test]
async fn an_unreadable_cover_is_replaced() {
    let mut w = world().await;
    let dir = std::path::Path::new(&w.env.root);
    std::fs::write(dir.join("GameA/art/secret.png"), png(300, 300)).unwrap();
    std::fs::write(dir.join("GameB/z.png"), png(20, 10)).unwrap();
    w.rule(None, false).await;
    w.rule(Some("GameA/"), true).await;
    let cover = format!("/api/storages/{}/cover", w.sid);
    let chosen = json!({"folder": "GameB", "image": "GameA/art/secret.png"});
    let r = w.admin.put(&cover, chosen).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    let url = format!("/api/storages/{}/thumbnail?path=GameB/", w.sid);
    for (c, want) in [(&mut w.admin, (256, 256)), (&mut w.bob, (20, 10))] {
        let r = c.get(&url).await;
        assert_eq!(r.status, StatusCode::OK);
        let img = image::load_from_memory(&r.body).unwrap();
        assert_eq!((img.width(), img.height()), want);
    }
}

/// Each entry says whether the caller may tag it: the rules on the item
/// count, not those on the folder being listed.
#[tokio::test]
async fn entries_say_what_can_be_tagged() {
    let mut w = world().await;
    w.rule(None, false).await;
    for (path, deny) in [("GameA/", false), ("GameA/art/pic.png", true)] {
        let rule = json!({"principal_type": "user", "principal_id": w.bob_id,
            "resource_type": "file", "storage_id": w.sid, "path": path,
            "grant": {"write_meta": true}, "is_deny": deny});
        let r = w.admin.post("/api/permissions", rule).await;
        assert_eq!(r.status, StatusCode::CREATED);
    }
    for (dir, folder, entry) in [
        ("", false, "GameA/"),
        ("GameA/", true, "GameA/art/"),
        ("GameA/art/", true, "GameA/art/pic.png"),
    ] {
        let url = format!("/api/files?storage_id={}&path={dir}", w.sid);
        let l = w.bob.get(&url).await.json();
        assert_eq!(l["can"]["write_meta"], folder, "{dir}");
        let entries = l["entries"].as_array().unwrap();
        let e = entries.iter().find(|e| e["path"] == entry).unwrap();
        assert_eq!(e["can_tag"], !entry.ends_with(".png"), "{entry}");
    }
    // A folder that is only on the way to one he may read is not his to tag.
    w.rule(Some("GameA/"), true).await;
    w.rule(Some("GameA/art/"), false).await;
    let url = format!("/api/files?storage_id={}&path=", w.sid);
    let l = w.bob.get(&url).await.json();
    let entries = l["entries"].as_array().unwrap();
    let e = entries.iter().find(|e| e["path"] == "GameA/").unwrap();
    assert_eq!(e["can_tag"], false);
    let tag = json!({"path": "GameA/", "field_type_id": 1, "field_value_id": 1});
    let r = w
        .bob
        .post(&format!("/api/storages/{}/tags", w.sid), tag)
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
}

/// The same for a chosen cover that is a link into a folder that is off limits.
#[cfg(unix)]
#[tokio::test]
async fn a_cover_behind_a_link_is_replaced() {
    let mut w = world().await;
    let dir = std::path::PathBuf::from(&w.env.root);
    std::fs::write(dir.join("GameA/art/secret.png"), png(300, 300)).unwrap();
    std::os::unix::fs::symlink("../GameA/art/secret.png", dir.join("GameB/a.png")).unwrap();
    std::fs::write(dir.join("GameB/z.png"), png(20, 10)).unwrap();
    w.rule(None, false).await;
    w.rule(Some("GameA/"), true).await;
    let cover = format!("/api/storages/{}/cover", w.sid);
    let chosen = json!({"folder": "GameB", "image": "GameB/a.png"});
    let r = w.admin.put(&cover, chosen).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    let url = format!("/api/storages/{}/thumbnail?path=GameB/", w.sid);
    for (c, want) in [(&mut w.admin, (256, 256)), (&mut w.bob, (20, 10))] {
        let r = c.get(&url).await;
        assert_eq!(r.status, StatusCode::OK);
        let img = image::load_from_memory(&r.body).unwrap();
        assert_eq!((img.width(), img.height()), want);
    }
}
