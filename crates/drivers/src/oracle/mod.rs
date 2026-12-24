//! Oracle, with Oracle's own driver, which needs no client on the computer.
//! It blocks, so each session has a thread of its own.

mod describe;
mod relay;
mod values;

use crate::{
    ApplyError, Capabilities, DbError, EachResult, InsertError, InsertResult, Outcome, Result, ScriptOutcome, Session,
    address,
};
use async_trait::async_trait;
use dbm_core::edits::{Origin, Row, insert, insert_into};
use dbm_core::export::{ORACLE_FORMATS, RowSink};
use dbm_core::import::NewRows;
use dbm_core::query::{Statement, TableQuery, long_columns};
use dbm_core::schema::{ObjectInfo, TableInfo};
use dbm_core::sql::batch::may_write;
use dbm_core::sql::split::{Verb, is_unit, script, statements};
use dbm_core::sql::token::{Token, TokenKind, tokenize, unquote};
use dbm_core::value::{Affinity, BIG};
use dbm_core::{Connection, DbKind, Value};
use oracledb::{Config, ErrorKind};
use relay::Relay;
use std::io::Read;
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use values::{columns, parameter, value};

const KIND: DbKind = DbKind::Oracle;
const CONNECT: Duration = Duration::from_secs(10);
/// How long the server may take to stop before the connection is given up.
const STOP: Duration = Duration::from_secs(3);
/// After so long without use it is checked whether the server is still there.
const IDLE: Duration = Duration::from_secs(30);

type Job = Box<dyn FnOnce(&mut Db) + Send>;

/// What the thread and the one who stops it share.
#[derive(Default)]
struct Control {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    relay: Option<Relay>,
    running: bool,
    cancelled: bool,
    /// Tells who waits for the running job that it was cancelled.
    stop: Arc<Notify>,
}

impl Control {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn cancelled(&self) -> bool {
        self.lock().cancelled
    }
}

/// The connection, on its thread.
struct Db {
    info: Connection,
    /// None after the connection broke; the next use opens it again.
    conn: Option<oracledb::Connection>,
    control: Arc<Control>,
    used: Instant,
    /// What PL/SQL prints is kept by the server, to be read.
    prints: bool,
    in_transaction: bool,
}

pub struct OracleSession {
    connection: Connection,
    worker: Mutex<(Sender<Job>, Arc<Control>)>,
}

/// Opens a connection to the service, or to the SID of this name.
fn open(c: &Connection) -> Result<(oracledb::Connection, Relay)> {
    if c.needs_password() {
        return Err(DbError { message: "The password is missing.".into(), login: true, ..Default::default() });
    }
    let service = c.database.trim();
    if service.is_empty() {
        return Err(DbError::new("The service name is missing."));
    }
    if service.contains(['(', ')', '=', '"']) {
        return Err(DbError::new(format!("{service} is not a service name.")));
    }
    let (host, port) = address(&c.server, 1521);
    let unknown = |e: std::io::Error| DbError::new(format!("The server {host} was not found: {e}"));
    let all: Vec<_> = (host.as_str(), port).to_socket_addrs().map_err(unknown)?.collect();
    let connect = |by: &str| -> Result<std::result::Result<(oracledb::Connection, Relay), oracledb::Error>> {
        let mut last = None;
        let mut socket = None;
        for a in &all {
            match TcpStream::connect_timeout(a, CONNECT) {
                Ok(s) => {
                    socket = Some(s);
                    break;
                }
                Err(e) => last = Some(e),
            }
        }
        let Some(socket) = socket else {
            let why = last.map(|e| format!(": {e}")).unwrap_or_default();
            return Err(DbError::new(format!("The server {host} does not answer on port {port}{why}")));
        };
        let relay = Relay::start(socket).map_err(|e| DbError::new(e.to_string()))?;
        let target = format!(
            "(DESCRIPTION=(ADDRESS=(PROTOCOL=TCP)(HOST=127.0.0.1)(PORT={}))(CONNECT_DATA=({by}={service})))",
            relay.port
        );
        let user = c.user.trim();
        let (user, admin) = match user.to_lowercase().strip_suffix(" as sysdba") {
            Some(name) => (user[..name.len()].trim(), true),
            // SYS cannot sign in any other way.
            None => (user, user.eq_ignore_ascii_case("sys")),
        };
        let config = Config::default().set_credentials(user, &c.password).set_transport_connect_timeout(Some(CONNECT));
        let config = if admin { config.set_auth_mode(oracledb::AUTH_MODE_SYSDBA) } else { config };
        let config = config.set_connect_string(&target).map_err(error)?;
        Ok(match oracledb::connect(config) {
            Ok(conn) => Ok((conn, relay)),
            Err(e) => {
                relay.close();
                Err(e)
            }
        })
    };
    match connect("SERVICE_NAME")? {
        Ok(done) => Ok(done),
        Err(e) if matches!(e.kind(), ErrorKind::InvalidServiceName(..)) => match connect("SID")? {
            Ok(done) => Ok(done),
            Err(_) => Err(DbError::new(format!("The server {host} has no service or SID named {service}."))),
        },
        Err(e) => Err(error(e)),
    }
}

