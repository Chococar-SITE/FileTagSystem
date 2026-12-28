//! One interface to both databases, shaped like rusqlite's: the statements in
//! the rest of the code are written once, in the SQL that SQLite and
//! PostgreSQL share, and what is left of the difference is dealt with in
//! [`super::pg`]. Errors are rusqlite's for both.
//!
//! In statements, write `IS NOT DISTINCT FROM ?` (not `IS ?`), `TRUE` and
//! `FALSE` (not 1 and 0), `ON CONFLICT DO NOTHING` (not `OR IGNORE`), and give
//! subqueries in `FROM` a name. `?`, `CURRENT_TIMESTAMP`, `LIKE` and `lower`
//! mean what they mean in SQLite.

use super::pg;
use rusqlite::types::{FromSql, Value, ValueRef};
use rusqlite::Result;
use std::cell::Cell;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

thread_local! {
    /// When what this thread reads must be done, if it has a limit.
    static UNTIL: Cell<Option<Instant>> = const { Cell::new(None) };
}

/// The time that the statements of this thread have from now, all together,
/// until it is dropped (see `Db::read_within`).
pub(super) struct Limit(Option<Instant>);

impl Limit {
    pub fn new(time: Duration) -> Self {
        Limit(UNTIL.replace(Some(Instant::now() + time)))
    }
}

impl Drop for Limit {
    fn drop(&mut self) {
        UNTIL.set(self.0);
    }
}

/// Is that time over? SQLite asks while it runs a statement (`configure`).
pub(super) fn out_of_time() -> bool {
    UNTIL.get().is_some_and(|until| Instant::now() >= until)
}

/// What SQLite says of a statement it gave up, and PostgreSQL of one that took
/// longer than it may there.
pub(super) const GIVEN_UP: rusqlite::ErrorCode = rusqlite::ErrorCode::OperationInterrupted;

/// A connection to the database, whichever it is.
pub struct Connection(pub(super) Backend);

pub(super) enum Backend {
    Lite(rusqlite::Connection),
    Pg(pg::Session),
}

impl Connection {
    /// Runs a statement; returns how many rows it changed.
    pub fn execute(&self, sql: &str, params: impl Params) -> Result<usize> {
        let values = params.values();
        match &self.0 {
            Backend::Lite(c) => c.prepare_cached(sql)?.execute(lite(&values)),
            Backend::Pg(s) => s.execute(sql, values),
        }
    }

    /// Runs an `INSERT` of one row; returns its `id`.
    pub fn insert(&self, sql: &str, params: impl Params) -> Result<i64> {
        match &self.0 {
            Backend::Lite(c) => {
                self.execute(sql, params)?;
                Ok(c.last_insert_rowid())
            }
            Backend::Pg(_) => self.query_row(&format!("{sql} RETURNING id"), params, |r| r.get(0)),
        }
    }

    /// Runs a statement once for each set of parameters. PostgreSQL gets them
    /// in one go, so the way there and back is not waited for each time.
    pub fn execute_many<P: Params>(
        &self,
        sql: &str,
        sets: impl IntoIterator<Item = P>,
    ) -> Result<()> {
        let mut sets = sets.into_iter().map(P::values);
        match &self.0 {
            Backend::Lite(c) => {
                let mut st = c.prepare_cached(sql)?;
                sets.try_for_each(|v| st.execute(lite(&v)).map(drop))
            }
            Backend::Pg(s) => s.execute_many(sql, sets.collect()),
        }
    }

    /// The first row; `QueryReturnedNoRows` if there is none.
    pub fn query_row<T>(
        &self,
        sql: &str,
        params: impl Params,
        f: impl FnOnce(&Row) -> Result<T>,
    ) -> Result<T> {
        let mut st = self.prepare(sql)?;
        let mut rows = st.query(params)?;
        let row = rows.next()?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
        f(&row)
    }

