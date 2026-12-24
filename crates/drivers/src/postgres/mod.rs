//! PostgreSQL, over its own protocol.

mod describe;
mod wire;

use crate::stop::Stop;
use crate::{
    ApplyError, Capabilities, DatabaseInfo, DbError, EachResult, InsertError, InsertResult, Outcome, Result,
    ScriptOutcome, Session,
};
use async_trait::async_trait;
use dbm_core::edits::{Origin, Row, insert_into};
use dbm_core::export::RowSink;
use dbm_core::import::NewRows;
use dbm_core::query::{Statement, TableQuery, long_columns};
use dbm_core::schema::{ObjectInfo, TableInfo};
use dbm_core::sql::batch::may_write;
use dbm_core::sql::split::script;
use dbm_core::sql::token::{Token, TokenKind, tokenize};
use dbm_core::value::BIG;
use dbm_core::{Connection, DbKind, Value};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Mutex as AsyncMutex;
use tokio::time::Instant;
use wire::{Client, Part};

const KIND: DbKind = DbKind::Postgres;
/// After so long without use it is checked whether the server is still there.
const IDLE: Duration = Duration::from_secs(30);

pub struct PostgresSession {
    connection: Connection,
    /// None after the connection broke; the next use opens it again.
    client: AsyncMutex<Option<Client>>,
    /// Stops what runs now.
    stop: Mutex<Arc<Stop>>,
}

fn cancelled() -> DbError {
    DbError { message: "Cancelled.".into(), cancelled: true, ..Default::default() }
}

impl PostgresSession {
    pub async fn open(connection: &Connection) -> Result<Self> {
        let client = Client::open(connection).await?;
        Ok(PostgresSession {
            connection: connection.clone(),
            client: AsyncMutex::new(Some(client)),
            stop: Mutex::default(),
        })
    }

    /// Runs `work` alone on the connection.
    async fn call<R>(&self, work: impl AsyncFnOnce(&mut Client) -> Result<R>) -> Result<R> {
        let mut guard = self.client.lock().await;
        let stop = Arc::<Stop>::default();
        *self.stop.lock().unwrap_or_else(|e| e.into_inner()) = stop.clone();
        // Taken out, so that a call that is given up closes it.
        let mut client = match guard.take() {
            Some(mut c) => {
                if c.used.elapsed() > IDLE && !c.alive().await {
                    // Going on without the transaction would do half of it.
                    if c.status != b'I' {
                        return Err(DbError::new(
                            "The connection to the server was lost. The open transaction was taken back.",
                        ));
                    }
                    None
                } else {
                    Some(c)
                }
            }
            None => None,
        };
        if client.is_none() {
            client = Some(tokio::select! {
                c = Client::open(&self.connection) => c?,
                () = stop.wait() => return Err(cancelled()),
            });
        }
        let mut client = client.expect("opened above");
        client.stop = stop;
        client.take_notices();
        let result = work(&mut client).await;
        client.settle().await;
        if !client.dead {
            client.used = Instant::now();
            *guard = Some(client);
        }
        result
    }

    async fn read(&self, sql: &str, params: &[Value], whole: bool) -> Result<Vec<Vec<Value>>> {
        self.call(async |c| c.read(sql, params, whole).await).await
    }

    fn check_writable(&self) -> Result<()> {
        if self.connection.read_only { Err(DbError::new("The connection is read-only.")) } else { Ok(()) }
    }
}

/// Ends a transaction that is not to be kept, whatever stopped it.
async fn rollback(c: &mut Client) {
    c.settle().await;
    c.stop = Arc::default();
    if !c.dead && c.batch("ROLLBACK").await.is_err() {
        // The server takes everything back when it is closed.
        c.dead = true;
    }
}

