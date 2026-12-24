//! A small client for PostgreSQL's protocol. It asks for every value as
//! text, which is what the grid shows, and so needs to know no types.

use super::{KIND, cancelled};
use crate::stop::Stop;
use crate::{DbError, Result, address};
use bytes::{BufMut, BytesMut};
use dbm_core::value::BIG;
use dbm_core::{Connection, Value};
use postgres_protocol::IsNull;
use postgres_protocol::authentication::md5_hash;
use postgres_protocol::authentication::sasl::{ChannelBinding, SCRAM_SHA_256, ScramSha256};
use postgres_protocol::message::backend::{ErrorFields, Message};
use postgres_protocol::message::frontend;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep_until, timeout};

const CONNECT: Duration = Duration::from_secs(10);
/// How long the server may take to stop before the connection is given up.
const STOP: Duration = Duration::from_secs(5);

trait Stream: AsyncRead + AsyncWrite + Send + Sync + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Sync + Unpin> Stream for T {}

pub struct Client {
    stream: Box<dyn Stream>,
    peer: SocketAddr,
    input: BytesMut,
    output: BytesMut,
    process: i32,
    secret: i32,
    /// The database it is connected to.
    pub database: String,
    /// The connection is of no use any more.
    pub dead: bool,
    /// `I` outside of a transaction, `T` inside, `E` in one that failed.
    pub status: u8,
    pub used: Instant,
    notices: Vec<String>,
    pub stop: Arc<Stop>,
    /// The request to stop, and until when the server may take.
    stopping: Option<(JoinHandle<()>, Instant)>,
}

/// What a statement sends back.
pub enum Part {
    Columns(Vec<String>),
    Row(Vec<Value>),
}

#[derive(Debug, Default)]
pub struct Reply {
    /// "UPDATE 3"
    pub tag: String,
    /// There were more rows than wanted.
    pub more: bool,
}

impl Reply {
    /// The rows changed, of statements that change some.
    pub fn affected(&self) -> Option<u64> {
        let verb = self.tag.split(' ').next()?;
        let counts = matches!(verb, "INSERT" | "UPDATE" | "DELETE" | "MERGE" | "COPY");
        self.tag.rsplit(' ').next()?.parse().ok().filter(|_| counts)
    }
}

/// How the values of a column are read.
#[derive(Clone, Copy)]
enum Read {
    Text,
    Int,
    Real,
    Decimal,
    Bool,
    Bytes,
}

fn read_as(oid: u32) -> Read {
    match oid {
        20 | 21 | 23 | 26 => Read::Int,
        700 | 701 => Read::Real,
        1700 => Read::Decimal,
        16 => Read::Bool,
        17 => Read::Bytes,
        _ => Read::Text,
    }
}

fn value(raw: &[u8], read: Read, whole: bool) -> Value {
    if let Read::Bytes = read {
        let digits = raw.strip_prefix(b"\\x").unwrap_or_default();
        let digit = |b: u8| (b as char).to_digit(16).unwrap_or_default() as u8;
        let bytes: Vec<u8> = digits.chunks(2).map(|p| digit(p[0]) << 4 | p.get(1).map_or(0, |b| digit(*b))).collect();
        return if bytes.len() > BIG && !whole { Value::shortened(false, &bytes) } else { Value::Blob(bytes) };
    }
    let text = String::from_utf8_lossy(raw);
    let known = match read {
        Read::Int => text.parse().ok().map(Value::Int),
        Read::Real => text.parse().ok().map(Value::Real),
        Read::Decimal if text.contains(|c: char| c.is_ascii_digit()) => Some(Value::Decimal(text.to_string())),
        Read::Bool => Some(Value::text(if raw == b"t" { "true" } else { "false" })),
        _ => None,
    };
    match known {
        Some(v) => v,
        None if raw.len() > BIG && !whole => Value::shortened(true, raw),
        None => Value::Text(text.into_owned()),
    }
}

