//! PostgreSQL behind the interface of [`super::sql`].
//!
//! The rest of the code is synchronous, on threads of its own, and so is this:
//! the connections live on a small runtime here, and a caller waits for it.
//!
//! What keeps the results the same as with SQLite: text columns sort and
//! compare by code point (`COLLATE "C"`), times are UTC text, and numbers and
//! booleans are converted to what a column is.

use crate::error::Error;
use futures_util::TryStreamExt;
use rusqlite::types::Value;
use rusqlite::ErrorCode;
use rusqlite::Result;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::error::Error as StdError;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock, PoisonError, Weak};
use std::time::Duration;
use tokio::runtime::Runtime;
use tokio_postgres::config::{Host, SslMode, TargetSessionAttrs};
use tokio_postgres::error::SqlState;
use tokio_postgres::types::private::BytesMut;
use tokio_postgres::types::{accepts, to_sql_checked, FromSql, IsNull, ToSql, Type};
use tokio_postgres::{Client, Config, NoTls, Row, RowStream};

/// Statements kept ready per connection.
const STATEMENTS: usize = 256;

/// Rows fetched at a time.
const PAGE: usize = 1000;

/// How to reach a database.
#[derive(Clone)]
pub struct Target {
    pub config: Config,
    tls: Option<rustls::ClientConfig>,
    /// For a server that lets us connect but then does not answer.
    answer_within: Duration,
}

/// Is the connection encrypted, and who vouches for the server?
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Tls {
    Off,
    /// A public authority.
    Public,
    /// An authority of one's own: its certificates, in PEM.
    Ca(String),
}

impl Target {
    pub fn new(mut config: Config, tls: &Tls) -> crate::error::Result<Self> {
        let tls = match tls {
            Tls::Off => None,
            Tls::Public => Some(crate::tls::public()?),
            Tls::Ca(pem) => Some(crate::tls::private(pem.as_bytes())?),
        };
        // Never "prefer": that would send everything in the clear to a server
        // (or somebody in between) that says it cannot encrypt.
        config.ssl_mode(match tls {
            Some(_) => SslMode::Require,
            None => SslMode::Disable,
        });
        Ok(Target {
            config,
            tls,
            answer_within: Duration::from_secs(15),
        })
    }

    pub fn is_encrypted(&self) -> bool {
        self.tls.is_some()
    }

    /// `postgres://user:password@host:5432/database`, with these after a `?`:
    /// `sslmode=disable` turns encryption off, which is on unless the server
    /// is on this machine, and `sslrootcert=<file>` names the certificate of
    /// one's own authority.
    pub fn parse(url: &str) -> crate::error::Result<Self> {
        let invalid = |e: &dyn std::fmt::Display| Error::invalid(format!("database address: {e}"));
        if !["postgres://", "postgresql://"]
            .iter()
            .any(|s| url.starts_with(s))
        {
            return Err(invalid(&"it must start with postgres://"));
        }
        let (base, query) = url.split_once('?').unwrap_or((url, ""));
        let (mut mode, mut ca, mut others) = (None, None, Vec::new());
        for pair in query.split('&').filter(|p| !p.is_empty()) {
            let value = url::form_urlencoded::parse(pair.as_bytes()).next();
            match value {
                Some((k, v)) if k == "sslmode" => mode = Some(v.into_owned()),
                Some((k, v)) if k == "sslrootcert" => ca = Some(v.into_owned()),
                _ => others.push(pair),
            }
        }
        let config: Config = format!("{base}?{}", others.join("&"))
            .parse()
            .map_err(|e| invalid(&e))?;
        let here = config.get_hosts().iter().all(|h| match h {
            Host::Tcp(h) => is_here(h),
            #[cfg(unix)]
            Host::Unix(_) => true,
        });
        let on = match mode.as_deref() {
            None => !here || ca.is_some(),
            Some("disable") => false,
            // Verified in full for all of them; less would protect from nobody.
            Some("require" | "verify-ca" | "verify-full") => true,
            Some(m) => {
                return Err(invalid(&format!(
                    "sslmode={m} is not disable or verify-full"
                )))
            }
        };
        let tls = match ca {
            _ if !on => Tls::Off,
            None => Tls::Public,
            Some(file) => Tls::Ca(
                std::fs::read_to_string(&file).map_err(|e| invalid(&format!("{file}: {e}")))?,
            ),
        };
        Self::new(config, &tls)
    }
}

