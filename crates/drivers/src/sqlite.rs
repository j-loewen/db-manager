//! SQLite. Each session has a thread of its own that owns the connection.

use crate::{
    ApplyError, Capabilities, DbError, EachResult, InsertError, InsertResult, Outcome, Result, ScriptOutcome, Session,
};
use async_trait::async_trait;
use dbm_core::ddl::{KEY_CHECK, PRIMARY, sqlite_checks};
use dbm_core::edits::{Origin, Row, insert};
use dbm_core::export::RowSink;
use dbm_core::import::NewRows;
use dbm_core::query::{Statement, TableQuery};
use dbm_core::schema::{ColumnInfo, ForeignKey, Identity, IndexInfo, ObjectInfo, ObjectKind, TableInfo, TriggerInfo};
use dbm_core::sql::split::script;
use dbm_core::sql::token::{TokenKind, tokenize};
use dbm_core::value::{Affinity, BIG};
use dbm_core::{DbKind, Value};
use rusqlite::types::{Assign, ValueRef};
use rusqlite::{Connection, ErrorCode, InterruptHandle, OpenFlags, OptionalExtension, ToSql};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::time::{Duration, Instant};

/// How long to wait for another program's lock.
const BUSY: Duration = Duration::from_secs(3);

type Job = Box<dyn FnOnce(&mut Connection) + Send>;

pub struct SqliteSession {
    jobs: Sender<Job>,
    interrupt: InterruptHandle,
    cancelled: Arc<AtomicBool>,
    read_only: bool,
    /// The version of the structure when a table was described last.
    described: Arc<AtomicI64>,
}

struct Param<'a>(&'a Value);

impl ToSql for Param<'_> {
    fn to_sql(&self, a: Assign) -> rusqlite::Result<()> {
        match self.0 {
            Value::Null => a.assign_null(),
            Value::Int(i) => a.assign_int(*i),
            Value::Real(r) => a.assign_real(*r),
            Value::Decimal(s) | Value::Text(s) => a.assign_transient_text(s),
            Value::Blob(b) => a.assign_transient_blob(b),
            Value::Big { .. } => Err(rusqlite::Error::InvalidQuery),
        }
    }
}

fn params(values: &[Value]) -> impl rusqlite::Params + '_ {
    rusqlite::params_from_iter(values.iter().map(Param))
}

/// A value of a row; long ones shortened unless `whole`.
fn value(v: ValueRef<'_>, whole: bool) -> Value {
    match v {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => Value::Int(i),
        ValueRef::Real(r) => Value::Real(r),
        ValueRef::Text(t) if t.len() > BIG && !whole => Value::shortened(true, t),
        ValueRef::Text(t) => Value::Text(String::from_utf8_lossy(t).into_owned()),
        ValueRef::Blob(b) if b.len() > BIG && !whole => Value::shortened(false, b),
        ValueRef::Blob(b) => Value::Blob(b.to_vec()),
    }
}

/// It has nothing to do with the statement.
fn is_fatal(e: &rusqlite::Error) -> bool {
    use ErrorCode::*;
    matches!(
        e.sqlite_error_code(),
        Some(DatabaseBusy | DatabaseLocked | DatabaseCorrupt | DiskFull | ReadOnly | SystemIoFailure)
    )
}

fn error(e: rusqlite::Error) -> DbError {
    let offset = match &e {
        rusqlite::Error::SqlInputError { offset, .. } => usize::try_from(*offset).ok(),
        _ => None,
    };
    let code = e.sqlite_error_code();
    let text = match &e {
        rusqlite::Error::SqlInputError { msg, .. } => msg.clone(),
        rusqlite::Error::SqliteFailure(_, Some(msg)) => msg.clone(),
        _ => e.to_string(),
    };
    let message = match code {
        Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked) => {
            "The database is locked by another program or by an open transaction in another tab.".into()
        }
        Some(ErrorCode::NotADatabase) => "This file is not a SQLite database, or it is encrypted.".into(),
        Some(ErrorCode::ReadOnly) => "The database is open read-only.".into(),
        Some(ErrorCode::OperationInterrupted) => "Cancelled.".into(),
        _ => text,
    };
    DbError { message, offset, cancelled: code == Some(ErrorCode::OperationInterrupted), login: false }
}

impl SqliteSession {
    pub async fn open(connection: &dbm_core::Connection, create: bool) -> Result<Self> {
        let (path, read_only) = (connection.path.clone(), connection.read_only && !create);
        if create && path.exists() {
            return Err(DbError::new(format!("{} exists already.", path.display())));
        }
        if !create && !path.is_file() {
            return Err(DbError::new(format!("File not found: {}", path.display())));
        }
        let (jobs, inbox) = channel::<Job>();
        let (ready, opened) = tokio::sync::oneshot::channel();
        std::thread::Builder::new()
            .name("sqlite".into())
            .spawn(move || {
                let open = || -> rusqlite::Result<(Connection, bool)> {
                    let mut flags = OpenFlags::SQLITE_OPEN_NO_MUTEX;
                    flags |=
                        if read_only { OpenFlags::SQLITE_OPEN_READ_ONLY } else { OpenFlags::SQLITE_OPEN_READ_WRITE };
                    if create {
                        flags |= OpenFlags::SQLITE_OPEN_CREATE;
                    }
                    let db = Connection::open_with_flags(&path, flags)?;
                    db.busy_timeout(BUSY)?;
                    // Reads the file, so that a wrong one is noticed now.
                    db.query_row("SELECT count(*) FROM sqlite_master", [], |_| Ok(()))?;
                    if create {
                        // An empty file is a valid database; write a header anyway.
                        db.execute_batch("VACUUM")?;
                    }
                    // The file may be write-protected.
                    let read_only = db.is_readonly("main")?;
                    Ok((db, read_only))
                };
                match open() {
                    Ok((mut db, read_only)) => {
                        let _ = ready.send(Ok((db.get_interrupt_handle(), read_only)));
                        for job in inbox {
                            job(&mut db);
                        }
                    }
                    Err(e) => {
                        let _ = ready.send(Err(error(e)));
                    }
                }
            })
            .map_err(|e| DbError::new(e.to_string()))?;
        let (interrupt, read_only) = opened.await.map_err(|_| closed())??;
        Ok(SqliteSession { jobs, interrupt, cancelled: Arc::default(), read_only, described: Arc::default() })
    }

