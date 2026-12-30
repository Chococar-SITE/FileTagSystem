//! The database (§4.0, §7.1): SQLite in a file, or PostgreSQL. One write
//! connection behind a mutex — the server is the sole writer, which serializes
//! writes and rules out "database is locked" — plus a small pool of read-only
//! connections that run concurrently.

mod pg;
mod sql;
pub mod transfer;

pub use pg::{Target, Tls};
pub use sql::{
    params, params_from_iter, Connection, Param, Params, Row, Rows, Statement, Transaction,
};

use crate::error::{Error, Result};
use rusqlite::config::DbConfig;
use rusqlite::OpenFlags;
use sql::Backend;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};

const MIGRATIONS: &[(i64, &str, &str)] = &[
    (
        1,
        "0001_init.sql",
        include_str!("db/migrations/0001_init.sql"),
    ),
    (
        2,
        "0002_fts.sql",
        include_str!("db/migrations/0002_fts.sql"),
    ),
    (
        3,
        "0003_tag_governance.sql",
        include_str!("db/migrations/0003_tag_governance.sql"),
    ),
    (
        4,
        "0004_scan_and_2fa.sql",
        include_str!("db/migrations/0004_scan_and_2fa.sql"),
    ),
    (
        5,
        "0005_session_cutoff.sql",
        include_str!("db/migrations/0005_session_cutoff.sql"),
    ),
    (
        6,
        "0006_user_sessions.sql",
        include_str!("db/migrations/0006_user_sessions.sql"),
    ),
    (
        7,
        "0007_missing_index.sql",
        include_str!("db/migrations/0007_missing_index.sql"),
    ),
    (
        8,
        "0008_transcode.sql",
        include_str!("db/migrations/0008_transcode.sql"),
    ),
    (
        9,
        "0009_indexes.sql",
        include_str!("db/migrations/0009_indexes.sql"),
    ),
    (
        10,
        "0010_tag_rules.sql",
        include_str!("db/migrations/0010_tag_rules.sql"),
    ),
    (
        11,
        "0011_passkeys.sql",
        include_str!("db/migrations/0011_passkeys.sql"),
    ),
    (
        12,
        "0012_passkey_codes.sql",
        include_str!("db/migrations/0012_passkey_codes.sql"),
    ),
    (
        13,
        "0013_admin_passkey.sql",
        include_str!("db/migrations/0013_admin_passkey.sql"),
    ),
];

/// The versions after [`PG_FIRST`], for PostgreSQL. Numbers and meaning are the
/// same as in `MIGRATIONS`.
const PG_MIGRATIONS: &[(i64, &str, &str)] = &[
    (
        10,
        "0010_tag_rules.sql",
        include_str!("db/postgres/0010_tag_rules.sql"),
    ),
    (
        11,
        "0011_passkeys.sql",
        include_str!("db/postgres/0011_passkeys.sql"),
    ),
    (
        12,
        "0012_passkey_codes.sql",
        include_str!("db/postgres/0012_passkey_codes.sql"),
    ),
    (
        13,
        "0013_admin_passkey.sql",
        include_str!("db/postgres/0013_admin_passkey.sql"),
    ),
];

/// PostgreSQL starts here, not with version 1.
const PG_FIRST: (i64, &str, &str) = (
    9,
    "0009_init.sql",
    include_str!("db/postgres/0009_init.sql"),
);

/// The oldest PostgreSQL that is supported.
const PG_OLDEST: i64 = 18;

/// The connections that read. Whoever has one keeps the others waiting.
pub const READERS: usize = 4;

/// How often SQLite asks whether a statement still has time, in steps of its
/// own: many times a millisecond.
const ASK_EVERY: i32 = 1000;

/// Was this read given up because it took too long ([`Db::read_within`])?
pub fn ran_out(e: &rusqlite::Error) -> bool {
    matches!(e, rusqlite::Error::SqliteFailure(f, _) if f.code == sql::GIVEN_UP)
}

/// SQLite's extended code for a foreign key without the row it refers to.
/// [`pg`] uses it as well.
const DANGLING: std::num::NonZeroI32 =
    std::num::NonZeroI32::new(rusqlite::ffi::SQLITE_CONSTRAINT_FOREIGNKEY).unwrap();

/// Did a write fail because something it refers to is not there (any more)?
pub fn is_dangling(e: &rusqlite::Error) -> bool {
    matches!(e, rusqlite::Error::SqliteFailure(f, _) if f.extended_code == DANGLING)
}