/// `user@host:5432/database`.
impl std::fmt::Display for Target {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let host = match self.config.get_hosts().first() {
            Some(Host::Tcp(h)) => h.clone(),
            #[cfg(unix)]
            Some(Host::Unix(p)) => p.display().to_string(),
            None => String::new(),
        };
        let port = self.config.get_ports().first().unwrap_or(&5432);
        let user = self.config.get_user().unwrap_or_default();
        let name = self.config.get_dbname().unwrap_or(user);
        write!(f, "{user}@{host}:{port}/{name}")
    }
}

/// This very machine: nothing passes over a network.
fn is_here(host: &str) -> bool {
    let host = host.trim_matches(['[', ']']);
    host == "localhost"
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

fn runtime() -> &'static Runtime {
    static RT: OnceLock<Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("postgres")
            .enable_all()
            .build()
            .expect("cannot start the database thread")
    })
}

/// Has the runtime do `work`, and waits.
fn wait<T: Send + 'static>(work: impl Future<Output = T> + Send + 'static) -> T {
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    runtime().spawn(async move {
        let _ = tx.send(work.await);
    });
    rx.recv().expect("the database thread is gone")
}

/// A connection, made when it is needed, and again when it was lost.
pub struct Session {
    target: Arc<Target>,
    role: Role,
    live: RefCell<Option<Live>>,
    transaction: Cell<Progress>,
    /// Has it been connected before?
    before: Cell<bool>,
    unread: RefCell<Weak<Mutex<Rows>>>,
}

/// The answer to a query. A long one is fetched as it is read: with a big
/// library it would take hundreds of megabytes.
pub struct Rows {
    here: VecDeque<Row>,
    rest: Option<Pin<Box<RowStream>>>,
}

impl Rows {
    pub fn next(&mut self) -> Result<Option<Row>> {
        if self.here.is_empty() {
            self.fetch(PAGE).map_err(error)?;
        }
        Ok(self.here.pop_front())
    }

    fn fetch(&mut self, most: usize) -> std::result::Result<(), tokio_postgres::Error> {
        let Some(mut rest) = self.rest.take() else {
            return Ok(());
        };
        let (rows, rest) = wait(async move {
            let mut rows = Vec::new();
            while rows.len() < most {
                match rest.try_next().await? {
                    Some(row) => rows.push(row),
                    None => return Ok((rows, None)),
                }
            }
            Ok((rows, Some(rest)))
        })?;
        self.here.extend(rows);
        self.rest = rest;
        Ok(())
    }
}

/// What a connection is for.
#[derive(Clone, Copy, PartialEq)]
pub enum Role {
    Reader,
    /// Beside a server that may be running (see [`Role::SoleWriter`]).
    Writer,
    /// The server's. Two servers on one database would undo each other's work
    /// (each has its own scans, for one), so only one can have this.
    SoleWriter,
}

struct Live {
    client: Arc<Client>,
    statements: HashMap<String, tokio_postgres::Statement>,
}

#[derive(Clone, Copy, PartialEq)]
enum Progress {
    None,
    Open,
    /// PostgreSQL refuses everything after an error, and then answers `COMMIT`
    /// by rolling back, without calling that an error.
    Failed,
}

/// Settings of every connection. Compiling a query takes longer than ours run.
/// The last ones have the server notice soon that we are gone, and with us our
/// lock, even in the middle of a query (not possible if it runs on Windows).
const SETUP: &str = "SET search_path = public;
    SET client_min_messages = warning;
    SET standard_conforming_strings = on;
    SET lock_timeout = '10s';
    SET jit = off;
    SET tcp_keepalives_idle = 30;
    SET tcp_keepalives_interval = 10;
    SET tcp_keepalives_count = 3;
    DO $$ BEGIN
        PERFORM set_config('client_connection_check_interval', '5s', false);
    EXCEPTION WHEN OTHERS THEN NULL;
    END $$;";

