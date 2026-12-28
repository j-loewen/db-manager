//! SQL Server, with Microsoft's own TDS client.

use crate::{
    ApplyError, Capabilities, DatabaseInfo, DbError, EachResult, InsertError, InsertResult, Outcome, Result,
    ScriptOutcome, Session,
};
use async_trait::async_trait;
use dbm_core::ddl;
use dbm_core::edits::{Origin, Row, insert};
use dbm_core::export::RowSink;
use dbm_core::import::NewRows;
use dbm_core::query::{Statement, TableQuery, long_columns};
use dbm_core::schema::{
    Check, ColumnInfo, ForeignKey, Identity, IndexInfo, Kept, ObjectInfo, ObjectKind, TableInfo, TriggerInfo,
    full_name, split_name,
};
use dbm_core::sql::batch::{batches, may_write};
use dbm_core::sql::split::{Verb, statements};
use dbm_core::sql::token::{Token, TokenKind, tokenize};
use dbm_core::value::{Affinity, BIG};
use dbm_core::{Connection, DbKind, Value};
use mssql_tds::connection::client_context::{ClientContext, TdsAuthenticationMethod};
use mssql_tds::connection::tds_client::{BatchErrorMode, ExecuteOptions, ResultSet, StatementResult, TdsClient};
use mssql_tds::connection_provider::tds_connection_provider::TdsConnectionProvider;
use mssql_tds::core::{CancelHandle, EncryptionSetting};
use mssql_tds::datatypes::column_values::{ColumnValues, SqlDate, SqlTime};
use mssql_tds::datatypes::decoder::DecimalParts;
use mssql_tds::datatypes::sql_string::SqlString;
use mssql_tds::datatypes::sqltypes::SqlType;
use mssql_tds::error::Error;
use mssql_tds::message::parameters::rpc_parameters::{RpcParameter, StatusFlags};
use std::fmt::Write;
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::sync::Mutex as AsyncMutex;

const KIND: DbKind = DbKind::SqlServer;
const CONNECT_SECONDS: u32 = 10;

pub struct MssqlSession {
    connection: Connection,
    /// None after the connection broke; the next use opens it again.
    client: AsyncMutex<Option<TdsClient>>,
    cancel: Mutex<Arc<CancelHandle>>,
}

async fn open(c: &Connection) -> Result<TdsClient> {
    if c.needs_password() {
        return Err(DbError { message: "The password is missing.".into(), login: true, ..Default::default() });
    }
    let mut context = ClientContext::default();
    context.application_name = "DB Manager".into();
    context.database = c.database.clone();
    context.connect_timeout = CONNECT_SECONDS;
    context.encryption_options.mode = EncryptionSetting::On;
    context.encryption_options.trust_server_certificate = c.trust_certificate;
    if c.windows_login {
        context.tds_authentication_method = TdsAuthenticationMethod::SSPI;
    } else {
        context.user_name = c.user.clone();
        context.password = c.password.clone();
    }
    // "host:1433" is what everything but SQL Server writes.
    let server = c.server.trim();
    let server = match server.rsplit_once(':') {
        Some((host, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) && !host.contains(':') => {
            format!("{host},{port}")
        }
        _ => server.to_string(),
    };
    let trusts = c.trust_certificate;
    Box::pin(TdsConnectionProvider {}.create_client(context, &server, None)).await.map_err(|e| {
        let certificate = !trusts && matches!(e, Error::TlsHandshakeError { .. } | Error::TlsError(_));
        let mut e = error(e);
        if certificate {
            e.message = format!(
                "The server's certificate could not be verified. If you know this server, turn on \"Trust the \
                 server's certificate\" in the connection.\n{}",
                e.message
            );
        }
        e
    })
}

fn error(e: Error) -> DbError {
    match e {
        Error::SqlServerError { diagnostics } => {
            let login = diagnostics.errors.iter().any(|e| e.number == 18456);
            // The last ones often only say that the statement was ended.
            let mut lines: Vec<String> = diagnostics.errors.into_iter().map(|e| e.message).collect();
            lines.dedup();
            DbError { message: lines.join("\n"), login, ..Default::default() }
        }
        Error::OperationCancelledError(_) => cancelled(),
        Error::TimeoutError(_) => DbError::new("The server does not answer."),
        e => DbError::new(e.to_string()),
    }
}

fn cancelled() -> DbError {
    DbError { message: "Cancelled.".into(), cancelled: true, ..Default::default() }
}

fn literal(s: &str) -> String {
    format!("N'{}'", s.replace('\'', "''"))
}

// --- Values -------------------------------------------------------------------

/// Year, month and day of a day counted from 0001-01-01.
fn date(days: i64) -> (i64, i64, i64) {
    // Howard Hinnant's civil_from_days; its days start at 0000-03-01.
    let z = days + 306;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(month <= 2), month, doy - (153 * mp + 2) / 5 + 1)
}

fn date_text(days: i64) -> String {
    let (y, m, d) = date(days);
    format!("{y:04}-{m:02}-{d:02}")
}

const SECOND: u64 = 10_000_000;
const MINUTE: u64 = 60 * SECOND;

/// `ticks` of 100 ns since midnight, with as many decimals as the column has.
fn time_text(ticks: u64, scale: u8) -> String {
    let s = ticks / SECOND;
    let mut out = format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60);
    if scale > 0 {
        let fraction = format!("{:07}", ticks % SECOND);
        let _ = write!(out, ".{}", &fraction[..usize::from(scale).min(7)]);
    }
    out
}

/// The driver calls the field nanoseconds, but it holds what the server
/// sends: steps of 100 ns.
fn ticks(t: &SqlTime) -> u64 {
    t.time_nanoseconds
}

fn moment_text(days: i64, t: &SqlTime) -> String {
    format!("{} {}", date_text(days), time_text(ticks(t), t.scale))
}

const DAYS_TO_1900: i64 = 693_595;

/// An integer with four decimals.
fn money_text(n: i64) -> String {
    let u = n.unsigned_abs();
    format!("{}{}.{:04}", if n < 0 { "-" } else { "" }, u / 10_000, u % 10_000)
}

