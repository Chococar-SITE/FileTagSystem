//! The program itself: its commands, and how it stops. With
//! `TEST_DATABASE_URL` the commands are tried with PostgreSQL.

use filetag_server::auth::{self, policy};
use filetag_server::db::{self, Db};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

/// Of the first administrator.
static PASSWORD: LazyLock<String> = LazyLock::new(any_password);

fn any_password() -> String {
    hex::encode(filetag_server::crypto::generate_key())
}

const PROGRAM: &str = env!("CARGO_BIN_EXE_filetag-server");

/// The program in `dir`, with nothing set but where to listen.
fn program(dir: &Path, addr: &str) -> Command {
    set_up(Command::new(PROGRAM), dir, addr)
}

fn set_up(mut c: Command, dir: &Path, addr: &str) -> Command {
    for k in [
        "ADMIN_PASSWORD",
        "ADMIN_USERNAME",
        "APP_JWT_KEY",
        "APP_KEYFILE",
        "APP_MASTER_KEY",
        "DATABASE_URL",
        "DATA_DIR",
        "DB_PATH",
    ] {
        c.env_remove(k);
    }
    c.current_dir(dir)
        .env("HTTP_ADDR", addr)
        .env("TRANSCODE", "off")
        .stdin(Stdio::null());
    c
}

