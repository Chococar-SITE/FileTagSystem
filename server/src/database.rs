//! Which database the site uses: `DATABASE_URL`, what was chosen in the web UI
//! (kept in `database.json` in the data folder), or the SQLite file. Also has
//! databases made on a PostgreSQL server, and moves everything to another one.

use crate::config::Config;
use crate::crypto::{self, KeyRing};
use crate::db::transfer::{self, Progress};
use crate::db::{self, Connection, Db, Target, Tls};
use crate::error::{Error, Result};
use filetag_shared::{DatabaseCheck, DatabaseChoice, LoginRequest, PostgresServer, TlsChoice};
use rusqlite::ErrorCode;
use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub enum Place {
    File(PathBuf),
    Postgres(Box<Target>),
}

fn settings_file(cfg: &Config) -> PathBuf {
    cfg.data_dir.join("database.json")
}

/// The database to use, or `None` if nobody has said yet: then the web UI asks.
pub fn configured(cfg: &Config, keys: &KeyRing) -> Result<Option<Place>> {
    if !cfg.database_url.is_empty() {
        let target = Target::parse(&cfg.database_url)
            .map_err(|e| Error::internal(format!("DATABASE_URL: {e}")))?;
        return Ok(Some(Place::Postgres(Box::new(target))));
    }
    if let Some(target) = chosen(cfg, keys)? {
        return Ok(Some(Place::Postgres(Box::new(target))));
    }
    let known = cfg.unattended || cfg.db_path.exists();
    Ok(known.then(|| Place::File(cfg.db_path.clone())))
}

/// The one chosen in the web UI.
fn chosen(cfg: &Config, keys: &KeyRing) -> Result<Option<Target>> {
    let file = settings_file(cfg);
    let server = load(&file, keys)
        .map_err(|e| Error::internal(format!("database settings {}: {e}", file.display())))?;
    server.map(|s| target(&s)).transpose()
}

fn load(file: &Path, keys: &KeyRing) -> Result<Option<PostgresServer>> {
    let text = match std::fs::read(file) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(Error::Io(e)),
    };
    let mut server: PostgresServer = serde_json::from_slice(&text).map_err(Error::internal)?;
    server.password = keys
        .decrypt_str(&server.password)
        .map_err(|e| Error::internal(format!("{e} (is it still the same master key?)")))?;
    Ok(Some(server))
}

fn save(file: &Path, server: &PostgresServer, keys: &KeyRing) -> Result<()> {
    let sealed = PostgresServer {
        password: keys.encrypt_str(&server.password)?,
        admin: None,
        ..server.clone()
    };
    let text = serde_json::to_vec_pretty(&sealed).map_err(Error::internal)?;
    crypto::write_secret_file(file, &text)
}

/// Opens the database for the server, waiting a while for one that is only
/// just starting (as after a reboot, or with Docker Compose).
pub fn open(place: &Place, cfg: &Config, keys: &KeyRing) -> Result<Db> {
    let target = match place {
        Place::File(path) => return Db::open(path),
        Place::Postgres(target) => target,
    };
    let start = Instant::now();
    let db = loop {
        match Db::connect((**target).clone(), true) {
            Err(e) if unreachable(&e) && start.elapsed() < Duration::from_secs(60) => {
                tracing::warn!("waiting for the database: {e}");
                std::thread::sleep(Duration::from_secs(3));
            }
            result => break result?,
        }
    };
    // Now with DATABASE_URL, but not before: bring along what there is.
    if !cfg.database_url.is_empty() && db.read_sync(transfer::is_empty)? {
        bring_along(&db, target, cfg, keys)?;
    }
    Ok(db)
}