fn value(v: ColumnValues, whole: bool) -> Value {
    let text = |s: String| {
        if s.len() > BIG && !whole { Value::shortened(true, s.as_bytes()) } else { Value::Text(s) }
    };
    match v {
        ColumnValues::Null => Value::Null,
        ColumnValues::TinyInt(i) => Value::Int(i.into()),
        ColumnValues::SmallInt(i) => Value::Int(i.into()),
        ColumnValues::Int(i) => Value::Int(i.into()),
        ColumnValues::BigInt(i) => Value::Int(i),
        ColumnValues::Bit(b) => Value::Int(b.into()),
        // The shortest digits that mean this number, not those of the double.
        ColumnValues::Real(r) => Value::Real(r.to_string().parse().unwrap_or(r.into())),
        ColumnValues::Float(f) => Value::Real(f),
        ColumnValues::Decimal(d) | ColumnValues::Numeric(d) => Value::Decimal(d.to_string()),
        ColumnValues::Money(m) => {
            Value::Decimal(money_text((i64::from(m.msb_part) << 32) | (i64::from(m.lsb_part) & 0xFFFF_FFFF)))
        }
        ColumnValues::SmallMoney(m) => Value::Decimal(money_text(m.int_val.into())),
        ColumnValues::String(s) => text(s.to_utf8_string()),
        ColumnValues::Xml(x) => {
            let units: Vec<u16> = x.bytes.as_chunks::<2>().0.iter().map(|b| u16::from_le_bytes(*b)).collect();
            text(String::from_utf16_lossy(&units).trim_start_matches('\u{feff}').to_string())
        }
        ColumnValues::Json(j) => text(j.as_string()),
        ColumnValues::Bytes(b) if b.len() > BIG && !whole => Value::shortened(false, &b),
        ColumnValues::Bytes(b) => Value::Blob(b),
        ColumnValues::Uuid(u) => Value::Text(u.to_string().to_uppercase()),
        ColumnValues::Date(d) => Value::Text(date_text(day(&d))),
        ColumnValues::Time(t) => Value::Text(time_text(ticks(&t), t.scale)),
        ColumnValues::DateTime2(d) => Value::Text(moment_text(d.days.into(), &d.time)),
        ColumnValues::DateTimeOffset(d) => {
            // Sent as UTC.
            const DAY: i64 = 24 * 60 * MINUTE as i64;
            let local = ticks(&d.datetime2.time) as i64 + i64::from(d.offset) * MINUTE as i64;
            let days = i64::from(d.datetime2.days) + local.div_euclid(DAY);
            let time = SqlTime { time_nanoseconds: local.rem_euclid(DAY) as u64, scale: d.datetime2.time.scale };
            let (sign, offset) = (if d.offset < 0 { '-' } else { '+' }, d.offset.unsigned_abs());
            Value::Text(format!("{} {sign}{:02}:{:02}", moment_text(days, &time), offset / 60, offset % 60))
        }
        ColumnValues::DateTime(d) => {
            // 300 ticks a second, shown as SQL Server does: .000, .003, .007
            let millis = (u64::from(d.time) * 10 + 1) / 3;
            Value::Text(format!("{} {}", date_text(i64::from(d.days) + DAYS_TO_1900), time_text(millis * 10_000, 3)))
        }
        ColumnValues::SmallDateTime(d) => Value::Text(format!(
            "{} {}",
            date_text(i64::from(d.days) + DAYS_TO_1900),
            time_text(u64::from(d.time) * MINUTE, 0)
        )),
        ColumnValues::Vector(v) => {
            let numbers: Vec<String> = v.as_f32().unwrap_or_default().iter().map(f32::to_string).collect();
            text(format!("[{}]", numbers.join(",")))
        }
    }
}

fn day(d: &SqlDate) -> i64 {
    d.get_days().into()
}

fn decimal(s: &str) -> Option<DecimalParts> {
    let scale = s.split_once('.').map_or(0, |p| p.1.len());
    let digits = s.bytes().filter(u8::is_ascii_digit).count();
    (digits <= 38).then(|| DecimalParts::from_string(s, 38, u8::try_from(scale).ok()?).ok()).flatten()
}

fn parameters(values: &[Value]) -> Vec<RpcParameter> {
    let text = |s: &str| {
        let bytes: Vec<u8> = s.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let units = bytes.len() / 2;
        let s = SqlString::new(bytes, mssql_tds::datatypes::sql_string::EncodingType::Utf16);
        if units <= 4000 { SqlType::NVarchar(Some(s), 4000) } else { SqlType::NVarcharMax(Some(s)) }
    };
    let one = |v: &Value| match v {
        Value::Null => SqlType::NVarchar(None, 4000),
        Value::Int(i) => SqlType::BigInt(Some(*i)),
        Value::Real(r) => SqlType::Float(Some(*r)),
        Value::Decimal(d) => decimal(d).map_or_else(|| text(d), |p| SqlType::Decimal(Some(p))),
        Value::Text(s) => text(s),
        Value::Blob(b) if b.len() <= 8000 => SqlType::VarBinary(Some(b.clone()), 8000),
        Value::Blob(b) => SqlType::VarBinaryMax(Some(b.clone())),
        // Never sent; the edits compare lengths instead.
        Value::Big { .. } => SqlType::NVarchar(None, 4000),
    };
    values
        .iter()
        .enumerate()
        .map(|(i, v)| RpcParameter::new(Some(format!("@P{}", i + 1)), StatusFlags::NONE, one(v)))
        .collect()
}

// --- The connection --------------------------------------------------------------

/// The names of the current result's columns.
fn names(client: &TdsClient) -> Vec<String> {
    client.get_metadata().iter().map(|c| c.column_name.clone()).collect()
}

impl MssqlSession {
    pub async fn open(connection: &Connection) -> Result<Self> {
        let client = open(connection).await?;
        Ok(MssqlSession {
            connection: connection.clone(),
            client: AsyncMutex::new(Some(client)),
            cancel: Mutex::default(),
        })
    }

    /// Runs `work` alone on the connection. A broken connection is opened
    /// again by the next call.
    async fn call<R>(
        &self,
        work: impl AsyncFnOnce(&mut TdsClient, &CancelHandle) -> std::result::Result<R, DbError>,
    ) -> Result<R> {
        let mut guard = self.client.lock().await;
        let mut cancel = CancelHandle::new();
        cancel.set_cancel_timeout_secs(5);
        let cancel = Arc::new(cancel);
        *self.cancel.lock().unwrap_or_else(|e| e.into_inner()) = cancel.clone();
        if guard.as_ref().is_none_or(TdsClient::is_connection_dead) {
            *guard = None;
            *guard = Some(open(&self.connection).await?);
        }
        let client = guard.as_mut().expect("opened above");
        let result = work(client, &cancel).await;
        if client.command_is_busy() && client.cancel_query(5).await.is_err() {
            *guard = None;
        }
        result
    }

    /// Runs one statement with parameters and reads its last result with rows.
    async fn read(&self, sql: &str, params: &[Value], whole: bool) -> Result<Vec<Vec<Value>>> {
        self.call(async |client, cancel| read(client, cancel, sql, params, whole).await).await
    }