/// Applies the per-connection PRAGMAs (rule 3 in CLAUDE.md). `foreign_keys` in
/// particular is per-connection and OFF by default.
fn configure(conn: &mut rusqlite::Connection, writer: bool) -> rusqlite::Result<()> {
    conn.execute_batch("PRAGMA foreign_keys = ON; PRAGMA busy_timeout = 5000;")?;
    if writer {
        conn.query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))?;
    }
    conn.execute_batch("PRAGMA synchronous = NORMAL;")?;
    // Otherwise SQLite compares every value with the conditions of the partial
    // indexes, and for that prepares a statement again each time it is used. We
    // never pass such a condition as a value.
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_QPSG, true)?;
    conn.set_prepared_statement_cache_capacity(64);
    // SQLite has no time limit for a statement; this ends one that is still
    // running when the time for it is over.
    conn.progress_handler(ASK_EVERY, Some(sql::out_of_time))?;
    Ok(())
}

/// Makes the SQLite file at `path`, unless it is there. Password hashes and
/// (encrypted) secrets are nobody else's business, not for a moment: whoever
/// has opened the file can go on reading it. So it is not left to SQLite,
/// which gives -wal and -shm the same mode.
#[cfg(unix)]
fn make_private(path: &Path) -> std::io::Result<()> {
    // Where SQLite would make it: a link leads there, and Linux follows 40.
    let mut file = path.to_path_buf();
    for _ in 0..40 {
        let Ok(to) = std::fs::read_link(&file) else {
            break;
        };
        file.pop();
        file.push(to);
    }
    // One that is there is not opened: closing it would take the locks from
    // another connection of this process.
    match crate::crypto::new_private_file(&file) {
        Err(e) if !file.exists() => Err(e),
        _ => Ok(()),
    }
}

/// The one connection that writes to the file at `path`, up to date.
fn open_file(path: &Path) -> Result<Connection> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    #[cfg(unix)]
    make_private(path)?;
    let mut c = rusqlite::Connection::open(path)?;
    configure(&mut c, true)?;
    let mut c = Connection(Backend::Lite(c));
    migrate(&mut c)?;
    Ok(c)
}

struct ReadPool {
    conns: Mutex<Vec<Connection>>,
    available: Condvar,
}

impl ReadPool {
    fn with<T>(&self, f: impl FnOnce(&Connection) -> T) -> T {
        let conn = {
            let mut guard = self.conns.lock().unwrap_or_else(PoisonError::into_inner);
            loop {
                if let Some(c) = guard.pop() {
                    break c;
                }
                guard = self
                    .available
                    .wait(guard)
                    .unwrap_or_else(PoisonError::into_inner);
            }
        };
        // Return the connection even if `f` panics.
        struct Return<'a>(&'a ReadPool, Option<Connection>);
        impl Drop for Return<'_> {
            fn drop(&mut self) {
                if let Some(c) = self.1.take() {
                    self.0
                        .conns
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push(c);
                    self.0.available.notify_one();
                }
            }
        }
        let ret = Return(self, Some(conn));
        f(ret.1.as_ref().expect("connection present"))
    }
}

/// Where the database is.
enum Place {
    File(PathBuf),
    Postgres(Arc<Target>),
}

impl Place {
    /// One more connection that only reads.
    fn reader(&self) -> Result<Connection> {
        let path = match self {
            Place::File(path) => path,
            Place::Postgres(target) => {
                let session = pg::Session::new(target.clone(), pg::Role::Reader);
                return Ok(Connection(Backend::Pg(session)));
            }
        };
        let mut r = rusqlite::Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_URI,
        )?;
        configure(&mut r, false)?;
        Ok(Connection(Backend::Lite(r)))
    }
}

/// Handle to the database: cheap to clone.
#[derive(Clone)]
pub struct Db {
    // In this order, which is also that of closing them: only a connection that
    // can write puts SQLite's log (`-wal`) back into the file as the last one.
    read: Arc<ReadPool>,
    write: Arc<Mutex<Connection>>,
    /// Everything is being moved to another database, or has been: what was
    /// written here now would be lost.
    closed: Arc<AtomicBool>,
    place: Arc<Place>,
}

impl Db {
    /// Opens (creating if needed) and migrates the SQLite database at `path`.
    pub fn open(path: &Path) -> Result<Db> {
        Db::new(open_file(path)?, Place::File(path.into()))
    }