/// Copies what the server used until now to `db`, which is empty.
fn bring_along(db: &Db, target: &Target, cfg: &Config, keys: &KeyRing) -> Result<()> {
    let old = match chosen(cfg, keys)? {
        Some(t) if t.to_string() == target.to_string() => return Ok(()),
        Some(t) => Place::Postgres(Box::new(t)),
        None if cfg.db_path.exists() => Place::File(cfg.db_path.clone()),
        // Mistyped while restoring a backup? An empty site would look as if
        // everything were lost.
        None if cfg.db_path_set => {
            return Err(Error::internal(format!(
                "DATABASE_URL names an empty database, and DB_PATH a file that is not there: {}. Correct DB_PATH, or remove it to start with nothing",
                cfg.db_path.display()
            )))
        }
        None => return Ok(()),
    };
    let name = describe(&old).0;
    tracing::info!("copying everything from {name}");
    let old = match old {
        Place::File(path) => Db::open(&path),
        Place::Postgres(t) => Db::connect(*t, true),
    }
    // Starting without it would look as if everything were lost.
    .map_err(|e| {
        Error::internal(format!(
            "DATABASE_URL names an empty database, and {name}, used until now, cannot be read: {e}. To start with nothing, move it (or {}) away",
            settings_file(cfg).display()
        ))
    })?;
    db.write_sync(|to| old.read_sync(|from| transfer::copy(from, to, |_| ())))?;
    tracing::info!("copied; the old database stays as it is, unused");
    Ok(())
}

fn unreachable(e: &Error) -> bool {
    matches!(e, Error::Db(e) if e.sqlite_error_code() == Some(ErrorCode::SystemIoFailure))
}

/// `user@host:5432/database`, or the file's name; and whether what is sent
/// there is encrypted.
pub fn describe(place: &Place) -> (String, bool) {
    match place {
        Place::File(path) => (
            path.file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into(),
            false,
        ),
        Place::Postgres(t) => (t.to_string(), t.is_encrypted()),
    }
}

// ── choosing one ─────────────────────────────────────────────────────────────

fn tls(server: &PostgresServer) -> Tls {
    match server.tls {
        TlsChoice::Off => Tls::Off,
        TlsChoice::Public => Tls::Public,
        TlsChoice::Ca => Tls::Ca(server.ca.clone()),
    }
}

fn target(server: &PostgresServer) -> Result<Target> {
    let mut config = tokio_postgres::Config::new();
    config
        .host(&server.host)
        .port(server.port)
        .dbname(&server.database)
        .user(&server.user)
        .password(&server.password);
    Target::new(config, &tls(server))
}

fn trimmed(server: &PostgresServer) -> Result<PostgresServer> {
    let name = |s: &str, what: &str| -> Result<String> {
        let s = s.trim();
        // PostgreSQL would cut longer ones off, and then not find them.
        if s.is_empty() || s.len() > 63 || s.chars().any(char::is_control) {
            return Err(Error::invalid(format!("{what} is missing or invalid")));
        }
        Ok(s.into())
    };
    let host = server.host.trim();
    if host.is_empty() || host.contains(|c: char| c.is_whitespace() || c.is_control()) {
        return Err(Error::invalid("the server's address is missing or invalid"));
    }
    Ok(PostgresServer {
        host: host.trim_matches(['[', ']']).into(),
        database: name(&server.database, "the database's name")?,
        user: name(&server.user, "the account's name")?,
        ..server.clone()
    })
}

/// What PostgreSQL says is for whoever is setting up the connection to read.
fn explained(e: Error) -> Error {
    match e {
        Error::Db(rusqlite::Error::SqliteFailure(_, Some(m))) => {
            Error::invalid(format!("database: {m}"))
        }
        e => e,
    }
}

/// Tries a choice, without changing anything.
pub fn check(choice: &DatabaseChoice) -> Result<DatabaseCheck> {
    let server = match choice {
        DatabaseChoice::Sqlite => {
            return Ok(DatabaseCheck {
                version: None,
                users: 0,
            })
        }
        DatabaseChoice::Postgres(server) => trimmed(server)?,
    };
    let look = || match &server.admin {
        Some(admin) => {
            let c = administer(&server, admin)?;
            may_create(&c, &server)?;
            Ok((version(&c)?, 0))
        }
        None => {
            let c = db::connection(target(&server)?);
            let version = version(&c)?;
            let schema = db::schema_version(&c)?;
            db::must_be_known(schema)?;
            let users = match schema {
                0 => {
                    db::must_be_unused(&c)?;
                    let sql = "SELECT has_schema_privilege('public', 'CREATE')";
                    if !c.query_row(sql, [], |r| r.get(0))? {
                        return Err(Error::invalid(
                            "this account may not make tables in the database",
                        ));
                    }
                    0
                }
                _ => c.query_row("SELECT count(*) FROM users", [], |r| r.get(0))?,
            };
            Ok((version, users))
        }
    };
    let (version, users) = look().map_err(explained)?;
    Ok(DatabaseCheck {
        version: Some(version),
        users,
    })
}