/// A parameter as text; the server finds out its type.
fn parameter(v: &Value) -> Option<String> {
    Some(match v {
        Value::Null => return None,
        Value::Real(r) if r.is_nan() => "NaN".into(),
        Value::Real(r) if r.is_infinite() => if *r > 0.0 { "Infinity" } else { "-Infinity" }.into(),
        Value::Blob(b) => format!("\\x{}", dbm_core::value::hex(b)),
        v => v.to_text().into_owned(),
    })
}

/// What a notice says, without where it comes from.
/// Gives the values to the statement that was sent before.
fn bind(params: &[Value], out: &mut BytesMut) -> std::io::Result<()> {
    let write = |v: &Value, out: &mut BytesMut| {
        Ok(match parameter(v) {
            Some(text) => {
                out.put_slice(text.as_bytes());
                IsNull::No
            }
            None => IsNull::Yes,
        })
    };
    frontend::bind("", "", [], params, write, [], out).map_err(|e| match e {
        frontend::BindError::Conversion(e) => std::io::Error::other(e),
        frontend::BindError::Serialization(e) => e,
    })
}

fn notice(fields: ErrorFields<'_>) -> String {
    let text = server_error(fields, "").error.message;
    text.lines().filter(|l| !l.starts_with("PL/")).collect::<Vec<_>>().join("\n")
}

struct ServerError {
    code: String,
    fatal: bool,
    error: DbError,
}

fn server_error(fields: ErrorFields<'_>, sql: &str) -> ServerError {
    let mut found = std::collections::HashMap::new();
    let mut all = fields;
    while let Ok(Some(f)) = fallible_iterator::FallibleIterator::next(&mut all) {
        found.insert(f.type_(), String::from_utf8_lossy(f.value_bytes()).into_owned());
    }
    let get = |t: u8| found.get(&t).map(String::as_str).unwrap_or_default();
    let mut message = get(b'M').to_string();
    if !get(b'D').is_empty() {
        message.push_str(&format!("\n{}", get(b'D')));
    }
    if !get(b'H').is_empty() {
        message.push_str(&format!("\nHint: {}", get(b'H')));
    }
    // Where in which function.
    for line in get(b'W').lines().filter(|l| l.starts_with("PL/")).take(3) {
        message.push_str(&format!("\n{line}"));
    }
    let code = get(b'C').to_string();
    if code == "25P02" {
        message.push_str("\nAn earlier statement of the transaction failed. Roll back to go on.");
    }
    let place = get(b'P').parse::<usize>().ok().and_then(|p| p.checked_sub(1));
    // It counts characters.
    let offset = place.map(|p| sql.char_indices().nth(p).map_or(sql.len(), |c| c.0));
    let login = matches!(code.as_str(), "28P01" | "28000");
    ServerError {
        fatal: matches!(get(b'V'), "FATAL" | "PANIC") || matches!(get(b'S'), "FATAL" | "PANIC"),
        code,
        error: DbError { message, offset, login, ..Default::default() },
    }
}

fn unexpected() -> DbError {
    DbError::new("The server sent an answer that does not belong here. Is it a PostgreSQL server?")
}

fn login(message: &str) -> DbError {
    DbError { message: message.into(), login: true, ..Default::default() }
}

impl Client {
    /// Connects to the database, or without one to any that the login may
    /// use: the others are found from there.
    pub async fn open(c: &Connection) -> Result<Client> {
        let user = c.user.trim();
        if user.is_empty() {
            return Err(login("The user name is missing."));
        }
        let given = [c.database.as_str()];
        let usual = ["postgres", user, "template1"];
        let names = if c.database.is_empty() { &usual[..] } else { &given[..] };
        let mut first = None;
        for name in names {
            match timeout(CONNECT * 2, Client::connect(c, user, name)).await {
                Ok(Ok(client)) => return Ok(client),
                // No such database, no right to use it.
                Ok(Err((code, e))) if matches!(code.as_str(), "3D000" | "42501" | "28000") => {
                    first.get_or_insert(e);
                }
                Ok(Err((_, e))) => return Err(e),
                Err(_) => return Err(DbError::new("The server does not answer.")),
            }
        }
        Err(first.unwrap_or_else(unexpected))
    }