    async fn call<R: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Connection, &AtomicBool) -> Result<R> + Send + 'static,
    ) -> Result<R> {
        let (done, result) = tokio::sync::oneshot::channel();
        let cancelled = self.cancelled.clone();
        self.jobs
            .send(Box::new(move |db| {
                cancelled.store(false, Ordering::SeqCst);
                let _ = done.send(f(db, &cancelled));
            }))
            .map_err(|_| closed())?;
        result.await.map_err(|_| closed())?
    }
}

fn closed() -> DbError {
    DbError::new("The connection is closed.")
}

fn cancelled() -> DbError {
    DbError { message: "Cancelled.".into(), cancelled: true, ..Default::default() }
}

impl Drop for SqliteSession {
    fn drop(&mut self) {
        // The thread ends with its last job.
        self.cancel();
    }
}

#[async_trait]
impl Session for SqliteSession {
    fn kind(&self) -> DbKind {
        DbKind::Sqlite
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities { read_only: self.read_only, needs_semicolons: true, schemas: false }
    }

    async fn objects(&self) -> Result<Vec<ObjectInfo>> {
        self.call(|db, _| {
            db.prepare(
                "SELECT type, name, tbl_name, sql LIKE 'CREATE UNIQUE %' FROM sqlite_master WHERE name NOT LIKE 'sqlite\\_%' ESCAPE '\\'
                 ORDER BY name COLLATE NOCASE",
            )
            .and_then(|mut s| {
                s.query_map([], |r| {
                    let kind = match r.get::<_, String>(0)?.as_str() {
                        "table" => ObjectKind::Table,
                        "view" => ObjectKind::View,
                        "index" => ObjectKind::Index,
                        _ => ObjectKind::Trigger,
                    };
                    let unique = r.get::<_, Option<bool>>(3)?.unwrap_or_default();
                    let detail = if unique { "unique" } else { "" }.to_string();
                    Ok(ObjectInfo { kind, name: r.get(1)?, parent: r.get(2)?, detail, ..Default::default() })
                })?
                .collect()
            })
            .map_err(error)
        })
        .await
    }

    async fn table(&self, name: &str) -> Result<TableInfo> {
        let name = name.to_string();
        let described = self.described.clone();
        self.call(move |db, _| {
            // Before: what changes in between is noticed then.
            described.store(schema_version(db).map_err(error)?, Ordering::Relaxed);
            describe(db, &name)
        })
        .await
    }

