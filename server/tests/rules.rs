//! Rules that tag items by their names (§5.13): people's tags come first, and
//! nobody sets or learns of tags where they may not.

mod common;

use axum::http::StatusCode;
use common::*;
use serde_json::{json, Value};

struct World {
    env: Env,
    admin: Client,
    sid: i64,
    /// A field with one value (`x`, `y`) and one with several (`m`, `n`).
    x: i64,
    y: i64,
    m: i64,
    n: i64,
}

async fn world_of(env: Env) -> World {
    let mut a = admin(&env).await;
    let sid = storage(&mut a, &env.root).await;
    env.db
        .write_sync(|c| {
            Ok(c.execute_batch(
                "INSERT INTO field_types(id,name,allow_multi) VALUES (101,'one',FALSE),(102,'many',TRUE);
                 INSERT INTO field_values(id,field_type_id,value,path) VALUES
                   (201,101,'x','/201/'),(202,101,'y','/202/'),(203,102,'m','/203/'),(204,102,'n','/204/');",
            )?)
        })
        .unwrap();
    World {
        env,
        admin: a,
        sid,
        x: 201,
        y: 202,
        m: 203,
        n: 204,
    }
}

async fn world() -> World {
    world_of(setup()).await
}

/// Files and folders whose name contains `text`, in every storage.
fn rule(text: &str, value: i64) -> Value {
    json!({"files": true, "folders": true, "test": "contains", "text": text, "field_value_id": value})
}

impl World {
    async fn scan(&self) {
        self.scan_at("").await
    }

    /// Scans the folder `path` and what is in it.
    async fn scan_at(&self, path: &str) {
        // stamps have microsecond resolution; make each scan strictly later
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        let mut a = admin(&self.env).await;
        let uri = format!("/api/storages/{}/scan", self.sid);
        let r = a.post(&uri, json!({"path": path})).await;
        assert_eq!(r.status, StatusCode::ACCEPTED);
        while self.env.state.jobs.is_running(self.sid) {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }

    async fn add(&mut self, rule: Value) -> i64 {
        let r = self.admin.post("/api/tag-rules", rule).await;
        assert_eq!(r.status, StatusCode::CREATED, "{}", r.json());
        r.json()["id"].as_i64().unwrap()
    }

    async fn apply(&mut self, id: i64) -> Value {
        let uri = format!("/api/tag-rules/{id}/apply");
        self.admin.post(&uri, json!({})).await.json()["count"].clone()
    }

    /// Paths and values set on them, in order.
    fn tags(&self) -> Vec<(String, i64)> {
        let all = self.env.db.read_sync(|c| {
            let mut st = c.prepare(
                "SELECT f.path, t.field_value_id FROM file_fields t JOIN files f ON f.id=t.file_id
                 ORDER BY 1, 2",
            )?;
            let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        });
        all.unwrap()
    }

    async fn tag(&mut self, path: &str, value: i64, method: &str) {
        let target = json!({"storage_id": self.sid, "path": path});
        let field = if value < 203 { 101 } else { 102 };
        let body = json!({"targets": [target],
            method: [{"field_type_id": field, "field_value_id": value}]});
        let r = self.admin.post("/api/tags/batch", body).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT);
    }

    /// Says that what was at `old` is now at `new`.
    async fn relink(&mut self, old: &str, new: &str) -> StatusCode {
        let missing = format!("/api/storages/{}/missing", self.sid);
        let list = self.admin.get(&missing).await.json();
        let mut items = list["items"].as_array().unwrap().iter();
        let item = items.find(|i| i["file"]["path"] == old).unwrap();
        let uri = format!("/api/files/{}/relink", item["file"]["id"]);
        self.admin.post(&uri, json!({"path": new})).await.status
    }

    fn write(&self, path: &str) {
        let path = std::path::Path::new(&self.env.root).join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"x").unwrap();
    }

    /// "bob", who may manage tags, and has these rights on `path`.
    async fn bob(&mut self, path: &str, grant: Value) -> (Client, i64) {
        let new = json!({"username": "bob", "password": "password-1"});
        let id = self.admin.post("/api/users", new).await.json()["id"].clone();
        let id = id.as_i64().unwrap();
        self.grant(id, path, grant, false).await;
        let v = json!({"principal_type": "user", "principal_id": id,
            "resource_type": "system", "grant": {"manage": true}});
        let r = self.admin.post("/api/permissions", v).await;
        assert_eq!(r.status, StatusCode::CREATED);
        let mut bob = Client::new(&self.env);
        bob.login("bob", "password-1").await;
        (bob, id)
    }

    async fn grant(&mut self, id: i64, path: &str, grant: Value, deny: bool) {
        let v = json!({"principal_type": "user", "principal_id": id, "is_deny": deny,
            "resource_type": "file", "storage_id": self.sid, "path": path, "grant": grant});
        let r = self.admin.post("/api/permissions", v).await;
        assert_eq!(r.status, StatusCode::CREATED);
    }

    fn audited(&self, action: &str) -> Vec<(Option<i64>, Value)> {
        let all = self.env.db.read_sync(|c| {
            let mut st =
                c.prepare("SELECT user_id, detail FROM audit_log WHERE action=? ORDER BY id")?;
            let rows = st.query_map([action], |r| {
                let detail: String = r.get(1)?;
                Ok((r.get(0)?, serde_json::from_str(&detail).unwrap()))
            })?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        });
        all.unwrap()
    }
}