    fn check_writable(&self) -> Result<()> {
        if self.connection.read_only { Err(DbError::new("The connection is read-only.")) } else { Ok(()) }
    }
}

async fn read(
    client: &mut TdsClient,
    cancel: &CancelHandle,
    sql: &str,
    params: &[Value],
    whole: bool,
) -> Result<Vec<Vec<Value>>> {
    read_or(client, cancel, sql, params, whole).await.map_err(error)
}

/// `read`, with the error as the server sent it.
async fn read_or(
    client: &mut TdsClient,
    cancel: &CancelHandle,
    sql: &str,
    params: &[Value],
    whole: bool,
) -> std::result::Result<Vec<Vec<Value>>, Error> {
    let options = ExecuteOptions { cancel: Some(cancel), ..Default::default() };
    // Dates are always written year, month, day, whatever the login's
    // language makes of that. It ends with the statement.
    let sql = format!("SET DATEFORMAT ymd; {sql}");
    let mut at = if params.is_empty() {
        client.execute(sql, options).await
    } else {
        client.execute_sp_executesql(sql, parameters(params), options).await
    }?;
    let mut rows = Vec::new();
    loop {
        match at {
            StatementResult::Rows => {
                rows.clear();
                while let Some(row) = client.next_row().await? {
                    rows.push(row.into_iter().map(|v| value(v, whole)).collect());
                }
            }
            StatementResult::NoRows { .. } => {}
            StatementResult::End => return Ok(rows),
        }
        at = client.advance().await?;
    }
}

/// Text and numbers of the catalog.
fn s(v: &Value) -> String {
    v.to_text().into_owned()
}

fn opt(v: &Value) -> Option<String> {
    (!v.is_null()).then(|| s(v))
}

fn yes(v: &Value) -> bool {
    matches!(v, Value::Int(i) if *i != 0)
}

#[async_trait]
impl Session for MssqlSession {
    fn kind(&self) -> DbKind {
        KIND
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities { read_only: self.connection.read_only, needs_semicolons: false, schemas: true }
    }

    async fn databases(&self) -> Result<Vec<DatabaseInfo>> {
        let rows = self
            .read(
                "SELECT name, CASE WHEN database_id <= 4 THEN 1 ELSE 0 END FROM sys.databases
                 WHERE state = 0 AND HAS_DBACCESS(name) = 1 ORDER BY 2, 1",
                &[],
                true,
            )
            .await?;
        Ok(rows.iter().map(|r| DatabaseInfo { name: s(&r[0]), system: yes(&r[1]) }).collect())
    }

    async fn objects(&self) -> Result<Vec<ObjectInfo>> {
        let rows = self
            .read(
                "SELECT o.type, SCHEMA_NAME(o.schema_id), o.name, SCHEMA_NAME(p.schema_id), p.name, 0, NULL
                 FROM sys.objects o LEFT JOIN sys.objects p ON p.object_id = o.parent_object_id
                 WHERE o.is_ms_shipped = 0 AND o.type IN ('U', 'V', 'P', 'PC', 'FN', 'IF', 'TF', 'FS', 'FT', 'TR', 'TA')
                 UNION ALL
                 SELECT 'I', NULL, i.name, SCHEMA_NAME(o.schema_id), o.name,
                 CASE WHEN i.is_primary_key = 1 OR i.is_unique_constraint = 1 THEN 1 ELSE 0 END,
                 CONCAT_WS(', ', CASE WHEN i.is_primary_key = 1 THEN 'primary key' WHEN i.is_unique = 1 THEN 'unique' END,
                 CASE WHEN i.type IN (1, 5) THEN 'clustered' END, CASE WHEN i.type IN (5, 6) THEN 'columnstore' END,
                 CASE WHEN i.is_disabled = 1 THEN 'disabled' END)
                 FROM sys.indexes i JOIN sys.objects o ON o.object_id = i.object_id
                 WHERE o.is_ms_shipped = 0 AND o.type IN ('U', 'V') AND i.type > 0 AND i.is_hypothetical = 0
                 ORDER BY 2, 3",
                &[],
                true,
            )
            .await?;
        let object = |r: &Vec<Value>| ObjectInfo {
            kind: match s(&r[0]).trim() {
                "U" => ObjectKind::Table,
                "V" => ObjectKind::View,
                "I" => ObjectKind::Index,
                "TR" | "TA" => ObjectKind::Trigger,
                "P" | "PC" => ObjectKind::Procedure,
                _ => ObjectKind::Function,
            },
            schema: opt(&r[1]),
            name: s(&r[2]),
            parent: opt(&r[4]).map(|p| full_name(opt(&r[3]).as_deref(), &p)).unwrap_or_default(),
            automatic: r[5] == Value::Int(1),
            detail: opt(&r[6]).unwrap_or_default(),
        };
        Ok(rows.iter().map(object).collect())
    }

    async fn table(&self, name: &str) -> Result<TableInfo> {
        self.call(async |client, cancel| describe(client, cancel, name).await).await
    }

    async fn referenced_by(&self, table: &str) -> Result<Vec<String>> {
        let rows = self
            .read(
                "SELECT DISTINCT SCHEMA_NAME(t.schema_id), t.name FROM sys.foreign_keys k
                 JOIN sys.tables t ON t.object_id = k.parent_object_id
                 WHERE k.referenced_object_id = OBJECT_ID(@P1) AND k.parent_object_id <> k.referenced_object_id
                 ORDER BY 1, 2",
                &[Value::text(KIND.quote_table(table))],
                true,
            )
            .await?;
        Ok(rows.iter().map(|r| full_name(opt(&r[0]).as_deref(), &s(&r[1]))).collect())
    }

    async fn definition(&self, name: &str) -> Result<String> {
        let rows =
            self.read("SELECT OBJECT_DEFINITION(OBJECT_ID(@P1))", &[Value::text(KIND.quote_table(name))], true).await?;
        rows.first().and_then(|r| opt(&r[0])).ok_or_else(|| {
            DbError::new(format!("The text of {name} cannot be read: it is encrypted, or the login may not see it."))
        })
    }