struct Server {
    child: Child,
    addr: String,
    url: String,
    dir: tempfile::TempDir,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Whether a server answers there. A connection alone proves nothing: it may
/// be another program's, or even lead back to itself.
fn healthy(addr: &str) -> bool {
    let ask = || {
        let mut s = TcpStream::connect(addr)?;
        s.set_read_timeout(Some(Duration::from_secs(5)))?;
        s.write_all(b"GET /api/health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")?;
        let mut answer = [0; 12];
        s.read_exact(&mut answer)?;
        std::io::Result::Ok(&answer == b"HTTP/1.1 200")
    };
    ask().unwrap_or(false)
}

/// `url`: a PostgreSQL database, or nothing for SQLite.
fn start(url: String) -> Server {
    start_by(|| Command::new(PROGRAM), url)
}

fn start_by(command: impl Fn() -> Command, url: String) -> Server {
    // The free port may be taken by someone else before the server has it.
    for _ in 0..5 {
        let dir = tempfile::tempdir().unwrap();
        let free = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = free.local_addr().unwrap().to_string();
        drop(free);
        let child = set_up(command(), dir.path(), &addr)
            .env("ADMIN_PASSWORD", PASSWORD.as_str())
            .env("DATABASE_URL", &url)
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let mut server = Server {
            child,
            addr,
            url: url.clone(),
            dir,
        };
        let start = Instant::now();
        while server.child.try_wait().unwrap().is_none() {
            if healthy(&server.addr) {
                return server;
            }
            assert!(start.elapsed() < Duration::from_secs(30), "does not start");
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    panic!("the server ends at once");
}

impl Server {
    fn run(&self, args: &[&str]) -> Output {
        program(self.dir.path(), &self.addr)
            .env("DATABASE_URL", &self.url)
            .args(args)
            .output()
            .unwrap()
    }

    /// The status, and the cookies that were set.
    fn post(&self, path: &str, cookies: &str, body: Value) -> (u16, String) {
        let body = body.to_string();
        let mut s = TcpStream::connect(&self.addr).unwrap();
        write!(
            s,
            "POST {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nCookie: {cookies}\r\n\
             Origin: http://localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        let mut answer = String::new();
        s.read_to_string(&mut answer).unwrap();
        let status = answer.split(' ').nth(1).unwrap().parse().unwrap();
        let set = answer.lines().filter_map(|l| {
            let (name, value) = l.split_once(": ")?;
            name.eq_ignore_ascii_case("set-cookie")
                .then(|| value.split(';').next())?
        });
        (status, set.collect::<Vec<_>>().join("; "))
    }

    /// The status, and everything that was said.
    fn get(&self, path: &str, cookies: &str) -> (u16, String) {
        let mut s = TcpStream::connect(&self.addr).unwrap();
        write!(
            s,
            "GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nCookie: {cookies}\r\n\r\n"
        )
        .unwrap();
        let mut answer = Vec::new();
        s.read_to_end(&mut answer).unwrap();
        let answer = String::from_utf8_lossy(&answer).into_owned();
        (answer.split(' ').nth(1).unwrap().parse().unwrap(), answer)
    }

    fn sign_in(&self, password: &str) -> (u16, String) {
        self.sign_in_as("admin", password)
    }

    fn sign_in_as(&self, name: &str, password: &str) -> (u16, String) {
        let body = json!({"username": name, "password": password});
        self.post("/api/auth/login", "", body)
    }

    /// Whether whoever has these cookies may do what administrators may.
    fn is_admin(&self, cookies: &str) -> bool {
        let name = filetag_server::crypto::random_hex(8);
        match self.post("/api/groups", cookies, json!({ "name": name })).0 {
            201 => true,
            403 => false,
            other => panic!("{other}"),
        }
    }

    /// Its database, beside it.
    fn db(&self) -> Db {
        let file = self.dir.path().join("data/filetag.db");
        match self.url.as_str() {
            "" => Db::open(&file),
            url => Db::connect(db::Target::parse(url).unwrap(), false),
        }
        .unwrap()
    }
}

/// A new database where the tests use PostgreSQL, or nothing for SQLite.
fn new_database() -> String {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        return String::new();
    };
    let name = format!("ft_test_{}", filetag_server::crypto::random_hex(8));
    db::connection(db::Target::parse(&url).unwrap())
        .execute_batch(&format!("CREATE DATABASE {name} TEMPLATE template0"))
        .unwrap();
    format!("{}/{name}", url.rsplit_once('/').unwrap().0)
}

/// What a command that was successful has said.
fn said(out: Output) -> String {
    assert_eq!(code(&out), 0, "{out:?}");
    String::from_utf8(out.stdout).unwrap()
}

fn new_password(said: &str) -> Option<&str> {
    let words = said.split(|c: char| !c.is_ascii_hexdigit());
    words.into_iter().find(|w| w.len() >= 16)
}

fn code(o: &Output) -> i32 {
    o.status.code().expect("ended by itself")
}

#[test]
fn commands_work_beside_a_running_server() {
    let mut server = start(new_database());
    assert_eq!(code(&server.run(&["healthcheck"])), 0);

    // A whole database, which is not replaced by the next one.
    let out = server.run(&["export-database", "copy.db"]);
    assert_eq!(code(&out), 0, "{out:?}");
    let copy = server.dir.path().join("copy.db");
    let name: String = rusqlite::Connection::open(&copy)
        .unwrap()
        .query_row("SELECT username FROM users", [], |r| r.get(0))
        .unwrap();
    assert_eq!(name, "admin");
    let before = std::fs::read(&copy).unwrap();
    let out = server.run(&["export-database", "copy.db"]);
    assert_eq!(code(&out), 1);
    assert!(String::from_utf8_lossy(&out.stderr).contains("exists already"));
    assert_eq!(std::fs::read(&copy).unwrap(), before);
    assert_eq!(code(&server.run(&["export-database"])), 1);

    let out = server.run(&["recover-admin", "nobody"]);
    assert_eq!(code(&out), 1, "{out:?}");
    assert_eq!(server.sign_in(&PASSWORD).0, 200);
    // `--password` says nothing new where passwords count anyway.
    let mut last = PASSWORD.to_string();
    for args in [
        &["recover-admin", "admin"][..],
        &["recover-admin", "--password"],
    ] {
        let said = said(server.run(args));
        let new = new_password(&said).expect("a password");
        assert_eq!(server.sign_in(&last).0, 401);
        assert_eq!(server.sign_in(new).0, 200);
        // No address, no code.
        assert!(!said.contains("One-time code"), "{said}");
        assert!(!said.contains("系統管理員"), "{said}");
        last = new.into();
    }
    let new = &*last;

    // A bad address, or anything else that is unclear, changes nothing.
    for args in [
        &["admin", "http://files.example"][..],
        &["admin", "https://10.0.0.1"],
        &["admin", "https://files.example/x"],
        &["admin", "https://files.example/x:80"],
        &["admin", "https://files.example?x"],
        &["admin", "https://files.example#x"],
        &["admin", "https://files.example\\x"],
        &["admin", "https://me@files.example"],
        &["admin", "https://files example"],
        &["admin", "https://files.example:80:80"],
        &["admin", "https://"],
        &["admin", "files.example"],
        &["https://a.example", "https://b.example"],
        &["--password", "admin", "https://files.example"],
    ] {
        let out = server.run(&[&["recover-admin"], args].concat());
        assert_eq!(code(&out), 1, "{args:?}: {out:?}");
        assert!(out.stdout.is_empty(), "{args:?}: {out:?}");
    }
    assert_eq!(server.sign_in(new).0, 200);

    // Good ones; the code counts at once.
    let mut codes = Vec::new();
    for (args, address) in [
        (
            &["admin", "https://files.example/"][..],
            "https://files.example",
        ),
        (&["http://localhost:8080"], "http://localhost:8080"),
    ] {
        let said = said(server.run(&[&["recover-admin"], args].concat()));
        let link = format!("  {address}/passkey#");
        let link = said.lines().find_map(|l| l.strip_prefix(&link));
        let link = link.expect("a link").to_string();
        assert_eq!(link.len(), 20, "{said}");
        let words = said.split_whitespace();
        let typed = words.clone().find(|w| w.replace('-', "") == link);
        assert_eq!(typed.expect("the code").len(), 23, "{said}");
        // Only for people: this output goes to a file.
        assert!(!said.contains('\x1b') && !said.contains('█'), "{said}");
        assert!(said.find("One-time code") < said.find("new password"));
        codes.push(link);
    }
    assert_eq!(server.sign_in(new).0, 401, "a new password as well");
    for (typed, want) in [(&codes[0], 400), (&codes[1], 200)] {
        let body = json!({ "code": typed });
        let r = server.post("/api/auth/passkey/code/start", "", body);
        assert_eq!(r.0, want, "the later one replaces the earlier");
    }

    server.child.kill().unwrap();
    server.child.wait().unwrap();
    assert_eq!(code(&server.run(&["healthcheck"])), 1);
    let out = server.run(&["recover-admin", "admin", "https://files.example"]);
    assert_eq!(code(&out), 0, "{out:?}");
}

/// Whoever forgot the password has tried it too often before asking for a new
/// one.
#[test]
fn a_new_password_from_the_terminal_ends_a_lockout() {
    let server = start(new_database());
    let tries = [0; 6].map(|_| server.sign_in(&any_password()).0);
    assert_eq!(tries, [401, 401, 401, 401, 401, 429]);
    assert_eq!(server.sign_in(&PASSWORD).0, 429);
    let said = said(server.run(&["recover-admin", "admin"]));
    let new = new_password(&said).expect("a password");
    assert_eq!(server.sign_in(new).0, 200);
    assert_eq!(server.sign_in(&PASSWORD).0, 401);
}

/// Where administrators sign in only with a passkey, the terminal gives a code
/// for a new one, and goes back to passwords only if asked to.
#[test]
fn recovering_where_administrators_need_a_passkey() {
    let server = start(new_database());
    let db = server.db();
    let theirs = any_password();
    let hash = auth::hash_password(&theirs).unwrap();
    let set_up = |c: &db::Connection| {
        policy::set_state(c, policy::State::On)?;
        for (name, admin) in [("ann", true), ("ben", true), ("eve", false)] {
            let id = auth::insert_user(c, name, "", &hash)?;
            if admin {
                let rule = "INSERT INTO permissions(principal_type, principal_id, resource_type,
                                                    can_admin, is_deny)
                            VALUES ('user', ?, 'system', TRUE, FALSE)";
                c.execute(rule, [id])?;
            }
        }
        let passkey = "INSERT INTO user_passkeys(user_id, credential_id, algorithm, public_key,
                         origin, backup_eligible, sign_count, name)
                       VALUES (1, 'x', -7, 'x', 'https://files.example', FALSE, 0, 'x')";
        c.execute(passkey, [])?;
        let sql = "UPDATE users SET is_active=FALSE WHERE username='ann'";
        Ok(c.execute(sql, [])?)
    };
    let ben = || server.sign_in_as("ben", &theirs);
    let (_, before) = server.sign_in(&PASSWORD);
    assert!(server.is_admin(&before));
    db.write_tx_sync(|c| set_up(c)).unwrap();
    assert_eq!(server.sign_in(&PASSWORD).0, 401);

    // A code, with an address or not, and no password.
    for args in [&["admin"][..], &["https://files.example"]] {
        let said = said(server.run(&[&["recover-admin"], args].concat()));
        assert!(said.contains("One-time code"), "{said}");
        assert!(!said.contains("new password"), "{said}");
        let link = "https://files.example/passkey#";
        assert_eq!(said.contains(link), args[0] != "admin", "{said}");
        let mut words = said.split_whitespace();
        let typed = words.find(|w| w.len() == 23 && w.matches('-').count() == 3);
        let body = json!({ "code": typed.expect("a code") });
        let r = server.post("/api/auth/passkey/code/start", "", body);
        assert_eq!(r.0, 200, "{said}");
        // At once, not when the code is used.
        let left = db.read_sync(|c| policy::has_passkey(c, 1)).unwrap();
        assert!(!left);
        assert_eq!(server.post("/api/groups", &before, json!({})).0, 401);
        // The password signs in again, but not as an administrator.
        let (status, cookies) = server.sign_in(&PASSWORD);
        assert_eq!(status, 200);
        assert!(!server.is_admin(&cookies));
    }
    assert_eq!(db.read_sync(policy::state).unwrap(), policy::State::On);

    // Back to passwords: the others' may have leaked long ago.
    let (status, bens) = ben();
    assert_eq!(status, 200);
    let first = said(server.run(&["recover-admin", "--password", "admin"]));
    assert_eq!(db.read_sync(policy::state).unwrap(), policy::State::Off);
    let lines: Vec<&str> = first.lines().map(str::trim).collect();
    assert!(lines.contains(&"ben") && !lines.contains(&"eve"), "{first}");
    // Also of one who is deactivated, and may not stay so.
    assert!(lines.contains(&"ann"), "{first}");
    db.write_sync(|c| Ok(c.execute("UPDATE users SET is_active=TRUE", [])?))
        .unwrap();
    assert_eq!(server.sign_in_as("ann", &theirs).0, 401);
    assert!(!first.contains("One-time code"), "{first}");
    assert_eq!(server.sign_in(&PASSWORD).0, 401);
    let (status, cookies) = server.sign_in(new_password(&first).expect("a password"));
    assert_eq!(status, 200);
    assert!(server.is_admin(&cookies));
    assert_eq!(server.post("/api/groups", &bens, json!({})).0, 401);
    assert_eq!(ben().0, 401);
    assert_eq!(server.sign_in_as("eve", &theirs).0, 200);
    let sql = "SELECT count(*) FROM audit_log WHERE action='admin.passkey' AND user_id IS NULL";
    let noted: i64 = db
        .read_sync(|c| Ok(c.query_row(sql, [], |r| r.get(0))?))
        .unwrap();
    assert_eq!(noted, 1);
}

/// A command must find the database there is, not make one, nor a key.
#[test]
fn commands_make_nothing_themselves() {
    let dir = tempfile::tempdir().unwrap();
    // No server can listen there: one started by mistake ends at once.
    let run = |args: &[&str]| program(dir.path(), "nowhere").args(args).output().unwrap();
    for args in [&["recover-admin", "admin"][..], &["export-database", "x"]] {
        assert_eq!(code(&run(args)), 1, "{args:?}");
    }
    // Mistyped, or only a question: no second server.
    let out = run(&["recover_admin", "admin"]);
    assert_eq!(code(&out), 2);
    assert!(String::from_utf8_lossy(&out.stderr).contains("recover-admin"));
    let out = run(&["--help"]);
    assert_eq!(code(&out), 0);
    assert!(String::from_utf8_lossy(&out.stdout).contains("export-database"));
    let out = run(&["--version"]);
    assert_eq!(code(&out), 0);
    assert!(String::from_utf8_lossy(&out.stdout).contains(env!("CARGO_PKG_VERSION")));
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

/// Only the server upgrades a database: an older server may be using it, or the
/// upgrade may yet be called off.
#[test]
fn commands_leave_a_database_of_another_version_alone() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    std::fs::create_dir(&data).unwrap();
    let migrations = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/db/migrations");
    let mut files: Vec<_> = std::fs::read_dir(migrations)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    files.sort();
    let c = rusqlite::Connection::open(data.join("filetag.db")).unwrap();
    for file in &files[..5] {
        c.execute_batch(&std::fs::read_to_string(file).unwrap())
            .unwrap();
    }
    let user = "INSERT INTO users(username, email, password_hash) VALUES ('admin', '', '')";
    c.execute(user, []).unwrap();
    drop(c);
    let all = || -> std::collections::BTreeMap<_, _> {
        let files = std::fs::read_dir(&data).unwrap().map(|e| e.unwrap().path());
        files
            .map(|p| (p.clone(), std::fs::read(p).unwrap()))
            .collect()
    };
    // As a server that has stopped leaves it, as a copy is, and a newer one.
    for (mode, version) in [("WAL", 5), ("DELETE", 5), ("DELETE", 999)] {
        let c = rusqlite::Connection::open(data.join("filetag.db")).unwrap();
        let set = format!("PRAGMA journal_mode = {mode}");
        c.query_row(&set, [], |_| Ok(())).unwrap();
        c.pragma_update(None, "user_version", version).unwrap();
        drop(c);
        let before = all();
        assert_eq!(before.len(), 1);
        for args in [&["export-database", "x.db"][..], &["recover-admin"]] {
            let out = program(dir.path(), "nowhere").args(args).output().unwrap();
            assert_eq!(code(&out), 1, "{args:?}: {out:?}");
            let said = String::from_utf8_lossy(&out.stderr);
            assert!(
                said.contains(&format!("schema v{version}, not v")),
                "{said}"
            );
            assert!(
                all() == before,
                "{args:?} changed something: {mode} {version}"
            );
        }
        assert!(!dir.path().join("x.db").exists());
    }
}

/// Found out before there is a database: one that exists already keeps the next
/// start from showing the setup wizard.
#[test]
fn a_short_key_for_sessions_is_refused_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let run = |key: &str| {
        let mut c = program(dir.path(), "nowhere");
        let c = c
            .env("ADMIN_PASSWORD", PASSWORD.as_str())
            .env("APP_JWT_KEY", key);
        let out = c.output().unwrap();
        assert_eq!(code(&out), 1);
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let said = run("only-31-characters-0123456789ab");
    assert!(
        said.contains("APP_JWT_KEY must have at least 32 characters"),
        "{said}"
    );
    assert!(!said.contains("0123456789ab"), "{said}");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    let said = run("exactly-32-characters-0123456789");
    assert!(said.contains("HTTP_ADDR"), "{said}");
}

/// A time that is too long to be taken as written is one that was mistyped,
/// perhaps: the log says which setting, once, when the server starts.
#[test]
fn a_time_that_is_cut_short_is_mentioned() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = program(dir.path(), "nowhere");
    let c = c.env("ADMIN_PASSWORD", PASSWORD.as_str());
    let c = c
        .env("REFRESH_TTL", "99999999h")
        .env("ACCESS_TTL", "876000h");
    let out = c.output().unwrap();
    assert_eq!(code(&out), 1, "nowhere to listen");
    let said = String::from_utf8_lossy(&out.stdout);
    let note = "REFRESH_TTL is more than 100 years: 100 years is used instead";
    assert_eq!(said.matches(note).count(), 1, "{said}");
    assert!(
        !said.contains("99999999") && !said.contains("ACCESS_TTL"),
        "{said}"
    );
}