/// Errors after which the connection is of no use.
fn is_dead(e: &oracledb::Error) -> bool {
    use ErrorKind::*;
    match e.kind() {
        DbError(_) => matches!(e.db_error_code(), Some(28 | 1012 | 1089 | 1092 | 3113 | 3114 | 3135 | 12537 | 12570)),
        DeadConnection
        | NotConnected
        | StreamOperation
        | UnableToRecover
        | CallTimeoutExceeded
        | OutOfData
        | UnexpectedError
        | LockPoisoned
        | InternalError(_)
        | UnknownPacketType(_)
        | UnknownTtcMessageType(..) => true,
        _ => false,
    }
}

fn error(e: oracledb::Error) -> DbError {
    match e.kind() {
        ErrorKind::DbError(d) => match d.code() {
            1013 => cancelled(),
            code => DbError {
                message: d.message().trim().to_string(),
                offset: Some(d.offset()).filter(|o| *o > 0),
                login: matches!(code, 1005 | 1017),
                ..Default::default()
            },
        },
        ErrorKind::UnsupportedDbType(t) => {
            let name = t.name().trim_start_matches("DB_TYPE_").replace('_', " ");
            let hint = match name.as_str() {
                "XMLTYPE" => "\nWrite XMLSERIALIZE(CONTENT column AS CLOB) in the query instead of the column.",
                _ => "\nLeave this column out of the query, or turn it into text there.",
            };
            DbError::new(format!("The query returns a column of the type {name}, which cannot be read here.{hint}"))
        }
        _ if is_dead(&e) => DbError::new(format!("The connection to the server was lost: {e}")),
        _ => DbError::new(e.to_string()),
    }
}

fn cancelled() -> DbError {
    DbError { message: "Cancelled.".into(), cancelled: true, ..Default::default() }
}

fn closed() -> DbError {
    DbError::new("The connection is closed.")
}

impl Db {
    fn new(info: Connection, control: Arc<Control>) -> Self {
        Db { info, conn: None, control, used: Instant::now(), prints: false, in_transaction: false }
    }

    /// Opens the connection, if there is none that works.
    fn ready(&mut self) -> Result<()> {
        if self.used.elapsed() > IDLE
            && let Some(c) = &self.conn
            && c.ping().is_err()
        {
            self.lost();
        }
        if self.conn.is_none() {
            let (conn, relay) = open(&self.info)?;
            self.control.lock().relay = Some(relay);
            self.conn = Some(conn);
            self.execute(&format!("ALTER SESSION SET {ORACLE_FORMATS}"), &[])?;
        }
        Ok(())
    }

    /// The server takes back what was not committed.
    fn lost(&mut self) {
        if let Some(r) = self.control.lock().relay.take() {
            r.close();
        }
        self.conn = None;
        (self.prints, self.in_transaction) = (false, false);
    }

    /// A signal to stop that came too late would hit the next statement.
    fn settle(&mut self) {
        for _ in 0..3 {
            let Some(c) = &self.conn else { return };
            match c.query_row("SELECT 1 FROM dual", &[]) {
                Ok(_) => return,
                Err(e) if e.db_error_code() == Some(1013) => {}
                Err(_) => break,
            }
        }
        self.lost();
    }