    /// Opens the SQLite database at `path` beside a server that may be using
    /// it: one of another version stays as it is and is refused.
    pub fn open_beside(path: &Path) -> Result<Db> {
        let flags = OpenFlags::default() - OpenFlags::SQLITE_OPEN_CREATE;
        let mut c = rusqlite::Connection::open_with_flags(path, flags)?;
        configure(&mut c, false)?;
        let mut c = Connection(Backend::Lite(c));
        must_be_current(&c)?;
        if let Backend::Lite(c) = &mut c.0 {
            configure(c, true)?;
        }
        Db::new(c, Place::File(path.into()))
    }

    /// Connects to a PostgreSQL database: as the server, which migrates it and
    /// refuses if another one is using it, or just beside one (`sole` = false).
    pub fn connect(target: Target, sole: bool) -> Result<Db> {
        let target = Arc::new(target);
        let role = if sole {
            pg::Role::SoleWriter
        } else {
            pg::Role::Writer
        };
        let writer = pg::Session::new(target.clone(), role);
        let mut writer = Connection(Backend::Pg(writer));
        if sole {
            migrate(&mut writer)?;
        } else {
            must_be_current(&writer)?;
        }
        Db::new(writer, Place::Postgres(target))
    }

    fn new(writer: Connection, place: Place) -> Result<Db> {
        let readers = (0..READERS).map(|_| place.reader());
        let readers: Vec<_> = readers.collect::<Result<_>>()?;
        Ok(Db {
            read: Arc::new(ReadPool {
                conns: Mutex::new(readers),
                available: Condvar::new(),
            }),
            write: Arc::new(Mutex::new(writer)),
            closed: Arc::default(),
            place: Arc::new(place),
        })
    }

    /// Runs `f` on a read-only connection (blocking).
    pub fn read_sync<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        self.read.with(f)
    }

    /// [`Db::read_sync`] for what takes minutes, like a backup: on a connection
    /// of its own, so those that requests wait for are all there.
    pub fn read_apart<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        f(&self.place.reader()?)
    }

    /// Runs `f` on the single write connection (blocking).
    pub fn write_sync<T>(&self, f: impl FnOnce(&mut Connection) -> Result<T>) -> Result<T> {
        // Before and after waiting for the connection: it can take a while.
        self.must_be_open()?;
        // A panic elsewhere while holding the lock rolled its transaction back
        // during unwinding, so the connection is sound. Refusing it would turn
        // one bug in one request into "nothing can be saved until a restart".
        let mut conn = self.write.lock().unwrap_or_else(PoisonError::into_inner);
        self.must_be_open()?;
        f(&mut conn)
    }

    /// Fails while everything is being moved to another database, and after that.
    pub fn must_be_open(&self) -> Result<()> {
        match self.closed.load(Ordering::Acquire) {
            true => Err(Error::Moving),
            false => Ok(()),
        }
    }

    /// Runs `f`, which copies everything to another database, while nothing
    /// can be written here. If it succeeds, nothing ever can again.
    pub fn replace_with<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        struct Reopen<'a>(&'a AtomicBool);
        impl Drop for Reopen<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        self.write_sync(|c| {
            self.closed.store(true, Ordering::Release);
            let reopen = Reopen(&self.closed);
            let out = f(c)?;
            std::mem::forget(reopen);
            Ok(out)
        })
    }

    pub fn is_postgres(&self) -> bool {
        matches!(*self.place, Place::Postgres(_))
    }

    /// Runs `f` on a read connection off the async runtime.
    pub async fn read<T, F>(&self, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> Result<T> + Send + 'static,
    {
        let db = self.clone();
        tokio::task::spawn_blocking(move || db.read_sync(f))
            .await
            .map_err(|e| Error::internal(format!("blocking task: {e}")))?
    }

    /// [`Db::read`] for what may take long, like a search: all that `f` reads
    /// has `time` together, and then fails with an error that [`ran_out`]
    /// knows. PostgreSQL also ends each statement by itself (`pg::READER`).
    pub async fn read_within<T, F>(&self, time: std::time::Duration, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> Result<T> + Send + 'static,
    {
        let limited = move |c: &Connection| {
            let _limit = sql::Limit::new(time);
            f(c)
        };
        self.read(limited).await
    }

    /// Runs `f` on the write connection off the async runtime.
    pub async fn write<T, F>(&self, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    {
        let db = self.clone();
        tokio::task::spawn_blocking(move || db.write_sync(f))
            .await
            .map_err(|e| Error::internal(format!("blocking task: {e}")))?
    }

    /// Runs `f` in ONE write transaction: committed when it returns `Ok`,
    /// rolled back otherwise. Use it for every multi-step change, with the
    /// `audit::log` call inside, so an operation and its record are atomic.
    pub fn write_tx_sync<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        self.write_sync(|c| {
            let tx = c.transaction()?;
            let out = f(&tx)?;
            tx.commit()?;
            Ok(out)
        })
    }

    /// [`Db::write_tx_sync`] off the async runtime.
    pub async fn write_tx<T, F>(&self, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> Result<T> + Send + 'static,
    {
        let db = self.clone();
        tokio::task::spawn_blocking(move || db.write_tx_sync(f))
            .await
            .map_err(|e| Error::internal(format!("blocking task: {e}")))?
    }

    /// Lets the database tidy up after a purge.
    pub fn tidy(&self) -> Result<()> {
        self.write_sync(|c| {
            // PostgreSQL does this by itself.
            if let Backend::Lite(c) = &c.0 {
                c.execute_batch("PRAGMA optimize;")?;
            }
            Ok(())
        })?;
        self.checkpoint().map(drop)
    }

    /// Has PostgreSQL count what is in `files` after a big scan. It does so by
    /// itself, but only within minutes; until then it plans for the few files
    /// there were before, and a search takes seconds instead of milliseconds.
    pub fn count_files(&self) -> Result<()> {
        match self.is_postgres() {
            true => self.write_sync(|c| Ok(c.execute_batch("ANALYZE files")?)),
            false => Ok(()),
        }
    }

    /// Puts SQLite's log (`-wal`) back into the file, which is then complete by
    /// itself. False if something is still being read that is in the way.
    pub fn checkpoint(&self) -> Result<bool> {
        self.write_sync(|c| match &c.0 {
            Backend::Lite(c) => Ok(c.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
                Ok(!r.get::<_, bool>(0)?)
            })?),
            Backend::Pg(_) => Ok(true),
        })
    }
}