/// Of those that read: somebody is waiting, or has given up long ago. And what
/// a query looks for matters for how it is best run, more than the time to
/// think about it.
const READER: &str = "SET default_transaction_read_only = on;
    SET statement_timeout = '60s';
    SET plan_cache_mode = force_custom_plan;";

impl Session {
    pub fn new(target: Arc<Target>, role: Role) -> Self {
        Session {
            target,
            role,
            live: RefCell::new(None),
            transaction: Cell::new(Progress::None),
            before: Cell::new(false),
            unread: RefCell::default(),
        }
    }

    fn client(&self) -> Result<Arc<Client>> {
        // An answer that has not been read blocks the next one.
        if let Some(rows) = self.unread.take().upgrade() {
            let mut rows = rows.lock().unwrap_or_else(PoisonError::into_inner);
            rows.fetch(usize::MAX).map_err(error)?;
        }
        let mut live = self.live.borrow_mut();
        if let Some(l) = live.as_ref().filter(|l| !l.client.is_closed()) {
            return Ok(l.client.clone());
        }
        // Whatever was in progress is lost with the connection.
        if self.transaction.get() != Progress::None {
            return Err(failure(
                ErrorCode::SystemIoFailure,
                "the connection was lost",
            ));
        }
        *live = None;
        // At first the previous server may need a moment to end.
        let patience = Duration::from_secs(if self.before.get() { 1 } else { 10 });
        let client = Arc::new(wait(connect(self.target.clone(), self.role, patience))?);
        self.before.set(true);
        *live = Some(Live {
            client: client.clone(),
            statements: HashMap::new(),
        });
        Ok(client)
    }

    fn statement(&self, client: &Arc<Client>, sql: &str) -> Result<tokio_postgres::Statement> {
        let mut live = self.live.borrow_mut();
        let live = live.as_mut().ok_or(rusqlite::Error::InvalidQuery)?;
        if let Some(st) = live.statements.get(sql) {
            return Ok(st.clone());
        }
        let (c, text) = (client.clone(), translate(sql));
        let st = wait(async move { c.prepare(&text).await }).map_err(|e| self.failed(e))?;
        if live.statements.len() >= STATEMENTS {
            live.statements.clear();
        }
        live.statements.insert(sql.into(), st.clone());
        Ok(st)
    }

    fn failed(&self, e: tokio_postgres::Error) -> rusqlite::Error {
        if self.transaction.get() == Progress::Open {
            self.transaction.set(Progress::Failed);
        }
        error(e)
    }

    pub fn query(&self, sql: &str, values: Vec<Value>) -> Result<Arc<Mutex<Rows>>> {
        let client = self.client()?;
        let st = self.statement(&client, sql)?;
        let params: Vec<_> = values.into_iter().map(Encoded).collect();
        let rest = wait(async move { client.query_raw(&st, params).await });
        let mut rows = Rows {
            here: VecDeque::new(),
            rest: Some(Box::pin(rest.map_err(|e| self.failed(e))?)),
        };
        // Only a writer has something to undo after an error, so all of them
        // happen here.
        let most = if self.role == Role::Reader {
            PAGE
        } else {
            usize::MAX
        };
        rows.fetch(most).map_err(|e| self.failed(e))?;
        let rows = Arc::new(Mutex::new(rows));
        *self.unread.borrow_mut() = Arc::downgrade(&rows);
        Ok(rows)
    }

    pub fn execute(&self, sql: &str, values: Vec<Value>) -> Result<usize> {
        let client = self.client()?;
        let st = self.statement(&client, sql)?;
        wait(async move {
            let params: Vec<_> = values.into_iter().map(Encoded).collect();
            let params: Vec<_> = params.iter().map(|p| p as &(dyn ToSql + Sync)).collect();
            client.execute(&st, &params).await
        })
        .map(|n| n as usize)
        .map_err(|e| self.failed(e))
    }