    async fn page(&self, query: &TableQuery, offset: u64, limit: u32) -> Result<Vec<Row>> {
        let q = query.page(KIND, offset, limit);
        let columns = query.table.columns.len();
        let long = long_columns(KIND, &query.table);
        let rows = self.read(&q.sql, &q.params, false).await?;
        Ok(rows
            .into_iter()
            .map(|mut values| {
                let lengths = values.split_off(columns);
                for (&col, len) in long.iter().zip(lengths) {
                    let Value::Int(len) = len else { continue };
                    if len as usize > BIG {
                        values[col] = match &values[col] {
                            Value::Blob(b) => Value::Big { text: false, len: len as usize, head: b.clone() },
                            v => Value::Big { text: true, len: len as usize, head: v.to_text().as_bytes().to_vec() },
                        };
                    }
                }
                Row { row_id: None, values }
            })
            .collect())
    }

    async fn count(&self, query: &TableQuery) -> Result<u64> {
        // COUNT(*) reads the whole table; without a filter the catalog knows
        // the number at once. It may be off while others write.
        if query.filters.is_empty() && query.table.kind == ObjectKind::Table {
            let sql = "SELECT SUM(row_count) FROM sys.dm_db_partition_stats
                       WHERE object_id = OBJECT_ID(@P1) AND index_id < 2";
            let name = Value::text(KIND.quote_table(&query.table.full_name()));
            // Needs a permission that not every login has.
            if let Ok(rows) = self.read(sql, &[name], true).await
                && let Some(Value::Int(n)) = rows.first().map(|r| &r[0])
            {
                return Ok((*n).max(0) as u64);
            }
        }
        let mut q = query.count(KIND);
        q.sql = q.sql.replacen("COUNT(*)", "COUNT_BIG(*)", 1);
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
        let work = async |client: &mut TdsClient, cancel: &CancelHandle| {
            let failed = async {
                // Any error ends the transaction, also those of triggers.
                read(client, cancel, "SET XACT_ABORT ON; SET NOCOUNT OFF; BEGIN TRANSACTION", &[], true)
                    .await
                    .map_err(|e| fail(None, false, e.message))?;
                for (origin, s) in changes {
                    let sql = format!("{}; SELECT @@ROWCOUNT", s.sql);
                    let rows = read(client, cancel, &sql, &s.params, true)
                        .await
                        .map_err(|e| fail(Some(origin.clone()), false, e.message))?;
                    match rows.first().and_then(|r| r.first()) {
                        Some(Value::Int(1)) => {}
                        Some(Value::Int(0)) => {
                            let why = "This row was changed or deleted by someone else since it was read.";
                            return Err(fail(Some(origin), true, why.into()));
                        }
                        _ => {
                            let why = "This change would have hit more than one row.";
                            return Err(fail(Some(origin), true, why.into()));
                        }
                    }
                }
                read(client, cancel, "COMMIT TRANSACTION", &[], true)
                    .await
                    .map_err(|e| fail(None, false, e.message))?;
                Ok(())
            }
            .await;
            Ok(match failed {
                Ok(()) => Ok(()),
                Err(e) => {
                    let end = "IF @@TRANCOUNT > 0 ROLLBACK TRANSACTION";
                    if read(client, &CancelHandle::new(), end, &[], true).await.is_err() {
                        // The server takes everything back when it is closed.
                        client.mark_connection_dead();
                    }
                    Err(e)
                }
            })
        };
        self.call(work).await.unwrap_or_else(|e| Err(fail(None, false, e.message)))
    }

    async fn insert(&self, mut rows: NewRows) -> InsertResult {
        self.check_writable()?;
        let table = dbm_core::query::table_name(KIND, &rows.table);
        // Numbers for an IDENTITY column are only taken after this.
        let own_numbers = rows.columns.iter().any(|&c| rows.table.columns[c].auto);
        let identity = |on: &str| format!("SET IDENTITY_INSERT {table} {on}");
        // A statement takes 2100 parameters.
        let most = (2000 / rows.columns.len().max(1)).clamp(1, 200);
        let work = async |client: &mut TdsClient, cancel: &CancelHandle| {
            let result = async {
                let mut done = 0;
                if own_numbers {
                    read(client, cancel, &identity("ON"), &[], true).await?;
                }
                read(client, cancel, "SET XACT_ABORT ON; BEGIN TRANSACTION", &[], true).await?;
                loop {
                    let batch = rows.batch(most, crate::BATCH).map_err(|e| InsertError::reading(&rows, e))?;
                    if batch.is_empty() {
                        break;
                    }
                    // One statement for each row and in a line of its own:
                    // the line of an error tells the row.
                    let (mut sql, mut values) = ("SET NOCOUNT ON;".to_string(), Vec::new());
                    for row in &batch {
                        sql.push('\n');
                        sql.push_str(&insert(KIND, &rows.table, &rows.columns, row, &mut values));
                        sql.push(';');
                    }
                    if let Err(e) = read_or(client, cancel, &sql, &values, true).await {
                        let line = own_line(&e).and_then(|l| l.checked_sub(2)).filter(|l| *l < batch.len());
                        let e = error(e);
                        return Err(match line {
                            Some(l) if !table.contains('\n') => InsertError::at(done + l as u64, 1, e),
                            _ => InsertError::at(done, batch.len(), e),
                        });
                    }
                    done += batch.len() as u64;
                    rows.wrote(batch.len());
                }
                read(client, cancel, "COMMIT TRANSACTION", &[], true).await?;
                Ok(done)
            };
            let mut result: InsertResult = result.await;
            let mut end = String::new();
            if result.is_err() {
                end.push_str("IF @@TRANCOUNT > 0 ROLLBACK TRANSACTION; ");
            }
            if own_numbers {
                end.push_str(&identity("OFF"));
            }
            if !end.is_empty() && read(client, &CancelHandle::new(), &end, &[], true).await.is_err() {
                // The server takes everything back when it is closed.
                client.mark_connection_dead();
            }
            if let Err(e) = &mut result {
                e.fatal |= client.is_connection_dead();
            }
            Ok(result)
        };
        self.call(work).await?
    }