fn set(tags: &[(&str, i64)]) -> Vec<(String, i64)> {
    tags.iter().map(|(p, v)| (p.to_string(), *v)).collect()
}

#[tokio::test]
async fn a_scan_tags_what_is_new_and_leaves_what_people_did() {
    let mut w = world().await;
    let png = json!({"storage_id": w.sid, "folder": "GameA", "files": true, "folders": false,
        "test": "extension", "text": " .PNG,Jpg", "field_value_id": w.x});
    let id = w.add(png).await;
    w.write("other.png");
    w.scan().await;
    assert_eq!(w.tags(), set(&[("GameA/art/pic.png", w.x)]));
    let done = json!({"count": 1, "rules": [id]});
    assert_eq!(w.audited("tag.rule"), [(None, done)]);

    // Taken off: only the button brings it back.
    w.tag("GameA/art/pic.png", w.x, "remove_values").await;
    w.scan().await;
    assert_eq!(w.tags(), []);
    // A new name is a new item.
    let at = |p: &str| std::path::Path::new(&w.env.root).join(p);
    std::fs::rename(at("GameA/readme.txt"), at("GameA/readme.jpg")).unwrap();
    w.scan().await;
    assert_eq!(w.tags(), set(&[("GameA/readme.jpg", w.x)]));
    assert_eq!(w.apply(id).await, 1);
    let both = set(&[("GameA/art/pic.png", w.x), ("GameA/readme.jpg", w.x)]);
    assert_eq!(w.tags(), both);
    assert_eq!(w.apply(id).await, 0);
    assert_eq!(w.audited("tag.rule").len(), 3);

    // Its tags stay when it goes.
    let uri = format!("/api/tag-rules/{id}");
    assert_eq!(w.admin.delete(&uri).await.status, StatusCode::NO_CONTENT);
    w.scan().await;
    assert_eq!(w.tags(), both);
    assert_eq!(w.admin.get("/api/tag-rules").await.json(), json!([]));
    // An old page must not come upon the next rule.
    assert_ne!(w.add(rule("x", w.x)).await, id);
    let made = &w.audited("tag_rule.create")[0].1;
    assert_eq!(made["text"], "PNG, Jpg");
    assert_eq!(made["folder"], "GameA/");
    assert_eq!(made["value"], "x");
    assert_eq!(w.audited("tag_rule.delete")[0].1, *made);
}

/// Neither a value on the item nor one from the folders above gives way, also
/// not by being hidden behind one of the item's own.
#[tokio::test]
async fn a_rule_fills_only_what_is_empty() {
    let mut w = world().await;
    w.scan().await;
    w.tag("GameA/", w.y, "apply").await;
    w.tag("GameA/", w.m, "apply").await;
    w.tag("GameB/", w.m, "apply").await;
    let (x, n) = (rule("Game", w.x), rule("Game", w.n));
    let seen = w.admin.post("/api/tag-rules/preview", x.clone()).await;
    let first = |paths: &[&str]| -> Vec<Value> {
        let shown = paths.iter().map(|p| json!({"storage": "main", "path": p}));
        shown.collect()
    };
    let want = json!({"count": 2, "new": 1, "first": first(&["GameA/", "GameB/"])});
    assert_eq!(seen.json(), want);
    assert_eq!(w.tags().len(), 3, "it is only a preview");
    let (x, n) = (w.add(x).await, w.add(n).await);
    assert_eq!(w.apply(x).await, 1);
    assert_eq!(w.apply(n).await, 2);
    // The folders pass both on.
    let a = w.add(rule("a", w.x)).await;
    let m = w.add(rule("pic", w.m)).await;
    assert_eq!((w.apply(a).await, w.apply(m).await), (json!(0), json!(0)));
    let want = [
        ("GameA/", w.y),
        ("GameA/", w.m),
        ("GameA/", w.n),
        ("GameB/", w.x),
        ("GameB/", w.m),
        ("GameB/", w.n),
    ];
    assert_eq!(w.tags(), set(&want));

    // The same in one scan: the folder comes first, and the older rule.
    w.write("New/a new one.txt");
    w.add(rule("new", w.y)).await;
    w.add(rule("new", w.x)).await;
    w.scan().await;
    let new = |t: &(String, i64)| t.0.starts_with("New/");
    let new: Vec<_> = w.tags().into_iter().filter(new).collect();
    assert_eq!(new, set(&[("New/", w.y)]));
}