    /// Statements are kept, so preparing one again costs next to nothing.
    pub fn prepare<'c>(&'c self, sql: &str) -> Result<Statement<'c>> {
        Ok(Statement(match &self.0 {
            Backend::Lite(c) => Prepared::Lite(c.prepare_cached(sql)?),
            Backend::Pg(s) => Prepared::Pg(s, sql.into()),
        }))
    }

    /// Several statements, without parameters.
    pub fn execute_batch(&self, sql: &str) -> Result<()> {
        match &self.0 {
            Backend::Lite(c) => c.execute_batch(sql),
            Backend::Pg(s) => s.batch(&pg::translate(sql)),
        }
    }

    /// [`Connection::execute_batch`] for what is written for one of the two.
    pub(super) fn raw_batch(&self, sql: &str) -> Result<()> {
        match &self.0 {
            Backend::Lite(c) => c.execute_batch(sql),
            Backend::Pg(s) => s.batch(sql),
        }
    }

    pub fn transaction(&mut self) -> Result<Transaction<'_>> {
        match &self.0 {
            // Takes the lock now: a command such as `recover-admin` may be
            // writing too, and could otherwise come in between.
            Backend::Lite(c) => c.execute_batch("BEGIN IMMEDIATE")?,
            Backend::Pg(s) => s.begin("BEGIN")?,
        }
        Ok(Transaction {
            conn: self,
            open: true,
        })
    }

    /// Everything read until the result is dropped is from this moment.
    pub(super) fn snapshot(&self) -> Result<Transaction<'_>> {
        match &self.0 {
            Backend::Lite(c) => c.execute_batch("BEGIN")?,
            Backend::Pg(s) => s.begin("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")?,
        }
        Ok(Transaction {
            conn: self,
            open: true,
        })
    }

    pub fn is_postgres(&self) -> bool {
        matches!(self.0, Backend::Pg(_))
    }

    /// Can `path` be stored? PostgreSQL cannot index text of more than about
    /// 2700 bytes, and finds files by an index on their paths.
    pub fn fits(&self, path: &str) -> bool {
        path.len() <= 2600 || !self.is_postgres()
    }
}

/// Rolled back unless committed.
pub struct Transaction<'c> {
    conn: &'c Connection,
    open: bool,
}

impl Transaction<'_> {
    pub fn commit(mut self) -> Result<()> {
        match &self.conn.0 {
            // If this fails, dropping `self` rolls back.
            Backend::Lite(c) => c.execute_batch("COMMIT")?,
            Backend::Pg(s) => s.commit()?,
        }
        self.open = false;
        Ok(())
    }
}

impl std::ops::Deref for Transaction<'_> {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        self.conn
    }
}

impl Drop for Transaction<'_> {
    fn drop(&mut self) {
        if !self.open {
            return;
        }
        match &self.conn.0 {
            // Some errors have ended it already.
            Backend::Lite(c) if c.is_autocommit() => {}
            Backend::Lite(c) => {
                if let Err(e) = c.execute_batch("ROLLBACK") {
                    tracing::error!("rollback: {e}");
                }
            }
            Backend::Pg(s) => s.rollback(),
        }
    }
}

pub struct Statement<'c>(Prepared<'c>);

enum Prepared<'c> {
    Lite(rusqlite::CachedStatement<'c>),
    Pg(&'c pg::Session, String),
}

impl Statement<'_> {
    pub fn query(&mut self, params: impl Params) -> Result<Rows<'_>> {
        // Many short statements take long as well.
        if out_of_time() {
            let given_up = rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_INTERRUPT);
            return Err(rusqlite::Error::SqliteFailure(given_up, None));
        }
        let values = params.values();
        Ok(match &mut self.0 {
            Prepared::Lite(st) => Rows::Lite(st.query(lite(&values))?),
            Prepared::Pg(s, sql) => Rows::Pg(s.query(sql, values)?, None),
        })
    }

    pub fn query_map<T, F>(&mut self, params: impl Params, f: F) -> Result<Mapped<'_, F>>
    where
        F: FnMut(&Row) -> Result<T>,
    {
        Ok(Mapped {
            rows: self.query(params)?,
            f,
        })
    }

    pub fn query_row<T>(
        &mut self,
        params: impl Params,
        f: impl FnOnce(&Row) -> Result<T>,
    ) -> Result<T> {
        let mut rows = self.query(params)?;
        let row = rows.next()?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
        f(&row)
    }

    pub fn execute(&mut self, params: impl Params) -> Result<usize> {
        let values = params.values();
        match &mut self.0 {
            Prepared::Lite(st) => st.execute(lite(&values)),
            Prepared::Pg(s, sql) => s.execute(sql, values),
        }
    }
}

pub enum Rows<'s> {
    Lite(rusqlite::Rows<'s>),
    /// With the current one.
    Pg(Arc<Mutex<pg::Rows>>, Option<tokio_postgres::Row>),
}

impl Rows<'_> {
    #[allow(clippy::should_implement_trait)] // rows borrow from `self`
    pub fn next(&mut self) -> Result<Option<Row<'_>>> {
        Ok(match self {
            Rows::Lite(rows) => rows.next()?.map(Row::Lite),
            Rows::Pg(rows, current) => {
                *current = rows.lock().unwrap_or_else(PoisonError::into_inner).next()?;
                current.as_ref().map(Row::Pg)
            }
        })
    }
}

pub struct Mapped<'s, F> {
    rows: Rows<'s>,
    f: F,
}

impl<T, F: FnMut(&Row) -> Result<T>> Iterator for Mapped<'_, F> {
    type Item = Result<T>;
    fn next(&mut self) -> Option<Result<T>> {
        match self.rows.next() {
            Ok(row) => row.map(|r| (self.f)(&r)),
            Err(e) => Some(Err(e)),
        }
    }
}