    async fn connect(c: &Connection, user: &str, database: &str) -> std::result::Result<Client, (String, DbError)> {
        let other = |e: DbError| (String::new(), e);
        let (host, port) = address(&c.server, 5432);
        let mut socket = match timeout(CONNECT, TcpStream::connect((host.as_str(), port))).await {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => {
                return Err(other(DbError::new(format!("The server {host} cannot be reached on port {port}: {e}"))));
            }
            Err(_) => return Err(other(DbError::new(format!("The server {host} does not answer on port {port}.")))),
        };
        let io = |e: std::io::Error| other(DbError::new(format!("The connection to the server was lost: {e}")));
        let peer = socket.peer_addr().map_err(io)?;
        let _ = socket.set_nodelay(true);

        let mut out = BytesMut::new();
        frontend::ssl_request(&mut out);
        socket.write_all(&out).await.map_err(io)?;
        let stream: Box<dyn Stream> = match socket.read_u8().await.map_err(io)? {
            b'S' => {
                let connector = native_tls::TlsConnector::builder()
                    .danger_accept_invalid_certs(c.trust_certificate)
                    .danger_accept_invalid_hostnames(c.trust_certificate)
                    .build()
                    .map_err(|e| other(DbError::new(e.to_string())))?;
                let tls = tokio_native_tls::TlsConnector::from(connector).connect(&host, socket).await;
                Box::new(tls.map_err(|e| {
                    let hint = if c.trust_certificate {
                        "The encrypted connection could not be set up."
                    } else {
                        "The server's certificate could not be verified. If you know this server, turn on \"Trust \
                         the server's certificate\" in the connection."
                    };
                    other(DbError::new(format!("{hint}\n{e}")))
                })?)
            }
            // It has no encryption.
            b'N' => Box::new(socket),
            _ => return Err(other(unexpected())),
        };
        let mut client = Client {
            stream,
            peer,
            input: BytesMut::with_capacity(64 * 1024),
            output: BytesMut::new(),
            process: 0,
            secret: 0,
            database: database.to_string(),
            dead: false,
            status: b'I',
            used: Instant::now(),
            notices: Vec::new(),
            stop: Arc::default(),
            stopping: None,
        };
        client.sign_in(c, user).await?;
        // Not all of them can be set while connecting through a pooler.
        let mut set =
            String::from("SET standard_conforming_strings = on; SET bytea_output = 'hex'; SET extra_float_digits = 3");
        if c.read_only {
            set.push_str("; SET default_transaction_read_only = on");
        }
        client.batch(&set).await.map_err(other)?;
        client.notices.clear();
        Ok(client)
    }