/// Lets the numbers of a column go on after those that were just written;
/// the server does not do it by itself.
async fn count_on(c: &mut Client, table: &TableInfo, columns: &[usize]) -> Result<()> {
    let name = dbm_core::query::table_name(KIND, table);
    let counted = |i: &&usize| {
        let col = &table.columns[**i];
        col.auto || col.default.as_deref().is_some_and(|d| d.starts_with("nextval("))
    };
    for i in columns.iter().filter(counted) {
        let column = &table.columns[*i].name;
        let params = [Value::text(&name), Value::text(column)];
        // Only a convenience: without the right to do it, the rows still count.
        c.batch("SAVEPOINT dbm_import").await?;
        let found = c.read("SELECT pg_catalog.pg_get_serial_sequence($1, $2)", &params, true).await;
        let sequence = found.ok().and_then(|r| r.first().map(|r| describe::s(&r[0]))).filter(|s| !s.is_empty());
        let moved = match sequence {
            Some(s) => {
                let sql = format!(
                    "SELECT pg_catalog.setval({}::regclass, m) FROM (SELECT max({}) AS m FROM {name}) x, {s} s
                     WHERE m >= s.last_value AND
                        (SELECT seqincrement FROM pg_catalog.pg_sequence WHERE seqrelid = {}::regclass) > 0",
                    wire::text(&s),
                    KIND.quote(column),
                    wire::text(&s)
                );
                c.read(&sql, &[], true).await.is_ok()
            }
            None => false,
        };
        if !moved {
            c.batch("ROLLBACK TO SAVEPOINT dbm_import").await?;
        }
    }
    Ok(())
}

/// COMMIT of a transaction that failed takes it back and is no error to the
/// server.
async fn commit(c: &mut Client) -> Result<()> {
    let reply = c.execute("COMMIT", &[], 0, true, &mut |_| Ok(())).await?;
    if reply.tag == "ROLLBACK" { Err(taken_back()) } else { Ok(()) }
}

fn taken_back() -> DbError {
    DbError::new("A statement of the transaction had failed, so nothing was committed: everything was taken back.")
}

/// Runs one statement of a script; what it did is added to `out`.
async fn run_one(
    c: &mut Client,
    sql: &str,
    limit: usize,
    range: std::ops::Range<usize>,
    out: &mut Vec<Outcome>,
) -> bool {
    let start = Instant::now();
    let mut o = Outcome { range: range.clone(), ..Default::default() };
    // With no rows at all, one is still asked for to know if there are more.
    let result = c
        .execute(sql, &[], limit.max(1), false, &mut |p| {
            match p {
                Part::Columns(names) => o.columns = names,
                Part::Row(r) => o.rows.push(r),
            }
            Ok(())
        })
        .await;
    let elapsed = start.elapsed();
    let notices = c.take_notices();
    if !notices.is_empty() {
        out.push(Outcome { range: range.clone(), note: Some(notices.join("\n")), elapsed, ..Default::default() });
    }
    o.elapsed = elapsed;
    o.reads_only = !o.columns.is_empty() && !may_write(sql, KIND);
    let failed = match result {
        Ok(reply) => {
            o.truncated = reply.more;
            o.affected = reply.affected();
            let ends = |t: &Token| ["COMMIT", "END"].iter().any(|w| t.text(sql).eq_ignore_ascii_case(w));
            let first = tokenize(sql, KIND).into_iter().find(Token::is_code);
            let ends = reply.tag == "ROLLBACK" && first.is_some_and(|t| t.kind == TokenKind::Word && ends(&t));
            ends.then(taken_back)
        }
        Err(mut e) => {
            e.offset = e.offset.map(|at| range.start + at.min(sql.len()));
            Some(e)
        }
    };
    let Some(e) = failed else {
        out.push(o);
        return true;
    };
    // What was read before stays.
    if !o.rows.is_empty() {
        out.push(o);
    }
    out.push(Outcome { error: Some(e), range, elapsed, ..Default::default() });
    false
}

#[async_trait]
impl Session for PostgresSession {
    fn kind(&self) -> DbKind {
        KIND
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities { read_only: self.connection.read_only, needs_semicolons: true, schemas: true }
    }

