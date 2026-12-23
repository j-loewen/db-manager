//! One interface to every database type. A [`Session`] is one connection to
//! the server or file; it runs one thing at a time and never blocks the
//! caller's thread.

pub mod sqlite;

use async_trait::async_trait;
use dbm_core::edits::{Origin, Row};
use dbm_core::export::RowSink;
use dbm_core::query::{Statement, TableQuery};
use dbm_core::schema::{ObjectInfo, TableInfo};
use dbm_core::{Connection, DbKind, Value};
use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct DbError {
    pub message: String,
    /// Where in the SQL, by byte.
    pub offset: Option<usize>,
    pub cancelled: bool,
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

/// What one statement of a script did.
#[derive(Clone, Debug, Default)]
pub struct Outcome {
    /// The statement in the script, by byte.
    pub range: Range<usize>,
    /// Empty for statements that return no rows.
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
    /// There were more rows than wanted.
    pub truncated: bool,
    /// Rows changed.
    pub affected: Option<u64>,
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
}

/// Saving failed and nothing was changed.
#[derive(Clone, Debug)]
pub struct ApplyError {
    pub origin: Option<Origin>,
    /// The row is not as it was read.
    pub conflict: bool,
    pub message: String,
}

#[async_trait]
pub trait Session: Send + Sync {
    fn kind(&self) -> DbKind;
    fn capabilities(&self) -> Capabilities;

    async fn objects(&self) -> Result<Vec<ObjectInfo>>;
    async fn table(&self, name: &str) -> Result<TableInfo>;
    /// Tables with a foreign key to this one.
    async fn referenced_by(&self, table: &str) -> Result<Vec<String>>;
    /// The CREATE statement of an index, trigger or view.
    async fn definition(&self, name: &str) -> Result<String>;

    async fn page(&self, query: &TableQuery, offset: u64, limit: u32) -> Result<Vec<Row>>;
    async fn count(&self, query: &TableQuery) -> Result<u64>;
    /// One value as a whole; `None` when there is no such row any more.
    async fn cell(&self, table: &TableInfo, row: &Row, col: usize) -> Result<Option<Value>>;

    /// Runs all statements or none; each must change exactly one row.
    async fn apply(&self, changes: Vec<(Origin, Statement)>) -> std::result::Result<(), ApplyError>;
    /// Runs statements that change the structure, all or none.
    async fn change_structure(&self, sql: Vec<String>) -> Result<()>;
    async fn run(&self, script: String, limit: usize) -> Result<ScriptOutcome>;
    /// Sends every row to the sink; the number of rows.
    async fn export(&self, query: Statement, sink: Box<dyn RowSink>) -> Result<u64>;

    /// Stops what is running now.
    fn cancel(&self);
}

/// Opens a connection.
pub async fn connect(connection: &Connection) -> Result<Arc<dyn Session>> {
    match connection.kind {
        DbKind::Sqlite => Ok(Arc::new(sqlite::SqliteSession::open(connection, false).await?)),
        other => Err(DbError::new(format!("{} is not supported yet.", other.label()))),
    }
}

/// Creates the database file and opens it.
pub async fn create(connection: &Connection) -> Result<Arc<dyn Session>> {
    match connection.kind {
        DbKind::Sqlite => Ok(Arc::new(sqlite::SqliteSession::open(connection, true).await?)),
        other => Err(DbError::new(format!("{} databases cannot be created here.", other.label()))),
    }
}