    async fn sign_in(&mut self, c: &Connection, user: &str) -> std::result::Result<(), (String, DbError)> {
        let other = |e: DbError| (String::new(), e);
        let io = |e: std::io::Error| other(DbError::new(e.to_string()));
        let database = self.database.clone();
        let settings = [
            ("user", user),
            ("database", &database),
            ("application_name", "DB Manager"),
            ("client_encoding", "UTF8"),
            ("DateStyle", "ISO"),
        ];
        frontend::startup_message(settings, &mut self.output).map_err(io)?;
        self.send().await.map_err(other)?;
        let mut scram: Option<ScramSha256> = None;
        let missing = || other(login("The password is missing."));
        loop {
            match self.receive().await.map_err(other)? {
                Message::AuthenticationOk => {}
                Message::AuthenticationCleartextPassword => {
                    if c.password.is_empty() {
                        return Err(missing());
                    }
                    frontend::password_message(c.password.as_bytes(), &mut self.output).map_err(io)?;
                    self.send().await.map_err(other)?;
                }
                Message::AuthenticationMd5Password(m) => {
                    if c.password.is_empty() {
                        return Err(missing());
                    }
                    let hash = md5_hash(user.as_bytes(), c.password.as_bytes(), m.salt());
                    frontend::password_message(hash.as_bytes(), &mut self.output).map_err(io)?;
                    self.send().await.map_err(other)?;
                }
                Message::AuthenticationSasl(m) => {
                    if c.password.is_empty() {
                        return Err(missing());
                    }
                    let mut offered = m.mechanisms();
                    let mut known = false;
                    while let Ok(Some(name)) = fallible_iterator::FallibleIterator::next(&mut offered) {
                        known |= name == SCRAM_SHA_256;
                    }
                    if !known {
                        return Err(other(DbError::new("The server wants a way to sign in that is not supported.")));
                    }
                    let s = ScramSha256::new(c.password.as_bytes(), ChannelBinding::unsupported());
                    frontend::sasl_initial_response(SCRAM_SHA_256, s.message(), &mut self.output).map_err(io)?;
                    scram = Some(s);
                    self.send().await.map_err(other)?;
                }
                Message::AuthenticationSaslContinue(m) => {
                    let s = scram.as_mut().ok_or_else(|| other(unexpected()))?;
                    s.update(m.data()).map_err(io)?;
                    frontend::sasl_response(s.message(), &mut self.output).map_err(io)?;
                    self.send().await.map_err(other)?;
                }
                Message::AuthenticationSaslFinal(m) => {
                    // Proves that the server knows the password too.
                    scram.as_mut().ok_or_else(|| other(unexpected()))?.finish(m.data()).map_err(io)?;
                }
                Message::AuthenticationGss | Message::AuthenticationSspi | Message::AuthenticationKerberosV5 => {
                    let why = "The server wants a Windows (Kerberos) login, which is not supported for PostgreSQL.";
                    return Err(other(DbError::new(why)));
                }
                Message::BackendKeyData(k) => (self.process, self.secret) = (k.process_id(), k.secret_key()),
                Message::ReadyForQuery(r) => {
                    self.status = r.status();
                    return Ok(());
                }
                Message::ErrorResponse(e) => {
                    let e = server_error(e.fields(), "");
                    return Err((e.code, e.error));
                }
                _ => return Err(other(unexpected())),
            }
        }
    }

    fn lost(&mut self, why: impl std::fmt::Display) -> DbError {
        self.dead = true;
        DbError::new(format!("The connection to the server was lost: {why}"))
    }

    async fn send(&mut self) -> Result<()> {
        let sent = async {
            self.stream.write_all(&self.output).await?;
            self.stream.flush().await
        };
        let result = sent.await;
        self.output.clear();
        result.map_err(|e| self.lost(e))
    }

    /// The next message; notices are put aside.
    async fn receive(&mut self) -> Result<Message> {
        loop {
            match Message::parse(&mut self.input) {
                Ok(Some(Message::NoticeResponse(n))) => {
                    let text = notice(n.fields());
                    // A loop can write without end.
                    if self.notices.len() < 10_000 {
                        self.notices.push(text);
                    }
                }
                Ok(Some(Message::ParameterStatus(_) | Message::NotificationResponse(_))) => {}
                Ok(Some(m)) => return Ok(m),
                Ok(None) => self.fill().await?,
                Err(e) => return Err(self.lost(e)),
            }
        }
    }