    async fn insert_each(&self, mut rows: NewRows) -> EachResult {
        self.check_writable()?;
        let table = dbm_core::query::table_name(KIND, &rows.table);
        let own_numbers = rows.columns.iter().any(|&c| rows.table.columns[c].auto);
        let identity =
            |on: &str| if own_numbers { format!("SET IDENTITY_INSERT {table} {on};") } else { String::new() };
        let most = (2000 / rows.columns.len().max(1)).clamp(1, 200);
        let work = async |client: &mut TdsClient, cancel: &CancelHandle| {
            let mut results: Vec<Option<String>> = Vec::new();
            loop {
                let batch = match rows.batch(most, usize::MAX) {
                    Ok(b) if b.is_empty() => break,
                    Ok(b) => b,
                    // Stopped.
                    Err(_) => break,
                };
                let mut sql = format!(
                    "SET NOCOUNT ON; SET XACT_ABORT OFF; DECLARE @e TABLE (n int, m nvarchar(4000)); {}",
                    identity("ON")
                );
                let mut values = Vec::new();
                for (n, row) in batch.iter().enumerate() {
                    let insert = insert(KIND, &rows.table, &rows.columns, row, &mut values);
                    let _ = write!(
                        sql,
                        "\nBEGIN TRY {insert}; END TRY BEGIN CATCH IF XACT_STATE() <> 0 ROLLBACK; \
                         INSERT @e VALUES ({n}, ERROR_MESSAGE()); END CATCH;"
                    );
                }
                let _ = write!(sql, "\n{} SELECT n, m FROM @e", identity("OFF"));
                let failed = match read(client, cancel, &sql, &values, true).await {
                    Ok(rows) => rows,
                    // The server cannot read one of the statements, or it is gone.
                    Err(e) => {
                        let fatal = client.is_connection_dead();
                        return Ok(Err(InsertError { fatal, ..e.into() }));
                    }
                };
                let start = results.len();
                results.resize(start + batch.len(), None);
                for f in failed {
                    if let [Value::Int(n), why] = f.as_slice() {
                        results[start + *n as usize] = Some(why.to_text().into_owned());
                    }
                }
            }
            Ok(Ok(results))
        };
        self.call(work).await?
    }