pub enum Row<'r> {
    Lite(&'r rusqlite::Row<'r>),
    Pg(&'r tokio_postgres::Row),
}

impl Row<'_> {
    /// The value of a column, given by number or name.
    pub fn get<I: Column, T: FromSql>(&self, column: I) -> Result<T> {
        match self {
            Row::Lite(r) => column.lite(r),
            Row::Pg(r) => {
                let i = column.pg(r)?;
                let v = pg::value(r, i)?;
                T::column_result(ValueRef::from(&v)).map_err(|e| {
                    rusqlite::Error::FromSqlConversionFailure(i, v.data_type(), Box::new(e))
                })
            }
        }
    }

    /// A text column, without copying it.
    pub fn text(&self, i: usize) -> Result<&str> {
        match self {
            Row::Lite(r) => r.get_ref(i)?.as_str().map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(
                    i,
                    rusqlite::types::Type::Text,
                    Box::new(e),
                )
            }),
            Row::Pg(r) => r.try_get(i).map_err(pg::error),
        }
    }
}

pub trait Column {
    fn lite<T: FromSql>(self, r: &rusqlite::Row) -> Result<T>;
    fn pg(self, r: &tokio_postgres::Row) -> Result<usize>;
}

impl Column for usize {
    fn lite<T: FromSql>(self, r: &rusqlite::Row) -> Result<T> {
        r.get(self)
    }
    fn pg(self, r: &tokio_postgres::Row) -> Result<usize> {
        if self < r.len() {
            Ok(self)
        } else {
            Err(rusqlite::Error::InvalidColumnIndex(self))
        }
    }
}

impl Column for &str {
    fn lite<T: FromSql>(self, r: &rusqlite::Row) -> Result<T> {
        r.get(self)
    }
    fn pg(self, r: &tokio_postgres::Row) -> Result<usize> {
        r.columns()
            .iter()
            .position(|c| c.name() == self)
            .ok_or_else(|| rusqlite::Error::InvalidColumnName(self.into()))
    }
}

/// What the `?` in a statement stand for: an array, [`params!`],
/// [`params_from_iter`], or the values themselves, which are then not copied.
pub trait Params {
    fn values(self) -> Vec<Value>;
}

fn lite(values: &[Value]) -> rusqlite::ParamsFromIter<&[Value]> {
    rusqlite::params_from_iter(values)
}

/// Something that can stand for a `?`.
pub trait Param {
    fn value(&self) -> Value;
}

/// Parameters of different types.
#[macro_export]
macro_rules! params {
    ($($p:expr),* $(,)?) => {
        &[$(&$p as &dyn $crate::db::Param),*] as &[&dyn $crate::db::Param]
    };
}
pub use crate::params;

macro_rules! param {
    ($($t:ty => |$v:ident| $e:expr;)+) => {$(
        impl Param for $t {
            fn value(&self) -> Value {
                let $v = self;
                $e
            }
        }
    )+};
}
param! {
    i64 => |v| Value::Integer(*v);
    u32 => |v| Value::Integer((*v).into());
    bool => |v| Value::Integer((*v).into());
    str => |v| Value::Text(v.into());
    String => |v| Value::Text(v.clone());
    Value => |v| v.clone();
}

impl<T: Param + ?Sized> Param for &T {
    fn value(&self) -> Value {
        (**self).value()
    }
}

impl<T: Param> Param for Option<T> {
    fn value(&self) -> Value {
        self.as_ref().map_or(Value::Null, T::value)
    }
}

impl Params for [&dyn Param; 0] {
    fn values(self) -> Vec<Value> {
        Vec::new()
    }
}

impl Params for &[&dyn Param] {
    fn values(self) -> Vec<Value> {
        self.iter().map(|v| v.value()).collect()
    }
}

impl Params for Vec<Value> {
    fn values(self) -> Vec<Value> {
        self
    }
}

macro_rules! arrays {
    ($($n:literal)+) => {$(
        impl<T: Param> Params for [T; $n] {
            fn values(self) -> Vec<Value> {
                self.iter().map(T::value).collect()
            }
        }
    )+};
}
arrays!(1 2 3 4);

/// See [`params_from_iter`].
pub struct FromIter<I>(I);

/// As many parameters as `values` has.
pub fn params_from_iter<I>(values: I) -> FromIter<I>
where
    I: IntoIterator,
    I::Item: Param,
{
    FromIter(values)
}

impl<I> Params for FromIter<I>
where
    I: IntoIterator,
    I::Item: Param,
{
    fn values(self) -> Vec<Value> {
        self.0.into_iter().map(|v| v.value()).collect()
    }
}