fn version(c: &Connection) -> Result<String> {
    db::check_postgres(c)?;
    let sql = "SELECT current_setting('server_version')";
    let v: String = c.query_row(sql, [], |r| r.get(0))?;
    // Some add what they are built for: "16.16 (Ubuntu 16.16-0ubuntu0.24.04.1)".
    Ok(v.split(' ').next().unwrap_or_default().into())
}

/// A database that was chosen, ready to be used.
pub struct Prepared {
    choice: DatabaseChoice,
    made: Option<Made>,
    /// Has everything been copied to it?
    filled: Cell<bool>,
}

/// What had to be made for it, so that it can be removed if it was in vain.
struct Made {
    server: PostgresServer,
    admin: LoginRequest,
}

/// Checks a choice, and makes the database and account if asked to.
pub fn prepare(choice: &DatabaseChoice) -> Result<Prepared> {
    let server = match choice {
        DatabaseChoice::Sqlite => {
            return Ok(Prepared {
                choice: DatabaseChoice::Sqlite,
                made: None,
                filled: Cell::default(),
            })
        }
        DatabaseChoice::Postgres(server) => trimmed(server)?,
    };
    let Some(admin) = &server.admin else {
        return Ok(Prepared {
            choice: DatabaseChoice::Postgres(server),
            made: None,
            filled: Cell::default(),
        });
    };
    let mut own = PostgresServer {
        password: crypto::random_hex(48),
        admin: None,
        ..server.clone()
    };
    own.password = provision(&server, admin, own.password).map_err(explained)?;
    Ok(Prepared {
        made: Some(Made {
            server: own.clone(),
            admin: admin.clone(),
        }),
        choice: DatabaseChoice::Postgres(own),
        filled: Cell::default(),
    })
}

impl Prepared {
    pub fn place(&self, cfg: &Config) -> Result<Place> {
        Ok(match &self.choice {
            DatabaseChoice::Sqlite => Place::File(cfg.db_path.clone()),
            DatabaseChoice::Postgres(server) => Place::Postgres(Box::new(target(server)?)),
        })
    }

    /// Opens it, with everything that is in `from`.
    pub fn open(
        &self,
        cfg: &Config,
        from: Option<&Connection>,
        step: impl Fn(Progress),
    ) -> Result<Db> {
        let place = self.place(cfg)?;
        match (&place, from) {
            (Place::Postgres(target), from) => {
                let db = Db::connect((**target).clone(), true).map_err(explained)?;
                if let Some(from) = from {
                    db.write_sync(|to| transfer::copy(from, to, step))?;
                    self.filled.set(true);
                }
                Ok(db)
            }
            (Place::File(path), None) => Db::open(path),
            (Place::File(path), Some(from)) => {
                let new = db::beside(path, ".new");
                db::export(from, &new, step)?;
                set_aside(path)?;
                std::fs::rename(&new, path)?;
                Db::open(path)
            }
        }
    }

    /// Remembers the choice for the next start.
    pub fn save(&self, cfg: &Config, keys: &KeyRing) -> Result<()> {
        let file = settings_file(cfg);
        match &self.choice {
            DatabaseChoice::Postgres(server) => save(&file, server, keys),
            DatabaseChoice::Sqlite => match std::fs::remove_file(&file) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(Error::Io(e)),
                _ => Ok(()),
            },
        }
    }

    /// Leaves everything as it was before [`prepare`]. Call it when the
    /// database is not used after all, or a second try would find it taken.
    pub fn undo(self) {
        let undo = || match (&self.made, &self.choice) {
            (Some(made), _) => {
                let c = administer(&made.server, &made.admin)?;
                remove(&c, &made.server)
            }
            (None, DatabaseChoice::Postgres(server)) if self.filled.get() => {
                transfer::clear(&db::connection(target(server)?))
            }
            _ => Ok(()),
        };
        if let Err(e) = undo() {
            tracing::warn!("cannot remove what is in the new database: {e}");
        }
    }
}

/// An SQLite file that is there already, from before a move to PostgreSQL, is
/// kept, but under another name.
fn set_aside(path: &Path) -> Result<()> {
    let stamp = crate::clock::file_stamp(crate::clock::now());
    for end in ["", "-wal", "-shm"] {
        let old = db::beside(path, &format!(".old-{stamp}{end}"));
        match std::fs::rename(db::beside(path, end), old) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(Error::Io(e)),
            _ => {}
        }
    }
    Ok(())
}