pub fn schema_version(c: &Connection) -> Result<i64> {
    match &c.0 {
        Backend::Lite(c) => Ok(c.query_row("PRAGMA user_version", [], |r| r.get(0))?),
        Backend::Pg(_) => {
            let made = "SELECT to_regclass('public.schema_version') IS NOT NULL";
            if !c.query_row(made, [], |r| r.get(0))? {
                return Ok(0);
            }
            Ok(c.query_row("SELECT version FROM schema_version", [], |r| r.get(0))?)
        }
    }
}

fn latest_version() -> i64 {
    MIGRATIONS.last().map_or(0, |(v, _, _)| *v)
}

/// A database written by a newer version is refused: running on a schema this
/// program does not know could silently lose data.
pub fn must_be_known(version: i64) -> Result<()> {
    let latest = latest_version();
    if version > latest {
        return Err(Error::conflict(format!(
            "the database (schema v{version}) was written by a newer version; this program supports up to v{latest}. Update it, or restore a backup"
        )));
    }
    Ok(())
}

/// For those that do not migrate a database.
fn must_be_current(c: &Connection) -> Result<()> {
    let (is, wanted) = (schema_version(c)?, latest_version());
    if is != wanted {
        return Err(Error::internal(format!(
            "the database has schema v{is}, not v{wanted}; start the server of this version with it first"
        )));
    }
    Ok(())
}

/// Applies pending migrations in order, tracked by a version number (§4.4).
pub fn migrate(conn: &mut Connection) -> Result<()> {
    if conn.is_postgres() {
        check_postgres(conn)?;
    }
    let current = schema_version(conn)?;
    must_be_known(current)?;
    if current == latest_version() {
        return Ok(());
    }
    match conn.0 {
        Backend::Lite(_) => migrate_sqlite(conn, current),
        Backend::Pg(_) => migrate_postgres(conn),
    }
}

/// One transaction for each version. A file with data in it is first copied to
/// `<db>.bak-v<N>`, so that a failed upgrade can be rolled back.
fn migrate_sqlite(conn: &mut Connection, current: i64) -> Result<()> {
    if let (1.., Backend::Lite(c)) = (current, &conn.0) {
        if let Some(path) = c.path().map(PathBuf::from).filter(|p| p.exists()) {
            let bak = beside(&path, &format!(".bak-v{current}"));
            snapshot(conn, &bak)?;
        }
    }
    for (version, name, body) in MIGRATIONS.iter().filter(|(v, _, _)| *v > current) {
        let tx = conn.transaction()?;
        tx.execute_batch(body)
            .map_err(|e| Error::internal(format!("db: migration {name}: {e}")))?;
        // PRAGMA cannot be parameterized; version is a constant we control.
        tx.execute_batch(&format!("PRAGMA user_version = {version}"))?;
        tx.commit()?;
    }
    Ok(())
}