#[tokio::test]
async fn a_rule_acts_with_the_rights_of_its_author() {
    let mut w = world().await;
    w.scan().await;
    let tag = json!({"read": true, "write_meta": true});
    let (mut bob, id) = w.bob("GameA/", tag.clone()).await;
    // Everything, as far as bob may tag it.
    let all = rule("a", w.x);
    let seen = bob.post("/api/tag-rules/preview", all.clone()).await.json();
    let first =
        ["GameA/", "GameA/art/", "GameA/readme.txt"].map(|p| json!({"storage": "main", "path": p}));
    assert_eq!(seen, json!({"count": 3, "new": 1, "first": first}));
    // Only what may be tagged can be the place of a rule.
    for (path, status) in [
        ("GameB/", 403),
        ("Nowhere/", 403),
        ("", 403),
        ("GameA/readme.txt", 400),
    ] {
        let mut at = rule("a", w.x);
        at["storage_id"] = json!(w.sid);
        at["folder"] = json!(path);
        for uri in ["/api/tag-rules", "/api/tag-rules/preview"] {
            let r = bob.post(uri, at.clone()).await;
            assert_eq!(r.status, status, "{uri} {path}");
        }
    }
    let r = bob.post("/api/tag-rules", all).await.json();
    assert_eq!(r["works"], true);
    let bobs = r["id"].as_i64().unwrap();
    w.write("Gab/a.txt");
    w.write("GameA/b/a.txt");
    w.scan().await;
    assert_eq!(w.tags(), set(&[("GameA/b/a.txt", w.x)]));
    // Also when the admin presses the button: not GameB/.
    assert_eq!(w.apply(bobs).await, 1);
    assert_eq!(w.tags(), set(&[("GameA/", w.x), ("GameA/b/a.txt", w.x)]));
    w.tag("GameA/", w.x, "remove_values").await;

    // Nothing is counted that may be tagged but not read.
    w.grant(id, "GameA/art/", json!({"read": true}), true).await;
    let seen = bob.post("/api/tag-rules/preview", rule("pic", w.m)).await;
    assert_eq!(seen.json()["count"], 0);
    // Nor do rules tell what there is, and what kind of thing.
    for path in ["", "nope", "pic.png"] {
        let mut at = rule("a", w.x);
        at["storage_id"] = json!(w.sid);
        at["folder"] = json!(format!("GameA/art/{path}"));
        let r = bob.post("/api/tag-rules/preview", at).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{path}");
    }

    // No right to manage tags: at a standstill, and the list says so.
    let works = |r: Resp| r.json()[0]["works"].clone();
    let off = json!({"is_active": false});
    let user = format!("/api/users/{id}");
    assert_eq!(w.admin.put(&user, off).await.status, StatusCode::NO_CONTENT);
    assert_eq!(works(w.admin.get("/api/tag-rules").await), false);
    w.write("GameA/c/a.txt");
    w.write("GameA/c/a2.txt");
    let before = w.tags();
    w.scan().await;
    assert_eq!(w.tags(), before);
    let uri = format!("/api/tag-rules/{bobs}/apply");
    assert_eq!(
        w.admin.post(&uri, json!({})).await.status,
        StatusCode::CONFLICT
    );
    w.admin.put(&user, json!({"is_active": true})).await;
    assert_eq!(works(w.admin.get("/api/tag-rules").await), true);
    // Gone for good: the rule waits for somebody to delete it.
    assert!(w.admin.delete(&user).await.status.is_success());
    assert_eq!(works(w.admin.get("/api/tag-rules").await), false);
    w.write("GameA/d/a.txt");
    w.scan().await;
    assert_eq!(w.tags(), before);
}