    /// Runs `f` with the statement and its parameters.
    fn with<R>(
        &mut self,
        sql: &str,
        params: &[Value],
        fetch: u32,
        f: impl FnOnce(oracledb::Statement, &[&dyn oracledb::ToDbValue]) -> std::result::Result<R, oracledb::Error>,
    ) -> Result<R> {
        let conn = self.conn.as_ref().ok_or_else(closed)?;
        let result = conn
            .statement(sql)
            // A table may have changed since the statement ran last.
            .and_then(|s| s.exclude_from_cache().fetch_array_size(fetch).prefetch_rows(fetch).build())
            .and_then(|s| {
                // They count in the order they stand in the text.
                let at = |n: &String| n.parse::<usize>().ok().and_then(|n| params.get(n.checked_sub(1)?));
                let values: Vec<_> = match params {
                    [] => Vec::new(),
                    _ => s.bind_names().iter().map(|n| parameter(at(n).unwrap_or(&Value::Null))).collect(),
                };
                f(s, &values.iter().map(|v| &**v).collect::<Vec<_>>())
            });
        result.map_err(|e| {
            if is_dead(&e) {
                self.lost();
            }
            error(e)
        })
    }

    /// The rows changed.
    fn execute(&mut self, sql: &str, params: &[Value]) -> Result<u64> {
        self.with(sql, params, 1, |mut s, p| Ok(s.execute(p)?.rows_affected()))
    }

    /// Adds rows in one go. False if they have to go one by one, also to
    /// find the one that fails.
    fn insert_batch(&mut self, rows: &NewRows, batch: &[Vec<Value>]) -> Result<bool> {
        let Some(columns) = columns(batch, rows.columns.len()) else { return Ok(false) };
        let marks: Vec<String> = (1..=columns.len()).map(|n| KIND.param(n)).collect();
        let sql = format!("{} ({})", insert_into(KIND, &rows.table, &rows.columns), marks.join(", "));
        // The rows before a failing one would stay.
        self.execute("SAVEPOINT dbm_import", &[])?;
        let result = self.with(&sql, &[], 1, |mut s, _| {
            let rows: Vec<Vec<&dyn oracledb::ToDbValue>> =
                (0..batch.len()).map(|r| columns.iter().map(|c| &*c[r]).collect()).collect();
            let rows: Vec<&[&dyn oracledb::ToDbValue]> = rows.iter().map(Vec::as_slice).collect();
            s.execute_batch(oracledb::BindParameters::Slice(&rows)).map(|_| ())
        });
        match result {
            Ok(()) => Ok(true),
            Err(_) if self.control.cancelled() => Err(cancelled()),
            Err(e) if e.cancelled || self.conn.is_none() => Err(e),
            Err(_) => self.execute("ROLLBACK TO SAVEPOINT dbm_import", &[]).map(|_| false),
        }
    }

    /// Reads all rows of a query.
    fn read(&mut self, sql: &str, params: &[Value], whole: bool) -> Result<Vec<Vec<Value>>> {
        let control = self.control.clone();
        let rows = self.with(sql, params, 500, |s, p| {
            let mut rows = Vec::new();
            for row in s.query(p)? {
                let row = row?;
                rows.push(
                    (0..row.columns().len()).map(|i| value(&row, i, whole)).collect::<std::result::Result<_, _>>()?,
                );
                if rows.len().is_multiple_of(500) && control.cancelled() {
                    return Ok(None);
                }
            }
            Ok(Some(rows))
        })?;
        rows.ok_or_else(cancelled)
    }

    /// The columns of a query, when it works.
    fn names(&mut self, sql: &str) -> Option<Vec<String>> {
        let sql = format!("SELECT * FROM (\n{sql}\n) WHERE 1 = 0");
        let names = self.with(&sql, &[], 1, |s, p| {
            Ok(s.query(p)?.columns().iter().map(|c| c.name().to_string()).collect::<Vec<_>>())
        });
        names.ok()
    }

    fn rollback(&mut self) {
        if let Some(c) = &self.conn
            && c.rollback().is_err()
        {
            self.lost();
        }
        self.in_transaction = false;
    }