/// Settings that cannot be read are not settings that are not there: with the
/// defaults, everything that protects the site would be off.
#[test]
fn a_settings_file_that_cannot_be_read_stops_everything() {
    let big5 = b"# settings\n# \xb3\xf8\xa9w\nADMIN_PASSWORD=s3cret-in-the-file\n";
    // What Notepad once called "Unicode", without the mark that says so.
    let utf16 = b"A\0=\0b\0\n\0";
    // A folder is as good as a file without the permission to read it, which
    // root has.
    for (text, why) in [
        (Some(&big5[..]), "line 2"),
        (Some(&utf16[..]), "NUL"),
        (None, ".env"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(".env");
        match text {
            Some(text) => std::fs::write(file, text).unwrap(),
            None => std::fs::create_dir(file).unwrap(),
        }
        for args in [
            &[][..],
            &["healthcheck"],
            &["recover-admin"],
            &["export-database", "x"],
        ] {
            // It cannot listen there: had it gone on, it would say so.
            let out = program(dir.path(), "nowhere").args(args).output().unwrap();
            let said = String::from_utf8_lossy(&out.stderr);
            assert_eq!(code(&out), 1, "{args:?}: {said}");
            assert!(said.contains(".env") && said.contains(why), "{said}");
            assert!(!said.contains("s3cret"), "{said}");
            assert!(!String::from_utf8_lossy(&out.stdout).contains("s3cret"));
        }
        // Nothing was begun, and what needs no settings still works.
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        let out = program(dir.path(), "nowhere").arg("--version").output();
        assert_eq!(code(&out.unwrap()), 0);
    }
}

/// What an editor puts before the first line does not hide it, and of a
/// setting that is there twice the last one counts, but not over the
/// environment.
#[test]
fn the_first_line_counts_and_the_last_of_two() {
    let refused = |text: &str, env: &str| {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".env"), text).unwrap();
        let mut c = program(dir.path(), "nowhere");
        let c = c
            .env("ADMIN_PASSWORD", PASSWORD.as_str())
            .env("API_RATE_BURST", env);
        let out = c.output().unwrap();
        assert_eq!(code(&out), 1);
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let said = refused("\u{feff}COOKIE_SECURE=maybe\n", "1");
    assert!(said.contains("COOKIE_SECURE=\"maybe\""), "{said}");
    let said = refused("COOKIE_SECURE=false\nCOOKIE_SECURE=maybe\n", "1");
    assert!(said.contains("COOKIE_SECURE=\"maybe\""), "{said}");
    let said = refused("COOKIE_SECURE=maybe\nCOOKIE_SECURE=false\n", "1");
    assert!(!said.contains("COOKIE_SECURE"), "{said}");
    let said = refused("API_RATE_BURST=a\nAPI_RATE_BURST=b\n", "outside");
    assert!(said.contains("API_RATE_BURST=\"outside\""), "{said}");
}