/// Where a rule is for is a name, too.
#[tokio::test]
async fn rules_for_hidden_places_are_hidden() {
    let mut w = world().await;
    w.scan().await;
    let (mut bob, _) = w
        .bob("GameA/", json!({"read": true, "write_meta": true}))
        .await;
    let mut hidden = rule("x", w.x);
    hidden["storage_id"] = json!(w.sid);
    hidden["folder"] = json!("GameB/");
    let id = w.add(hidden).await;
    let everywhere = w.add(rule("x", w.x)).await;
    let list = bob.get("/api/tag-rules").await.json();
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_eq!(list[0]["id"], everywhere);
    let r = bob.delete(&format!("/api/tag-rules/{id}")).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    let r = bob
        .post(&format!("/api/tag-rules/{id}/apply"), json!({}))
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);

    // Without the right to manage tags there is nothing to see at all.
    let new = json!({"username": "eve", "password": "password-1"});
    w.admin.post("/api/users", new).await;
    let mut eve = Client::new(&w.env);
    eve.login("eve", "password-1").await;
    assert_eq!(
        eve.get("/api/tag-rules").await.status,
        StatusCode::FORBIDDEN
    );
    for uri in ["/api/tag-rules", "/api/tag-rules/preview"] {
        let r = eve.post(uri, rule("x", w.x)).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN);
    }
    let r = eve
        .post(&format!("/api/tag-rules/{id}/apply"), json!({}))
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
}