    /// What PL/SQL wrote with DBMS_OUTPUT since the last time.
    fn printed(&mut self) -> Option<String> {
        const SQL: &str = "DECLARE l VARCHAR2(32767); s INTEGER; c CLOB; BEGIN LOOP DBMS_OUTPUT.GET_LINE(l, s); \
                           EXIT WHEN s <> 0; c := c || l || CHR(10); END LOOP; :1 := c; END;";
        let text = self.with(SQL, &[], 1, |mut s, _| {
            let mut row = s.execute(&[&oracledb::DB_TYPE_CLOB])?.out_bind_data();
            let mut text = String::new();
            if let Some(mut lob) = row.take::<Option<oracledb::Lob>>(0)? {
                // Without it only the output is missing.
                let _ = lob.read_to_string(&mut text);
            }
            Ok(Some(text))
        });
        text.ok()?.map(|t| t.trim_end_matches('\n').to_string()).filter(|t| !t.is_empty())
    }

    /// Runs a statement of a script; the outcomes are added to `out`, and
    /// false tells that it failed.
    fn run_one(&mut self, sql: &str, limit: usize, out: &mut Outcome) -> Result<()> {
        let code: Vec<Token> = tokenize(sql, KIND).into_iter().filter(Token::is_code).collect();
        let verb = statements(sql, &code, false, KIND).first().map_or(Verb::Other, |p| p.verb);
        let word = |i: usize| {
            code.get(i).filter(|t| t.kind == TokenKind::Word).map(|t| t.text(sql).to_uppercase()).unwrap_or_default()
        };
        // EXEC is no SQL, but what Oracle's tools understand.
        let call = matches!(word(0).as_str(), "EXEC" | "EXECUTE");
        let text = match code.first() {
            Some(t) if call => format!("BEGIN {}; END;", sql[t.end..].trim().trim_end_matches(';')),
            _ if is_unit(verb) && !sql.trim_end().ends_with(';') => format!("{sql};"),
            _ => sql.to_string(),
        };
        let block = call || verb == Verb::Block;
        if block && !self.prints {
            self.execute("BEGIN DBMS_OUTPUT.ENABLE(NULL); END;", &[])?;
            self.prints = true;
        }
        let control = self.control.clone();
        let mut done = Outcome::default();
        let fetch = limit.clamp(1, 1000) as u32;
        let result = self.with(&text, &[], fetch, |mut s, p| {
            if !s.is_query() {
                let n = if s.bind_names().is_empty() || s.is_ddl() { s.execute(p)?.rows_affected() } else { u64::MAX };
                done.affected = (s.is_dml() || n == u64::MAX).then_some(n);
                return Ok(());
            }
            let rows = s.query(p)?;
            done.columns = rows.columns().iter().map(|c| c.name().to_string()).collect();
            for row in rows {
                let row = row?;
                if done.rows.len() == limit {
                    done.truncated = true;
                    break;
                }
                done.rows.push(
                    (0..row.columns().len()).map(|i| value(&row, i, false)).collect::<std::result::Result<_, _>>()?,
                );
                if done.rows.len().is_multiple_of(500) && control.cancelled() {
                    break;
                }
            }
            Ok(())
        });
        out.columns = done.columns;
        out.rows = done.rows;
        out.truncated = done.truncated;
        out.affected = done.affected;
        if block {
            out.note = self.conn.is_some().then(|| self.printed()).flatten();
        }
        result.map_err(|mut e| {
            if e.offset.is_none() && block {
                e.offset = line_of(&e.message).and_then(|l| line_start(sql, l));
            }
            e.offset = e.offset.filter(|o| !call && *o <= sql.len());
            e
        })?;
        if done.affected == Some(u64::MAX) {
            out.affected = None;
            return Err(DbError::new("Values for parameters such as :name cannot be entered here. Write them out."));
        }
        if self.control.cancelled() {
            return Err(cancelled());
        }
        if matches!(word(0).as_str(), "CREATE" | "ALTER") {
            self.compile_errors(sql, &code)?;
        }
        Ok(())
    }