    async fn fill(&mut self) -> Result<()> {
        self.input.reserve(64 * 1024);
        let stop = self.stop.clone();
        let until = self.stopping.as_ref().map(|s| s.1);
        let read = tokio::select! {
            n = self.stream.read_buf(&mut self.input) => n,
            () = stop.wait(), if until.is_none() => {
                self.interrupt();
                return Ok(());
            }
            () = sleep_until(until.unwrap_or_else(Instant::now)), if until.is_some() => {
                self.dead = true;
                return Err(DbError {
                    message: "Cancelled. The server did not stop, so the connection was given up; what was not \
                              committed is taken back."
                        .into(),
                    ..cancelled()
                });
            }
        };
        match read {
            Ok(0) => Err(self.lost("the server closed it.")),
            Ok(_) => Ok(()),
            Err(e) => Err(self.lost(e)),
        }
    }

    /// Asks the server to stop, over a connection of its own as PostgreSQL
    /// wants it.
    fn interrupt(&mut self) {
        let (peer, process, secret) = (self.peer, self.process, self.secret);
        let request = async move {
            let mut out = BytesMut::new();
            frontend::cancel_request(process, secret, &mut out);
            if let Ok(mut s) = TcpStream::connect(peer).await
                && s.write_all(&out).await.is_ok()
            {
                // It is closed when the signal was sent.
                let _ = s.read(&mut [0]).await;
            }
        };
        let request = tokio::spawn(async move {
            let _ = timeout(STOP, request).await;
        });
        self.stopping = Some((request, Instant::now() + STOP));
    }

    /// After a stop: makes sure that the signal does not hit the next
    /// statement.
    pub async fn settle(&mut self) {
        let Some((request, _)) = self.stopping.take() else { return };
        self.stop = Arc::default();
        let _ = timeout(STOP, request).await;
        for _ in 0..2 {
            if !self.alive().await {
                self.dead = true;
                return;
            }
        }
        self.notices.clear();
    }

    pub async fn alive(&mut self) -> bool {
        let _ = timeout(STOP, self.batch("SELECT 1")).await.map_err(|_| self.dead = true);
        !self.dead
    }

    pub fn take_notices(&mut self) -> Vec<String> {
        std::mem::take(&mut self.notices)
    }

    /// Runs statements whose results do not matter.
    pub async fn batch(&mut self, sql: &str) -> Result<()> {
        if self.dead {
            return Err(DbError::new("The connection is closed."));
        }
        self.output.clear();
        frontend::query(sql, &mut self.output).map_err(|e| DbError::new(e.to_string()))?;
        self.send().await?;
        self.answer(sql, 0, false, &mut |_| Ok(())).await.map(|_| ())
    }

    /// Runs one statement and hands over its columns and rows; `limit` 0 is
    /// all of them.
    pub async fn execute(
        &mut self,
        sql: &str,
        params: &[Value],
        limit: usize,
        whole: bool,
        each: &mut (dyn FnMut(Part) -> Result<()> + Send),
    ) -> Result<Reply> {
        if self.stop.is_set() {
            return Err(cancelled());
        }
        if self.dead {
            return Err(DbError::new("The connection is closed."));
        }
        if sql.contains('\0') {
            return Err(DbError::new("The SQL holds a character with the code 0."));
        }
        let out = &mut self.output;
        out.clear();
        let max = i32::try_from(limit).ok().filter(|l| *l > 0).map_or(0, |l| l.saturating_add(1));
        let built = (|| -> std::io::Result<()> {
            frontend::parse("", sql, [], out)?;
            bind(params, out)?;
            frontend::describe(b'P', "", out)?;
            frontend::execute("", max, out)?;
            frontend::sync(out);
            Ok(())
        })();
        built.map_err(|e| DbError::new(e.to_string()))?;
        self.send().await?;
        self.answer(sql, limit, whole, each).await
    }