    async fn referenced_by(&self, table: &str) -> Result<Vec<String>> {
        let table = table.to_string();
        self.call(move |db, _| {
            db.prepare(
                "SELECT DISTINCT m.name FROM sqlite_master m, pragma_foreign_key_list(m.name) f
                 WHERE m.type = 'table' AND lower(f.\"table\") = lower(?1) AND lower(m.name) <> lower(?1) ORDER BY 1",
            )
            .and_then(|mut s| s.query_map([&table], |r| r.get(0))?.collect())
            .map_err(error)
        })
        .await
    }

    async fn definition(&self, name: &str) -> Result<String> {
        let name = name.to_string();
        self.call(move |db, _| {
            db.query_row("SELECT coalesce(sql, '') FROM sqlite_master WHERE name = ?1", [&name], |r| r.get(0))
                .map_err(error)
        })
        .await
    }

    async fn page(&self, query: &TableQuery, offset: u64, limit: u32) -> Result<Vec<Row>> {
        let statement = query.page(DbKind::Sqlite, offset, limit);
        let (row_id, columns) = (query.has_row_id(), query.table.columns.len());
        self.call(move |db, _| {
            let mut s = db.prepare_cached(&statement.sql).map_err(error)?;
            let first = usize::from(row_id);
            let rows = s.query_map(params(&statement.params), |r| {
                Ok(Row {
                    row_id: if row_id { r.get::<_, Option<i64>>(0)?.map(Value::Int) } else { None },
                    values: (0..columns)
                        .map(|i| r.get_ref(first + i).map(|v| value(v, false)))
                        .collect::<Result2<_>>()?,
                })
            });
            rows.and_then(Iterator::collect).map_err(error)
        })
        .await
    }

    async fn count(&self, query: &TableQuery) -> Result<u64> {
        let s = query.count(DbKind::Sqlite);
        self.call(move |db, _| {
            db.query_row(&s.sql, params(&s.params), |r| r.get::<_, i64>(0)).map(|n| n.max(0) as u64).map_err(error)
        })
        .await
    }

    async fn cell(&self, table: &TableInfo, row: &Row, col: usize) -> Result<Option<Value>> {
        let s = dbm_core::edits::cell(DbKind::Sqlite, table, row, col);
        self.call(move |db, _| {
            db.query_row(&s.sql, params(&s.params), |r| Ok(value(r.get_ref(0)?, true))).optional().map_err(error)
        })
        .await
    }

    async fn apply(&self, changes: Vec<(Origin, Statement)>) -> std::result::Result<(), ApplyError> {
        let outcome = self
            .call(move |db, _| {
                let fail = |origin: Option<Origin>, conflict, message| ApplyError { origin, conflict, message };
                let run = || -> std::result::Result<(), ApplyError> {
                    let tx = db
                        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                        .map_err(|e| fail(None, false, error(e).message))?;
                    for (origin, s) in changes {
                        match tx.prepare_cached(&s.sql).and_then(|mut p| p.execute(params(&s.params))) {
                            Ok(1) => {}
                            Ok(n) => {
                                let message = if n == 0 {
                                    "This row was changed or deleted by someone else since it was read."
                                } else {
                                    "This change would have hit more than one row."
                                };
                                return Err(fail(Some(origin), true, message.into()));
                            }
                            Err(e) => return Err(fail(Some(origin), false, error(e).message)),
                        }
                    }
                    // Deferred foreign keys are checked here; an error drops `tx`, which rolls back.
                    tx.commit().map_err(|e| fail(None, false, error(e).message))
                };
                Ok(run())
            })
            .await;
        outcome.unwrap_or_else(|e| Err(ApplyError { origin: None, conflict: false, message: e.message }))
    }

    async fn insert(&self, mut rows: NewRows) -> InsertResult {
        let work = move |db: &mut Connection, _: &AtomicBool| {
            let mut run = || -> InsertResult {
                let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).map_err(error)?;
                let mut done = 0;
                loop {
                    let batch = rows.batch(1000, crate::BATCH).map_err(|e| InsertError::reading(&rows, e))?;
                    if batch.is_empty() {
                        break;
                    }
                    for row in &batch {
                        let mut values = Vec::new();
                        let sql = insert(DbKind::Sqlite, &rows.table, &rows.columns, row, &mut values);
                        tx.prepare_cached(&sql).and_then(|mut p| p.execute(params(&values))).map_err(|e| {
                            let fatal = is_fatal(&e);
                            InsertError { fatal, ..InsertError::at(done, 1, error(e)) }
                        })?;
                        done += 1;
                    }
                    rows.wrote(batch.len());
                }
                tx.commit().map_err(|e| InsertError::commit(error(e)))?;
                Ok(done)
            };
            Ok(run())
        };
        self.call(work).await?
    }

    async fn insert_each(&self, mut rows: NewRows) -> EachResult {
        let work = move |db: &mut Connection, stop: &AtomicBool| {
            let mut run = || -> EachResult {
                let batch = rows.batch(usize::MAX, usize::MAX).map_err(|e| InsertError::reading(&rows, e))?;
                let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).map_err(error)?;
                let mut results = Vec::new();
                for row in &batch {
                    let mut values = Vec::new();
                    let sql = insert(DbKind::Sqlite, &rows.table, &rows.columns, row, &mut values);
                    let result = tx.prepare_cached(&sql).and_then(|mut p| p.execute(params(&values)));
                    if stop.load(Ordering::SeqCst) {
                        break;
                    }
                    match result {
                        Err(e) if is_fatal(&e) => return Err(error(e).into()),
                        r => results.push(r.err().map(|e| error(e).message)),
                    }
                    // RAISE(ROLLBACK) in a trigger ended the transaction.
                    if tx.is_autocommit() {
                        return Err(InsertError::commit(DbError::new(results.pop().flatten().unwrap_or_default())));
                    }
                }
                tx.commit().map_err(|e| InsertError::commit(error(e)))?;
                Ok(results)
            };
            Ok(run())
        };
        self.call(work).await?
    }

    async fn change_structure(&self, sql: Vec<String>) -> Result<()> {
        let described = self.described.clone();
        self.call(move |db, _| {
            // With foreign keys on, DROP TABLE first deletes the rows, and
            // with them rows of other tables (ON DELETE CASCADE).
            let keys: bool = db.query_row("PRAGMA foreign_keys", [], |r| r.get(0)).map_err(error)?;
            db.pragma_update(None, "foreign_keys", false).map_err(error)?;
            let run = |db: &mut Connection| -> Result<()> {
                let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).map_err(error)?;
                let checked = sql.iter().any(|s| s == KEY_CHECK);
                if checked && schema_version(&tx).map_err(error)? != described.load(Ordering::Relaxed) {
                    return Err(DbError::new("The structure of the database was changed in the meantime. Try again."));
                }
                // Keys that were broken before, or cannot be checked, are not
                // the fault of this change.
                let broken = if checked { broken_keys(&tx).ok() } else { None };
                for s in &sql {
                    if s != KEY_CHECK {
                        tx.execute_batch(s).map_err(error)?;
                    } else if let Some(before) = broken {
                        let now = broken_keys(&tx).map_err(error)?;
                        if now > before {
                            let n = now - before;
                            return Err(DbError::new(format!(
                                "Rows with a foreign key would point to nothing after this change ({n} rows)."
                            )));
                        }
                    }
                }
                tx.commit().map_err(error)
            };
            let result = run(db);
            // It stays on when a statement failed.
            db.pragma_update(None, "legacy_alter_table", false).map_err(error)?;
            db.pragma_update(None, "foreign_keys", keys).map_err(error)?;
            result
        })
        .await
    }

    async fn run(&self, sql: String, limit: usize) -> Result<ScriptOutcome> {
        self.call(move |db, stop| {
            let mut out = ScriptOutcome::default();
            for s in script(&sql, DbKind::Sqlite) {
                let mut o = Outcome { range: s.range.clone(), ..Default::default() };
                let start = Instant::now();
                let result = if stop.load(Ordering::SeqCst) {
                    Err(cancelled())
                } else {
                    run_one(db, &sql[s.range.clone()], limit, stop, &mut o)
                };
                o.elapsed = start.elapsed();
                if let Err(mut e) = result {
                    e.offset = e.offset.map(|x| x + s.range.start);
                    o.error = Some(e);
                }
                let failed = o.error.is_some();
                out.outcomes.push(o);
                if failed {
                    break;
                }
            }
            out.in_transaction = !db.is_autocommit();
            Ok(out)
        })
        .await
    }

    async fn export(&self, query: Statement, mut sink: Box<dyn RowSink>) -> Result<u64> {
        self.call(move |db, stop| {
            let io = |e: std::io::Error| DbError::new(format!("Writing the file failed: {e}"));
            let mut s = db.prepare(&query.sql).map_err(error)?;
            let names: Vec<String> = s.column_names().map(String::from).collect();
            sink.columns(&names).map_err(io)?;
            let mut rows = s.query(params(&query.params)).map_err(error)?;
            let mut n = 0;
            let mut values = Vec::with_capacity(names.len());
            while let Some(r) = rows.next().map_err(error)? {
                if stop.load(Ordering::Relaxed) {
                    return Err(cancelled());
                }
                values.clear();
                for i in 0..names.len() {
                    values.push(value(r.get_ref(i).map_err(error)?, true));
                }
                sink.row(&values).map_err(io)?;
                n += 1;
            }
            sink.finish().map_err(io)?;
            Ok(n)
        })
        .await
    }

    fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.interrupt.interrupt();
    }
}