    pub fn execute_many(&self, sql: &str, sets: Vec<Vec<Value>>) -> Result<()> {
        use futures_util::{stream, StreamExt};
        let client = self.client()?;
        let st = self.statement(&client, sql)?;
        wait(async move {
            stream::iter(sets)
                .map(|values| {
                    let (client, st) = (&client, &st);
                    async move {
                        let params: Vec<_> = values.into_iter().map(Encoded).collect();
                        client.execute_raw(st, &params).await
                    }
                })
                .buffered(256)
                .try_for_each(|_| std::future::ready(Ok(())))
                .await
        })
        .map_err(|e| self.failed(e))
    }

    /// Several statements, sent as they are.
    pub fn batch(&self, sql: &str) -> Result<()> {
        let (client, sql) = (self.client()?, sql.to_string());
        wait(async move { client.batch_execute(&sql).await }).map_err(|e| self.failed(e))
    }

    pub fn begin(&self, how: &str) -> Result<()> {
        self.batch(how)?;
        self.transaction.set(Progress::Open);
        Ok(())
    }

    pub fn commit(&self) -> Result<()> {
        if self.transaction.get() == Progress::Failed {
            return Err(failure(ErrorCode::OperationAborted, "a statement failed"));
        }
        self.batch("COMMIT")?;
        self.transaction.set(Progress::None);
        Ok(())
    }

    pub fn rollback(&self) {
        let undone = self.batch("ROLLBACK");
        self.transaction.set(Progress::None);
        if undone.is_err() {
            // A connection that is gone rolls back by itself; make sure of it.
            *self.live.borrow_mut() = None;
        }
    }
}

/// Connects, and for the only writer also takes the lock.
async fn connect(target: Arc<Target>, role: Role, patience: Duration) -> Result<Client> {
    let mut config = target.config.clone();
    config
        .application_name("filetag")
        .connect_timeout(Duration::from_secs(10))
        // Not a standby, which would refuse every change.
        .target_session_attrs(TargetSessionAttrs::ReadWrite)
        // Notice a server that is gone without a word.
        .tcp_user_timeout(Duration::from_secs(30))
        .keepalives_idle(Duration::from_secs(30))
        .keepalives_interval(Duration::from_secs(10))
        .keepalives_retries(3);
    let tls = target.tls.clone();
    let within = target.answer_within;
    let client = timely(within, async move {
        // The connection is driven by a task of its own, until it ends.
        let client = match tls {
            Some(tls) => {
                let tls = tokio_postgres_rustls::MakeRustlsConnect::new(tls);
                let (client, connection) = config.connect(tls).await?;
                tokio::spawn(connection);
                client
            }
            None => {
                let (client, connection) = config.connect(NoTls).await?;
                tokio::spawn(connection);
                client
            }
        };
        client.batch_execute(SETUP).await?;
        if role == Role::Reader {
            client.batch_execute(READER).await?;
        }
        Ok(client)
    })
    .await?;
    if role == Role::SoleWriter {
        lock(&client, patience, within).await?;
    }
    Ok(client)
}