/// All versions in one transaction: either every one of them works, or the
/// database stays as it was.
fn migrate_postgres(conn: &mut Connection) -> Result<()> {
    let tx = conn.transaction()?;
    // Another program may be about to do the same.
    tx.execute_batch("SELECT pg_advisory_xact_lock(7311584027363912)")?;
    let current = schema_version(&tx)?;
    if current == 0 {
        must_be_unused(&tx)?;
        tx.execute_batch("CREATE TABLE schema_version (version BIGINT NOT NULL)")?;
        tx.execute_batch("INSERT INTO schema_version VALUES (0)")?;
    }
    let first = (current == 0).then_some(&PG_FIRST);
    let later = PG_MIGRATIONS.iter().filter(|(v, _, _)| *v > current);
    for (version, name, body) in first.into_iter().chain(later) {
        tx.raw_batch(body)
            .map_err(|e| Error::internal(format!("db: migration {name}: {e}")))?;
        tx.execute("UPDATE schema_version SET version=?", [version])?;
    }
    tx.commit()?;
    Ok(())
}

/// Is this PostgreSQL database another program's? Names such as `users` are
/// likely to be in use then.
pub fn must_be_unused(c: &Connection) -> Result<()> {
    let table: Option<String> = c.query_row(
        "SELECT CAST(min(tablename) AS TEXT) FROM pg_tables WHERE schemaname='public'",
        [],
        |r| r.get(0),
    )?;
    match table {
        None => Ok(()),
        Some(name) => Err(Error::conflict(format!(
            "the database is not empty: it has a table {name:?}"
        ))),
    }
}

/// Can this server and database be used?
pub fn check_postgres(c: &Connection) -> Result<()> {
    let (version, encoding): (i64, String) = c.query_row(
        "SELECT CAST(current_setting('server_version_num') AS BIGINT) / 10000,
                current_setting('server_encoding')",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if version < PG_OLDEST {
        return Err(Error::conflict(format!(
            "PostgreSQL {version} is too old: {PG_OLDEST} or later is needed"
        )));
    }
    if encoding != "UTF8" {
        return Err(Error::conflict(format!(
            "the database's encoding is {encoding}, but must be UTF8"
        )));
    }
    Ok(())
}

/// A connection to a PostgreSQL database that need not be ours: nothing is
/// checked or changed.
pub fn connection(target: Target) -> Connection {
    let session = pg::Session::new(Arc::new(target), pg::Role::Writer);
    Connection(Backend::Pg(session))
}

/// [`export`], without following the progress.
pub fn snapshot(conn: &Connection, target: &Path) -> Result<()> {
    export(conn, target, |_| ())
}

/// Writes a consistent copy of the database to `target`, as an SQLite file
/// readable by its owner only, replacing an earlier file there (say, from an
/// interrupted attempt) just when the new copy is complete.
pub fn export(conn: &Connection, target: &Path, step: impl Fn(transfer::Progress)) -> Result<()> {
    let tmp = beside(target, ".tmp");
    let remove = || {
        for end in ["", "-journal", "-wal", "-shm"] {
            let _ = std::fs::remove_file(beside(&tmp, end));
        }
    };
    let write = || {
        // Before there is anything in it. SQLite gives those beside it the
        // same mode, and `VACUUM INTO` accepts a file that is empty.
        crate::crypto::new_private_file(&tmp)?;
        match &conn.0 {
            Backend::Lite(c) => {
                c.execute("VACUUM INTO ?", [tmp.to_string_lossy()])?;
            }
            Backend::Pg(_) => {
                let mut copy = open_file(&tmp)?;
                transfer::copy(conn, &mut copy, step)?;
                // One file, without a log beside it.
                if let Backend::Lite(c) = &copy.0 {
                    c.query_row("PRAGMA journal_mode = DELETE", [], |_| Ok(()))?;
                }
            }
        }
        std::fs::rename(&tmp, target)?;
        Ok(())
    };
    remove();
    // Half a copy is no use, and may fill the disk.
    write().inspect_err(|_| remove())
}

/// The path with something added to the file's whole name: what belongs to a
/// database is recognised by that (`storage::PrivatePaths`).
pub fn beside(path: &Path, end: &str) -> PathBuf {
    let mut p = path.as_os_str().to_owned();
    p.push(end);
    p.into()
}

/// Builds `?,?,?` with `n` placeholders.
pub fn placeholders(n: usize) -> String {
    let mut s = String::with_capacity(n * 2);
    for i in 0..n {
        if i > 0 {
            s.push(',');
        }
        s.push('?');
    }
    s
}