type Result2<T> = rusqlite::Result<T>;

fn run_one(db: &Connection, sql: &str, limit: usize, stop: &AtomicBool, o: &mut Outcome) -> Result<()> {
    let mut s = db.prepare(sql).map_err(error)?;
    if s.parameter_count() > 0 {
        let name = s.parameter_name(1).unwrap_or("?").to_string();
        return Err(DbError::new(format!("The query has a parameter ({name}); write the value instead.")));
    }
    o.reads_only = s.readonly();
    o.columns = s.column_names().map(String::from).collect();
    let before = db.total_changes();
    let count = o.columns.len();
    let mut rows = s.raw_query();
    while let Some(r) = rows.next().map_err(error)? {
        if stop.load(Ordering::Relaxed) {
            return Err(cancelled());
        }
        if o.rows.len() == limit {
            o.truncated = true;
            break;
        }
        o.rows.push((0..count).map(|i| r.get_ref(i).map(|v| value(v, false))).collect::<Result2<_>>().map_err(error)?);
    }
    drop(rows);
    let word = sql.trim_start().get(..7).unwrap_or(sql).to_ascii_uppercase();
    let changes_rows = ["INSERT", "UPDATE", "DELETE", "REPLACE", "WITH"].iter().any(|w| word.starts_with(w));
    if !o.reads_only && changes_rows {
        // Without what triggers did, unless only they did something.
        let all = db.total_changes() - before;
        o.affected = Some(if all == 0 { 0 } else { db.changes() });
    }
    Ok(())
}

fn schema_version(db: &Connection) -> rusqlite::Result<i64> {
    db.query_row("PRAGMA schema_version", [], |r| r.get(0))
}

/// How many foreign keys point to nothing.
fn broken_keys(db: &Connection) -> rusqlite::Result<u64> {
    let mut check = db.prepare(KEY_CHECK)?;
    let mut rows = check.query([])?;
    let mut n = 0;
    while rows.next()?.is_some() {
        n += 1;
    }
    Ok(n)
}

/// The condition of an index for some of the rows.
fn condition(sql: &str) -> Option<String> {
    let mut depth = 0;
    let at = tokenize(sql, DbKind::Sqlite).into_iter().find(|t| {
        match t.kind {
            TokenKind::Open => depth += 1,
            TokenKind::Close => depth -= 1,
            _ => {}
        }
        depth == 0 && t.kind == TokenKind::Word && t.text(sql).eq_ignore_ascii_case("WHERE")
    })?;
    Some(sql[at.end..].trim().to_string())
}