// ── making one ───────────────────────────────────────────────────────────────

/// Signs in with the account that may make databases.
fn administer(server: &PostgresServer, admin: &LoginRequest) -> Result<Connection> {
    let target = target(&PostgresServer {
        database: "postgres".into(),
        user: admin.username.trim().into(),
        password: admin.password.clone(),
        admin: None,
        ..server.clone()
    })?;
    Ok(db::connection(target))
}

fn is_superuser(c: &Connection) -> Result<bool> {
    let sql = "SELECT rolsuper FROM pg_roles WHERE rolname = current_user";
    Ok(c.query_row(sql, [], |r| r.get(0))?)
}

fn may_create(c: &Connection, server: &PostgresServer) -> Result<()> {
    let sql = "SELECT rolsuper OR (rolcreaterole AND rolcreatedb) FROM pg_roles
               WHERE rolname = current_user";
    if !c.query_row(sql, [], |r| r.get(0))? {
        return Err(Error::invalid(
            "the administrator account may not make databases and accounts",
        ));
    }
    let taken = |sql: &str, name: &str| c.query_row(sql, [name], |r| r.get::<_, bool>(0));
    // Another program's, perhaps; its password must not be changed.
    if taken(
        "SELECT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = CAST(? AS TEXT))",
        &server.user,
    )? {
        return Err(Error::conflict("the account exists already"));
    }
    if taken(
        "SELECT EXISTS (SELECT 1 FROM pg_database WHERE datname = CAST(? AS TEXT))",
        &server.database,
    )? {
        return Err(Error::conflict("the database exists already"));
    }
    Ok(())
}

fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Makes an account that can do nothing but sign in, and a database that only
/// it can use. Returns the account's password.
fn provision(server: &PostgresServer, admin: &LoginRequest, password: String) -> Result<String> {
    let c = administer(server, admin)?;
    db::check_postgres(&c)?;
    may_create(&c, server)?;
    let (name, user) = (quoted(&server.database), quoted(&server.user));
    // Sent as a hash, so that the password itself is in nobody's log.
    let hash = postgres_protocol::password::scram_sha_256(password.as_bytes());
    c.execute_batch(&format!("CREATE ROLE {user} LOGIN PASSWORD '{hash}'"))?;
    let make = || {
        belong(&c, &user, true)?;
        c.execute_batch(&format!(
            "CREATE DATABASE {name} OWNER {user} ENCODING 'UTF8' TEMPLATE template0"
        ))?;
        belong(&c, &user, false)?;
        let own = target(&PostgresServer {
            password: password.clone(),
            admin: None,
            ..server.clone()
        })?;
        db::connection(own).execute_batch(&format!("REVOKE ALL ON DATABASE {name} FROM PUBLIC"))?;
        Ok(password.clone())
    };
    make().inspect_err(|_: &Error| {
        let _ = remove(&c, server);
    })
}

/// Has the administrator be a member of the account's role, or not. Needed to
/// hand something over to another account, or to remove what it owns, unless
/// they are a superuser.
fn belong(c: &Connection, user: &str, member: bool) -> Result<()> {
    if !is_superuser(c)? {
        c.execute_batch(&match member {
            true => format!("GRANT {user} TO CURRENT_USER"),
            false => format!("REVOKE {user} FROM CURRENT_USER"),
        })?;
    }
    Ok(())
}

/// Removes the database and account that [`provision`] made.
fn remove(c: &Connection, server: &PostgresServer) -> Result<()> {
    let (name, user) = (quoted(&server.database), quoted(&server.user));
    belong(c, &user, true)?;
    let drop = |how| c.execute_batch(&format!("DROP DATABASE IF EXISTS {name}{how}"));
    // Only a superuser may end the autovacuum that may be at work in it, so
    // FORCE is refused then, before it ends anything. Without FORCE PostgreSQL
    // has autovacuum leave, and waits 5 seconds for everybody else. Those left
    // after that are our own connections, for which FORCE is needed.
    drop(" WITH (FORCE)")
        .or_else(|_| drop(""))
        .or_else(|_| drop(" WITH (FORCE)"))?;
    c.execute_batch(&format!("DROP ROLE IF EXISTS {user}"))?;
    Ok(())
}
