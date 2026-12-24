//! Choosing a database on the first start, and moving to another one. What
//! needs PostgreSQL runs only with `TEST_DATABASE_URL` (see `db::open_for_test`).

mod common;

use axum::http::StatusCode;
use common::authenticator::Authenticator;
use common::*;
use filetag_server::api::Site;
use filetag_server::config::Config;
use filetag_server::crypto::{generate_key, random_hex, KeyRing};
use filetag_server::database::{self, Place};
use filetag_server::db::{self, Connection, Db, Target};
use filetag_server::error::{Error, Result};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

/// A server that has not been set up, as `main` starts it.
struct New {
    cfg: Config,
    keys: KeyRing,
    site: Arc<Site>,
    code: String,
}

fn new_server(dir: &Path) -> New {
    let mut cfg = Config::for_tests(dir);
    cfg.unattended = false;
    let keys = KeyRing::new(&generate_key(), &[]).unwrap();
    assert!(database::configured(&cfg, &keys).unwrap().is_none());
    let site = Site::new(cfg.clone(), keys.clone(), vec![7; 64]);
    let code = site.ask();
    New {
        cfg,
        keys,
        site,
        code,
    }
}

impl New {
    fn client(&self) -> Client {
        let peer = std::net::SocketAddr::from(([10, 0, 0, 1], 5555));
        let app = self.site.router();
        Client {
            app: app.layer(axum::extract::connect_info::MockConnectInfo(peer)),
            cookies: HashMap::new(),
        }
    }

    fn request(&self, database: &Value) -> Value {
        json!({"code": self.code, "database": database,
            "admin": {"username": "boss", "password": ADMIN_PASS}})
    }

    async fn set_up(&self, database: &Value) -> Client {
        let mut c = self.client();
        let r = c.post("/api/setup", self.request(database)).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", text(&r));
        assert_eq!(c.login("boss", ADMIN_PASS).await.status, StatusCode::OK);
        c
    }
}

fn text(r: &Resp) -> String {
    String::from_utf8_lossy(&r.body).into_owned()
}

/// The PostgreSQL server for tests: how to ask for a new database there.
struct Pg {
    target: Target,
    new: Value,
}

fn postgres() -> Option<Pg> {
    let url = std::env::var("TEST_DATABASE_URL").ok()?;
    let u = url::Url::parse(&url).unwrap();
    let name = format!("ft_test_{}", random_hex(8));
    let new = json!({"kind": "postgres",
        "host": u.host_str(), "port": u.port().unwrap_or(5432), "tls": "off",
        "database": name, "user": name,
        "admin": {"username": u.username(), "password": u.password()}});
    Some(Pg {
        target: Target::parse(&url).unwrap(),
        new,
    })
}

impl Pg {
    fn admin(&self) -> Connection {
        db::connection(self.target.clone())
    }
    fn exists(&self, what: &str) -> bool {
        let name = self.new["database"].as_str().unwrap();
        let sql = match what {
            "role" => "SELECT count(*) FROM pg_roles WHERE rolname = CAST(? AS TEXT)",
            _ => "SELECT count(*) FROM pg_database WHERE datname = CAST(? AS TEXT)",
        };
        self.admin()
            .query_row(sql, [name], |r| r.get::<_, i64>(0))
            .unwrap()
            > 0
    }
}

impl Drop for Pg {
    fn drop(&mut self) {
        let name = self.new["database"].as_str().unwrap();
        let c = self.admin();
        let _ = c.execute_batch(&format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)"));
        let _ = c.execute_batch(&format!("DROP ROLE IF EXISTS {name}"));
    }
}