/// Escapes LIKE wildcards for use with `ESCAPE '\'`.
pub fn escape_like(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

/// A new, empty database for a test. `TEST_DATABASE_URL` (the address of a
/// PostgreSQL server where databases can be made) has all tests use that.
#[doc(hidden)]
pub fn open_for_test(dir: &Path) -> Db {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        return Db::open(&dir.join("t.db")).expect("open db");
    };
    let mut target = Target::parse(&url).expect("TEST_DATABASE_URL");
    let name = format!("ft_test_{}", crate::crypto::random_hex(8));
    pg::Session::new(Arc::new(target.clone()), pg::Role::Writer)
        .batch(&format!("CREATE DATABASE {name} TEMPLATE template0"))
        .expect("create database");
    target.config.dbname(&name);
    Db::connect(target, true).expect("open db")
}

#[cfg(test)]
pub(crate) fn test_db() -> (tempfile::TempDir, Db) {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = open_for_test(dir.path());
    (dir, db)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// SQLite, whatever the other tests use.
    fn file_db() -> (tempfile::TempDir, Db) {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("t.db")).unwrap();
        (dir, db)
    }

    #[test]
    fn both_schemas_have_the_same_indexes() {
        let (_d, db) = file_db();
        let sql = "SELECT name FROM sqlite_master WHERE type='index' AND sql IS NOT NULL";
        let mut lite: Vec<String> = db
            .read_sync(|c| {
                let mut st = c.prepare(sql)?;
                let names = st.query_map([], |r| r.get(0))?;
                Ok(names.collect::<rusqlite::Result<_>>()?)
            })
            .unwrap();
        let mut pg: Vec<_> = std::iter::once(&PG_FIRST)
            .chain(PG_MIGRATIONS)
            .flat_map(|(.., sql)| sql.split("INDEX ").skip(1))
            .map(|rest| rest.split(' ').next().unwrap())
            .collect();
        lite.sort();
        pg.sort();
        assert_eq!(lite, pg);
    }

    /// With PostgreSQL this took minutes when the list was read for every row.
    #[test]
    fn a_long_list_can_be_a_filter() {
        let (_d, db) = test_db();
        let sql = "WITH RECURSIVE n(i) AS
                       (SELECT CAST(1 AS BIGINT) UNION ALL SELECT i + 1 FROM n WHERE i < 200000)
                   SELECT count(*) FROM n WHERE i IN (SELECT value FROM json_each(?))";
        let list = serde_json::json!((0..5000).map(|i| i * 50).collect::<Vec<i64>>());
        let start = std::time::Instant::now();
        let run = |c: &Connection| Ok(c.query_row(sql, [list.to_string()], |r| r.get(0))?);
        let found: i64 = db.read_sync(run).unwrap();
        assert_eq!(found, 4000);
        // Those that write keep their plans.
        for _ in 0..8 {
            assert_eq!(db.write_sync(|c| run(c)).unwrap(), found);
        }
        assert!(start.elapsed() < std::time::Duration::from_secs(20));
    }

    #[test]
    fn a_long_answer_can_be_interrupted_by_other_questions() {
        let (_d, db) = test_db();
        let n = 2500;
        db.write_tx_sync(|c| {
            for i in 0..n {
                c.execute("INSERT INTO groups(name) VALUES (?)", [format!("g{i}")])?;
            }
            Ok(())
        })
        .unwrap();
        db.read_sync(|c| {
            let mut st = c.prepare("SELECT id FROM groups ORDER BY id")?;
            let mut rows = st.query([])?;
            let mut last = 0;
            for i in 0..n {
                let id: i64 = rows.next()?.expect("a row").get(0)?;
                assert!(id > last);
                last = id;
                if i % 600 == 5 {
                    let sql = "SELECT name FROM groups WHERE id=?";
                    let name: String = c.query_row(sql, [id], |r| r.get(0))?;
                    assert_eq!(name, format!("g{i}"));
                }
            }
            assert!(rows.next()?.is_none());
            // Nor does it matter if nobody reads the rest.
            let first: i64 = c.query_row("SELECT id FROM groups ORDER BY id", [], |r| r.get(0))?;
            assert!(first > 0);
            Ok(())
        })
        .unwrap();
    }

    /// Counts without end, until stopped.
    const ENDLESS: &str = "WITH RECURSIVE n(i) AS
            (SELECT CAST(1 AS BIGINT) UNION ALL SELECT i + 1 FROM n)
        SELECT count(*) FROM n";

    #[tokio::test]
    async fn a_read_with_a_limit_is_given_up_in_time() {
        use std::time::{Duration, Instant};
        let (_d, db) = file_db();
        let start = Instant::now();
        let count = |c: &Connection| Ok(c.query_row(ENDLESS, [], |r| r.get::<_, i64>(0))?);
        let r = db.read_within(Duration::from_millis(200), count).await;
        assert!(matches!(&r, Err(Error::Db(e)) if ran_out(e)), "{r:?}");
        assert!(start.elapsed() < Duration::from_secs(20));
        // So are many short statements, ...
        let many = |c: &Connection| loop {
            c.query_row("SELECT count(*) FROM groups", [], |r| r.get::<_, i64>(0))?;
        };
        let r: Result<()> = db.read_within(Duration::from_millis(200), many).await;
        assert!(matches!(&r, Err(Error::Db(e)) if ran_out(e)), "{r:?}");
        // ... but nothing else, on any of the connections or threads.
        let long = "WITH RECURSIVE n(i) AS
                (SELECT CAST(1 AS BIGINT) UNION ALL SELECT i + 1 FROM n WHERE i < 100000)
            SELECT count(*) FROM n";
        for _ in 0..2 * READERS {
            let all = |c: &Connection| Ok(c.query_row(long, [], |r| r.get::<_, i64>(0))?);
            let n = tokio::task::spawn_blocking({
                let db = db.clone();
                move || db.read_sync(all)
            });
            assert_eq!(n.await.unwrap().unwrap(), 100_000);
        }
        let quick = |c: &Connection| Ok(c.query_row("SELECT 1", [], |r| r.get::<_, i64>(0))?);
        let r = db.read_within(Duration::from_secs(60), quick).await;
        assert_eq!(r.unwrap(), 1);
    }

    #[test]
    fn nothing_is_written_once_replaced() {
        let (_d, db) = file_db();
        let add = |name: &str| db.write_sync(|c| crate::auth::create_group(c, name));
        let closed = |r: Result<i64>| assert!(matches!(r, Err(Error::Moving)), "{r:?}");
        let failed = db.replace_with(|_| {
            closed(add("during")); // Refused at once, not after waiting.
            Err::<(), _>(Error::internal("failed"))
        });
        assert!(matches!(failed, Err(Error::Internal(_))));
        add("after a failure").unwrap();
        db.replace_with(|_| Ok(())).unwrap();
        closed(add("too late"));
        let n = |c: &Connection| {
            Ok(c.query_row("SELECT count(*) FROM groups", [], |r| r.get::<_, i64>(0))?)
        };
        assert_eq!(db.read_sync(n).unwrap(), 1);
    }

    #[test]
    fn pragmas_on_every_connection() {
        let (_d, db) = file_db();
        let fk: i64 = db
            .write_sync(|c| Ok(c.query_row("PRAGMA foreign_keys", [], |r| r.get(0))?))
            .unwrap();
        assert_eq!(fk, 1);
        let fk_r: i64 = db
            .read_sync(|c| Ok(c.query_row("PRAGMA foreign_keys", [], |r| r.get(0))?))
            .unwrap();
        assert_eq!(fk_r, 1);
        let mode: String = db
            .write_sync(|c| Ok(c.query_row("PRAGMA journal_mode", [], |r| r.get(0))?))
            .unwrap();
        assert_eq!(mode, "wal");
        let bt: i64 = db
            .read_sync(|c| Ok(c.query_row("PRAGMA busy_timeout", [], |r| r.get(0))?))
            .unwrap();
        assert_eq!(bt, 5000);
    }

    #[test]
    fn migrations_versioned_and_idempotent() {
        let (dir, db) = file_db();
        let v = db.read_sync(schema_version).unwrap();
        assert_eq!(v, MIGRATIONS.last().unwrap().0);
        drop(db);
        let db2 = Db::open(&dir.path().join("t.db")).unwrap();
        assert_eq!(db2.read_sync(schema_version).unwrap(), v);
    }

    #[test]
    fn readers_cannot_write() {
        let (_d, db) = test_db();
        let r = db.read_sync(|c| {
            c.execute("INSERT INTO groups(name) VALUES ('x')", [])?;
            Ok(())
        });
        assert!(r.is_err());
    }

    #[test]
    fn cascade_delete_works() {
        let (_d, db) = test_db();
        db.write_sync(|c| {
            c.execute_batch(
                "INSERT INTO storage_providers(id,name,type,root_path) VALUES (1,'s','local','/r');
                 INSERT INTO files(id,storage_id,path) VALUES (10,1,'a/');
                 DELETE FROM storage_providers WHERE id=1;",
            )?;
            let n: i64 = c.query_row("SELECT count(*) FROM files", [], |r| r.get(0))?;
            assert_eq!(n, 0);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn fts5_trigram_available() {
        let (_d, db) = file_db();
        db.write_sync(|c| {
            c.execute_batch(
                "INSERT INTO field_types(id,name) VALUES (1,'t');
                 INSERT INTO field_values(id,field_type_id,value,path) VALUES (1,1,'明日方舟','/1/');",
            )?;
            let n: i64 = c.query_row(
                "SELECT count(*) FROM field_value_fts WHERE text MATCH '\"方舟\"' OR text MATCH '\"明日方\"'",
                [],
                |r| r.get(0),
            )?;
            assert!(n >= 1);
            Ok(())
        })
        .unwrap();
    }

    /// Copying `t.db` must be enough once nobody uses it any more.
    #[test]
    fn a_closed_database_is_one_file() {
        let (d, db) = file_db();
        db.write_sync(|c| crate::auth::create_group(c, "g"))
            .unwrap();
        assert!(d.path().join("t.db-wal").exists());
        drop(db);
        assert!(!d.path().join("t.db-wal").exists());
    }

    /// Whoever opened the file in that moment could read on for good.
    #[cfg(unix)]
    #[test]
    fn a_new_database_is_private_from_the_start() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::AtomicUsize;
        let d = tempfile::tempdir().unwrap();
        let files: Vec<_> = (0..40).map(|i| d.path().join(format!("{i}.db"))).collect();
        let (at, done) = (AtomicUsize::new(0), AtomicBool::new(false));
        let modes = std::thread::scope(|s| {
            let watch = s.spawn(|| {
                let mut modes = std::collections::BTreeSet::new();
                while !done.load(Ordering::Relaxed) {
                    let file = &files[at.load(Ordering::Relaxed)];
                    modes.extend(file.metadata().map(|m| m.permissions().mode() & 0o777));
                }
                modes
            });
            for (i, file) in files.iter().enumerate() {
                at.store(i, Ordering::Relaxed);
                drop(open_file(file).unwrap());
            }
            done.store(true, Ordering::Relaxed);
            watch.join().unwrap()
        });
        assert_eq!(Vec::from_iter(modes), [0o600]);
    }

    /// `DB_PATH` may be a link to another disk, where SQLite makes the file.
    #[cfg(unix)]
    #[test]
    fn a_new_database_behind_a_link_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir(d.path().join("disk")).unwrap();
        for (link, to) in [("a.db", "disk/a.db"), ("b.db", "a.db")] {
            std::os::unix::fs::symlink(to, d.path().join(link)).unwrap();
        }
        let mode = |p: &str| {
            let meta = d.path().join(p).symlink_metadata().unwrap();
            meta.permissions().mode() & 0o777
        };
        drop(open_file(&d.path().join("b.db")).unwrap());
        assert_eq!(mode("disk/a.db"), 0o600);
        // And one that is there is as it was, link or not.
        let open = std::fs::Permissions::from_mode(0o640);
        std::fs::set_permissions(d.path().join("disk/a.db"), open).unwrap();
        drop(open_file(&d.path().join("b.db")).unwrap());
        drop(open_file(&d.path().join("disk/a.db")).unwrap());
        assert_eq!(mode("disk/a.db"), 0o640);
    }

    #[cfg(unix)]
    #[test]
    fn a_copy_is_private_from_the_start() {
        use std::os::unix::fs::PermissionsExt;
        let (d, db) = file_db();
        db.write_sync(|c| {
            Ok(c.execute_batch("CREATE TABLE big AS SELECT zeroblob(50000000) AS x")?)
        })
        .unwrap();
        let target = d.path().join("copy.db");
        let done = AtomicBool::new(false);
        let modes = std::thread::scope(|s| {
            let watch = s.spawn(|| {
                let mut modes = std::collections::BTreeSet::new();
                while !done.load(Ordering::Relaxed) {
                    for end in ["", ".tmp", ".tmp-journal"] {
                        let file = d.path().join(format!("copy.db{end}"));
                        modes.extend(file.metadata().map(|m| m.permissions().mode() & 0o777));
                    }
                }
                modes
            });
            let copied = db.read_sync(|c| snapshot(c, &target));
            done.store(true, Ordering::Relaxed);
            copied.unwrap();
            watch.join().unwrap()
        });
        assert!(modes.iter().all(|m| *m == 0o600), "{modes:?}");
    }
}