    /// Runs an INSERT for each of these rows, sent in one go. The error comes
    /// with the place of the row that failed.
    pub async fn insert(
        &mut self,
        sql: &str,
        rows: &[Vec<Value>],
    ) -> std::result::Result<(), (Option<usize>, DbError)> {
        if self.stop.is_set() {
            return Err((None, cancelled()));
        }
        if self.dead {
            return Err((None, DbError::new("The connection is closed.")));
        }
        let out = &mut self.output;
        out.clear();
        frontend::parse("", sql, [], out).map_err(|e| (None, DbError::new(e.to_string())))?;
        for (n, row) in rows.iter().enumerate() {
            bind(row, out)
                .and_then(|()| frontend::execute("", 0, out))
                .map_err(|e| (Some(n), DbError::new(e.to_string())))?;
        }
        frontend::sync(out);
        self.send().await.map_err(|e| (None, e))?;
        let mut done = 0;
        let mut failed = None;
        loop {
            match self.receive().await {
                Ok(Message::CommandComplete(_)) => done += 1,
                Ok(Message::ErrorResponse(e)) => {
                    let mut e = server_error(e.fields(), sql);
                    self.dead |= e.fatal;
                    let stopped = e.code == "57014" && self.stop.is_set();
                    if stopped {
                        e.error = cancelled();
                    }
                    failed.get_or_insert(((!stopped).then_some(done), e.error));
                }
                Ok(Message::ReadyForQuery(r)) => {
                    self.status = r.status();
                    return failed.map_or(Ok(()), Err);
                }
                Ok(_) => {}
                Err(e) => return Err(failed.unwrap_or((None, e))),
            }
        }
    }

    /// Runs an INSERT for each of these rows in a transaction of its own, all
    /// sent in one go; for each why it failed. Fewer when it was stopped.
    pub async fn insert_each(&mut self, sql: &str, rows: &[Vec<Value>]) -> Result<Vec<Option<String>>> {
        if self.stop.is_set() {
            return Err(cancelled());
        }
        if self.dead {
            return Err(DbError::new("The connection is closed."));
        }
        let out = &mut self.output;
        out.clear();
        for row in rows {
            let built = frontend::parse("", sql, [], out)
                .and_then(|()| bind(row, out))
                .and_then(|()| frontend::execute("", 0, out));
            built.map_err(|e| DbError::new(e.to_string()))?;
            frontend::sync(out);
        }
        self.send().await?;
        let mut results = Vec::new();
        let mut failed = None;
        for _ in rows {
            loop {
                match self.receive().await? {
                    Message::ErrorResponse(e) => {
                        let e = server_error(e.fields(), sql);
                        self.dead |= e.fatal;
                        failed.get_or_insert(e.error.message);
                    }
                    Message::ReadyForQuery(r) => {
                        self.status = r.status();
                        break;
                    }
                    _ => {}
                }
            }
            results.push(failed.take());
        }
        Ok(results)
    }

