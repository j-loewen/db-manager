//! MySQL and MariaDB, over their own protocol.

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
use dbm_core::sql::token::{Token, tokenize};
use dbm_core::value::BIG;
use dbm_core::{Connection, DbKind, Value};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Mutex as AsyncMutex;
use tokio::time::Instant;
use wire::{Client, Part, Want};

const KIND: DbKind = DbKind::MySql;
/// After so long without use it is checked whether the server is still there.
const IDLE: Duration = Duration::from_secs(30);

pub struct MySqlSession {
    connection: Connection,
    /// The database in use, which USE changes.
    database: Mutex<String>,
    /// None after the connection broke; the next use opens it again.
    client: AsyncMutex<Option<Client>>,
    /// Stops what runs now.
    stop: Mutex<Arc<Stop>>,
}

fn cancelled() -> DbError {
    DbError { message: "Cancelled.".into(), cancelled: true, ..Default::default() }
}

impl MySqlSession {
    pub async fn open(connection: &Connection) -> Result<Self> {
        let client = Client::open(connection).await?;
        Ok(MySqlSession {
            connection: connection.clone(),
            database: Mutex::new(connection.database.clone()),
            client: AsyncMutex::new(Some(client)),
            stop: Mutex::default(),
        })
    }

    fn database(&self) -> String {
        self.database.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Runs `work` alone on the connection.
    async fn call<R>(&self, work: impl AsyncFnOnce(&mut Client) -> Result<R>) -> Result<R> {
        let mut guard = self.client.lock().await;
        let stop = Arc::<Stop>::default();
        *self.stop.lock().unwrap_or_else(|e| e.into_inner()) = stop.clone();
        // Taken out, so that a call that is given up closes it.
        let mut client = match guard.take() {
            Some(mut c) => {
                let open = c.in_transaction;
                if c.used.elapsed() > IDLE && !c.alive().await {
                    // Going on without the transaction would do half of it.
                    if open {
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
            let connection = Connection { database: self.database(), ..self.connection.clone() };
            client = Some(tokio::select! {
                c = Client::open(&connection) => c?,
                () = stop.wait() => return Err(cancelled()),
            });
        }
        let mut client = client.expect("opened above");
        client.stop = stop;
        let result = work(&mut client).await;
        client.settle().await;
        if !client.dead {
            client.used = Instant::now();
            *guard = Some(client);
        }
        result
    }

    fn check_writable(&self) -> Result<()> {
        if self.connection.read_only { Err(DbError::new("The connection is read-only.")) } else { Ok(()) }
    }
}

/// Ends a transaction that is not to be kept, whatever stopped it. Says so
/// when a part of it stays.
async fn rollback(c: &mut Client) -> &'static str {
    c.settle().await;
    c.stop = Arc::default();
    if c.dead {
        return "";
    }
    match c.batch("ROLLBACK").await {
        Ok(r) if r.warnings > 0 => {
            "\nThis table's engine has no transactions, so the changes before this one were kept. Refresh to see them."
        }
        Ok(_) => "",
        Err(_) => {
            // The server takes everything back when it is closed.
            c.dead = true;
            ""
        }
    }
}

fn first_word(sql: &str) -> String {
    tokenize(sql, KIND).iter().find(|t| Token::is_code(t)).map(|t| t.text(sql).to_uppercase()).unwrap_or_default()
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
    let verb = first_word(sql);
    let only_reads = !may_write(sql, KIND);
    // With no rows at all, one is still asked for to know if there are more.
    let want = Want { rows: limit.max(1), whole: false, only_reads };
    let mut results: Vec<Outcome> = Vec::new();
    let result = c
        .execute(sql, &[], want, &mut |p| {
            match (p, results.last_mut()) {
                (Part::Columns(columns), _) => {
                    results.push(Outcome { columns, reads_only: only_reads, ..Default::default() });
                }
                (Part::Row(r), Some(o)) => o.rows.push(r),
                (Part::End(more), Some(o)) => o.truncated = more,
                _ => {}
            }
            Ok(())
        })
        .await;
    let elapsed = start.elapsed();
    let mut error = None;
    match result {
        // SLEEP() that is stopped just returns.
        Ok(_) if c.stop.is_set() && only_reads => error = Some(cancelled()),
        Ok(reply) => {
            if reply.warnings > 0 && verb != "SHOW" {
                let rows = c.read("SHOW WARNINGS", &[]).await.unwrap_or_default();
                let line = |r: &Vec<Value>| r.iter().map(Value::to_text).collect::<Vec<_>>().join(" ");
                let notes: Vec<String> = rows.iter().map(line).collect();
                if !notes.is_empty() {
                    out.push(Outcome {
                        range: range.clone(),
                        note: Some(notes.join("\n")),
                        elapsed,
                        ..Default::default()
                    });
                }
            }
            if results.is_empty() {
                let counts =
                    reply.affected > 0 || matches!(&*verb, "INSERT" | "UPDATE" | "DELETE" | "REPLACE" | "LOAD");
                results.push(Outcome { affected: counts.then_some(reply.affected), ..Default::default() });
            }
        }
        Err(mut e) => {
            e.offset = e.offset.map(|at| range.start + at.min(sql.len()));
            error = Some(e);
            // What was read before stays.
            results.retain(|o| !o.rows.is_empty());
        }
    }
    let done = error.is_none();
    out.extend(results.into_iter().map(|o| Outcome { range: range.clone(), elapsed, ..o }));
    if error.is_some() {
        out.push(Outcome { error, range, elapsed, ..Default::default() });
    }
    done
}

#[async_trait]
impl Session for MySqlSession {
    fn kind(&self) -> DbKind {
        KIND
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities { read_only: self.connection.read_only, needs_semicolons: true, schemas: false }
    }

    async fn databases(&self) -> Result<Vec<DatabaseInfo>> {
        let rows = self.call(async |c| c.read("SHOW DATABASES", &[]).await).await?;
        let own = ["information_schema", "mysql", "performance_schema", "sys"];
        let mut all: Vec<DatabaseInfo> = rows
            .iter()
            .map(|r| describe::s(&r[0]))
            .map(|name| DatabaseInfo { system: own.iter().any(|o| o.eq_ignore_ascii_case(&name)), name })
            .collect();
        all.sort_by_key(|d| (d.system, d.name.to_lowercase()));
        Ok(all)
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
        let columns = query.table.columns.len();
        let long = long_columns(KIND, &query.table);
        let rows = self.call(async |c| c.read_some(&q.sql, &q.params, false).await).await?;
        Ok(rows
            .into_iter()
            .map(|mut values| {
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
                Row { row_id: None, values }
            })
            .collect())
    }

    async fn count(&self, query: &TableQuery) -> Result<u64> {
        let q = query.count(KIND);
        let rows = self.call(async |c| c.read(&q.sql, &q.params).await).await?;
        Ok(rows.first().map_or(0, |r| if let Value::Int(n) = r[0] { n.max(0) as u64 } else { 0 }))
    }

    async fn cell(&self, table: &TableInfo, row: &Row, col: usize) -> Result<Option<Value>> {
        let q = dbm_core::edits::cell(KIND, table, row, col);
        let rows = self.call(async |c| c.read(&q.sql, &q.params).await).await;
        Ok(rows?.pop().and_then(|mut r| r.pop()))
    }

    async fn apply(&self, changes: Vec<(Origin, Statement)>) -> std::result::Result<(), ApplyError> {
        let fail = |origin: Option<Origin>, conflict, message| ApplyError { origin, conflict, message };
        self.check_writable().map_err(|e| fail(None, false, e.message))?;
        let work = async |c: &mut Client| {
            let mode = c.mode.clone();
            let set = |mode: &str| format!("SET SESSION sql_mode = {}", wire::text(mode));
            let mut result = async {
                let start = |e: DbError| fail(None, false, e.message);
                // Else a value that does not fit would be cut to one that does.
                c.batch(&set(&format!("{mode},STRICT_ALL_TABLES"))).await.map_err(start)?;
                c.batch("START TRANSACTION").await.map_err(start)?;
                for (origin, s) in changes {
                    let reply = c
                        .execute(&s.sql, &s.params, Want::ALL, &mut |_| Ok(()))
                        .await
                        .map_err(|e| fail(Some(origin.clone()), false, e.message))?;
                    let why = match reply.affected {
                        1 => continue,
                        0 => "This row was changed or deleted by someone else since it was read.",
                        _ => "This change would have hit more than one row.",
                    };
                    return Err(fail(Some(origin), true, why.into()));
                }
                c.batch("COMMIT").await.map_err(start)
            }
            .await;
            if let Err(e) = &mut result {
                e.message.push_str(rollback(c).await);
            }
            if !c.dead && c.batch(&set(&mode)).await.is_err() {
                c.dead = true;
            }
            Ok(result.map(|_| ()))
        };
        self.call(work).await.unwrap_or_else(|e| Err(fail(None, false, e.message)))
    }

    async fn insert(&self, mut rows: NewRows) -> InsertResult {
        self.check_writable()?;
        let head = insert_into(KIND, &rows.table, &rows.columns);
        // Where a failed statement leaves nothing behind, many rows go into
        // one; if it fails, they go one by one to find the row.
        let together = rows.table.sql.contains("ENGINE=InnoDB");
        let work = async |c: &mut Client| {
            let mode = c.mode.clone();
            let set = |mode: &str| format!("SET SESSION sql_mode = {}", wire::text(mode));
            let bytes = crate::BATCH.min(c.max_packet / 4);
            let mut result: InsertResult = async {
                let mut done = 0;
                // Else a value that does not fit would be cut to one that does;
                // and the number 0 would become the next free one.
                c.batch(&set(&format!("{mode},STRICT_ALL_TABLES,NO_AUTO_VALUE_ON_ZERO"))).await?;
                c.batch("START TRANSACTION").await?;
                loop {
                    let batch = rows.batch(1000, bytes).map_err(|e| InsertError::reading(&rows, e))?;
                    if batch.is_empty() {
                        break;
                    }
                    let one = |row: &Vec<Value>| {
                        format!("({})", row.iter().map(|v| KIND.literal(v)).collect::<Vec<_>>().join(", "))
                    };
                    let mut single = !together;
                    if together {
                        let sql = format!("{head} {}", batch.iter().map(one).collect::<Vec<_>>().join(", "));
                        if let Err(e) = c.execute(&sql, &[], Want::ALL, &mut |_| Ok(())).await {
                            let all = |e| InsertError::at(done, batch.len(), e);
                            if e.cancelled || c.dead || c.stop.is_set() {
                                return Err(e.into());
                            }
                            // After a deadlock the server has ended it.
                            if !c.alive().await || !c.in_transaction {
                                return Err(all(e));
                            }
                            single = true;
                        }
                    }
                    if single {
                        for (n, row) in batch.iter().enumerate() {
                            c.execute(&format!("{head} {}", one(row)), &[], Want::ALL, &mut |_| Ok(()))
                                .await
                                .map_err(|e| InsertError::at(done + n as u64, 1, e))?;
                        }
                    }
                    done += batch.len() as u64;
                    rows.wrote(batch.len());
                }
                c.batch("COMMIT").await?;
                Ok(done)
            }
            .await;
            if let Err(e) = &mut result {
                let kept = rollback(c).await;
                e.kept = !kept.is_empty();
                e.fatal |= c.dead;
                // Else the rows before were meant to stay.
                if !rows.more {
                    e.message.push_str(kept);
                }
            }
            if !c.dead && c.batch(&set(&mode)).await.is_err() {
                c.dead = true;
            }
            Ok(result)
        };
        self.call(work).await?
    }

    async fn insert_each(&self, mut rows: NewRows) -> EachResult {
        self.check_writable()?;
        let head = insert_into(KIND, &rows.table, &rows.columns);
        let batch = rows.batch(usize::MAX, usize::MAX).map_err(|e| InsertError::reading(&rows, e))?;
        let work = async |c: &mut Client| {
            let mode = c.mode.clone();
            let set = |mode: &str| format!("SET SESSION sql_mode = {}", wire::text(mode));
            c.batch(&set(&format!("{mode},STRICT_ALL_TABLES,NO_AUTO_VALUE_ON_ZERO"))).await?;
            let mut results = Vec::new();
            for row in &batch {
                let values: Vec<String> = row.iter().map(|v| KIND.literal(v)).collect();
                let sql = format!("{head} ({})", values.join(", "));
                let result = c.execute(&sql, &[], Want::ALL, &mut |_| Ok(())).await;
                if c.stop.is_set() || c.dead {
                    match result {
                        Ok(_) => results.push(None),
                        Err(e) if c.dead && results.is_empty() => return Err(e),
                        Err(_) => {}
                    }
                    break;
                }
                results.push(result.err().map(|e| e.message));
            }
            c.settle().await;
            if !c.dead && c.batch(&set(&mode)).await.is_err() {
                c.dead = true;
            }
            Ok(results)
        };
        Ok(self.call(work).await?)
    }

    /// Every such statement is permanent at once; the server knows no other
    /// way.
    async fn change_structure(&self, sql: Vec<String>) -> Result<()> {
        self.check_writable()?;
        self.call(async |c| {
            for (n, s) in sql.iter().enumerate() {
                c.execute(s, &[], Want::ALL, &mut |_| Ok(())).await.map_err(|mut e| {
                    if n > 0 {
                        e.message.push_str("\nThe statements before this one were carried out.");
                    }
                    e
                })?;
            }
            Ok(())
        })
        .await
    }

    async fn run(&self, sql: String, limit: usize) -> Result<ScriptOutcome> {
        self.call(async |c| {
            let mut out = ScriptOutcome::default();
            let mut moved = false;
            for s in script(&sql, KIND) {
                let text = &sql[s.range.clone()];
                moved |= matches!(&*first_word(text), "USE" | "DROP");
                if !run_one(c, text, limit, s.range, &mut out.outcomes).await {
                    break;
                }
            }
            c.settle().await;
            if moved && let Ok(rows) = c.read("SELECT DATABASE()", &[]).await {
                let now = rows.first().map(|r| describe::s(&r[0])).unwrap_or_default();
                *self.database.lock().unwrap_or_else(|e| e.into_inner()) = now;
            }
            out.in_transaction = !c.dead && c.in_transaction;
            out.database = Some(self.database()).filter(|d| !d.is_empty());
            Ok(out)
        })
        .await
    }

    async fn export(&self, query: Statement, mut sink: Box<dyn RowSink>) -> Result<u64> {
        let io = |e: std::io::Error| DbError::new(format!("Writing the file failed: {e}"));
        self.call(async |c| {
            let (mut n, mut results) = (0, 0);
            c.execute(&query.sql, &query.params, Want::ALL, &mut |p| match p {
                Part::Columns(names) => {
                    results += 1;
                    if results == 1 { sink.columns(&names).map_err(io) } else { Ok(()) }
                }
                // Of a CALL with several results the first one counts.
                Part::Row(r) if results == 1 => {
                    n += 1;
                    sink.row(&r).map_err(io)
                }
                _ => Ok(()),
            })
            .await?;
            if results == 0 {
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

impl Drop for MySqlSession {
    fn drop(&mut self) {
        self.cancel();
    }
}