    /// Oracle creates a procedure or trigger also when it has errors; they
    /// have to be asked for.
    fn compile_errors(&mut self, sql: &str, code: &[Token]) -> Result<()> {
        let word = |i: usize| {
            code.get(i).filter(|t| t.kind == TokenKind::Word).map(|t| t.text(sql).to_uppercase()).unwrap_or_default()
        };
        let mut i = 1;
        while matches!(word(i).as_str(), "OR" | "REPLACE" | "EDITIONABLE" | "NONEDITIONABLE" | "FORCE" | "NO") {
            i += 1;
        }
        let first = i;
        let mut kind = word(i);
        if !matches!(kind.as_str(), "PROCEDURE" | "FUNCTION" | "PACKAGE" | "TRIGGER" | "TYPE" | "VIEW") {
            return Ok(());
        }
        i += 1;
        if word(i) == "BODY" {
            kind.push_str(" BODY");
            i += 1;
        }
        if word(i) == "IF" {
            i += 3;
        }
        let part = |t: &Token| match t.kind {
            TokenKind::Quoted => unquote(t.text(sql)),
            _ => t.text(sql).to_uppercase(),
        };
        let Some(mut name) = code.get(i).map(part) else { return Ok(()) };
        let mut owner = Value::Null;
        if code.get(i + 1).is_some_and(|t| t.kind == TokenKind::Dot)
            && let Some(t) = code.get(i + 2)
        {
            owner = Value::Text(name);
            name = part(t);
        }
        let rows = self.read(
            "SELECT line, position, text FROM all_errors WHERE name = :1 AND type = :2 AND attribute = 'ERROR'
             AND owner = NVL(:3, SYS_CONTEXT('USERENV', 'CURRENT_SCHEMA')) ORDER BY sequence",
            &[Value::Text(name), Value::text(&kind), owner],
            true,
        )?;
        let Some(place) = rows.first() else { return Ok(()) };
        let n = |v: &Value| v.to_text().parse::<usize>().unwrap_or_default();
        // "Statement ignored" says nothing new.
        let mut lines: Vec<String> =
            rows.iter().map(|r| r[2].to_text().trim().to_string()).filter(|t| !t.ends_with("ignored")).collect();
        lines.dedup();
        let what = kind.to_lowercase();
        // Lines count from the word that says what it is, and for triggers
        // from where the code starts.
        let start = match kind.as_str() {
            "TRIGGER" => code.iter().find(|t| {
                let w = t.text(sql);
                ["DECLARE", "BEGIN", "COMPOUND", "CALL"].iter().any(|x| w.eq_ignore_ascii_case(x))
            }),
            _ => code.get(first),
        };
        let offset = start.filter(|_| word(0) == "CREATE").and_then(|t| {
            let rest = &sql[t.start..];
            let line = line_start(rest, n(&place[0]))?;
            // The position counts bytes from the line's start.
            let at = (line + n(&place[1]).saturating_sub(1)).min(rest.len());
            Some(t.start + if rest.is_char_boundary(at) { at } else { line })
        });
        let message = format!("The {what} was created, but it has errors and cannot be used:\n{}", lines.join("\n"));
        Err(DbError { message, offset, ..Default::default() })
    }
}

/// Where line `n`, from 1, starts.
fn line_start(sql: &str, n: usize) -> Option<usize> {
    let before: Vec<&str> = sql.split_inclusive('\n').take(n.checked_sub(1)?).collect();
    (before.len() == n - 1).then(|| before.iter().map(|l| l.len()).sum())
}

/// "ORA-06512: at line 5", which has no name for the code that was run.
fn line_of(message: &str) -> Option<usize> {
    let (_, rest) = message.split_once("ORA-06512: at line ")?;
    rest.split(|c: char| !c.is_ascii_digit()).next()?.parse().ok()
}

/// A thread with a connection, opened when it is needed first.
fn start(info: Connection) -> Result<(Sender<Job>, Arc<Control>)> {
    let (jobs, inbox) = channel::<Job>();
    let control = Arc::<Control>::default();
    let mut db = Db::new(info, control.clone());
    std::thread::Builder::new()
        .name("oracle".into())
        .spawn(move || {
            for job in inbox {
                job(&mut db);
            }
        })
        .map_err(|e| DbError::new(e.to_string()))?;
    Ok((jobs, control))
}

impl OracleSession {
    pub async fn open(connection: &Connection) -> Result<Self> {
        let s = OracleSession { connection: connection.clone(), worker: Mutex::new(start(connection.clone())?) };
        s.call(|_| Ok(())).await?;
        Ok(s)
    }