fn describe(db: &Connection, name: &str) -> Result<TableInfo> {
    let row = db
        .query_row("SELECT type, name, coalesce(sql, '') FROM sqlite_master WHERE name = ?1 COLLATE NOCASE AND type IN ('table', 'view')", [name], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
        })
        .optional()
        .map_err(error)?;
    let Some((kind, name, sql)) = row else {
        return Err(DbError::new(format!("There is no table or view named {name} any more.")));
    };
    let kind = if kind == "view" { ObjectKind::View } else { ObjectKind::Table };
    let columns: Vec<ColumnInfo> = db
        .prepare("SELECT name, type, \"notnull\", dflt_value, pk, hidden FROM pragma_table_xinfo(?1) WHERE hidden <> 1")
        .and_then(|mut s| {
            s.query_map([&name], |r| {
                let type_name: String = r.get(1)?;
                Ok(ColumnInfo {
                    name: r.get(0)?,
                    affinity: Affinity::of_sqlite_type(&type_name),
                    type_name,
                    not_null: r.get(2)?,
                    default: r.get(3)?,
                    key: r.get(4)?,
                    generated: r.get::<_, i64>(5)? > 1,
                    auto: false,
                    default_name: None,
                    kept: Default::default(),
                })
            })?
            .collect()
        })
        .map_err(error)?;
    let (table_type, without_row_id): (String, bool) = db
        .query_row("SELECT type, wr FROM pragma_table_list WHERE schema = 'main' AND name = ?1", [&name], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .optional()
        .map_err(error)?
        .unwrap_or_default();
    let identity = match table_type.as_str() {
        "view" => Identity::None("Views cannot be edited here.".into()),
        "virtual" | "shadow" => Identity::None("Virtual tables cannot be edited here.".into()),
        _ => identity(&columns, without_row_id),
    };
    let mut indexes = Vec::new();
    let mut list = db
        .prepare(
            "SELECT l.name, l.\"unique\", l.origin, coalesce(m.sql, '') FROM pragma_index_list(?1) l
             LEFT JOIN sqlite_master m ON m.type = 'index' AND m.name = l.name ORDER BY l.name",
        )
        .map_err(error)?;
    let mut rows = list.query([&name]).map_err(error)?;
    while let Some(r) = rows.next().map_err(error)? {
        let index: String = r.get(0).map_err(error)?;
        let columns: Vec<(String, bool)> = db
            .prepare("SELECT coalesce(name, '(expression)'), \"desc\" FROM pragma_index_xinfo(?1) WHERE key = 1 ORDER BY seqno")
            .and_then(|mut s| s.query_map([&index], |r| Ok((r.get(0)?, r.get(1)?)))?.collect())
            .map_err(error)?;
        let (columns, descending) = columns.into_iter().unzip();
        let origin: String = r.get(2).map_err(error)?;
        let automatic = origin != "c";
        let sql: String = r.get(3).map_err(error)?;
        indexes.push(IndexInfo {
            unique: r.get(1).map_err(error)?,
            automatic,
            exact: !automatic,
            kind: if origin == "pk" { PRIMARY.into() } else { String::new() },
            filter: condition(&sql),
            sql,
            name: index,
            columns,
            descending,
            ..Default::default()
        });
    }
    let mut foreign_keys: Vec<(i64, ForeignKey)> = Vec::new();
    let mut list = db
        .prepare(
            "SELECT id, \"table\", \"from\", coalesce(\"to\", ''), on_update, on_delete
             FROM pragma_foreign_key_list(?1) ORDER BY id, seq",
        )
        .map_err(error)?;
    let mut rows = list.query([&name]).map_err(error)?;
    while let Some(r) = rows.next().map_err(error)? {
        let id: i64 = r.get(0).map_err(error)?;
        if foreign_keys.last().is_none_or(|k| k.0 != id) {
            let key = ForeignKey {
                table: r.get(1).map_err(error)?,
                on_update: r.get(4).map_err(error)?,
                on_delete: r.get(5).map_err(error)?,
                ..Default::default()
            };
            foreign_keys.push((id, key));
        }
        if let Some((_, k)) = foreign_keys.last_mut() {
            k.columns.push(r.get(2).map_err(error)?);
            k.to_columns.push(r.get(3).map_err(error)?);
        }
    }
    let triggers = db
        .prepare("SELECT name, coalesce(sql, '') FROM sqlite_master WHERE type = 'trigger' AND tbl_name = ?1 COLLATE NOCASE ORDER BY name")
        .and_then(|mut s| s.query_map([&name], |r| Ok(TriggerInfo { name: r.get(0)?, sql: r.get(1)?, disabled: false }))?.collect())
        .map_err(error)?;
    Ok(TableInfo {
        checks: if kind == ObjectKind::Table { sqlite_checks(&name, &sql) } else { Vec::new() },
        kind,
        schema: None,
        name,
        columns,
        identity,
        indexes,
        foreign_keys: foreign_keys.into_iter().map(|k| k.1).collect(),
        triggers,
        sql,
    })
}

