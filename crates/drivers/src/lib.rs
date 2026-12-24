//! One interface to every database type. A [`Session`] is one connection to
//! the server or file; it runs one thing at a time and never blocks the
//! caller's thread.

pub mod mssql;
pub mod mysql;
pub mod oracle;
pub mod postgres;
mod skip;
pub mod sqlite;
mod stop;

pub use skip::{Skipped, insert_or_skip};

use async_trait::async_trait;
use dbm_core::edits::{Origin, Row};
use dbm_core::export::RowSink;
use dbm_core::import::NewRows;
use dbm_core::query::{Statement, TableQuery};
use dbm_core::schema::{ObjectInfo, TableInfo};
use dbm_core::{Connection, DbKind, Value};
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct DbError {
    pub message: String,
    /// Where in the SQL, by byte.
    pub offset: Option<usize>,
    pub cancelled: bool,
    /// The login was refused or incomplete; another password may help.
    pub login: bool,
}

impl DbError {
    pub fn new(message: impl Into<String>) -> Self {
        DbError { message: message.into(), ..Default::default() }
    }
}

impl std::fmt::Display for DbError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for DbError {}

pub type Result<T> = std::result::Result<T, DbError>;

/// What the user interface may offer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Capabilities {
    pub read_only: bool,
    /// Several statements need semicolons between them.
    pub needs_semicolons: bool,
    pub schemas: bool,
}

/// A database of a server.
#[derive(Clone, Debug, PartialEq)]
pub struct DatabaseInfo {
    pub name: String,
    /// Belongs to the server itself.
    pub system: bool,
}

/// What one statement of a script did.
#[derive(Clone, Debug, Default)]
pub struct Outcome {
    /// The statement in the script, by byte. For SQL Server its whole batch.
    pub range: Range<usize>,
    /// Empty for statements that return no rows.
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
    /// There were more rows than wanted.
    pub truncated: bool,
    /// Rows changed.
    pub affected: Option<u64>,
    /// What happened, in words: PRINT and the like.
    pub note: Option<String>,
    /// Running it again changes nothing.
    pub reads_only: bool,
    pub elapsed: Duration,
    /// Its offset counts from the start of the script.
    pub error: Option<DbError>,
}

#[derive(Clone, Debug, Default)]
pub struct ScriptOutcome {
    /// Up to the first failing statement.
    pub outcomes: Vec<Outcome>,
    /// BEGIN without COMMIT: the changes are not permanent yet.
    pub in_transaction: bool,
    /// The database in use afterwards, where USE can change it.
    pub database: Option<String>,
}

/// Saving failed and nothing was changed.
#[derive(Clone, Debug)]
pub struct ApplyError {
    pub origin: Option<Origin>,
    /// The row is not as it was read.
    pub conflict: bool,
    pub message: String,
}

/// Adding rows failed and none was added.
#[derive(Clone, Debug, Default)]
pub struct InsertError {
    /// The row that failed, counted from 1, or those among which it is.
    pub rows: Option<(u64, u64)>,
    pub message: String,
    pub cancelled: bool,
    /// The table's engine has no transactions: the rows before stay.
    pub kept: bool,
    /// It has nothing to do with the rows: others would fail too.
    pub fatal: bool,
}

impl From<DbError> for InsertError {
    fn from(e: DbError) -> Self {
        InsertError { message: e.message, cancelled: e.cancelled, fatal: true, ..Default::default() }
    }
}

impl InsertError {
    /// One of `count` rows after the first `done`.
    fn at(done: u64, count: usize, e: DbError) -> Self {
        InsertError { rows: Some((done + 1, done + count as u64)), ..InsertError::commit(e) }
    }

    /// Some keys are only checked at the end, so a row may be the reason.
    fn commit(e: DbError) -> Self {
        InsertError { fatal: false, ..e.into() }
    }

    /// The file could not be read on, or the user stopped it.
    fn reading(rows: &NewRows, message: String) -> Self {
        InsertError { message, cancelled: rows.stop.load(Ordering::Relaxed), ..Default::default() }
    }
}

type EachResult = std::result::Result<Vec<Option<String>>, InsertError>;
pub type InsertResult = std::result::Result<u64, InsertError>;

