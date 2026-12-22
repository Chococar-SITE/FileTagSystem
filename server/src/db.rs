//! SQLite access (§4.0, §7.1). One write connection behind a mutex — the server
//! is the sole writer, which serializes writes and rules out "database is
//! locked" — plus a small pool of read-only connections that WAL lets run
//! concurrently. Every connection gets the mandatory PRAGMAs; `foreign_keys`
//! in particular is per-connection and OFF by default.

use crate::error::{Error, Result};
use rusqlite::{Connection, OpenFlags};
use std::path::{Path, PathBuf};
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
];

const READERS: usize = 4;

/// Applies the per-connection PRAGMAs (rule 3 in CLAUDE.md).
fn configure(conn: &Connection, writer: bool) -> rusqlite::Result<()> {
    conn.execute_batch("PRAGMA foreign_keys = ON; PRAGMA busy_timeout = 5000;")?;
    if writer {
        conn.query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))?;
    }
    conn.execute_batch("PRAGMA synchronous = NORMAL;")?;
    Ok(())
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

/// Handle to the database: cheap to clone.
#[derive(Clone)]
pub struct Db {
    write: Arc<Mutex<Connection>>,
    read: Arc<ReadPool>,
    path: PathBuf,
}

impl Db {
    /// Opens (creating if needed) and migrates the database at `path`.
    pub fn open(path: &Path) -> Result<Db> {
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir)?;
        }
        let fresh = !path.exists();
        let mut w = Connection::open(path)?;
        if fresh {
            owner_only(path)?; // SQLite gives -wal and -shm the same mode
        }
        configure(&w, true)?;
        migrate(&mut w)?;

        let mut readers = Vec::with_capacity(READERS);
        for _ in 0..READERS {
            let r = Connection::open_with_flags(
                path,
                OpenFlags::SQLITE_OPEN_READ_ONLY
                    | OpenFlags::SQLITE_OPEN_NO_MUTEX
                    | OpenFlags::SQLITE_OPEN_URI,
            )?;
            configure(&r, false)?;
            readers.push(r);
        }
        Ok(Db {
            write: Arc::new(Mutex::new(w)),
            read: Arc::new(ReadPool {
                conns: Mutex::new(readers),
                available: Condvar::new(),
            }),
            path: path.to_path_buf(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Runs `f` on a read-only connection (blocking).
    pub fn read_sync<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        self.read.with(f)
    }

    /// Runs `f` on the single write connection (blocking).
    pub fn write_sync<T>(&self, f: impl FnOnce(&mut Connection) -> Result<T>) -> Result<T> {
        // A panic elsewhere while holding the lock rolled its transaction back
        // during unwinding, so the connection is sound. Refusing it would turn
        // one bug in one request into "nothing can be saved until a restart".
        let mut conn = self.write.lock().unwrap_or_else(PoisonError::into_inner);
        f(&mut conn)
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

    /// Truncates the WAL (§7.1 maintenance).
    pub fn checkpoint(&self) -> Result<()> {
        self.write_sync(|c| {
            c.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
            Ok(())
        })
    }
}

pub fn schema_version(conn: &Connection) -> Result<i64> {
    Ok(conn.query_row("PRAGMA user_version", [], |r| r.get(0))?)
}

/// Applies pending migrations in order, one transaction each, tracked by
/// `PRAGMA user_version` (§4.4). A file-backed DB with pending migrations is
/// first copied to `<db>.bak-v<N>` so a failed upgrade can be rolled back.
/// A database written by a newer version is refused: running on a schema this
/// program does not know could silently lose data.
pub fn migrate(conn: &mut Connection) -> Result<()> {
    let current = schema_version(conn)?;
    let latest = MIGRATIONS.last().map_or(0, |(v, _, _)| *v);
    if current > latest {
        return Err(Error::internal(format!(
            "the database (schema v{current}) was written by a newer version; this program supports up to v{latest}. Update it, or restore a backup"
        )));
    }
    let pending: Vec<_> = MIGRATIONS.iter().filter(|(v, _, _)| *v > current).collect();
    if pending.is_empty() {
        return Ok(());
    }
    if current > 0 {
        if let Some(path) = conn.path().map(PathBuf::from).filter(|p| p.exists()) {
            let bak = path.with_extension(format!("db.bak-v{current}"));
            snapshot(conn, &bak)?;
        }
    }
    for (version, name, body) in pending {
        let tx = conn.transaction()?;
        tx.execute_batch(body)
            .map_err(|e| Error::internal(format!("db: migration {name}: {e}")))?;
        // PRAGMA cannot be parameterized; version is a constant we control.
        tx.execute_batch(&format!("PRAGMA user_version = {version}"))?;
        tx.commit()?;
    }
    Ok(())
}

/// Writes a consistent copy of the database to `target`, readable by its owner
/// only, replacing an earlier file there (say, from an interrupted attempt)
/// just when the new copy is complete.
pub fn snapshot(conn: &Connection, target: &Path) -> Result<()> {
    let mut tmp = target.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    if tmp.exists() {
        std::fs::remove_file(&tmp)?; // VACUUM INTO refuses an existing file
    }
    conn.execute("VACUUM INTO ?", [tmp.to_string_lossy()])?;
    owner_only(&tmp)?;
    std::fs::rename(&tmp, target)?;
    Ok(())
}

/// Password hashes and (encrypted) secrets are nobody else's business.
fn owner_only(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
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

#[cfg(test)]
pub(crate) fn test_db() -> (tempfile::TempDir, Db) {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = Db::open(&dir.path().join("t.db")).expect("open db");
    (dir, db)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pragmas_on_every_connection() {
        let (_d, db) = test_db();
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
        let (dir, db) = test_db();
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
        let (_d, db) = test_db();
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
}