fn identity(columns: &[ColumnInfo], without_row_id: bool) -> Identity {
    let mut key: Vec<usize> = (0..columns.len()).filter(|&i| columns[i].key > 0).collect();
    key.sort_by_key(|&i| columns[i].key);
    // "INTEGER PRIMARY KEY" is the row number itself. Other key columns may
    // hold NULL, several times, unless they are NOT NULL.
    let row_number = matches!(key[..], [k] if columns[k].type_name.eq_ignore_ascii_case("INTEGER"));
    if !key.is_empty() && (without_row_id || row_number || key.iter().all(|&k| columns[k].not_null)) {
        return Identity::Key(key);
    }
    let taken = |n: &str| columns.iter().any(|c| c.name.eq_ignore_ascii_case(n));
    match ["rowid", "_rowid_", "oid"].into_iter().find(|n| !taken(n)) {
        Some(n) => Identity::RowId(n.into()),
        None => Identity::None("This table has nothing that identifies a row.".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dbm_core::edits::{Edits, NewRow, RowKey};
    use dbm_core::export::Format;
    use dbm_core::filter::Filter;
    use std::path::PathBuf;

    struct Db {
        file: PathBuf,
        s: Option<SqliteSession>,
    }

    impl Db {
        async fn new(name: &str, sql: &str) -> Db {
            let file = std::env::temp_dir().join(format!("dbm-{name}-{}.db", std::process::id()));
            let _ = std::fs::remove_file(&file);
            let c = dbm_core::Connection { path: file.clone(), ..Default::default() };
            let s = SqliteSession::open(&c, true).await.unwrap();
            let db = Db { file, s: Some(s) };
            db.exec(sql).await;
            db
        }

        fn s(&self) -> &SqliteSession {
            self.s.as_ref().unwrap()
        }

        async fn exec(&self, sql: &str) {
            for o in self.s().run(sql.into(), 10).await.unwrap().outcomes {
                assert_eq!(o.error, None);
            }
        }

        async fn table(&self, name: &str) -> TableQuery {
            TableQuery::all(Arc::new(self.s().table(name).await.unwrap()))
        }

        async fn rows(&self, name: &str) -> Vec<Row> {
            self.s().page(&self.table(name).await, 0, 500).await.unwrap()
        }

        async fn text(&self, name: &str) -> String {
            let rows = self.rows(name).await;
            let line = |r: &Row| r.values.iter().map(|v| v.to_cell()).collect::<Vec<_>>().join("|");
            rows.iter().map(line).collect::<Vec<_>>().join("\n")
        }
    }

    impl Drop for Db {
        fn drop(&mut self) {
            self.s = None;
            for _ in 0..50 {
                if std::fs::remove_file(&self.file).is_ok() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }

    /// Changes the first row's last column and the second's, deletes the
    /// third, adds one.
    async fn edit_all(db: &Db, name: &str, new: NewRow) {
        let q = db.table(name).await;
        let t = &q.table;
        let rows = db.rows(name).await;
        let last = t.columns.iter().rposition(|c| !c.generated).unwrap();
        let mut e = Edits::default();
        let key = |i: usize| RowKey::of(t, &rows[i]).unwrap();
        e.set(key(0), &rows[0], last, Value::text("changed"));
        e.set(key(1), &rows[1], last, Value::Null);
        e.set_deleted(key(2), &rows[2], true);
        e.new_rows.push(new);
        db.s().apply(e.statements(DbKind::Sqlite, t)).await.unwrap();
    }

    #[tokio::test]
    async fn edits_with_every_kind_of_key() {
        let db = Db::new(
            "keys",
            "CREATE TABLE plain (id INTEGER PRIMARY KEY, v TEXT);
             INSERT INTO plain VALUES (1, 'a'), (2, NULL), (9223372036854775807, x'00ff');
             CREATE TABLE pair (a TEXT NOT NULL, b INT NOT NULL, v, PRIMARY KEY (b, a)) WITHOUT ROWID;
             INSERT INTO pair VALUES ('x', 1, 1.5), ('X', 1, 'b'), ('x', 2, 'c');
             CREATE TABLE none (\"my \"\"col]\", v);
             INSERT INTO none VALUES (1, 1), (1, 1), (1, 1);
             CREATE TABLE loose (k TEXT PRIMARY KEY, v);
             INSERT INTO loose VALUES (NULL, 1), (NULL, 1), (NULL, 1);
             CREATE TABLE \"my \"\"table\" (rowid TEXT, n INT, twice AS (n * 2) STORED);
             INSERT INTO \"my \"\"table\" (rowid, n) VALUES ('a', 1), ('b', 2), ('c', 3);",
        )
        .await;
        let identity = async |n: &str| db.table(n).await.table.identity.clone();
        assert_eq!(identity("plain").await, Identity::Key(vec![0]));
        assert_eq!(identity("pair").await, Identity::Key(vec![1, 0]));
        assert_eq!(identity("none").await, Identity::RowId("rowid".into()));
        assert_eq!(identity("loose").await, Identity::RowId("rowid".into()));
        assert_eq!(identity("my \"table").await, Identity::RowId("_rowid_".into()));

        edit_all(&db, "plain", NewRow::from([(1, Value::text("new"))])).await;
        // The largest row number was deleted, so the new row follows the rest.
        assert_eq!(db.text("plain").await, "1|changed\n2|NULL\n3|new");
        edit_all(&db, "pair", NewRow::from([(0, Value::text("n")), (1, Value::Int(3))])).await;
        // Ordered by the key (b, a): X before x.
        assert_eq!(db.text("pair").await, "X|1|changed\nx|1|NULL\nn|3|NULL");
        edit_all(&db, "none", NewRow::new()).await;
        assert_eq!(db.text("none").await, "1|changed\n1|NULL\nNULL|NULL");
        edit_all(&db, "loose", NewRow::from([(0, Value::text("k"))])).await;
        assert_eq!(db.text("loose").await, "NULL|changed\nNULL|NULL\nk|NULL");
        edit_all(&db, "my \"table", NewRow::from([(1, Value::Int(9))])).await;
        assert_eq!(db.text("my \"table").await, "a|changed|0\nb|NULL|NULL\nNULL|9|18");
    }

    #[tokio::test]
    async fn conflicts_change_nothing() {
        let db = Db::new(
            "conflict",
            "CREATE TABLE t (id INTEGER PRIMARY KEY, a TEXT COLLATE NOCASE, b INT NOT NULL);
             INSERT INTO t VALUES (1, 'x', 1), (2, 'y', 2);",
        )
        .await;
        let q = db.table("t").await;
        let rows = db.rows("t").await;
        let mut e = Edits::default();
        e.set(RowKey::of(&q.table, &rows[0]).unwrap(), &rows[0], 2, Value::Int(5));
        e.set(RowKey::of(&q.table, &rows[1]).unwrap(), &rows[1], 1, Value::text("mine"));
        // Someone else changes only the case.
        db.exec("UPDATE t SET a = 'Y' WHERE id = 2").await;
        let err = db.s().apply(e.statements(DbKind::Sqlite, &q.table)).await.unwrap_err();
        assert!(err.conflict);
        assert_eq!(err.origin, Some(Origin::Row(RowKey::of(&q.table, &rows[1]).unwrap())));
        assert_eq!(db.text("t").await, "1|x|1\n2|Y|2", "rolled back");

        let mut e = Edits::default();
        e.new_rows.push(NewRow::from([(0, Value::Int(7)), (2, Value::Int(1))]));
        e.new_rows.push(NewRow::from([(1, Value::text("no b"))]));
        let err = db.s().apply(e.statements(DbKind::Sqlite, &q.table)).await.unwrap_err();
        assert_eq!((err.origin, err.conflict), (Some(Origin::New(1)), false));
        assert!(err.message.contains("NOT NULL"), "{}", err.message);
        assert_eq!(db.rows("t").await.len(), 2);
    }

    #[tokio::test]
    async fn long_values() {
        let db = Db::new(
            "long",
            "CREATE TABLE t (id INTEGER PRIMARY KEY, a TEXT, b BLOB);
             INSERT INTO t VALUES (1, replace(hex(zeroblob(50000)), '0', 'ä'), zeroblob(70000));",
        )
        .await;
        let q = db.table("t").await;
        let row = db.rows("t").await.remove(0);
        assert!(matches!(row.values[1], Value::Big { text: true, len: 200_000, .. }));
        assert!(matches!(row.values[2], Value::Big { text: false, len: 70_000, .. }));
        let whole = db.s().cell(&q.table, &row, 1).await.unwrap().unwrap();
        assert_eq!(whole.to_text().chars().count(), 100_000);
        // Replacing and deleting them works although only the start is known.
        let mut e = Edits::default();
        e.set(RowKey::of(&q.table, &row).unwrap(), &row, 1, Value::text("short"));
        db.s().apply(e.statements(DbKind::Sqlite, &q.table)).await.unwrap();
        let row = db.rows("t").await.remove(0);
        let mut e = Edits::default();
        e.set_deleted(RowKey::of(&q.table, &row).unwrap(), &row, true);
        db.s().apply(e.statements(DbKind::Sqlite, &q.table)).await.unwrap();
        assert_eq!(db.s().cell(&q.table, &row, 1).await.unwrap(), None);
    }

    #[tokio::test]
    async fn filters_and_sorting() {
        let db = Db::new(
            "filter",
            "CREATE TABLE t (id INTEGER PRIMARY KEY, a TEXT, n INT);
             INSERT INTO t VALUES (1, '100%', 3), (2, '1000', 2), (3, NULL, 1), (4, 'b', 2);",
        )
        .await;
        let q = db.table("t").await;
        let ids = async |filters: Vec<(usize, Filter)>, sort| {
            let q = TableQuery { table: q.table.clone(), filters, sort };
            let rows = db.s().page(&q, 0, 100).await.unwrap();
            assert_eq!(db.s().count(&q).await.unwrap() as usize, rows.len());
            rows.iter().map(|r| r.values[0].to_text().into_owned()).collect::<String>()
        };
        assert_eq!(ids(vec![(1, Filter::Contains("0%".into()))], None).await, "1");
        assert_eq!(ids(vec![(1, Filter::Null)], None).await, "3");
        assert_eq!(ids(vec![(2, Filter::Compare(">=", Value::Int(2))), (1, Filter::NotNull)], None).await, "124");
        assert_eq!(ids(vec![], Some((2, true))).await, "1243");
        let page = db.s().page(&q, 3, 2).await.unwrap();
        assert_eq!(page.len(), 1);
    }

    #[tokio::test]
    async fn scripts() {
        let db = Db::new("script", "CREATE TABLE t (id INTEGER PRIMARY KEY, a)").await;
        let run = async |sql: &str| db.s().run(sql.into(), 3).await.unwrap();
        let r =
            run("INSERT INTO t (a) VALUES (1), (2); SELECT a AS x, 'ü' FROM t; UPDATE t SET a = 1; SELEC; SELECT 1")
                .await;
        assert_eq!(r.outcomes.len(), 4);
        assert_eq!(r.outcomes[0].affected, Some(2));
        assert_eq!(r.outcomes[1].columns, vec!["x", "'ü'"]);
        assert_eq!((r.outcomes[1].rows.len(), r.outcomes[1].reads_only, r.outcomes[1].affected), (2, true, None));
        assert_eq!(r.outcomes[3].error.as_ref().unwrap().offset, Some(r.outcomes[3].range.start));
        let r = run("WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM c) SELECT n FROM c").await;
        assert_eq!((r.outcomes[0].rows.len(), r.outcomes[0].truncated), (3, true));
        assert!(run("BEGIN; DELETE FROM t").await.in_transaction);
        assert!(!run("ROLLBACK").await.in_transaction);
        assert_eq!(db.rows("t").await.len(), 2);
        // Empty text and empty BLOB are not NULL when written back.
        let q = db.table("t").await;
        let mut e = Edits::default();
        e.new_rows.push(NewRow::from([(1, Value::Blob(vec![]))]));
        e.new_rows.push(NewRow::from([(1, Value::text(""))]));
        db.s().apply(e.statements(DbKind::Sqlite, &q.table)).await.unwrap();
        let r = run("SELECT group_concat(typeof(a)) FROM t WHERE id > 2").await;
        assert_eq!(r.outcomes[0].rows[0][0], Value::text("blob,text"));
        assert!(run("SELECT ?1").await.outcomes[0].error.is_some());
    }

    #[tokio::test]
    async fn cancelling() {
        let db = Db::new("cancel", "").await;
        let endless =
            "SELECT count(*) FROM (WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM c) SELECT n FROM c)";
        let stop = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            db.s().cancel();
        };
        let (r, ()) = tokio::join!(db.s().run(format!("{endless}; SELECT 1"), 10), stop);
        let r = r.unwrap();
        assert_eq!(r.outcomes.len(), 1);
        assert!(r.outcomes[0].error.as_ref().unwrap().cancelled);
        db.exec("SELECT 1").await;
    }

    #[tokio::test]
    async fn structure() {
        let db = Db::new(
            "structure",
            "CREATE TABLE p (id INTEGER PRIMARY KEY, code TEXT UNIQUE);
             CREATE TABLE c (id INTEGER PRIMARY KEY, p INT REFERENCES p (id) ON DELETE CASCADE);
             CREATE INDEX c_p ON c (p);
             CREATE VIEW v AS SELECT * FROM c;
             CREATE TRIGGER g AFTER INSERT ON c BEGIN SELECT 1; END;
             INSERT INTO p VALUES (1, 'a'); INSERT INTO c VALUES (1, 1);",
        )
        .await;
        let names: Vec<String> =
            db.s().objects().await.unwrap().into_iter().map(|o| format!("{} {}", o.kind.word(), o.name)).collect();
        assert_eq!(names, vec!["table c", "index c_p", "trigger g", "table p", "view v"]);
        let c = db.table("c").await.table;
        assert_eq!((c.indexes[0].name.as_str(), c.indexes[0].automatic), ("c_p", false));
        assert_eq!((c.foreign_keys[0].table.as_str(), c.foreign_keys[0].on_delete.as_str()), ("p", "CASCADE"));
        assert_eq!(c.triggers.len(), 1);
        assert!(db.table("p").await.table.indexes[0].automatic);
        assert!(db.table("v").await.table.editable().is_err());
        assert_eq!(db.s().referenced_by("P").await.unwrap(), vec!["c"]);

        // A view keeps its triggers, and one that does not work is not saved.
        db.exec("CREATE TRIGGER vt INSTEAD OF DELETE ON v BEGIN SELECT 1; END").await;
        let v = db.table("v").await.table;
        let new = |sql: &str| dbm_core::replace::replace(DbKind::Sqlite, &v, None, sql).unwrap();
        db.s().change_structure(new("CREATE VIEW v AS SELECT id FROM c")).await.unwrap();
        let now = db.table("v").await.table;
        assert_eq!((now.columns.len(), &now.triggers), (1, &v.triggers));
        assert!(db.s().change_structure(new("CREATE VIEW v AS SELECT nothing FROM c")).await.is_err());
        assert_eq!(db.table("v").await.table, now);

        // All or nothing, and dropping a table leaves other tables' rows alone.
        assert!(db.s().change_structure(vec!["DROP TABLE p".into(), "nonsense".into()]).await.is_err());
        assert_eq!(db.rows("p").await.len(), 1);
        db.s().change_structure(vec!["DROP TABLE p".into()]).await.unwrap();
        assert_eq!(db.rows("c").await.len(), 1);
        assert!(db.s().table("p").await.is_err());
        let keys = db.s().run("PRAGMA foreign_keys".into(), 1).await.unwrap();
        assert_eq!(keys.outcomes[0].rows[0][0], Value::Int(1), "on again");
    }

    #[tokio::test]
    async fn opening() {
        let db = Db::new("open", "CREATE TABLE t (a); INSERT INTO t VALUES (1)").await;
        let c = |path: PathBuf, read_only| dbm_core::Connection { path, read_only, ..Default::default() };
        let missing = std::env::temp_dir().join("dbm-missing.db");
        assert!(SqliteSession::open(&c(missing.clone(), false), false).await.is_err());
        assert!(!missing.exists(), "never created silently");
        assert!(SqliteSession::open(&c(db.file.clone(), false), true).await.is_err(), "never replaced");
        let text = std::env::temp_dir().join(format!("dbm-text-{}.db", std::process::id()));
        std::fs::write(&text, "this is certainly not a database file, just text".repeat(50)).unwrap();
        let e = SqliteSession::open(&c(text.clone(), false), false).await.err().unwrap();
        assert!(e.message.contains("not a SQLite database"), "{e}");
        std::fs::remove_file(text).unwrap();
        let ro = SqliteSession::open(&c(db.file.clone(), true), false).await.unwrap();
        assert!(ro.capabilities().read_only);
        let r = ro.run("DELETE FROM t".into(), 1).await.unwrap();
        assert!(r.outcomes[0].error.as_ref().unwrap().message.contains("read-only"));
    }

    #[tokio::test]
    async fn exporting() {
        let db = Db::new("export", "CREATE TABLE t (a, b); INSERT INTO t VALUES (1, 'ä'), (2, zeroblob(70000))").await;
        let file = std::env::temp_dir().join(format!("dbm-export-{}.sql", std::process::id()));
        let sink = Format::Sql.sink(std::fs::File::create(&file).unwrap(), DbKind::Sqlite, "t", false);
        assert_eq!(db.s().export(db.table("t").await.rows(DbKind::Sqlite), sink).await.unwrap(), 2);
        let sql = std::fs::read_to_string(&file).unwrap();
        std::fs::remove_file(file).unwrap();
        // The file read back gives the same rows.
        let copy = Db::new("export2", "CREATE TABLE t (a, b)").await;
        copy.exec(&sql).await;
        assert_eq!(copy.text("t").await, db.text("t").await);
        assert_eq!(copy.text("t").await, "1|ä\n2|BLOB · 68.4 KB");
    }
}