    async fn databases(&self) -> Result<Vec<DatabaseInfo>> {
        let sql = "SELECT datname, datistemplate FROM pg_catalog.pg_database
                   WHERE datallowconn AND has_database_privilege(oid, 'CONNECT') ORDER BY 2, lower(datname::text), 1";
        let rows = self.read(sql, &[], true).await?;
        let info = |r: &Vec<Value>| DatabaseInfo { name: describe::s(&r[0]), system: describe::yes(&r[1]) };
        Ok(rows.iter().map(info).collect())
    }

    async fn objects(&self) -> Result<Vec<ObjectInfo>> {
        self.call(describe::objects).await
    }

    async fn table(&self, name: &str) -> Result<TableInfo> {
        self.call(async |c| describe::table(c, name).await).await
    }

    async fn referenced_by(&self, table: &str) -> Result<Vec<String>> {
        self.call(async |c| describe::referenced_by(c, table).await).await
    }

    async fn definition(&self, name: &str) -> Result<String> {
        self.call(async |c| describe::definition(c, name).await).await
    }

    async fn page(&self, query: &TableQuery, offset: u64, limit: u32) -> Result<Vec<Row>> {
        let q = query.page(KIND, offset, limit);
        let (row_id, columns) = (query.has_row_id(), query.table.columns.len());
        let long = long_columns(KIND, &query.table);
        let rows = self.read(&q.sql, &q.params, false).await?;
        Ok(rows
            .into_iter()
            .map(|mut values| {
                let row_id = row_id.then(|| values.remove(0));
                let lengths = values.split_off(columns);
                for (&col, len) in long.iter().zip(lengths) {
                    let Value::Int(len) = len else { continue };
                    let len = len as usize;
                    if len > BIG {
                        values[col] = match &values[col] {
                            Value::Blob(b) => Value::Big { text: false, len, head: b.clone() },
                            v => Value::Big { text: true, len, head: v.to_text().as_bytes().to_vec() },
                        };
                    }
                }
                Row { row_id, values }
            })
            .collect())
    }

    async fn count(&self, query: &TableQuery) -> Result<u64> {
        let q = query.count(KIND);
        let rows = self.read(&q.sql, &q.params, true).await?;
        Ok(rows.first().map_or(0, |r| if let Value::Int(n) = r[0] { n.max(0) as u64 } else { 0 }))
    }

    async fn cell(&self, table: &TableInfo, row: &Row, col: usize) -> Result<Option<Value>> {
        let q = dbm_core::edits::cell(KIND, table, row, col);
        Ok(self.read(&q.sql, &q.params, true).await?.pop().and_then(|mut r| r.pop()))
    }

    async fn apply(&self, changes: Vec<(Origin, Statement)>) -> std::result::Result<(), ApplyError> {
        let fail = |origin: Option<Origin>, conflict, message| ApplyError { origin, conflict, message };
        self.check_writable().map_err(|e| fail(None, false, e.message))?;
        let work = async |c: &mut Client| {
            let result = async {
                c.batch("BEGIN").await.map_err(|e| fail(None, false, e.message))?;
                for (origin, s) in changes {
                    let reply = c
                        .execute(&s.sql, &s.params, 0, true, &mut |_| Ok(()))
                        .await
                        .map_err(|e| fail(Some(origin.clone()), false, e.message))?;
                    let why = match reply.affected() {
                        Some(1) => continue,
                        Some(0) => "This row was changed or deleted by someone else since it was read.",
                        _ => "This change would have hit more than one row.",
                    };
                    return Err(fail(Some(origin), true, why.into()));
                }
                commit(c).await.map_err(|e| fail(None, false, e.message))
            }
            .await;
            if result.is_err() {
                rollback(c).await;
            }
            Ok(result)
        };
        self.call(work).await.unwrap_or_else(|e| Err(fail(None, false, e.message)))
    }