/// The same for a variable: it is set, only not to anything that can be used.
#[cfg(unix)]
#[test]
fn a_variable_that_is_not_unicode_is_an_error() {
    use std::os::unix::ffi::OsStrExt;
    let bad = std::ffi::OsStr::from_bytes(b"hidden\xe9");
    let dir = tempfile::tempdir().unwrap();
    let run = |name: &str, args: &[&str]| {
        let mut c = program(dir.path(), "nowhere");
        let out = c.env(name, bad).args(args).output().unwrap();
        assert_eq!(code(&out), 1, "{name}");
        let said = [out.stdout, out.stderr].concat();
        let said = String::from_utf8_lossy(&said).into_owned();
        assert!(said.contains(name), "{name}: {said}");
        assert!(said.contains("is not valid Unicode"), "{said}");
        assert!(!said.contains("hidden"), "{said}");
    };
    for name in [
        "REQUIRE_ADMIN_2FA",
        "DATA_DIR",
        "DATABASE_URL",
        "APP_MASTER_KEY",
        "APP_JWT_KEY",
        "ADMIN_USERNAME",
        "ADMIN_PASSWORD",
        "GITHUB_OAUTH_CLIENT_SECRET",
        "WEB_DIST",
        "RUST_LOG",
    ] {
        run(name, &[]);
    }
    run("DATA_DIR", &["recover-admin"]);
    run("HTTP_ADDR", &["healthcheck"]);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

/// Few open files are allowed by default, but more if the program asks.
#[cfg(unix)]
#[test]
fn it_may_have_many_open_files() {
    let few = || {
        let mut c = Command::new("sh");
        c.args(["-c", "ulimit -S -n 64 && exec \"$0\"", PROGRAM]);
        c
    };
    let server = start_by(few, String::new());
    let open: Vec<_> = (0..100)
        .map(|_| TcpStream::connect(&server.addr).unwrap())
        .collect();
    assert!(healthy(&server.addr));
    drop(open);
}

/// There is room for so many connections, and those that ask nothing do not
/// keep it for long.
#[test]
fn connections_are_limited_as_set() {
    let limited = || {
        let mut c = Command::new(PROGRAM);
        c.env("MAX_CONNECTIONS", "4")
            .env("FIRST_REQUEST_TIMEOUT", "4s");
        c
    };
    let server = start_by(limited, String::new());
    // More than there is room for: the others are closed at once. The first
    // time, the one that asked whether the server is up may still have a place.
    let mut silent = Vec::new();
    for _ in 0..2 {
        silent.extend((0..8).map(|_| TcpStream::connect(&server.addr).unwrap()));
        assert!(!healthy(&server.addr), "there is still room");
        std::thread::sleep(Duration::from_millis(300));
    }
    let start = Instant::now();
    while !healthy(&server.addr) {
        assert!(start.elapsed() < Duration::from_secs(30), "stays full");
        std::thread::sleep(Duration::from_millis(100));
    }
    drop(silent);
}

/// Backups and the database may be symlinks to a bigger disk. Whoever may read
/// that disk must not find them there.
#[cfg(unix)]
#[test]
fn what_is_the_servers_own_is_not_served_through_links() {
    let linked = || {
        let mut c = Command::new("sh");
        let links = "mkdir -p data big/backups && echo 1 > big/film.txt &&
            ln -s ../big/backups data/backups && ln -s ../big/site.db data/filetag.db &&
            exec \"$0\"";
        c.args(["-c", links, PROGRAM]);
        c
    };
    let server = start_by(linked, String::new());
    let big = server.dir.path().join("big");
    let start = Instant::now();
    let backup = loop {
        let mut found = std::fs::read_dir(big.join("backups")).unwrap().flatten();
        let name = found.find_map(|e| e.file_name().into_string().ok());
        if let Some(name) = name.filter(|n| n.ends_with(".db")) {
            break name;
        }
        assert!(start.elapsed() < Duration::from_secs(20), "no backup");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(big.join("site.db").is_file());

    let (_, cookies) = server.sign_in(&PASSWORD);
    let body = json!({"name": "big", "type": "local", "root_path": big});
    assert_eq!(server.post("/api/storages", &cookies, body).0, 201);
    let list = |path: &str| server.get(&format!("/api/files?storage_id=1&path={path}"), &cookies);
    let raw = |path: &str| {
        let url = format!("/api/storages/1/raw?path={path}");
        server.get(&url, &cookies).0
    };
    let (status, all) = list("");
    assert_eq!(status, 200);
    assert!(all.contains("film.txt"), "{all}");
    assert!(!all.contains("site.db"), "{all}");
    assert!(!all.contains("backups"), "{all}");
    assert_eq!(raw("film.txt"), 200);
    for p in ["site.db", "site.db-wal", &format!("backups/{backup}")] {
        assert_eq!(raw(p), 404, "{p}");
    }
    assert_eq!(list("backups/").0, 404);
}

/// Others with an account on the machine get to read nothing that it keeps.
#[cfg(unix)]
#[test]
fn what_the_server_makes_is_its_own() {
    use std::os::unix::fs::PermissionsExt;
    let server = start(new_database());
    let mode = |p: &str| {
        let meta = server.dir.path().join(p).metadata().unwrap();
        meta.permissions().mode() & 0o777
    };
    assert_eq!(mode("data"), 0o700);
    assert_eq!(mode("data/thumbnails"), 0o700);
    if server.url.is_empty() {
        assert_eq!(mode("data/filetag.db"), 0o600);
    }
}

/// What takes the log may end before the server does (`2>&1 | tee`): then the
/// lines are lost, and nothing else.
#[cfg(unix)]
#[test]
fn it_goes_on_when_nobody_reads_the_log() {
    let (reader, writer) = std::io::pipe().unwrap();
    let piped = || {
        let mut c = Command::new("sh");
        c.args(["-c", "exec \"$0\" >&2", PROGRAM])
            .env("SCAN_MAX_ITEMS", "1")
            .stderr(writer.try_clone().unwrap());
        c
    };
    let mut server = start_by(piped, String::new());
    let (_, cookies) = server.sign_in(&PASSWORD);
    let lib = server.dir.path().join("lib");
    std::fs::create_dir(&lib).unwrap();
    for f in ["1.txt", "2.txt"] {
        std::fs::write(lib.join(f), b"x").unwrap();
    }
    drop(reader);

    // A scan that fails says so in the log.
    let body = json!({"name": "lib", "type": "local", "root_path": lib});
    assert_eq!(server.post("/api/storages", &cookies, body).0, 201);
    let scan = || server.post("/api/storages/1/scan", &cookies, json!({})).0;
    assert_eq!(scan(), 202);
    let start = Instant::now();
    loop {
        let (_, said) = server.get("/api/storages/1/status", &cookies);
        if said.contains("\"error\"") && !said.contains("\"scanning\"") {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(10), "{said}");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(scan(), 202, "another one");

    // So does stopping.
    let stop = Command::new("kill")
        .arg(server.child.id().to_string())
        .status();
    assert!(stop.unwrap().success());
    assert_eq!(server.child.wait().unwrap().code(), Some(0));
}

/// `docker stop` waits 10 seconds, whatever the server is doing; and afterwards
/// `filetag.db` can be copied by itself.
#[cfg(unix)]
#[test]
fn stopping_is_quick_and_leaves_one_complete_file() {
    let mut server = start(String::new());
    let (status, cookies) = server.sign_in(&PASSWORD);
    assert_eq!(status, 200);
    for i in 0..5 {
        let body = json!({"name": format!("g{i}")});
        assert_eq!(server.post("/api/groups", &cookies, body).0, 201);
    }
    // Moving to a server that never says anything.
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let body = json!({"password": *PASSWORD, "database": {"kind": "postgres",
        "host": "127.0.0.1", "port": silent.local_addr().unwrap().port(),
        "tls": "off", "database": "x", "user": "x", "password": "x"}});
    assert_eq!(server.post("/api/database/move", &cookies, body).0, 202);
    let _waiting = silent.accept().unwrap();

    let stop = Command::new("kill")
        .arg(server.child.id().to_string())
        .status();
    assert!(stop.unwrap().success());
    let start = Instant::now();
    let status = loop {
        if let Some(status) = server.child.try_wait().unwrap() {
            break status;
        }
        assert!(start.elapsed() < Duration::from_secs(5), "does not stop");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(status.code(), Some(0));

    let copy = server.dir.path().join("copy.db");
    std::fs::copy(server.dir.path().join("data/filetag.db"), &copy).unwrap();
    let groups: i64 = rusqlite::Connection::open(&copy)
        .unwrap()
        .query_row("SELECT count(*) FROM groups", [], |r| r.get(0))
        .unwrap();
    assert_eq!(groups, 5);
}