/// About as many bytes are sent at once.
const BATCH: usize = 1 << 20;

#[async_trait]
pub trait Session: Send + Sync {
    fn kind(&self) -> DbKind;
    fn capabilities(&self) -> Capabilities;

    /// The databases of the server; empty where a connection is one.
    async fn databases(&self) -> Result<Vec<DatabaseInfo>> {
        Ok(Vec::new())
    }
    async fn objects(&self) -> Result<Vec<ObjectInfo>>;
    async fn table(&self, name: &str) -> Result<TableInfo>;
    /// Tables with a foreign key to this one.
    async fn referenced_by(&self, table: &str) -> Result<Vec<String>>;
    /// The CREATE statement of an index, trigger, view or procedure.
    async fn definition(&self, name: &str) -> Result<String>;

    async fn page(&self, query: &TableQuery, offset: u64, limit: u32) -> Result<Vec<Row>>;
    async fn count(&self, query: &TableQuery) -> Result<u64>;
    /// One value as a whole; `None` when there is no such row any more.
    async fn cell(&self, table: &TableInfo, row: &Row, col: usize) -> Result<Option<Value>>;

    /// Runs all statements or none; each must change exactly one row.
    async fn apply(&self, changes: Vec<(Origin, Statement)>) -> std::result::Result<(), ApplyError>;
    /// Adds all rows or none; the number of rows.
    async fn insert(&self, rows: NewRows) -> InsertResult;
    /// Adds each of these few rows by itself; for each why it failed, if it
    /// did. There are fewer results than rows when it was stopped.
    async fn insert_each(&self, rows: NewRows) -> EachResult;
    /// Runs statements that change the structure, all or none.
    async fn change_structure(&self, sql: Vec<String>) -> Result<()>;
    async fn run(&self, script: String, limit: usize) -> Result<ScriptOutcome>;
    /// Sends every row to the sink; the number of rows.
    async fn export(&self, query: Statement, sink: Box<dyn RowSink>) -> Result<u64>;

    /// Stops what is running now.
    fn cancel(&self);
}

/// Host and port of a server, `usual` without a port.
fn address(server: &str, usual: u16) -> (String, u16) {
    let server = server.trim();
    let split = server.rsplit_once([':', ',']).and_then(|(h, p)| Some((h, p.trim().parse().ok()?)));
    let (host, port) = match split {
        // An IPv6 address without a port has colons too.
        Some((h, p)) if !h.contains(':') || h.ends_with(']') => (h, p),
        _ => (server, usual),
    };
    (host.trim().trim_start_matches('[').trim_end_matches(']').to_string(), port)
}

/// Opens a connection.
pub async fn connect(connection: &Connection) -> Result<Arc<dyn Session>> {
    match connection.kind {
        DbKind::Sqlite => Ok(Arc::new(sqlite::SqliteSession::open(connection, false).await?)),
        DbKind::SqlServer => Ok(Arc::new(mssql::MssqlSession::open(connection).await?)),
        DbKind::Oracle => Ok(Arc::new(oracle::OracleSession::open(connection).await?)),
        DbKind::Postgres => Ok(Arc::new(postgres::PostgresSession::open(connection).await?)),
        DbKind::MySql => Ok(Arc::new(mysql::MySqlSession::open(connection).await?)),
    }
}

/// Creates the database file and opens it.
pub async fn create(connection: &Connection) -> Result<Arc<dyn Session>> {
    match connection.kind {
        DbKind::Sqlite => Ok(Arc::new(sqlite::SqliteSession::open(connection, true).await?)),
        other => Err(DbError::new(format!("{} databases cannot be created here.", other.label()))),
    }
}

#[cfg(test)]
mod tests {
    use super::address;

    #[test]
    fn addresses() {
        assert_eq!(address("box", 1521), ("box".into(), 1521));
        assert_eq!(address("box:1522", 1521), ("box".into(), 1522));
        assert_eq!(address("box,1522", 1521), ("box".into(), 1522));
        assert_eq!(address("fe80::1", 5432), ("fe80::1".into(), 5432));
        assert_eq!(address("[fe80::1]:1522", 5432), ("fe80::1".into(), 1522));
    }
}