    async fn change_structure(&self, sql: Vec<String>) -> Result<()> {
        self.check_writable()?;
        self.call(async |client, cancel| {
            let mut result = read(client, cancel, "SET XACT_ABORT ON; BEGIN TRANSACTION", &[], true).await.map(|_| ());
            for s in sql {
                if result.is_ok() {
                    // Alone in its batch, as CREATE VIEW and others need it.
                    result = plain(client, cancel, s).await;
                }
            }
            if result.is_ok() {
                result = plain(client, cancel, "COMMIT TRANSACTION".into()).await;
            }
            if result.is_err() {
                let end = "IF @@TRANCOUNT > 0 ROLLBACK TRANSACTION".to_string();
                if plain(client, &CancelHandle::new(), end).await.is_err() {
                    client.mark_connection_dead();
                }
            }
            result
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
        self.call(async |client, cancel| {
            let mut out = ScriptOutcome::default();
            let all = batches(&sql, KIND);
            'script: for (n, b) in all.iter().enumerate() {
                for _ in 0..b.times {
                    let failed = run_batch(client, cancel, &sql, b.range.clone(), limit, &mut out.outcomes).await;
                    if failed {
                        if n + 1 < all.len()
                            && let Some(e) = out.outcomes.last_mut().and_then(|o| o.error.as_mut())
                            && !e.cancelled
                        {
                            e.message.push_str("\nThe batches after the next GO were not run.");
                        }
                        break 'script;
                    }
                }
            }
            if client.is_connection_dead() {
                return Ok(out);
            }
            out.in_transaction = client.has_active_transaction();
            out.database = Some(client.database().to_string());
            Ok(out)
        })
        .await
    }

    async fn export(&self, query: Statement, mut sink: Box<dyn RowSink>) -> Result<u64> {
        let io = |e: std::io::Error| DbError::new(format!("Writing the file failed: {e}"));
        self.call(async |client, cancel| {
            let options = ExecuteOptions { cancel: Some(cancel), ..Default::default() };
            let mut at = if query.params.is_empty() {
                client.execute(query.sql, options).await
            } else {
                let sql = format!("SET DATEFORMAT ymd; {}", query.sql);
                client.execute_sp_executesql(sql, parameters(&query.params), options).await
            }
            .map_err(error)?;
            while !matches!(at, StatementResult::Rows) {
                if at == StatementResult::End {
                    return Err(DbError::new("The query returns no rows."));
                }
                at = client.advance().await.map_err(error)?;
            }
            sink.columns(&names(client)).map_err(io)?;
            let mut n = 0;
            while let Some(row) = client.next_row().await.map_err(error)? {
                let row: Vec<Value> = row.into_iter().map(|v| value(v, true)).collect();
                sink.row(&row).map_err(io)?;
                n += 1;
            }
            sink.finish().map_err(io)?;
            Ok(n)
        })
        .await
    }

    fn cancel(&self) {
        self.cancel.lock().unwrap_or_else(|e| e.into_inner()).cancel();
    }
}

impl Drop for MssqlSession {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// Runs a batch whose results do not matter.
async fn plain(client: &mut TdsClient, cancel: &CancelHandle, sql: String) -> Result<()> {
    let options = ExecuteOptions { cancel: Some(cancel), ..Default::default() };
    let result = client.execute(sql.clone(), options).await.map(|_| ());
    let result = if result.is_ok() { client.close_query().await } else { result };
    result.map_err(|e| {
        let offset = place(&e, &sql);
        DbError { offset, ..error(e) }
    })
}

/// The line of the SQL an error is about, if it is not one of a trigger.
fn own_line(e: &Error) -> Option<usize> {
    let Error::SqlServerError { diagnostics } = e else { return None };
    let first = diagnostics.errors.first().filter(|e| e.proc_name.as_deref().unwrap_or_default().is_empty())?;
    usize::try_from(first.line_number?).ok()
}

/// The first code of the line an error is about. Lines inside a procedure
/// count only where the SQL is the one that makes it.
fn place(e: &Error, sql: &str) -> Option<usize> {
    let Error::SqlServerError { diagnostics } = e else { return None };
    let code = tokenize(sql, KIND).into_iter().find(Token::is_code)?;
    let creates = ["CREATE", "ALTER"].iter().any(|w| code.text(sql).eq_ignore_ascii_case(w));
    let own = |name: &str| name.is_empty() || (creates && sql.contains(&split_name(name).1));
    let first = diagnostics.errors.first().filter(|e| own(e.proc_name.as_deref().unwrap_or_default()))?;
    let line = usize::try_from(first.line_number?).ok().filter(|l| *l > 0)?;
    let at = sql.split_inclusive('\n').take(line - 1).map(str::len).sum::<usize>();
    Some(at + sql[at..].len() - sql[at..].trim_start().len())
}

/// Runs a batch and adds an outcome for every result; whether it failed.
async fn run_batch(
    client: &mut TdsClient,
    cancel: &CancelHandle,
    script: &str,
    range: std::ops::Range<usize>,
    limit: usize,
    out: &mut Vec<Outcome>,
) -> bool {
    let sql = &script[range.clone()];
    let code: Vec<Token> = tokenize(sql, KIND).into_iter().filter(Token::is_code).collect();
    let pieces = statements(sql, &code, true, KIND);
    let word = |t: &Token, w: &str| t.kind == TokenKind::Word && t.text(sql).eq_ignore_ascii_case(w);
    // One query that can be run again for an export.
    let single = pieces.len() == 1 && pieces[0].verb == Verb::Rows && !may_write(sql, KIND);
    // Without its surroundings, for the result's title and the export.
    let trimmed = match (code.first(), code.last()) {
        (Some(a), Some(b)) => range.start + a.start..range.start + b.end,
        _ => range.clone(),
    };
    let changes_rows = code.iter().any(|t| ["INSERT", "UPDATE", "DELETE", "MERGE"].iter().any(|w| word(t, w)));
    let new = || Outcome { range: trimmed.clone(), reads_only: single, ..Default::default() };
    let before = out.len();
    let mut failed = false;
    let mut start = Instant::now();
    let options = ExecuteOptions { cancel: Some(cancel), on_error: BatchErrorMode::Continue, ..Default::default() };
    let mut at = client.execute(sql.to_string(), options).await;
    loop {
        let printed: Vec<String> = client
            .take_info_messages()
            .into_iter()
            // "Changed database context to …", "Changed language setting to …"
            .filter(|m| !matches!(m.number, 5701 | 5703))
            .map(|m| m.message)
            .collect();
        if !printed.is_empty() {
            out.push(Outcome { note: Some(printed.join("\n")), elapsed: start.elapsed(), ..new() });
        }
        match at {
            Ok(StatementResult::End) => break,
            Ok(StatementResult::NoRows { rows_affected }) => {
                if let Some(n) = rows_affected {
                    let note = Some(format!("{n} {} changed", if n == 1 { "row" } else { "rows" }));
                    out.push(Outcome { affected: Some(n), note, elapsed: start.elapsed(), ..new() });
                }
            }
            Ok(StatementResult::Rows) => {
                let mut o = Outcome { columns: names(client), ..new() };
                let read = loop {
                    if o.rows.len() == limit {
                        // Looks whether there is one more.
                        match client.next_row().await {
                            Ok(None) => break Ok(()),
                            Ok(Some(_)) => o.truncated = true,
                            Err(e) => break Err(e),
                        }
                        break Ok(());
                    }
                    match client.next_row().await {
                        Ok(Some(row)) => o.rows.push(row.into_iter().map(|v| value(v, false)).collect()),
                        Ok(None) => break Ok(()),
                        Err(e) => break Err(e),
                    }
                };
                o.elapsed = start.elapsed();
                let stop = o.truncated && single;
                out.push(o);
                if let Err(e) = read {
                    at = Err(e);
                    continue;
                }
                if stop {
                    // Nothing follows, so the server need not send the rest.
                    let _ = client.cancel_query(5).await;
                    break;
                }
            }
            Err(e) => {
                failed = true;
                let offset = place(&e, sql).map(|at| range.start + at);
                let e = DbError { offset, ..error(e) };
                let stop = e.cancelled || !client.has_open_batch();
                out.push(Outcome { error: Some(e), elapsed: start.elapsed(), ..new() });
                if stop {
                    break;
                }
            }
        }
        start = Instant::now();
        at = client.advance().await;
    }
    if out.len() == before {
        let note = Some(if changes_rows { "Done, no row count" } else { "Done" }.to_string());
        out.push(Outcome { note, elapsed: start.elapsed(), ..new() });
    }
    failed
}

// --- A table's structure -------------------------------------------------------------

async fn describe(client: &mut TdsClient, cancel: &CancelHandle, name: &str) -> Result<TableInfo> {
    // Several results in one round trip.
    let id = literal(&KIND.quote_table(name));
    let sql = format!(
        "DECLARE @t int = OBJECT_ID({id});
         SELECT SCHEMA_NAME(schema_id), name, type, OBJECT_DEFINITION(object_id) FROM sys.objects
         WHERE object_id = @t AND type IN ('U', 'V');
         SELECT c.name, t.name, st.name, c.max_length, c.precision, c.scale, c.is_nullable, c.is_computed, c.is_identity,
         d.definition, d.name, cc.definition, SCHEMA_NAME(t.schema_id), t.is_user_defined, c.generated_always_type,
         c.collation_name, CAST(ic.seed_value AS bigint), CAST(ic.increment_value AS bigint), cc.is_persisted,
         c.is_sparse, m.masking_function,
         CASE WHEN c.collation_name <> CONVERT(nvarchar(128), DATABASEPROPERTYEX(DB_NAME(), 'Collation')) THEN 1 END,
         (SELECT 'xml(' + CASE WHEN c.is_xml_document = 1 THEN 'DOCUMENT ' ELSE 'CONTENT ' END
         + QUOTENAME(SCHEMA_NAME(x.schema_id)) + '.' + QUOTENAME(x.name) + ')' FROM sys.xml_schema_collections x
         WHERE x.xml_collection_id = c.xml_collection_id AND c.xml_collection_id > 0)
         FROM sys.columns c JOIN sys.types t ON t.user_type_id = c.user_type_id
         LEFT JOIN sys.types st ON st.user_type_id = c.system_type_id
         LEFT JOIN sys.default_constraints d ON d.object_id = c.default_object_id
         LEFT JOIN sys.computed_columns cc ON cc.object_id = c.object_id AND cc.column_id = c.column_id
         LEFT JOIN sys.masked_columns m ON m.object_id = c.object_id AND m.column_id = c.column_id
         LEFT JOIN sys.identity_columns ic ON ic.object_id = c.object_id AND ic.column_id = c.column_id
         WHERE c.object_id = @t ORDER BY c.column_id;
         SELECT i.name, i.is_unique, i.is_primary_key, i.is_unique_constraint, i.type_desc, i.filter_definition,
         c.name, x.is_descending_key, x.is_included_column, c.is_nullable,
         i.type, i.is_disabled, i.is_padded, i.fill_factor, i.ignore_dup_key, i.allow_row_locks, i.allow_page_locks,
         ds.name, ds.type, ds.is_default,
         (SELECT MIN(p.data_compression_desc) FROM sys.partitions p WHERE p.object_id = i.object_id AND p.index_id = i.index_id),
         (SELECT st.no_recompute FROM sys.stats st WHERE st.object_id = i.object_id AND st.stats_id = i.index_id)
         FROM sys.indexes i LEFT JOIN sys.data_spaces ds ON ds.data_space_id = i.data_space_id JOIN sys.index_columns x ON x.object_id = i.object_id AND x.index_id = i.index_id
         JOIN sys.columns c ON c.object_id = x.object_id AND c.column_id = x.column_id
         WHERE i.object_id = @t AND i.type > 0 AND i.is_hypothetical = 0
         ORDER BY i.is_primary_key DESC, i.name, x.is_included_column, x.key_ordinal, x.index_column_id;
         SELECT k.name, SCHEMA_NAME(r.schema_id), r.name, a.name, b.name,
         k.update_referential_action_desc, k.delete_referential_action_desc
         FROM sys.foreign_keys k JOIN sys.foreign_key_columns x ON x.constraint_object_id = k.object_id
         JOIN sys.objects r ON r.object_id = k.referenced_object_id
         JOIN sys.columns a ON a.object_id = k.parent_object_id AND a.column_id = x.parent_column_id
         JOIN sys.columns b ON b.object_id = k.referenced_object_id AND b.column_id = x.referenced_column_id
         WHERE k.parent_object_id = @t ORDER BY k.name, x.constraint_column_id;
         SELECT name, OBJECT_DEFINITION(object_id), is_disabled FROM sys.triggers WHERE parent_id = @t ORDER BY name;
         SELECT name, definition FROM sys.check_constraints WHERE parent_object_id = @t ORDER BY name;"
    );
    let options = ExecuteOptions { cancel: Some(cancel), ..Default::default() };
    let mut at = client.execute(sql, options).await.map_err(error)?;
    let mut sets: Vec<Vec<Vec<Value>>> = Vec::new();
    while at != StatementResult::End {
        if at == StatementResult::Rows {
            let mut rows = Vec::new();
            while let Some(row) = client.next_row().await.map_err(error)? {
                rows.push(row.into_iter().map(|v| value(v, true)).collect());
            }
            sets.push(rows);
        }
        at = client.advance().await.map_err(error)?;
    }
    let [object, columns, indexes, keys, triggers, checks] = <[_; 6]>::try_from(sets)
        .map_err(|_| DbError::new("The server's description of the table is not understood."))?;
    let Some(object) = object.first() else {
        return Err(DbError::new(format!("There is no table or view named {name} any more.")));
    };
    let mut t = TableInfo {
        kind: if s(&object[2]).trim() == "V" { ObjectKind::View } else { ObjectKind::Table },
        schema: opt(&object[0]),
        name: s(&object[1]),
        columns: Vec::new(),
        identity: Identity::None(String::new()),
        indexes: Vec::new(),
        foreign_keys: Vec::new(),
        checks: Vec::new(),
        triggers: triggers
            .iter()
            .map(|r| TriggerInfo {
                name: s(&r[0]),
                sql: opt(&r[1]).unwrap_or_default().trim().into(),
                disabled: yes(&r[2]),
            })
            .collect(),
        sql: String::new(),
    };
    // The lines of the CREATE TABLE.
    let mut lines = Vec::new();
    for r in &columns {
        let base = opt(&r[2]).unwrap_or_else(|| s(&r[1]));
        let own_type = yes(&r[13]);
        let type_name = type_text(&base, &r[3], &r[4], &r[5]);
        let computed = yes(&r[7]);
        let auto = yes(&r[8]);
        let by_system = !matches!(r[14], Value::Int(0) | Value::Null);
        let unreadable = matches!(base.as_str(), "timestamp" | "geometry" | "geography" | "sql_variant");
        let column = ColumnInfo {
            name: s(&r[0]),
            affinity: Affinity::of_sqlserver_type(&base),
            not_null: !yes(&r[6]),
            default: opt(&r[9]).or_else(|| opt(&r[11])),
            key: 0,
            generated: computed || auto || by_system || unreadable,
            auto,
            default_name: opt(&r[10]),
            type_name,
            kept: Kept {
                own_type: own_type.then(|| full_type(&s(&r[12]), &s(&r[1]))).or_else(|| opt(&r[22])),
                collation: opt(&r[15]).filter(|_| !r[21].is_null()),
                sparse: yes(&r[19]),
                mask: opt(&r[20]),
                on_null: false,
            },
        };
        let mut line = KIND.quote(&column.name);
        if computed {
            let _ = write!(line, " AS {}{}", s(&r[11]), if yes(&r[18]) { " PERSISTED" } else { "" });
        } else {
            let shown = if own_type { full_type(&s(&r[12]), &s(&r[1])) } else { column.type_name.clone() };
            let _ = write!(line, " {shown}");
            if auto {
                let _ = write!(line, " IDENTITY({},{})", s(&r[16]), s(&r[17]));
            }
            line.push_str(if column.not_null { " NOT NULL" } else { " NULL" });
            if let (Some(name), Some(d)) = (&column.default_name, &column.default) {
                let _ = write!(line, " CONSTRAINT {} DEFAULT {d}", KIND.quote(name));
            }
        }
        lines.push(line);
        t.columns.push(column);
    }
    let table = KIND.quote_table(&t.full_name());
    let place = |t: &TableInfo, name: &str| t.columns.iter().position(|c| c.name == name);
    // A key made of a unique index that has no NULL.
    let mut second: Option<Vec<usize>> = None;
    let mut primary = Vec::new();
    for part in indexes.chunk_by(|a, b| a[0] == b[0]) {
        let first = &part[0];
        let name = s(&first[0]);
        let (unique, is_primary, constraint) = (yes(&first[1]), yes(&first[2]), yes(&first[3]));
        let (included, key): (Vec<_>, Vec<_>) = part.iter().partition(|r| yes(&r[8]));
        let quoted = |r: &&Vec<Value>| KIND.quote(&s(&r[6])) + if yes(&r[7]) { " DESC" } else { "" };
        let list = key.iter().map(quoted).collect::<Vec<_>>().join(", ");
        let kind = s(&first[4]);
        let places: Vec<usize> = key.iter().filter_map(|r| place(&t, &s(&r[6]))).collect();
        if is_primary {
            for (n, &c) in places.iter().enumerate() {
                t.columns[c].key = n as u32 + 1;
            }
            primary = places;
        } else if unique && first[5].is_null() && key.iter().all(|r| !yes(&r[9])) && second.is_none() {
            second = Some(places);
        }
        let sql;
        let own = is_primary || constraint;
        if own {
            let what = if is_primary { "PRIMARY KEY" } else { "UNIQUE" };
            let line = format!("CONSTRAINT {} {what} {kind} ({list})", KIND.quote(&name));
            sql = format!("ALTER TABLE {table} ADD {line}");
            lines.push(line);
        } else {
            let unique = if unique { "UNIQUE " } else { "" };
            let names: Vec<String> = included.iter().map(|r| KIND.quote(&s(&r[6]))).collect();
            // A columnstore index counts all its columns as included.
            let columns = match list.is_empty() {
                true if kind.starts_with("NON") => format!(" ({})", names.join(", ")),
                true => String::new(),
                false => format!(" ({list})"),
            };
            let mut create = format!("CREATE {unique}{kind} INDEX {} ON {table}{columns}", KIND.quote(&name));
            if !included.is_empty() && !list.is_empty() {
                let _ = write!(create, " INCLUDE ({})", names.join(", "));
            }
            if let Some(f) = opt(&first[5]) {
                let _ = write!(create, " WHERE {f}");
            }
            create.push_str(&index_options(first));
            sql = create;
        }
        t.indexes.push(IndexInfo {
            name,
            unique,
            automatic: own,
            exact: !own
                && matches!(first[10], Value::Int(1 | 2 | 5 | 6))
                && !yes(&first[11])
                && s(&first[18]).trim() == "FG",
            descending: key.iter().map(|r| yes(&r[7])).collect(),
            included: if key.is_empty() { Vec::new() } else { included.iter().map(|r| s(&r[6])).collect() },
            kind: kind.to_lowercase(),
            filter: opt(&first[5]),
            columns: key.iter().chain(if key.is_empty() { &included } else { &[][..] }).map(|r| s(&r[6])).collect(),
            sql,
        });
    }
    for part in keys.chunk_by(|a, b| a[0] == b[0]) {
        let first = &part[0];
        let rule = |v: &Value| s(v).replace('_', " ");
        let k = ForeignKey {
            name: s(&first[0]),
            columns: part.iter().map(|r| s(&r[3])).collect(),
            table: full_name(opt(&first[1]).as_deref(), &s(&first[2])),
            to_columns: part.iter().map(|r| s(&r[4])).collect(),
            on_update: rule(&first[5]),
            on_delete: rule(&first[6]),
        };
        let quoted = |names: &[String]| names.iter().map(|n| KIND.quote(n)).collect::<Vec<_>>().join(", ");
        let rules = [("DELETE", &k.on_delete), ("UPDATE", &k.on_update)];
        let rules: String =
            rules.iter().filter(|r| r.1 != "NO ACTION").map(|(on, r)| format!(" ON {on} {r}")).collect();
        lines.push(format!(
            "CONSTRAINT {} FOREIGN KEY ({}) REFERENCES {} ({}){rules}",
            KIND.quote(&s(&first[0])),
            quoted(&k.columns),
            KIND.quote_table(&k.table),
            quoted(&k.to_columns)
        ));
        t.foreign_keys.push(k);
    }
    for r in &checks {
        lines.push(format!("CONSTRAINT {} CHECK {}", KIND.quote(&s(&r[0])), s(&r[1])));
        t.checks.push(Check { name: s(&r[0]), condition: ddl::bare(&s(&r[1]), KIND), column: None });
    }
    let has_long_key = |cols: &[usize]| cols.iter().any(|&c| t.columns[c].base_type() == "sql_variant");
    t.identity = match (t.kind, second) {
        (ObjectKind::View, _) => Identity::None("Views cannot be edited here.".into()),
        _ if !primary.is_empty() && !has_long_key(&primary) => Identity::Key(primary),
        (_, Some(cols)) if !has_long_key(&cols) => Identity::Key(cols),
        _ => Identity::None(
            "This table has no primary key and no unique index, so its rows cannot be told apart for editing.".into(),
        ),
    };
    t.sql = match t.kind {
        ObjectKind::View => opt(&object[3]).unwrap_or_else(|| "-- The text of this view cannot be read.".into()),
        _ => format!("CREATE TABLE {table} (\n\t{}\n)", lines.join(",\n\t")),
    };
    t.sql = t.sql.trim().to_string();
    Ok(t)
}

/// What an index was made with, as far as it is not the default.
fn index_options(r: &[Value]) -> String {
    let columnstore = matches!(r[10], Value::Int(5 | 6));
    let mut with = Vec::new();
    if yes(&r[12]) {
        with.push("PAD_INDEX = ON".to_string());
    }
    if yes(&r[13]) {
        with.push(format!("FILLFACTOR = {}", s(&r[13])));
    }
    for (at, usual, name) in [
        (14, false, "IGNORE_DUP_KEY"),
        (21, false, "STATISTICS_NORECOMPUTE"),
        (15, true, "ALLOW_ROW_LOCKS"),
        (16, true, "ALLOW_PAGE_LOCKS"),
    ] {
        if !columnstore && !r[at].is_null() && yes(&r[at]) != usual {
            with.push(format!("{name} = {}", if usual { "OFF" } else { "ON" }));
        }
    }
    let compression = s(&r[20]);
    if !matches!(compression.as_str(), "NONE" | "" | "COLUMNSTORE") && !r[20].is_null() {
        with.push(format!("DATA_COMPRESSION = {compression}"));
    }
    let mut out = if with.is_empty() { String::new() } else { format!(" WITH ({})", with.join(", ")) };
    if s(&r[18]).trim() == "FG" && !yes(&r[19]) {
        let _ = write!(out, " ON {}", KIND.quote(&s(&r[17])));
    }
    out
}

fn full_type(schema: &str, name: &str) -> String {
    format!("{}.{}", KIND.quote(schema), KIND.quote(name))
}

/// `nvarchar(50)`, `decimal(10,2)`, `datetime2(3)`
fn type_text(base: &str, length: &Value, precision: &Value, scale: &Value) -> String {
    let n = |v: &Value| if let Value::Int(i) = v { *i } else { 0 };
    match base {
        "char" | "varchar" | "binary" | "varbinary" | "nchar" | "nvarchar" => match n(length) {
            -1 => format!("{base}(max)"),
            len if base.starts_with('n') => format!("{base}({})", len / 2),
            len => format!("{base}({len})"),
        },
        "decimal" | "numeric" => format!("{base}({},{})", n(precision), n(scale)),
        // 7 is what they have without a number.
        "time" | "datetime2" | "datetimeoffset" if n(scale) != 7 => format!("{base}({})", n(scale)),
        _ => base.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_and_numbers() {
        assert_eq!(date_text(0), "0001-01-01");
        assert_eq!(date_text(DAYS_TO_1900), "1900-01-01");
        assert_eq!(date_text(3_652_058), "9999-12-31");
        assert_eq!(date_text(738_944), "2024-02-29");
        assert_eq!(time_text(37_230_040_000, 3), "01:02:03.004");
        assert_eq!(time_text(0, 0), "00:00:00");
        assert_eq!(money_text(-5), "-0.0005");
        assert_eq!(money_text(i64::MIN), "-922337203685477.5808");
    }
}