    async fn insert(&self, mut rows: NewRows) -> InsertResult {
        self.check_writable()?;
        let marks: Vec<String> = (1..=rows.columns.len()).map(|n| KIND.param(n)).collect();
        let sql = format!("{} ({})", insert_into(KIND, &rows.table, &rows.columns), marks.join(", "));
        let work = async |c: &mut Client| {
            let mut result: InsertResult = async {
                let mut done = 0;
                c.batch("BEGIN").await?;
                loop {
                    let batch = rows.batch(500, crate::BATCH).map_err(|e| InsertError::reading(&rows, e))?;
                    if batch.is_empty() {
                        break;
                    }
                    c.insert(&sql, &batch).await.map_err(|(n, e)| match n {
                        Some(n) => InsertError::at(done + n as u64, 1, e),
                        None => e.into(),
                    })?;
                    // A trigger may write one for every row.
                    c.take_notices();
                    done += batch.len() as u64;
                    rows.wrote(batch.len());
                }
                if !rows.more {
                    count_on(c, &rows.table, &rows.columns).await?;
                }
                commit(c).await.map_err(InsertError::commit)?;
                Ok(done)
            }
            .await;
            if let Err(e) = &mut result {
                rollback(c).await;
                e.fatal |= c.dead;
            }
            Ok(result)
        };
        self.call(work).await?
    }

    async fn insert_each(&self, mut rows: NewRows) -> EachResult {
        self.check_writable()?;
        let marks: Vec<String> = (1..=rows.columns.len()).map(|n| KIND.param(n)).collect();
        let sql = format!("{} ({})", insert_into(KIND, &rows.table, &rows.columns), marks.join(", "));
        let batch = rows.batch(usize::MAX, usize::MAX).map_err(|e| InsertError::reading(&rows, e))?;
        let work = async |c: &mut Client| {
            let result = c.insert_each(&sql, &batch).await;
            c.take_notices();
            c.settle().await;
            result
        };
        Ok(self.call(work).await?)
    }

    async fn change_structure(&self, sql: Vec<String>) -> Result<()> {
        self.check_writable()?;
        self.call(async |c| {
            let result = async {
                c.batch("BEGIN").await?;
                for s in &sql {
                    c.execute(s, &[], 1, true, &mut |_| Ok(())).await?;
                }
                commit(c).await
            }
            .await;
            if result.is_err() {
                rollback(c).await;
            }
            result
        })
        .await
    }

    async fn run(&self, sql: String, limit: usize) -> Result<ScriptOutcome> {
        self.call(async |c| {
            let mut out = ScriptOutcome::default();
            for s in script(&sql, KIND) {
                if !run_one(c, &sql[s.range.clone()], limit, s.range, &mut out.outcomes).await {
                    break;
                }
            }
            out.in_transaction = !c.dead && c.status != b'I';
            out.database = Some(c.database.clone());
            Ok(out)
        })
        .await
    }

    async fn export(&self, query: Statement, mut sink: Box<dyn RowSink>) -> Result<u64> {
        let io = |e: std::io::Error| DbError::new(format!("Writing the file failed: {e}"));
        self.call(async |c| {
            let (mut n, mut columns) = (0, false);
            c.execute(&query.sql, &query.params, 0, true, &mut |p| match p {
                Part::Columns(names) => {
                    columns = true;
                    sink.columns(&names).map_err(io)
                }
                Part::Row(r) => {
                    n += 1;
                    sink.row(&r).map_err(io)
                }
            })
            .await?;
            if !columns {
                return Err(DbError::new("The query returns no rows."));
            }
            sink.finish().map_err(io)?;
            Ok(n)
        })
        .await
    }

    fn cancel(&self) {
        self.stop.lock().unwrap_or_else(|e| e.into_inner()).set();
    }
}

impl Drop for PostgresSession {
    fn drop(&mut self) {
        self.cancel();
    }
}