/// An administrator who has yet to set up the 2FA that is required cannot tag,
/// and neither can their rules.
#[tokio::test]
async fn no_rules_without_the_2fa_required() {
    let env = setup_with(|c| c.require_admin_2fa = true);
    let root = env.root.clone();
    let add = env.db.write_sync(move |c| {
        c.execute_batch(
            "INSERT INTO field_types(id,name) VALUES (101,'one');
             INSERT INTO field_values(id,field_type_id,value,path) VALUES (201,101,'x','/201/');",
        )?;
        let sid = c.insert(
            "INSERT INTO storage_providers(name,type,root_path) VALUES ('main','local',?)",
            [&root],
        )?;
        c.execute_batch(
            "INSERT INTO tag_rules(user_id,folder,on_files,on_folders,name_test,text,field_value_id)
             SELECT id, '', TRUE, TRUE, 'contains', 'a', 201 FROM users",
        )?;
        Ok(sid)
    });
    let sid = add.unwrap();
    let tagged = || -> i64 {
        let sql = "SELECT count(*) FROM file_fields";
        let n = env
            .db
            .read_sync(|c| Ok(c.query_row(sql, [], |r| r.get(0))?));
        n.unwrap()
    };
    let scan = || async {
        let (db, jobs) = (env.db.clone(), &env.state.jobs);
        let scan = filetag_shared::ScanSettings::default();
        jobs.start(
            db,
            sid,
            std::path::PathBuf::from(&env.root),
            String::new(),
            scan,
        )
        .unwrap();
        while jobs.is_running(sid) {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    };
    scan().await;
    assert_eq!(tagged(), 0);
    env.db
        .write_sync(|c| {
            Ok(c.execute_batch(
                "INSERT INTO user_2fa(user_id,totp_secret,is_enabled) SELECT id,'k:c',TRUE FROM users",
            )?)
        })
        .unwrap();
    std::fs::write(format!("{}/a.txt", env.root), b"").unwrap();
    scan().await;
    assert_eq!(tagged(), 1);
}

#[tokio::test]
async fn rules_follow_the_values_and_folders_they_name() {
    let mut w = world().await;
    let mut at = rule("txt", w.x);
    at["storage_id"] = json!(w.sid);
    at["folder"] = json!("GameA/");
    let id = w.add(at).await;
    let r = w
        .admin
        .post(
            &format!("/api/field-values/{}/merge", w.x),
            json!({"target_id": w.y}),
        )
        .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    let list = w.admin.get("/api/tag-rules").await.json();
    assert_eq!(list[0]["value"]["breadcrumb"], json!(["y"]));
    w.scan().await;
    assert_eq!(w.tags(), set(&[("GameA/readme.txt", w.y)]));

    // The folder gets a new name, and so does what a person has tagged in it.
    w.tag("GameA/readme.txt", w.y, "remove_values").await;
    let root = std::path::Path::new(&w.env.root).to_owned();
    std::fs::rename(root.join("GameA"), root.join("Moved")).unwrap();
    let everywhere = w.add(rule("txt", w.y)).await;
    w.scan().await;
    assert_eq!(w.tags(), set(&[("Moved/readme.txt", w.y)]), "a new item");
    w.tag("Moved/readme.txt", w.y, "remove_values").await;
    assert_eq!(w.relink("GameA/", "Moved/").await, StatusCode::OK);
    let list = w.admin.get("/api/tag-rules").await.json();
    assert_eq!(list[0]["folder"], "Moved/");

    // What is deleted takes its rules along, and says so before.
    let uri = format!("/api/field-values/{}", w.y);
    let dry = w.admin.delete(&format!("{uri}?dry_run=1")).await.json();
    assert_eq!(dry["rules"], 2, "{id} and {everywhere}");
    assert_eq!(w.admin.delete(&uri).await.status, StatusCode::NO_CONTENT);
    assert_eq!(w.admin.get("/api/tag-rules").await.json(), json!([]));
}

/// A renamed file is found under its new name first, tagged by a rule, and only
/// then does somebody say that it is the old one.
#[tokio::test]
async fn relinking_prefers_what_people_chose() {
    let mut w = world().await;
    w.add(rule("old", w.x)).await;
    w.add(rule("old", w.m)).await;
    w.write("old.txt");
    w.scan().await;
    w.tag("old.txt", w.y, "apply").await;
    w.tag("old.txt", w.n, "apply").await;
    w.tag("old.txt", w.m, "remove_values").await;
    let root = std::path::Path::new(&w.env.root).to_owned();
    std::fs::rename(root.join("old.txt"), root.join("older.txt")).unwrap();
    w.scan().await;
    assert_eq!(w.relink("old.txt", "older.txt").await, StatusCode::OK);
    assert_eq!(w.tags(), set(&[("older.txt", w.y), ("older.txt", w.n)]));

    // What somebody has confirmed at the new place is no longer the rule's.
    std::fs::rename(root.join("older.txt"), root.join("oldest.txt")).unwrap();
    w.scan().await;
    w.tag("oldest.txt", w.x, "apply").await;
    assert_eq!(w.relink("older.txt", "oldest.txt").await, StatusCode::OK);
    assert_eq!(w.tags(), set(&[("oldest.txt", w.x), ("oldest.txt", w.n)]));
}

/// In a renamed folder, the tags of a rule only give way where something is
/// remembered: on the item, or on a folder that passes it on.
#[tokio::test]
async fn relinking_a_folder_leaves_the_rest_to_the_rules() {
    let mut w = world().await;
    for path in ["Old/a.txt", "Old/b.txt", "Old/sub/c.txt"] {
        w.write(path);
    }
    w.scan().await;
    w.tag("Old/b.txt", w.y, "apply").await;
    w.tag("Old/sub/", w.y, "apply").await;
    w.tag("Old/", w.n, "apply").await;
    w.add(rule("txt", w.x)).await;
    let root = std::path::Path::new(&w.env.root).to_owned();
    std::fs::rename(root.join("Old"), root.join("New")).unwrap();
    w.scan().await;
    assert_eq!(w.tags().iter().filter(|t| t.1 == w.x).count(), 3);
    assert_eq!(w.relink("Old/", "New/").await, StatusCode::OK);
    let want = [
        ("New/", w.n),
        ("New/a.txt", w.x),
        ("New/b.txt", w.y),
        ("New/sub/", w.y),
    ];
    assert_eq!(w.tags(), set(&want));
}

/// What only came to be in the renamed folder has nothing remembered of its
/// own, but the folders it is in have: it ends up as it would have, had the
/// folder kept its name.
#[tokio::test]
async fn relinking_a_folder_counts_for_what_is_new_in_it() {
    let mut w = world().await;
    for path in ["Old/a.txt", "Old/sub/c.txt", "Keep/sub/c.txt"] {
        w.write(path);
    }
    w.scan().await;
    for top in ["Old/", "Keep/"] {
        w.tag(top, w.n, "apply").await;
        w.tag(&format!("{top}sub/"), w.y, "apply").await;
    }
    w.add(rule("txt", w.x)).await;
    w.add(rule("txt", w.m)).await;
    let root = std::path::Path::new(&w.env.root).to_owned();
    std::fs::rename(root.join("Old"), root.join("New")).unwrap();
    for top in ["New/", "Keep/"] {
        for path in ["new.txt", "sub/new.txt", "sub/deep/new.txt"] {
            w.write(&format!("{top}{path}"));
        }
    }
    w.scan().await;
    // The tags of `top` and what is in it.
    let at = |w: &World, top: &str| -> Vec<(String, i64)> {
        let mut tags = w.tags();
        tags.retain(|(path, _)| path.starts_with(top));
        tags
    };
    let kept = [("Keep/", w.n), ("Keep/new.txt", w.x), ("Keep/sub/", w.y)];
    assert_eq!(at(&w, "Keep/"), set(&kept));
    assert_eq!(at(&w, "New/").len(), 10, "five files, two rules");
    assert_eq!(w.relink("Old/", "New/").await, StatusCode::OK);
    let want = [
        ("New/", w.n),
        ("New/a.txt", w.x),
        ("New/new.txt", w.x),
        ("New/sub/", w.y),
    ];
    assert_eq!(at(&w, "New/"), set(&want));
    // The folder is scanned again by itself.
    while w.env.state.jobs.is_running(w.sid) {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }

    // One file takes the place of another: nothing else gives way.
    w.add(rule("log", w.x)).await;
    w.write("was.log");
    w.scan().await;
    w.tag("was.log", w.y, "apply").await;
    std::fs::rename(root.join("was.log"), root.join("is.log")).unwrap();
    w.write("is.log.gz");
    w.scan().await;
    assert_eq!(w.relink("was.log", "is.log").await, StatusCode::OK);
    let want = [("is.log", w.y), ("is.log.gz", w.x)];
    assert_eq!(at(&w, "is.log"), set(&want));
}

/// Scanning just the folders that changed remembers what is in the renamed
/// one, and not the folder itself: nothing was known at the new place of
/// anything that moves there. The tags that move in count all the same.
#[tokio::test]
async fn relinking_counts_where_the_folder_itself_was_not_known() {
    let mut w = world().await;
    for path in ["P/Old/a.txt", "P/Old/sub/c.txt", "P/keep.md", "Q/keep.md"] {
        w.write(path);
    }
    w.scan().await;
    w.tag("P/Old/", w.y, "apply").await;
    w.tag("P/Old/sub/", w.n, "apply").await;
    w.add(rule("txt", w.x)).await;
    w.add(rule("txt", w.m)).await;
    let root = std::path::Path::new(&w.env.root).to_owned();
    std::fs::rename(root.join("P/Old"), root.join("Q/New")).unwrap();
    std::fs::rename(root.join("Q/New/a.txt"), root.join("Q/New/b.txt")).unwrap();
    std::fs::rename(root.join("Q/New/sub"), root.join("Q/New/part")).unwrap();
    w.scan_at("Q/New/").await;
    w.scan_at("P/").await;
    let found = [
        ("P/Old/", w.y),
        ("P/Old/sub/", w.n),
        ("Q/New/b.txt", w.x),
        ("Q/New/b.txt", w.m),
        ("Q/New/part/c.txt", w.x),
        ("Q/New/part/c.txt", w.m),
    ];
    assert_eq!(w.tags(), set(&found));
    let known = w.env.db.read_sync(|c| {
        let sql = "SELECT count(*) FROM files WHERE path='Q/New/'";
        Ok(c.query_row(sql, [], |r| r.get::<_, i64>(0))?)
    });
    assert_eq!(known.unwrap(), 0, "only what is in the folder");
    assert_eq!(w.relink("P/Old/", "Q/New/").await, StatusCode::OK);
    while w.env.state.jobs.is_running(w.sid) {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    // `sub` is still missing: whoever relinks that decides about `part`.
    let want = [
        ("Q/New/", w.y),
        ("Q/New/b.txt", w.m),
        ("Q/New/part/c.txt", w.m),
        ("Q/New/sub/", w.n),
    ];
    assert_eq!(w.tags(), set(&want));
}

#[tokio::test]
async fn rules_are_checked_and_limited() {
    let mut w = world().await;
    let with = |key: &str, v: Value| {
        let mut r = rule("a", 201);
        r[key] = v;
        r
    };
    let mut none = with("files", json!(false));
    none["folders"] = json!(false);
    let mut commas = with("test", json!("extension"));
    commas["text"] = json!(" , .");
    for bad in [
        none,
        commas,
        with("text", json!("  ")),
        with("text", json!("a\nb")),
        with("text", json!("a".repeat(201))),
        with("folder", json!("GameA/")),
        with("field_value_id", json!(999)),
    ] {
        for uri in ["/api/tag-rules", "/api/tag-rules/preview"] {
            let r = w.admin.post(uri, bad.clone()).await;
            assert_eq!(r.status, StatusCode::BAD_REQUEST, "{uri} {bad}");
        }
    }
    let r = w
        .admin
        .post("/api/tag-rules", with("storage_id", json!(99)))
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    for _ in 0..200 {
        w.add(rule("a", w.x)).await;
    }
    let r = w.admin.post("/api/tag-rules", rule("a", w.x)).await;
    assert_eq!(r.status, StatusCode::CONFLICT);
}

/// More than one portion: everything is reached, and logged as one.
#[tokio::test]
async fn many_items_are_one_entry() {
    let mut w = world().await;
    let sid = w.sid;
    w.env
        .db
        .write_sync(move |c| {
            for i in 0..4100 {
                c.execute(
                    "INSERT INTO files(storage_id,path,is_dir,last_scanned) VALUES (?,?,FALSE,'2020')",
                    filetag_server::db::params![sid, format!("Many/{i}.cbz")],
                )?;
            }
            Ok(())
        })
        .unwrap();
    let id = w.add(rule("CBZ", w.x)).await;
    assert_eq!(w.apply(id).await, 4100);
    assert_eq!(w.tags().len(), 4100);
    let done = json!({"count": 4100, "rules": [id]});
    assert_eq!(w.audited("tag.rule"), [(Some(1), done)]);
    let log = w.admin.get("/api/audit?limit=20").await.json();
    let entries = log.as_array().unwrap();
    let e = entries.iter().find(|e| e["action"] == "tag.rule").unwrap();
    assert_eq!(
        (&e["resource_type"], &e["resource_id"]),
        (&json!("tag_rule"), &json!(id))
    );
}

/// A folder that would be tagged passes that on to all below it, also to what
/// the preview only comes to in a later portion.
#[tokio::test]
async fn a_preview_counts_what_is_then_tagged() {
    let mut w = world().await;
    let sid = w.sid;
    w.env
        .db
        .write_sync(move |c| {
            let other = c.insert(
                "INSERT INTO storage_providers(name,type,root_path) VALUES ('other','local','/none')",
                [],
            )?;
            let insert = |sid: i64, paths: Vec<String>| {
                let sql = "INSERT INTO files(storage_id,path,is_dir,last_scanned) VALUES";
                let sql = format!("{sql} ({sid},?,FALSE,'2020')");
                c.execute_many(&sql, paths.into_iter().map(|p| [p]))
            };
            insert(sid, vec!["Pics/".into()])?;
            insert(sid, (0..4100).map(|i| format!("Pics/pic {i}.png")).collect())?;
            // There, the folder itself is not known.
            insert(other, vec!["Pics/pic.png".into()])?;
            Ok(())
        })
        .unwrap();
    let rule = rule("pic", w.x);
    let seen = w.admin.post("/api/tag-rules/preview", rule.clone()).await;
    let seen = seen.json();
    assert_eq!((&seen["count"], &seen["new"]), (&json!(4102), &json!(2)));
    let id = w.add(rule).await;
    assert_eq!(w.apply(id).await, seen["new"]);
}

/// Rules cannot tell what is denied where a link leads, so they pass over what
/// is behind one: also what an earlier version has scanned there, and a folder
/// that has become a link since.
#[cfg(unix)]
#[tokio::test]
async fn what_is_behind_a_link_is_no_longer_known() {
    let mut w = world().await;
    let root = std::path::PathBuf::from(&w.env.root);
    let files = ["plan-1", "plan-2", "art"].map(|f| format!("Team/Secret/{f}"));
    files.iter().for_each(|path| w.write(path));
    w.write("Pub/was/plan-3");
    std::os::unix::fs::symlink("../Team", root.join("Pub/link")).unwrap();
    let all = json!({"read": true, "write_meta": true, "manage": true});
    let (mut bob, id) = w.bob("Pub/", all.clone()).await;
    w.grant(id, "Team/", all.clone(), false).await;
    w.grant(id, "Team/Secret/", all, true).await;
    let scan = format!("/api/storages/{}/scan", w.sid);
    let r = bob.post(&scan, json!({"path": "Pub/link"})).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    w.scan().await;
    std::fs::rename(root.join("Pub/was"), root.join("Team/Secret/was")).unwrap();
    std::os::unix::fs::symlink("../Team/Secret/was", root.join("Pub/was")).unwrap();
    let paths = async |c: &mut Client, uri: &str| -> Vec<String> {
        let list = c.get(uri).await.json();
        let list = list["results"].as_array().unwrap().iter();
        list.map(|e| e["path"].as_str().unwrap().to_string())
            .collect()
    };
    // As an earlier version left them.
    let old = w.env.db.write_sync(|c| {
        for path in &files {
            c.execute(
                "INSERT INTO files(storage_id,path,is_dir,last_scanned) VALUES (?,?,FALSE,'2020')",
                filetag_server::db::params![w.sid, path.replace("Team", "Pub/link")],
            )?;
        }
        c.execute(
            "UPDATE files SET thumbnail_path=(SELECT 'file:' || a.id FROM files a WHERE a.path=?)
             WHERE path='Pub/'",
            ["Pub/link/Secret/art"],
        )?;
        Ok(())
    });
    old.unwrap();
    w.tag("Pub/link/Secret/plan-2", w.x, "apply").await;
    let search = "/api/search?name=plan";
    assert_eq!(paths(&mut bob, search).await.len(), 3);

    w.scan().await;
    // What somebody has tagged is still remembered, but not for rules.
    let left = ["Pub/link/Secret/plan-2"];
    assert_eq!(paths(&mut bob, search).await, left);
    let cover = paths(&mut bob, "/api/search?name=art").await;
    assert!(cover.contains(&"Pub/link/Secret/art".into()), "{cover:?}");
    let r = bob.post("/api/tag-rules/preview", rule("plan", w.m)).await;
    assert_eq!(r.json()["count"], 0, "{}", r.json());
    assert_eq!(paths(&mut w.admin, search).await.len(), 4);
}

/// An item said to be behind a link now is there, but known to rules no more.
#[cfg(unix)]
#[tokio::test]
async fn relinking_to_a_link_does_not_scan_there() {
    let mut w = world().await;
    let root = std::path::PathBuf::from(&w.env.root);
    w.write("Old/plan-1");
    w.write("Old/plan-2");
    w.scan().await;
    w.tag("Old/plan-1", w.x, "apply").await;
    std::fs::create_dir(root.join("Team")).unwrap();
    std::fs::rename(root.join("Old"), root.join("Team/New")).unwrap();
    w.write("Team/New/plan-3");
    std::os::unix::fs::symlink("Team", root.join("link")).unwrap();
    // What is missing is found out by a scan, but not where it went.
    let gone = w.env.db.write_sync(|c| {
        Ok(c.execute(
            "UPDATE files SET path_status='missing' WHERE path LIKE 'Old/%'",
            [],
        )?)
    });
    assert_eq!(gone.unwrap(), 3);
    assert_eq!(w.relink("Old/", "link/New").await, StatusCode::OK);
    assert!(!w.env.state.jobs.is_running(w.sid));
    let status = w.env.state.jobs.status(w.sid);
    assert_eq!(
        (&*status.state, &*status.path),
        ("done", ""),
        "the last one"
    );
    let rows = w.env.db.read_sync(|c| {
        let mut st = c.prepare(
            "SELECT path, path_status, last_scanned FROM files WHERE path LIKE 'link/%'",
        )?;
        let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        Ok(rows.collect::<rusqlite::Result<Vec<(String, String, Option<String>)>>>()?)
    });
    let there = ("link/New/plan-1".to_string(), "ok".to_string(), None);
    assert_eq!(rows.unwrap(), [there]);
}

/// Going through everything takes a while. Whoever asked for it is looked at
/// again for every portion: signed out, closed, or without the right since,
/// they tag nothing more.
#[tokio::test]
async fn a_run_ends_with_the_right_to_it() {
    for (change, status) in [
        ("UPDATE users SET is_active=FALSE WHERE id=", 401),
        (
            "UPDATE user_sessions SET revoked_at=CURRENT_TIMESTAMP WHERE user_id=",
            401,
        ),
        ("DELETE FROM user_groups WHERE user_id=", 403),
    ] {
        let mut w = world().await;
        if w.env.db.is_postgres() {
            return; // the trigger below is one of SQLite
        }
        let sid = w.sid;
        // What bob may do, he may as one of a group.
        let new = json!({"username": "bob", "password": "password-1"});
        let bob = w.admin.post("/api/users", new).await.json()["id"].clone();
        let bob = bob.as_i64().unwrap();
        let crew = json!({"name": "crew"});
        let crew = w.admin.post("/api/groups", crew).await.json()["id"].clone();
        let members = format!("/api/groups/{crew}/members");
        let r = w.admin.post(&members, json!({"user_id": bob})).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT);
        for mut rule in [
            json!({"resource_type": "system", "grant": {"manage": true}}),
            json!({"resource_type": "storage", "resource_id": sid,
                "grant": {"read": true, "write_meta": true}}),
        ] {
            rule["principal_type"] = "group".into();
            rule["principal_id"] = crew.clone();
            let r = w.admin.post("/api/permissions", rule).await;
            assert_eq!(r.status, StatusCode::CREATED);
        }
        // The change comes while the first portion is tagged.
        w.env
            .db
            .write_sync(move |c| {
                for i in 0..4100 {
                    c.execute(
                        "INSERT INTO files(storage_id,path,is_dir,last_scanned) VALUES (?,?,FALSE,'2020')",
                        filetag_server::db::params![sid, format!("Many/{i}.cbz")],
                    )?;
                }
                Ok(c.execute_batch(&format!(
                    "CREATE TRIGGER meanwhile AFTER INSERT ON file_fields
                     BEGIN {change}{bob}; END;"
                ))?)
            })
            .unwrap();
        let id = w.add(rule("CBZ", w.x)).await;
        let mut c = Client::new(&w.env);
        c.login("bob", "password-1").await;
        let r = c
            .post(&format!("/api/tag-rules/{id}/apply"), json!({}))
            .await;
        assert_eq!(r.status, status, "{change}");
        // What was done by then stays, and is on record.
        assert_eq!(w.tags().len(), 2000, "{change}");
        let done = json!({"count": 2000, "rules": [id]});
        assert_eq!(w.audited("tag.rule"), [(Some(bob), done)], "{change}");
    }
}