async fn lock(client: &Client, patience: Duration, within: Duration) -> Result<()> {
    let start = tokio::time::Instant::now();
    loop {
        let sql = "SELECT pg_try_advisory_lock(7311584027363911)";
        if timely(within, client.query_one(sql, &[])).await?.get(0) {
            return Ok(());
        }
        if start.elapsed() > patience {
            return Err(failure(
                ErrorCode::DatabaseLocked,
                "another server is using this database",
            ));
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

async fn timely<T>(
    within: Duration,
    work: impl Future<Output = std::result::Result<T, tokio_postgres::Error>>,
) -> Result<T> {
    match tokio::time::timeout(within, work).await {
        Ok(done) => done.map_err(error),
        Err(_) => Err(failure(
            ErrorCode::SystemIoFailure,
            "error connecting to server: timed out",
        )),
    }
}

fn failure(code: ErrorCode, message: impl Into<String>) -> rusqlite::Error {
    failure_as(code, std::num::NonZeroI32::MIN, message)
}

fn failure_as(
    code: ErrorCode,
    extended_code: std::num::NonZeroI32,
    message: impl Into<String>,
) -> rusqlite::Error {
    let e = rusqlite::ffi::Error {
        code,
        extended_code,
    };
    rusqlite::Error::SqliteFailure(e, Some(message.into()))
}

/// The same kind of error as SQLite's, with PostgreSQL's words.
pub fn error(e: tokio_postgres::Error) -> rusqlite::Error {
    let cause = e.source().map(|c| c.to_string()).unwrap_or_default();
    // It will not get better by trying again.
    let refused = ["fatal alert", "invalid peer certificate"];
    let code = match e.code() {
        Some(c) if c.code().starts_with("23") => ErrorCode::ConstraintViolation,
        Some(c) if *c == SqlState::READ_ONLY_SQL_TRANSACTION => ErrorCode::ReadOnly,
        Some(c) if *c == SqlState::DISK_FULL => ErrorCode::DiskFull,
        // Shutting down, or not up yet.
        Some(c) if c.code().starts_with("57P") => ErrorCode::SystemIoFailure,
        // `statement_timeout`.
        Some(c) if *c == SqlState::QUERY_CANCELED => super::sql::GIVEN_UP,
        Some(c) if c.code().starts_with("40") || *c == SqlState::LOCK_NOT_AVAILABLE => {
            ErrorCode::DatabaseBusy
        }
        Some(_) => ErrorCode::Unknown,
        None if refused.iter().any(|r| cause.contains(r)) => ErrorCode::Unknown,
        None => ErrorCode::SystemIoFailure,
    };
    let message = match e.as_db_error() {
        Some(d) => format!("{} (SQLSTATE {})", d.message(), d.code().code()),
        None if cause.is_empty() => e.to_string(),
        None if cause.contains("HandshakeFailure") => format!(
            "{e}: {cause} (PostgreSQL 17 and earlier only offer the curve P-256, which is not used here)"
        ),
        None => format!("{e}: {cause}"),
    };
    match e.code() == Some(&SqlState::FOREIGN_KEY_VIOLATION) {
        true => failure_as(code, super::DANGLING, message),
        false => failure(code, message),
    }
}

/// Rewrites a statement in the few places where PostgreSQL has other words for
/// what SQLite does. Quoted text and comments stay as they are.
pub fn translate(sql: &str) -> String {
    // Many ids as one parameter. As an array, PostgreSQL knows how many they are
    // and how common, without which it would often choose a bad plan.
    let ids = "(id_list(?))";
    let sql = sql
        .replace(
            "NOT IN (SELECT value FROM json_each(?))",
            &format!("<> ALL {ids}"),
        )
        .replace(
            "IN (SELECT value FROM json_each(?))",
            &format!("= ANY {ids}"),
        )
        .replace(
            "SELECT value FROM json_each(?)",
            &format!("SELECT unnest{ids}"),
        );
    let mut out = String::with_capacity(sql.len() + 32);
    let mut rest = sql.as_str();
    let mut last = 0;
    while let Some(c) = rest.chars().next() {
        let taken = match c {
            '\'' | '"' => 1 + rest[1..].find(c).map_or(rest.len() - 1, |i| i + 1),
            '-' if rest.starts_with("--") => rest.find('\n').unwrap_or(rest.len()),
            '?' => {
                let digits = rest[1..].bytes().take_while(u8::is_ascii_digit).count();
                let n = rest[1..=digits].parse().unwrap_or(last + 1);
                last = last.max(n);
                out.push_str(&format!("${n}"));
                rest = &rest[1 + digits..];
                continue;
            }
            c if c.is_ascii_alphabetic() || c == '_' => {
                let word = rest
                    .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                    .unwrap_or(rest.len());
                let (word, after) = rest.split_at(word);
                out.push_str(match word {
                    "CURRENT_TIMESTAMP" => "utc_now()",
                    // Upper and lower case are the same, for ASCII letters.
                    "LIKE" => "ILIKE",
                    "lower" if after.starts_with('(') => "ascii_lower",
                    word => word,
                });
                rest = after;
                continue;
            }
            c => c.len_utf8(),
        };
        out.push_str(&rest[..taken]);
        rest = &rest[taken..];
    }
    out
}

/// Column `i` of a row.
pub fn value(r: &Row, i: usize) -> Result<Value> {
    struct Cell(Value);
    impl<'a> FromSql<'a> for Cell {
        fn from_sql(ty: &Type, raw: &'a [u8]) -> Result<Self, Box<dyn StdError + Sync + Send>> {
            Ok(Cell(match *ty {
                Type::BOOL => Value::Integer(bool::from_sql(ty, raw)?.into()),
                Type::INT2 => Value::Integer(i16::from_sql(ty, raw)?.into()),
                Type::INT4 => Value::Integer(i32::from_sql(ty, raw)?.into()),
                Type::INT8 => Value::Integer(i64::from_sql(ty, raw)?),
                Type::FLOAT8 => Value::Real(f64::from_sql(ty, raw)?),
                Type::BYTEA => Value::Blob(raw.into()),
                _ => Value::Text(<&str>::from_sql(ty, raw)?.into()),
            }))
        }
        fn from_sql_null(_: &Type) -> Result<Self, Box<dyn StdError + Sync + Send>> {
            Ok(Cell(Value::Null))
        }
        accepts!(BOOL, INT2, INT4, INT8, FLOAT8, BYTEA, TEXT, VARCHAR, NAME, UNKNOWN);
    }
    r.try_get::<_, Cell>(i).map(|c| c.0).map_err(error)
}

#[derive(Debug)]
struct Encoded(Value);

impl ToSql for Encoded {
    fn to_sql(
        &self,
        ty: &Type,
        out: &mut BytesMut,
    ) -> Result<IsNull, Box<dyn StdError + Sync + Send>> {
        match (&self.0, ty) {
            (Value::Null, _) => Ok(IsNull::Yes),
            (Value::Integer(n), &Type::BOOL) => (*n != 0).to_sql(ty, out),
            (Value::Integer(n), &Type::INT2) => i16::try_from(*n)?.to_sql(ty, out),
            (Value::Integer(n), &Type::INT4) => i32::try_from(*n)?.to_sql(ty, out),
            (Value::Integer(n), &Type::INT8) => n.to_sql(ty, out),
            (Value::Integer(n), &Type::FLOAT8) => (*n as f64).to_sql(ty, out),
            (Value::Integer(n), &Type::TEXT) => n.to_string().to_sql(ty, out),
            (Value::Real(n), &Type::FLOAT8) => n.to_sql(ty, out),
            (Value::Text(s), &Type::TEXT | &Type::VARCHAR | &Type::NAME | &Type::JSON) => {
                s.as_str().to_sql(&Type::TEXT, out)
            }
            (Value::Blob(b), &Type::BYTEA) => b.as_slice().to_sql(ty, out),
            (v, ty) => Err(format!("a {} cannot be a {ty}", v.data_type()).into()),
        }
    }
    fn accepts(_: &Type) -> bool {
        true
    }
    to_sql_checked!();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_silent_server_is_given_up_on() {
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = silent.local_addr().unwrap().port();
        for tls in ["disable", "require"] {
            let url = format!("postgres://me:x@127.0.0.1:{port}/db?sslmode={tls}");
            let mut target = Target::parse(&url).unwrap();
            target.answer_within = Duration::from_secs(1);
            let e = Session::new(Arc::new(target), Role::Reader).batch("SELECT 1");
            let e = e.unwrap_err().to_string();
            assert!(e.contains("timed out"), "{e}");
        }
    }

    #[test]
    fn statements_are_translated() {
        for (sqlite, postgres) in [
            (
                "SELECT ?, ?2, ? WHERE a=?1 AND b='?' -- ?",
                "SELECT $1, $2, $3 WHERE a=$1 AND b='?' -- ?",
            ),
            (
                "WHERE v LIKE ? ESCAPE '\\' AND \"LIKE\"=? AND s=' LIKE lower('",
                "WHERE v ILIKE $1 ESCAPE '\\' AND \"LIKE\"=$2 AND s=' LIKE lower('",
            ),
            (
                "SET at=CURRENT_TIMESTAMP WHERE lower(名)=lower(?) AND flower=follower",
                "SET at=utc_now() WHERE ascii_lower(名)=ascii_lower($1) AND flower=follower",
            ),
            ("'it''s ?' ?", "'it''s ?' $1"),
            ("'open", "'open"),
        ] {
            assert_eq!(translate(sqlite), postgres);
        }
    }
}