async fn moved(c: &mut Client, database: &Value) -> Value {
    let body = json!({"password": ADMIN_PASS, "database": database});
    let r = c.post("/api/database/move", body).await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", text(&r));
    for _ in 0..200 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let s = c.get("/api/database").await.json();
        if s["moving"]["running"] == false {
            return s;
        }
    }
    panic!("it takes too long");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_server_asks_for_everything() {
    let d = tempfile::tempdir().unwrap();
    let new = new_server(d.path());
    let mut c = new.client();
    let r = c.get("/api/auth/me").await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(r.json()["error"], filetag_shared::SETUP_REQUIRED);
    assert_eq!(c.get("/api/health").await.status, StatusCode::OK);

    let sqlite = json!({"kind": "sqlite"});
    // Only with the code from the log, and not with an account that is no use.
    let mut long = new.request(&sqlite);
    long["code"] = "0".repeat(65 << 10).into();
    let r = c.post("/api/setup", long).await;
    assert_eq!(r.json()["error"], "too much at once");
    let mut wrong = new.request(&sqlite);
    wrong["code"] = "0".repeat(16).into();
    for path in ["/api/setup", "/api/setup/check"] {
        let r = c.post(path, wrong.clone()).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{path}");
    }
    let mut weak = new.request(&sqlite);
    weak["admin"]["password"] = "short".into();
    let mut nobody = new.request(&sqlite);
    nobody["admin"] = Value::Null;
    for body in [weak, nobody] {
        let r = c.post("/api/setup", body).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", text(&r));
    }

    let mut c = new.set_up(&sqlite).await;
    assert_eq!(c.get("/api/auth/me").await.json()["is_admin"], true);
    let status = c.get("/api/database").await.json();
    assert_eq!(status["postgres"], false);
    assert_eq!(status["place"], "t.db");
    // Once only; and the next start does not ask again.
    let r = c.post("/api/setup", new.request(&sqlite)).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    let next = database::configured(&new.cfg, &new.keys).unwrap();
    assert!(matches!(next, Some(Place::File(p)) if p == new.cfg.db_path));
}