    /// Reads until the server is ready again.
    async fn answer(
        &mut self,
        sql: &str,
        limit: usize,
        whole: bool,
        each: &mut (dyn FnMut(Part) -> Result<()> + Send),
    ) -> Result<Reply> {
        let mut reply = Reply::default();
        let mut failed: Option<DbError> = None;
        let mut kinds: Vec<Read> = Vec::new();
        let mut rows = 0;
        loop {
            let message = match self.receive().await {
                Ok(m) => m,
                // What the server said before it closed the connection.
                Err(e) => return Err(failed.unwrap_or(e)),
            };
            let part = match message {
                Message::RowDescription(d) => {
                    let mut names = Vec::new();
                    let mut fields = d.fields();
                    kinds.clear();
                    while let Ok(Some(f)) = fallible_iterator::FallibleIterator::next(&mut fields) {
                        names.push(f.name().to_string());
                        kinds.push(read_as(f.type_oid()));
                    }
                    Part::Columns(names)
                }
                Message::DataRow(d) => {
                    rows += 1;
                    if limit > 0 && rows > limit {
                        reply.more = true;
                        continue;
                    }
                    let mut row = Vec::with_capacity(kinds.len());
                    let mut ranges = d.ranges();
                    while let Ok(Some(r)) = fallible_iterator::FallibleIterator::next(&mut ranges) {
                        let read = kinds.get(row.len()).copied().unwrap_or(Read::Text);
                        row.push(r.map_or(Value::Null, |r| value(&d.buffer()[r], read, whole)));
                    }
                    Part::Row(row)
                }
                // COPY … TO STDOUT: its lines are shown as rows.
                Message::CopyOutResponse(_) => Part::Columns(vec!["COPY".into()]),
                Message::CopyData(d) => {
                    rows += 1;
                    if limit > 0 && rows > limit {
                        reply.more = true;
                        continue;
                    }
                    let line = d.data().strip_suffix(b"\n").unwrap_or(d.data());
                    Part::Row(vec![match std::str::from_utf8(line) {
                        Ok(text) => Value::text(text),
                        Err(_) => Value::Blob(line.to_vec()),
                    }])
                }
                Message::CopyInResponse(_) => {
                    let why = "COPY … FROM STDIN has no data here. Use INSERT.";
                    let _ = frontend::copy_fail(why, &mut self.output);
                    // The one that was sent before is ignored.
                    frontend::sync(&mut self.output);
                    self.send().await?;
                    failed.get_or_insert(DbError::new(why));
                    continue;
                }
                Message::CommandComplete(c) => {
                    reply.tag = c.tag().unwrap_or_default().to_string();
                    continue;
                }
                Message::ErrorResponse(e) => {
                    let mut e = server_error(e.fields(), sql);
                    self.dead |= e.fatal;
                    if e.code == "57014" && self.stop.is_set() {
                        e.error = cancelled();
                    }
                    failed.get_or_insert(e.error);
                    continue;
                }
                Message::ReadyForQuery(r) => {
                    self.status = r.status();
                    return match failed {
                        Some(e) => Err(e),
                        None => Ok(reply),
                    };
                }
                _ => continue,
            };
            if failed.is_none()
                && let Err(e) = each(part)
            {
                // What comes after is of no use; it is not worth waiting for.
                self.dead = true;
                return Err(e);
            }
        }
    }

    /// All rows of a query.
    pub async fn read(&mut self, sql: &str, params: &[Value], whole: bool) -> Result<Vec<Vec<Value>>> {
        let mut rows = Vec::new();
        self.execute(sql, params, 0, whole, &mut |p| {
            if let Part::Row(r) = p {
                rows.push(r);
            }
            Ok(())
        })
        .await?;
        Ok(rows)
    }
}

/// A name in single quotes.
pub fn text(s: &str) -> String {
    KIND.literal(&Value::text(s))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values() {
        let v = |raw: &str, oid| value(raw.as_bytes(), read_as(oid), false);
        assert_eq!(v("-5", 20), Value::Int(-5));
        assert_eq!(v("1.50", 1700), Value::Decimal("1.50".into()));
        assert_eq!(v("NaN", 1700), Value::text("NaN"));
        assert_eq!(v("-Infinity", 701), Value::Real(f64::NEG_INFINITY));
        assert_eq!(v("0.1", 700), Value::Real(0.1));
        assert_eq!(v("t", 16), Value::text("true"));
        assert_eq!(v("\\x00ff", 17), Value::Blob(vec![0, 255]));
        assert_eq!(v("\\x", 17), Value::Blob(vec![]));
        assert_eq!(v("{1,2}", 1007), Value::text("{1,2}"));
        assert_eq!(parameter(&Value::Blob(vec![1])).unwrap(), "\\x01");
        assert_eq!(parameter(&Value::Real(f64::INFINITY)).unwrap(), "Infinity");
    }

    #[test]
    fn tags() {
        let n = |tag: &str| Reply { tag: tag.into(), more: false }.affected();
        assert_eq!(n("INSERT 0 5"), Some(5));
        assert_eq!(n("UPDATE 0"), Some(0));
        assert_eq!(n("SELECT 5"), None);
        assert_eq!(n("CREATE TABLE"), None);
    }
}