    fn worker(&self) -> std::sync::MutexGuard<'_, (Sender<Job>, Arc<Control>)> {
        self.worker.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Runs `f` on the thread, with a connection that works.
    async fn call<R: Send + 'static>(&self, f: impl FnOnce(&mut Db) -> Result<R> + Send + 'static) -> Result<R> {
        let (done, mut result) = tokio::sync::oneshot::channel();
        let stop = Arc::new(Notify::new());
        let own_stop = stop.clone();
        let control = {
            let worker = self.worker();
            let job = move |db: &mut Db| {
                {
                    let mut s = db.control.lock();
                    (s.running, s.cancelled, s.stop) = (true, false, own_stop);
                }
                let r = db.ready().and_then(|()| f(db));
                let stopped = {
                    let mut s = db.control.lock();
                    s.running = false;
                    std::mem::take(&mut s.cancelled)
                };
                if stopped {
                    db.settle();
                }
                db.used = Instant::now();
                let _ = done.send(r);
            };
            worker.0.send(Box::new(job)).map_err(|_| closed())?;
            worker.1.clone()
        };
        tokio::select! {
            r = &mut result => return r.map_err(|_| closed())?,
            () = stop.notified() => {}
        }
        if let Ok(r) = tokio::time::timeout(STOP, &mut result).await {
            return r.map_err(|_| closed())?;
        }
        // The server does not listen. Without the connection it takes back
        // what it did, when it notices.
        if let Some(r) = control.lock().relay.take() {
            r.close();
        }
        *self.worker() = start(self.connection.clone())?;
        Err(DbError {
            message: "Cancelled. The server did not stop, so the connection was given up; what was not committed is \
                      taken back."
                .into(),
            cancelled: true,
            ..Default::default()
        })
    }

    fn check_writable(&self) -> Result<()> {
        if self.connection.read_only { Err(DbError::new("The connection is read-only.")) } else { Ok(()) }
    }
}

impl Drop for OracleSession {
    fn drop(&mut self) {
        // The thread ends with its last job.
        self.cancel();
    }
}

#[async_trait]
impl Session for OracleSession {
    fn kind(&self) -> DbKind {
        KIND
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities { read_only: self.connection.read_only, needs_semicolons: true, schemas: true }
    }

    async fn objects(&self) -> Result<Vec<ObjectInfo>> {
        self.call(describe::objects).await
    }

    async fn table(&self, name: &str) -> Result<TableInfo> {
        let name = name.to_string();
        self.call(move |db| describe::table(db, &name)).await
    }

    async fn referenced_by(&self, table: &str) -> Result<Vec<String>> {
        let table = table.to_string();
        self.call(move |db| describe::referenced_by(db, &table)).await
    }

    async fn definition(&self, name: &str) -> Result<String> {
        let name = name.to_string();
        self.call(move |db| describe::definition(db, &name)).await
    }