#[tokio::test(flavor = "multi_thread")]
async fn databases_and_accounts_are_made() {
    let Some(pg) = postgres() else { return };
    let d = tempfile::tempdir().unwrap();
    let new = new_server(d.path());
    let mut c = new.client();
    let check = c.post("/api/setup/check", new.request(&pg.new)).await;
    assert_eq!(check.status, StatusCode::OK, "{}", text(&check));
    assert_eq!(check.json()["users"], 0);
    assert!(!pg.exists("role"), "a check changes nothing");

    let mut c = new.set_up(&pg.new).await;
    let status = c.get("/api/database").await.json();
    assert_eq!(status["postgres"], true);
    let (role, sup, others): (bool, bool, bool) = pg
        .admin()
        .query_row(
            "SELECT rolcreatedb OR rolcreaterole, rolsuper,
                    has_database_privilege('public', CAST(?1 AS TEXT), 'CONNECT')
             FROM pg_roles WHERE rolname = CAST(?1 AS TEXT)",
            [pg.new["user"].as_str().unwrap()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!((role, sup, others), (false, false, false));

    // The next start finds it, and can sign in; the password is not readable.
    let saved = std::fs::read_to_string(d.path().join("database.json")).unwrap();
    assert!(!saved.contains("admin"), "{saved}");
    let Some(Place::Postgres(t)) = database::configured(&new.cfg, &new.keys).unwrap() else {
        panic!("not saved")
    };
    let password = String::from_utf8(t.config.get_password().unwrap().to_vec()).unwrap();
    assert!(password.len() > 30 && !saved.contains(&password));
    let users = Db::connect(*t, false)
        .unwrap()
        .read_sync(filetag_server::auth::count_users)
        .unwrap();
    assert_eq!(users, 1);
    let other = KeyRing::new(&generate_key(), &[]).unwrap();
    assert!(database::configured(&new.cfg, &other).is_err());

    // Another server must not take over what exists …
    let d2 = tempfile::tempdir().unwrap();
    let second = new_server(d2.path());
    let r = second
        .client()
        .post("/api/setup", second.request(&pg.new))
        .await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", text(&r));
    assert!(pg.exists("role") && pg.exists("database"));
    // … nor use it at the same time, but it sees that a site is in there.
    let mut own = pg.new.clone();
    own["admin"] = Value::Null;
    own["password"] = password.into();
    let mut c2 = second.client();
    let r = c2.post("/api/setup/check", second.request(&own)).await;
    assert_eq!(r.json()["users"], 1, "{}", text(&r));
    let r = c2.post("/api/setup", second.request(&own)).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert!(text(&r).contains("another server"), "{}", text(&r));
}

#[tokio::test(flavor = "multi_thread")]
async fn mistakes_are_explained_and_undone() {
    let Some(pg) = postgres() else { return };
    let d = tempfile::tempdir().unwrap();
    let new = new_server(d.path());
    let mut c = new.client();
    let with = |key: &str, v: Value| {
        let mut db = pg.new.clone();
        db[key] = v;
        db
    };
    for (db, part) in [
        (with("host", "".into()), "address"),
        (with("port", 1.into()), "error connecting"),
        (with("user", "x".repeat(64).into()), "account"),
        (with("tls", "public".into()), "TLS"),
        (with("tls", "ca".into()), "PEM"),
        (
            with("admin", json!({"username": "nobody", "password": "x"})),
            "28P01",
        ),
        (
            with("admin", json!({"username": "bad\u{0}", "password": "x"})),
            "",
        ),
    ] {
        for path in ["/api/setup/check", "/api/setup"] {
            let r = c.post(path, new.request(&db)).await;
            assert_eq!(r.status, StatusCode::BAD_REQUEST, "{part}: {}", text(&r));
            assert!(text(&r).contains(part), "{part}: {}", text(&r));
        }
    }
    // It turns out late that the first account is not possible.
    let mut body = new.request(&pg.new);
    body["admin"] = Value::Null;
    let r = c.post("/api/setup", body).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert!(!pg.exists("role") && !pg.exists("database"));

    // Somebody else's database is left alone.
    let mine = db::connection(pg.target.clone());
    let name = pg.new["database"].as_str().unwrap();
    mine.execute_batch(&format!("CREATE DATABASE {name}"))
        .unwrap();
    let mut target = pg.target.clone();
    target.config.dbname(name);
    let theirs = db::connection(target.clone());
    theirs.execute_batch("CREATE TABLE users (x INT)").unwrap();
    let err = Db::connect(target, true).err().unwrap();
    assert!(
        matches!(&err, Error::Conflict(m) if m.contains("users")),
        "{err}"
    );
}

/// Once administrators need a passkey, a fresh proof is in place of the
/// password. Nothing answers at the address, but the move begins.
#[tokio::test(flavor = "multi_thread")]
async fn a_move_takes_the_password_or_the_passkey() {
    let d = tempfile::tempdir().unwrap();
    let new = new_server(d.path());
    let mut c = new.set_up(&json!({"kind": "sqlite"})).await;
    let to = json!({"kind": "postgres", "host": "127.0.0.1", "port": 1, "tls": "off",
                    "database": "d", "user": "u", "password": "p"});
    let with = |password: Option<&str>| {
        let mut body = json!({ "database": to });
        if let Some(p) = password {
            body["password"] = p.into();
        }
        body
    };
    let uri = "/api/database/move";
    for password in [None, Some("wrong")] {
        let r = c.post(uri, with(password)).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST);
        assert_eq!(r.json()["error"], "current password is incorrect");
    }
    assert!(moved(&mut c, &to).await["moving"]["error"].is_string());

    let mut device = Authenticator::new("https://files.example", -7);
    let r = add_passkey(&mut c, ADMIN_PASS, &mut device).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", text(&r));
    let r = c.post(uri, with(None)).await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", text(&r));
    // The password no longer does it.
    let raw = rusqlite::Connection::open(&new.cfg.db_path).unwrap();
    let old = "UPDATE user_sessions SET passkey_at='2026-01-02 03:04:05'";
    raw.execute(old, []).unwrap();
    for password in [None, Some(ADMIN_PASS)] {
        let r = c.post(uri, with(password)).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN);
        assert_eq!(r.json()["error"], filetag_shared::CONFIRM);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_site_can_move_there_and_back() {
    let Some(pg) = postgres() else { return };
    let d = tempfile::tempdir().unwrap();
    let new = new_server(d.path());
    let root = d.path().join("lib");
    std::fs::create_dir_all(root.join("A")).unwrap();
    std::fs::write(root.join("A/x.txt"), b"hello").unwrap();
    let sqlite = json!({"kind": "sqlite"});
    let mut c = new.set_up(&sqlite).await;
    let sid = storage(&mut c, &root.to_string_lossy()).await;
    let ft = c
        .post("/api/field-types", json!({"name": "作品"}))
        .await
        .json()["id"]
        .clone();
    let v = c
        .post(
            "/api/field-values",
            json!({"field_type_id": ft, "value": "明日方舟"}),
        )
        .await
        .json()["id"]
        .clone();
    let r = c
        .post(
            &format!("/api/storages/{sid}/tags"),
            json!({"path": "A/", "field_type_id": ft, "field_value_id": v}),
        )
        .await;
    assert!(r.status.is_success(), "{}", text(&r));
    let look = async |c: &mut Client| {
        let q =
            format!("/api/search?filters[0][field_type_id]={ft}&filters[0][field_value_id]={v}");
        let found = c.get(&q).await;
        assert_eq!(found.status, StatusCode::OK, "{}", text(&found));
        let users = c.get("/api/users").await.json();
        (found.json(), users)
    };
    // The passkey works wherever the site has gone.
    let mut phone = Authenticator::new("https://files.example", -7);
    phone.count = 1;
    let r = add_passkey(&mut c, ADMIN_PASS, &mut phone).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", text(&r));
    let mut passkey_works = async || {
        phone.count += 1;
        let r = passkey_login(&mut new.client(), &phone).await;
        assert_eq!(r.status, StatusCode::OK, "{}", text(&r));
    };
    passkey_works().await;
    let before = look(&mut c).await;
    assert!(before.0.to_string().contains("A/"), "{}", before.0);

    // Not to where it is.
    let r = c
        .post("/api/database/move", json!({ "database": sqlite }))
        .await;
    assert_eq!(r.status, StatusCode::CONFLICT);

    // A failed attempt changes nothing.
    let mut bad = pg.new.clone();
    bad["port"] = 1.into();
    let s = moved(&mut c, &bad).await;
    assert!(s["moving"]["error"]
        .as_str()
        .unwrap()
        .contains("error connecting"));
    assert_eq!(s["postgres"], false);
    assert_eq!(look(&mut c).await, before);

    // There: still signed in, and everything is found.
    let s = moved(&mut c, &pg.new).await;
    assert_eq!(s["moving"]["error"], Value::Null, "{s}");
    assert_eq!(s["postgres"], true);
    assert_eq!(s["moving"]["done"], s["moving"]["total"]);
    assert_eq!(look(&mut c).await, before);
    passkey_works().await;
    let r = c
        .post(
            "/api/field-types",
            json!({"name": "角色", "allow_multi": true}),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", text(&r));
    let next = database::configured(&new.cfg, &new.keys).unwrap();
    assert!(matches!(next, Some(Place::Postgres(_))));
    // The old file is complete by itself once the last request is done with it.
    for i in 0.. {
        if !d.path().join("t.db-wal").exists() {
            break;
        }
        assert!(i < 100, "still open");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // And back, to a new file beside the old one.
    let s = moved(&mut c, &sqlite).await;
    assert_eq!(s["moving"]["error"], Value::Null, "{s}");
    assert_eq!(s["postgres"], false);
    assert_eq!(look(&mut c).await, before);
    passkey_works().await;
    let types = c.get("/api/field-types").await.json();
    assert_eq!(types.as_array().unwrap().len(), 2, "{types}");
    let next = database::configured(&new.cfg, &new.keys).unwrap();
    assert!(matches!(next, Some(Place::File(_))));
    let old = std::fs::read_dir(d.path())
        .unwrap()
        .filter(|e| {
            let name = e.as_ref().unwrap().file_name();
            name.to_string_lossy().starts_with("t.db.old-")
        })
        .count();
    assert!(old >= 1);
    let log = c.get("/api/audit").await.json();
    let moves: Vec<_> = log
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["action"] == "database.move")
        .collect();
    assert_eq!(moves.len(), 2, "{log}");
    assert!(!log
        .to_string()
        .contains(pg.new["admin"]["password"].as_str().unwrap()));
}

/// What was copied, or made, is removed when the last step fails, so that the
/// next try works.
#[tokio::test(flavor = "multi_thread")]
async fn a_move_can_be_tried_again() {
    let Some(pg) = postgres() else { return };
    let d = tempfile::tempdir().unwrap();
    let new = new_server(d.path());
    let mut c = new.set_up(&json!({"kind": "sqlite"})).await;
    let name = pg.new["database"].as_str().unwrap();
    // An administrator like that of a hosted database: no superuser.
    let admin = format!("{name}_admin");
    pg.admin()
        .execute_batch(&format!(
            "CREATE ROLE {admin} LOGIN CREATEROLE CREATEDB PASSWORD 'x'"
        ))
        .unwrap();
    let mut make = pg.new.clone();
    make["admin"] = json!({"username": admin, "password": "x"});
    // And a database made by hand.
    let ready = postgres().unwrap();
    let own = ready.new["database"].as_str().unwrap();
    for sql in [
        format!("CREATE ROLE {own} LOGIN PASSWORD 'y'"),
        format!("CREATE DATABASE {own} OWNER {own}"),
    ] {
        ready.admin().execute_batch(&sql).unwrap();
    }
    let mut use_it = ready.new.clone();
    use_it["admin"] = Value::Null;
    use_it["password"] = "y".into();

    let settings = d.path().join("database.json");
    for database in [make, use_it] {
        // The settings cannot be saved.
        std::fs::create_dir(&settings).unwrap();
        let s = moved(&mut c, &database).await;
        assert_eq!(s["moving"]["error"], "internal error", "{s}");
        assert_eq!(s["postgres"], false);
        std::fs::remove_dir(&settings).unwrap();
        let s = moved(&mut c, &database).await;
        assert_eq!(s["moving"]["error"], Value::Null, "{s}");
        assert_eq!(s["postgres"], true);
        let s = moved(&mut c, &json!({"kind": "sqlite"})).await;
        assert_eq!(s["moving"]["error"], Value::Null, "{s}");
    }
    drop(pg); // with the role that its administrator made
    let _ = ready
        .admin()
        .execute_batch(&format!("DROP ROLE IF EXISTS {admin}"));
}

/// Somebody whom only a superuser may send away is in the new database, but
/// about to leave, like autovacuum when it is asked to.
#[test]
fn what_was_made_is_removed_while_autovacuum_is_there() {
    let Some(pg) = postgres() else { return };
    let name = pg.new["database"].as_str().unwrap();
    let admin = format!("{name}_admin");
    pg.admin()
        .execute_batch(&format!(
            "CREATE ROLE {admin} LOGIN CREATEROLE CREATEDB PASSWORD 'x'"
        ))
        .unwrap();
    let mut make = pg.new.clone();
    make["admin"] = json!({"username": admin, "password": "x"});
    let made = database::prepare(&serde_json::from_value(make).unwrap()).unwrap();
    assert!(pg.exists("database") && pg.exists("role"));

    let mut inside = pg.target.clone();
    inside.config.dbname(name);
    let inside = db::connection(inside);
    inside.query_row("SELECT 1", [], |_| Ok(())).unwrap();
    let undo = std::thread::spawn(move || made.undo());
    let waiting = "SELECT count(*) FROM pg_stat_activity
                   WHERE state = 'active' AND query = CAST(? AS TEXT)";
    let plain = format!("DROP DATABASE IF EXISTS \"{name}\"");
    let watch = pg.admin();
    while !undo.is_finished() {
        let n: i64 = watch.query_row(waiting, [&plain], |r| r.get(0)).unwrap();
        if n > 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(inside);
    undo.join().unwrap();
    assert!(!pg.exists("database"), "the database is still there");
    assert!(!pg.exists("role"), "the account is still there");
    drop(pg); // with the role that its administrator made
    let _ = postgres()
        .unwrap()
        .admin()
        .execute_batch(&format!("DROP ROLE IF EXISTS {admin}"));
}

/// With `DATABASE_URL` set for the first time, what the server used until now
/// comes along: the file, or the database chosen in the web UI.
#[tokio::test(flavor = "multi_thread")]
async fn a_database_address_brings_everything_along() {
    let (Some(pg), Some(second)) = (postgres(), postgres()) else {
        return;
    };
    let d = tempfile::tempdir().unwrap();
    let new = new_server(d.path());
    let mut c = new.set_up(&json!({"kind": "sqlite"})).await;
    let url = std::env::var("TEST_DATABASE_URL").unwrap();
    let (server, _) = url.rsplit_once('/').unwrap();
    let start_with = |to: &Pg| {
        let name = to.new["database"].as_str().unwrap();
        to.admin()
            .execute_batch(&format!("CREATE DATABASE {name}"))
            .unwrap();
        let mut cfg = new.cfg.clone();
        cfg.database_url = format!("{server}/{name}");
        let place = database::configured(&cfg, &new.keys).unwrap().unwrap();
        // The second time there is something in it already.
        for _ in 0..2 {
            database::open(&place, &cfg, &new.keys).unwrap();
        }
        let db = database::open(&place, &cfg, &new.keys).unwrap();
        let groups = db.read_sync(filetag_server::auth::list_groups).unwrap();
        groups.into_iter().map(|g| g.name).collect::<Vec<_>>()
    };
    let add = async |c: &mut Client, name: &str| {
        let r = c.post("/api/groups", json!({"name": name})).await;
        assert_eq!(r.status, StatusCode::CREATED);
    };
    add(&mut c, "one").await;
    assert_eq!(start_with(&second), ["one"]);

    let s = moved(&mut c, &pg.new).await;
    assert_eq!(s["moving"]["error"], Value::Null, "{s}");
    add(&mut c, "two").await;
    let third = postgres().unwrap();
    // Not while a server is using it.
    let name = third.new["database"].as_str().unwrap().to_string();
    third
        .admin()
        .execute_batch(&format!("CREATE DATABASE {name}"))
        .unwrap();
    let mut cfg = new.cfg.clone();
    cfg.database_url = format!("{server}/{name}");
    let place = database::configured(&cfg, &new.keys).unwrap().unwrap();
    let e = database::open(&place, &cfg, &new.keys).err().unwrap();
    assert!(e.to_string().contains("another server"), "{e}");
    // As if it had been stopped.
    let end = "SELECT count(pg_terminate_backend(pid)) FROM pg_stat_activity
               WHERE datname = CAST(? AS TEXT)";
    pg.admin()
        .query_row(end, [pg.new["database"].as_str().unwrap()], |_| Ok(()))
        .unwrap();
    let db = database::open(&place, &cfg, &new.keys).unwrap();
    let groups = db.read_sync(filetag_server::auth::list_groups).unwrap();
    assert_eq!(groups.len(), 2, "not the old file");
}

/// With `TEST_DATABASE_CA`: a file with the authority of the server's
/// certificate, which must be for the host in `TEST_DATABASE_URL`.
#[test]
fn connections_can_be_encrypted() {
    let Ok(ca) = std::env::var("TEST_DATABASE_CA") else {
        return;
    };
    let url = std::env::var("TEST_DATABASE_URL").unwrap();
    let encrypted = |options: &str| -> Result<bool> {
        let c = db::connection(Target::parse(&format!("{url}?{options}"))?);
        let sql = "SELECT ssl FROM pg_stat_ssl WHERE pid = pg_backend_pid()";
        Ok(c.query_row(sql, [], |r| r.get(0))?)
    };
    assert!(!encrypted("sslmode=disable").unwrap());
    let version = "SELECT CAST(current_setting('server_version_num') AS BIGINT)";
    let version: i64 = db::connection(Target::parse(&url).unwrap())
        .query_row(version, [], |r| r.get(0))
        .unwrap();
    let private = encrypted(&format!("sslrootcert={ca}"));
    if version < 180_000 {
        let e = private.unwrap_err().to_string();
        assert!(e.contains("P-256"), "{e}");
        return;
    }
    assert!(private.unwrap());
    // Not with a certificate that no public authority vouches for.
    let e = encrypted("sslmode=require").unwrap_err().to_string();
    assert!(e.contains("UnknownIssuer"), "{e}");
}

/// The database server restarts: requests fail in between, not afterwards.
#[test]
fn lost_connections_are_made_again() {
    if postgres().is_none() {
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let db = db::open_for_test(d.path());
    let add = |name: &str| db.write_sync(|c| filetag_server::auth::create_group(c, name));
    let count = || {
        db.read_sync(
            |c| Ok(c.query_row("SELECT count(*) FROM groups", [], |r| r.get::<_, i64>(0))?),
        )
    };
    // The other way round: what a killed server was doing does not go on.
    let check = |c: &Connection| -> Result<String> {
        let sql = "SELECT current_setting('client_connection_check_interval')";
        Ok(c.query_row(sql, [], |r| r.get(0))?)
    };
    assert_eq!(db.read_sync(check).unwrap(), "5s");
    assert_eq!(db.write_sync(|c| check(c)).unwrap(), "5s");
    add("one").unwrap();
    assert_eq!(count().unwrap(), 1);
    let cut = |c: &Connection| -> Result<()> {
        c.query_row(
            "SELECT count(pg_terminate_backend(pid)) FROM pg_stat_activity
             WHERE datname = current_database() AND pid <> pg_backend_pid()",
            [],
            |_| Ok(()),
        )?;
        std::thread::sleep(Duration::from_millis(200));
        Ok(())
    };
    db.write_sync(|c| cut(c)).unwrap(); // the readers'
    assert_eq!(count().unwrap(), 1);
    // The writer's, in the middle of a change: that is undone as a whole.
    let r = db.write_tx_sync(|c| {
        filetag_server::auth::create_group(c, "two")?;
        db.read_sync(cut)?; // Readers may do this to their own account.
        filetag_server::auth::create_group(c, "three")
    });
    assert!(r.is_err());
    assert_eq!(count().unwrap(), 1);
    add("two").unwrap();
    assert_eq!(count().unwrap(), 2);
}

/// Known before setting up, not as an "internal error" afterwards.
#[tokio::test(flavor = "multi_thread")]
async fn a_newer_database_is_refused_with_the_reason() {
    if postgres().is_none() {
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let db = db::open_for_test(d.path());
    let name: String = db
        .write_sync(|c| {
            c.execute("UPDATE schema_version SET version = version + 1", [])?;
            Ok(c.query_row("SELECT current_database()::text", [], |r| r.get(0))?)
        })
        .unwrap();
    drop(db);
    let u = url::Url::parse(&std::env::var("TEST_DATABASE_URL").unwrap()).unwrap();
    let choice = json!({"kind": "postgres", "tls": "off", "database": name,
        "host": u.host_str(), "port": u.port().unwrap_or(5432),
        "user": u.username(), "password": u.password()});
    let new = new_server(&d.path().join("new"));
    let mut c = new.client();
    for path in ["/api/setup/check", "/api/setup"] {
        let r = c.post(path, new.request(&choice)).await;
        assert_eq!(r.status, StatusCode::CONFLICT, "{path}: {}", text(&r));
        assert!(text(&r).contains("newer version"), "{path}: {}", text(&r));
    }
}

/// A scan does not go on while the server is stopping, and what it has not
/// seen is not taken for gone.
#[tokio::test(flavor = "multi_thread")]
async fn stopping_cancels_scans() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().join("lib");
    std::fs::create_dir(&root).unwrap();
    // More than are saved at a time.
    for i in 0..1500 {
        std::fs::write(root.join(format!("{i}")), b"").unwrap();
    }
    let new = new_server(d.path());
    let db = db::open_for_test(d.path());
    let state = new.site.state(db.clone()).unwrap();
    let jobs = state.jobs.clone();
    new.site.run(state, Place::File(new.cfg.db_path.clone()));
    db.write_sync(|c| {
        c.execute_batch(
            "INSERT INTO storage_providers(id,name,type,root_path) VALUES (1,'s','local','/r');
             INSERT INTO files(storage_id,path,last_scanned) VALUES (1,'z/seen.txt','2000-01-01');",
        )?;
        // Nothing can be saved until this returns.
        jobs.start(db.clone(), 1, root, String::new(), Default::default())?;
        new.site.wind_down();
        Ok(())
    })
    .unwrap();
    while jobs.is_running(1) {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(jobs.status(1).state, "cancelled");
    let gone = "SELECT count(*) FROM files WHERE path_status='missing'";
    let gone: i64 = db
        .read_sync(|c| Ok(c.query_row(gone, [], |r| r.get(0))?))
        .unwrap();
    assert_eq!(gone, 0);
}

/// A mistyped `DB_PATH` during a restore must not end in an empty site.
#[test]
fn a_file_to_restore_that_is_not_there_is_an_error() {
    let Some(pg) = postgres() else {
        return;
    };
    let name = pg.new["database"].as_str().unwrap();
    pg.admin()
        .execute_batch(&format!("CREATE DATABASE {name}"))
        .unwrap();
    let url = std::env::var("TEST_DATABASE_URL").unwrap();
    let d = tempfile::tempdir().unwrap();
    let keys = KeyRing::new(&generate_key(), &[]).unwrap();
    let mut cfg = Config::for_tests(d.path());
    cfg.database_url = format!("{}/{name}", url.rsplit_once('/').unwrap().0);
    cfg.db_path_set = true;
    let place = database::configured(&cfg, &keys).unwrap().unwrap();
    let e = database::open(&place, &cfg, &keys).err().unwrap();
    assert!(e.to_string().contains("t.db"), "{e}");
    // Nobody has named the default one: this is simply a new server.
    cfg.db_path_set = false;
    let db = database::open(&place, &cfg, &keys).unwrap();
    db.write_sync(|c| filetag_server::auth::create_group(c, "one"))
        .unwrap();
    drop(db);
    // Once there is something in the database, the file does not matter.
    cfg.db_path_set = true;
    database::open(&place, &cfg, &keys).unwrap();
}