    async fn page(&self, query: &TableQuery, offset: u64, limit: u32) -> Result<Vec<Row>> {
        let q = query.page(KIND, offset, limit);
        let (row_id, columns) = (query.has_row_id(), query.table.columns.len());
        let long = long_columns(KIND, &query.table);
        let binary: Vec<bool> = query.table.columns.iter().map(|c| c.affinity == Affinity::Binary).collect();
        self.call(move |db| {
            let rows = db.read(&q.sql, &q.params, true)?;
            let shorten = |v: Value| match v {
                Value::Text(s) if s.len() > BIG => Value::shortened(true, s.as_bytes()),
                Value::Blob(b) if b.len() > BIG => Value::shortened(false, &b),
                v => v,
            };
            Ok(rows
                .into_iter()
                .map(|mut values| {
                    let row_id = row_id.then(|| values.remove(0));
                    let lengths = values.split_off(columns);
                    let mut values: Vec<Value> = values
                        .into_iter()
                        .enumerate()
                        .map(|(i, v)| if long.contains(&i) { v } else { shorten(v) })
                        .collect();
                    for (&col, len) in long.iter().zip(lengths) {
                        // The driver tells nothing from empty.
                        if len.to_text() == "0" {
                            values[col] = if binary[col] { Value::Blob(Vec::new()) } else { Value::text("") };
                        }
                        let len = len.to_text().parse::<usize>().unwrap_or_default();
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
        })
        .await
    }

    async fn count(&self, query: &TableQuery) -> Result<u64> {
        let q = query.count(KIND);
        self.call(move |db| {
            let rows = db.read(&q.sql, &q.params, true)?;
            Ok(rows.first().and_then(|r| r[0].to_text().parse().ok()).unwrap_or_default())
        })
        .await
    }

    async fn cell(&self, table: &TableInfo, row: &Row, col: usize) -> Result<Option<Value>> {
        let q = dbm_core::edits::cell(KIND, table, row, col);
        self.call(move |db| Ok(db.read(&q.sql, &q.params, true)?.pop().and_then(|mut r| r.pop()))).await
    }

    async fn apply(&self, changes: Vec<(Origin, Statement)>) -> std::result::Result<(), ApplyError> {
        let fail = |origin: Option<Origin>, conflict, message| ApplyError { origin, conflict, message };
        self.check_writable().map_err(|e| fail(None, false, e.message))?;
        let work = move |db: &mut Db| {
            let all = || {
                for (origin, s) in changes {
                    let result = db.execute(&s.sql, &s.params);
                    let n = result.map_err(|e| fail(Some(origin.clone()), false, e.message))?;
                    let why = match n {
                        1 => continue,
                        0 => "This row was changed or deleted by someone else since it was read.",
                        _ => "This change would have hit more than one row.",
                    };
                    return Err(fail(Some(origin), true, why.into()));
                }
                db.execute("COMMIT", &[]).map_err(|e| fail(None, false, e.message))?;
                Ok(())
            };
            let result = all();
            if result.is_err() {
                db.rollback();
            }
            Ok(result)
        };
        self.call(work).await.unwrap_or_else(|e| Err(fail(None, false, e.message)))
    }

    async fn insert(&self, mut rows: NewRows) -> InsertResult {
        self.check_writable()?;
        // These types are written with a function around the value, which
        // takes no NULL.
        let special = |c: &usize| matches!(&*rows.table.columns[*c].base_type(), "xmltype" | "boolean");
        let together = !rows.columns.iter().any(special);
        let work = move |db: &mut Db| {
            let mut all = || -> InsertResult {
                let mut done = 0;
                loop {
                    let batch = rows.batch(1000, crate::BATCH).map_err(|e| InsertError::reading(&rows, e))?;
                    if batch.is_empty() {
                        break;
                    }
                    if !(together && db.insert_batch(&rows, &batch)?) {
                        for (n, row) in batch.iter().enumerate() {
                            if db.control.cancelled() {
                                return Err(cancelled().into());
                            }
                            let mut values = Vec::new();
                            let sql = insert(KIND, &rows.table, &rows.columns, row, &mut values);
                            db.execute(&sql, &values).map_err(|e| InsertError::at(done + n as u64, 1, e))?;
                        }
                    }
                    done += batch.len() as u64;
                    rows.wrote(batch.len());
                }
                db.execute("COMMIT", &[]).map_err(InsertError::commit)?;
                Ok(done)
            };
            let mut result = all();
            if let Err(e) = &mut result {
                db.rollback();
                e.fatal |= db.conn.is_none();
            }
            Ok(result)
        };
        self.call(work).await?
    }

    async fn insert_each(&self, mut rows: NewRows) -> EachResult {
        self.check_writable()?;
        let work = move |db: &mut Db| {
            let mut all = || -> EachResult {
                let batch = rows.batch(usize::MAX, usize::MAX).map_err(|e| InsertError::reading(&rows, e))?;
                let mut results = Vec::new();
                for row in &batch {
                    let mut values = Vec::new();
                    let sql = insert(KIND, &rows.table, &rows.columns, row, &mut values);
                    // A statement that fails takes back only itself.
                    let result = db.execute(&sql, &values);
                    if db.control.cancelled() {
                        break;
                    }
                    match result {
                        Err(e) if db.conn.is_none() => return Err(e.into()),
                        r => results.push(r.err().map(|e| e.message)),
                    }
                }
                db.execute("COMMIT", &[]).map_err(InsertError::commit)?;
                Ok(results)
            };
            let result = all();
            if result.is_err() {
                db.rollback();
            }
            Ok(result)
        };
        self.call(work).await?
    }

    /// Oracle commits each such statement at once; there is no taking back.
    async fn change_structure(&self, sql: Vec<String>) -> Result<()> {
        self.check_writable()?;
        self.call(move |db| {
            for (n, s) in sql.iter().enumerate() {
                db.run_one(s, 0, &mut Outcome::default()).map_err(|mut e| {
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
        if self.connection.read_only && may_write(&sql, KIND) {
            return Err(DbError::new(
                "This connection is read-only, and the SQL may change something. Turn off \"Open read-only\" on the \
                 server to run it.",
            ));
        }
        self.call(move |db| {
            let mut out = ScriptOutcome::default();
            let mut only_reads = !db.in_transaction;
            for s in script(&sql, KIND) {
                let text = &sql[s.range.clone()];
                let reads_only = !may_write(text, KIND);
                only_reads &= reads_only;
                let start = Instant::now();
                let mut o = Outcome { range: s.range.clone(), ..Default::default() };
                let result = db.run_one(text, limit, &mut o);
                o.elapsed = start.elapsed();
                o.reads_only = reads_only && !o.columns.is_empty();
                match result {
                    Ok(()) => out.outcomes.push(o),
                    Err(mut e) => {
                        e.offset = e.offset.map(|at| s.range.start + at);
                        // What was read or printed before stays.
                        if !o.rows.is_empty() || o.note.is_some() {
                            out.outcomes.push(o.clone());
                        }
                        out.outcomes.push(Outcome {
                            error: Some(e),
                            range: s.range,
                            elapsed: o.elapsed,
                            ..Default::default()
                        });
                        break;
                    }
                }
            }
            if !only_reads && db.conn.is_some() {
                let open = db.read("SELECT DBMS_TRANSACTION.LOCAL_TRANSACTION_ID FROM dual", &[], true);
                db.in_transaction = open.is_ok_and(|r| r.first().is_some_and(|r| !r[0].is_null()));
            }
            out.in_transaction = db.in_transaction;
            Ok(out)
        })
        .await
    }

    async fn export(&self, query: Statement, mut sink: Box<dyn RowSink>) -> Result<u64> {
        self.call(move |db| {
            let control = db.control.clone();
            let mut problem = None;
            let mut n = 0;
            db.with(&query.sql, &query.params, 1000, |s, p| {
                if !s.is_query() {
                    problem = Some(DbError::new("The query returns no rows."));
                    return Ok(());
                }
                let mut write = |r: std::io::Result<()>| {
                    problem = r.err().map(|e| DbError::new(format!("Writing the file failed: {e}")));
                    problem.is_none()
                };
                let rows = s.query(p)?;
                let names: Vec<String> = rows.columns().iter().map(|c| c.name().to_string()).collect();
                if !write(sink.columns(&names)) {
                    return Ok(());
                }
                for row in rows {
                    let row = row?;
                    let values: Vec<Value> = (0..row.columns().len())
                        .map(|i| value(&row, i, true))
                        .collect::<std::result::Result<_, _>>()?;
                    if !write(sink.row(&values)) {
                        return Ok(());
                    }
                    n += 1;
                    if n % 500 == 0 && control.cancelled() {
                        return Ok(());
                    }
                }
                write(sink.finish());
                Ok(())
            })?;
            match problem {
                Some(e) => Err(e),
                None if control.cancelled() => Err(cancelled()),
                None => Ok(n),
            }
        })
        .await
    }

    fn cancel(&self) {
        let control = self.worker().1.clone();
        let mut s = control.lock();
        // Under the lock, so that it cannot hit what comes after.
        if s.running && !s.cancelled {
            s.cancelled = true;
            if let Some(r) = &s.relay {
                r.interrupt();
            }
            s.stop.notify_one();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines() {
        assert_eq!(line_start("a\nbc\nd", 3), Some(5));
        assert_eq!(line_start("a", 1), Some(0));
        assert_eq!(line_start("a", 3), None);
        assert_eq!(line_of("ORA-01476: divisor is equal to zero\nORA-06512: at line 12\n"), Some(12));
    }
}
