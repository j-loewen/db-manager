//! A small client for MySQL's protocol, which MariaDB speaks too. It gets
//! every value as text, which is what the grid shows.

use super::{KIND, cancelled};
use crate::stop::Stop;
use crate::{DbError, Result, address};
use bytes::{Buf, BufMut, Bytes, BytesMut};
use dbm_core::sql::token::{TokenKind, tokenize, unquote};
use dbm_core::value::BIG;
use dbm_core::{Connection, Value};
use ed25519_dalek::hazmat::{ExpandedSecretKey, raw_sign};
use ed25519_dalek::{Signer, SigningKey, VerifyingKey};
use rsa::pkcs8::DecodePublicKey;
use sha1::Sha1;
use sha2::{Digest, Sha256, Sha512};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep_until, timeout};

const CONNECT: Duration = Duration::from_secs(10);
/// How long the server may take to stop before the connection is given up.
const STOP: Duration = Duration::from_secs(5);
/// How long rows that nobody wants are read before the server is asked to
/// stop sending them.
const ENOUGH: Duration = Duration::from_millis(100);
/// A longer message goes in several packets.
const PACKET: usize = 0xFF_FFFF;

// What client and server can do.
const FOUND_ROWS: u32 = 1 << 1;
const LONG_FLAG: u32 = 1 << 2;
const WITH_DATABASE: u32 = 1 << 3;
const PROTOCOL_41: u32 = 1 << 9;
const TLS: u32 = 1 << 11;
const TRANSACTIONS: u32 = 1 << 13;
const SECURE: u32 = 1 << 15;
const MULTI_RESULTS: u32 = 1 << 17;
const PLUGIN_AUTH: u32 = 1 << 19;

const IN_TRANSACTION: u16 = 1;
const MORE_RESULTS: u16 = 8;

const QUIT: u8 = 1;
const QUERY: u8 = 3;
const PING: u8 = 14;

trait Stream: AsyncRead + AsyncWrite + Send + Sync + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Sync + Unpin> Stream for T {}

pub struct Client {
    stream: Box<dyn Stream>,
    input: BytesMut,
    /// To open another one, which stops this one.
    connection: Connection,
    id: u32,
    /// The number of the next packet of a conversation.
    number: u8,
    /// The most bytes the server takes at once.
    pub max_packet: usize,
    /// The server's rules, as they are set for this connection.
    pub mode: String,
    pub maria: bool,
    /// The connection is of no use any more.
    pub dead: bool,
    pub in_transaction: bool,
    /// Errors do not say whether a transaction is still open.
    unsure: bool,
    pub used: Instant,
    pub stop: Arc<Stop>,
    /// The request to stop, and until when the server may take.
    stopping: Option<(JoinHandle<()>, Instant)>,
    /// From when on the server is asked to send no more rows.
    enough: Option<Instant>,
}

/// What a statement sends back. A CALL can have several results.
pub enum Part {
    Columns(Vec<String>),
    Row(Vec<Value>),
    /// The end of a result: whether there were more rows than wanted.
    End(bool),
}

#[derive(Debug, Default, Clone, Copy)]
pub struct Reply {
    pub affected: u64,
    pub warnings: u16,
}

/// How much of a result is wanted.
#[derive(Clone, Copy)]
pub struct Want {
    /// 0: all rows.
    pub rows: usize,
    /// Long values too, not only their start.
    pub whole: bool,
    /// Nothing is lost when the server stops early.
    pub only_reads: bool,
}

impl Want {
    pub const ALL: Want = Want { rows: 0, whole: true, only_reads: false };
}

/// How the values of a column are read.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Read {
    Text,
    Int,
    Real,
    Decimal,
    Bits,
    Bytes,
}

fn read_as(kind: u8, binary: bool) -> Read {
    match kind {
        1 | 2 | 3 | 8 | 9 | 13 => Read::Int,
        4 | 5 => Read::Real,
        0 | 246 => Read::Decimal,
        16 => Read::Bits,
        // VECTOR and shapes
        242 | 255 => Read::Bytes,
        15 | 249..=254 if binary => Read::Bytes,
        _ => Read::Text,
    }
}

fn value(raw: &[u8], read: Read, whole: bool) -> Value {
    let text = match read {
        Read::Bytes if raw.len() > BIG && !whole => return Value::shortened(false, raw),
        Read::Bytes => return Value::Blob(raw.to_vec()),
        Read::Bits => {
            let n = raw.iter().fold(0u64, |n, b| n << 8 | u64::from(*b));
            return i64::try_from(n).map_or_else(|_| Value::Decimal(n.to_string()), Value::Int);
        }
        _ => String::from_utf8_lossy(raw),
    };
    match read {
        // The largest of "bigint unsigned" do not fit.
        Read::Int => text.parse().map_or_else(|_| Value::Decimal(text.to_string()), Value::Int),
        Read::Real => text.parse().map_or_else(|_| Value::text(text), Value::Real),
        Read::Decimal => Value::Decimal(text.into_owned()),
        _ if raw.len() > BIG && !whole => Value::shortened(true, raw),
        _ => Value::Text(text.into_owned()),
    }
}

/// The statement with the values in the place of its `?`.
fn with_values(sql: &str, params: &[Value]) -> String {
    if params.is_empty() {
        return sql.to_string();
    }
    let mut out = String::with_capacity(sql.len() + 16 * params.len());
    let mut params = params.iter();
    for t in tokenize(sql, KIND) {
        match params.as_slice() {
            [v, ..] if t.kind == TokenKind::Param && t.text(sql) == "?" => {
                out.push_str(&KIND.literal(v));
                params.next();
            }
            _ => out.push_str(t.text(sql)),
        }
    }
    out
}

/// Reads the parts of a packet; one that is too short is an error.
struct Reader(Bytes);

impl Reader {
    fn need(&self, n: usize) -> Result<()> {
        if self.0.len() < n { Err(unexpected()) } else { Ok(()) }
    }

    fn u8(&mut self) -> Result<u8> {
        self.need(1)?;
        Ok(self.0.get_u8())
    }

    fn u16(&mut self) -> Result<u16> {
        self.need(2)?;
        Ok(self.0.get_u16_le())
    }

    fn take(&mut self, n: usize) -> Result<Bytes> {
        self.need(n)?;
        Ok(self.0.split_to(n))
    }

    /// A number with its length before it.
    fn number(&mut self) -> Result<u64> {
        let first = self.u8()?;
        let size = match first {
            0..=250 => return Ok(first.into()),
            252 => 2,
            253 => 3,
            254 => 8,
            _ => return Err(unexpected()),
        };
        self.need(size)?;
        Ok(self.0.get_uint_le(size))
    }

    fn text(&mut self) -> Result<Bytes> {
        let len = self.number()?;
        self.take(usize::try_from(len).map_err(|_| unexpected())?)
    }

    /// Up to a zero byte, or to the end.
    fn until_zero(&mut self) -> Bytes {
        let end = self.0.iter().position(|b| *b == 0).unwrap_or(self.0.len());
        let found = self.0.split_to(end);
        if !self.0.is_empty() {
            self.0.advance(1);
        }
        found
    }
}

fn string(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

fn unexpected() -> DbError {
    DbError::new("The server sent an answer that does not belong here. Is it a MySQL server?")
}

fn login(message: &str) -> DbError {
    DbError { message: message.into(), login: true, ..Default::default() }
}

/// Reads an error packet: its number and what it says.
fn server_error(packet: Bytes, sql: &str) -> (u16, DbError) {
    let mut r = Reader(packet);
    let _ = r.u8();
    let code = r.u16().unwrap_or_default();
    if r.0.first() == Some(&b'#') {
        r.0.advance(r.0.len().min(6));
    }
    let message = string(&r.0);
    let offset = place(code, &message, sql);
    // Access denied, also for a plugin of the system.
    let login = matches!(code, 1045 | 1698 | 1862);
    (code, DbError { message, offset, login, ..Default::default() })
}

/// Where in the SQL an error is; the server says it only in words.
fn place(code: u16, message: &str, sql: &str) -> Option<usize> {
    if matches!(code, 1064 | 1149) {
        let (before, line) = message.rsplit_once("' at line ")?;
        let near = before.split_once("near '").map(|n| n.1).unwrap_or_default();
        if near.is_empty() {
            return Some(sql.trim_end().len());
        }
        let line: usize = line.trim().parse().ok()?;
        let start = match line.checked_sub(2) {
            Some(n) => sql.match_indices('\n').nth(n).map(|m| m.0 + 1)?,
            None => 0,
        };
        return Some(sql[start..].find(near).map_or(start, |at| start + at));
    }
    // Unknown column, table, function: 'shop.name'
    if matches!(code, 1052 | 1054 | 1109 | 1146 | 1305 | 1630) {
        let full = message.split(['\'', ' ']).find(|p| message.contains(&format!("'{p}'")) || p.contains('.'))?;
        let name = full.rsplit('.').next()?;
        let same = |text: &str| text.eq_ignore_ascii_case(name) || unquote(text).eq_ignore_ascii_case(name);
        let is_name = |k| matches!(k, TokenKind::Word | TokenKind::Quoted | TokenKind::String);
        return tokenize(sql, KIND).iter().find(|t| is_name(t.kind) && same(t.text(sql))).map(|t| t.start);
    }
    None
}

/// The password, mixed with what the server sent.
fn native_password(password: &[u8], salt: &[u8]) -> Vec<u8> {
    let once = Sha1::digest(password);
    let twice = Sha1::digest(once);
    let mixed = Sha1::new().chain_update(salt).chain_update(twice).finalize();
    once.iter().zip(mixed).map(|(a, b)| a ^ b).collect()
}

fn sha2_password(password: &[u8], salt: &[u8]) -> Vec<u8> {
    let once = Sha256::digest(password);
    let twice = Sha256::digest(once);
    let mixed = Sha256::new().chain_update(twice).chain_update(salt).finalize();
    once.iter().zip(mixed).map(|(a, b)| a ^ b).collect()
}

/// MariaDB's "ed25519": like the signature of that name, but the password
/// stands in the place of the key.
fn ed25519_password(password: &[u8], salt: &[u8]) -> Vec<u8> {
    let secret = ExpandedSecretKey::from_bytes(&Sha512::digest(password).into());
    raw_sign::<Sha512>(&secret, salt, &VerifyingKey::from(&secret)).to_bytes().to_vec()
}

/// MariaDB's "parsec": the server says how the key is made of the password,
/// and both sides add a random part to what is signed.
fn parsec_password(password: &[u8], salt: &[u8], how: &[u8], own: [u8; 32]) -> Option<Vec<u8>> {
    let [b'P', times @ 0..=10, key_salt @ ..] = how else { return None };
    let mut key = [0; 32];
    pbkdf2::pbkdf2_hmac::<Sha512>(password, key_salt, 1024 << times, &mut key);
    let signed = SigningKey::from_bytes(&key).sign(&[salt, &own].concat());
    Some([&own[..], &signed.to_bytes()].concat())
}

/// For connections without encryption: only the server can read it.
fn sealed_password(password: &[u8], salt: &[u8], key: &[u8]) -> Option<Vec<u8>> {
    let key = rsa::PublicKey::from_public_key_pem(std::str::from_utf8(key).ok()?.trim()).ok()?;
    let ended = password.iter().chain([&0]);
    let mixed: Vec<u8> = ended.zip(salt.iter().cycle()).map(|(a, b)| a ^ b).collect();
    key.oaep_encrypt::<Sha1>(&mixed).ok()
}

/// The first message of the server.
struct Greeting {
    id: u32,
    salt: Vec<u8>,
    can: u32,
    plugin: String,
    maria: bool,
}

impl Greeting {
    fn read(packet: Bytes) -> Result<Greeting> {
        let mut r = Reader(packet);
        if r.u8()? != 10 {
            return Err(unexpected());
        }
        let maria = string(&r.until_zero()).contains("MariaDB");
        r.need(4)?;
        let id = r.0.get_u32_le();
        let mut salt = r.take(8)?.to_vec();
        r.u8()?;
        let mut can = u32::from(r.u16()?);
        r.take(3)?;
        can |= u32::from(r.u16()?) << 16;
        let len = usize::from(r.u8()?);
        r.take(10)?;
        salt.extend(r.take(len.saturating_sub(8).max(13).min(r.0.len()))?);
        // It ends with a zero byte.
        salt.truncate(20);
        let plugin = string(&r.until_zero());
        if can & PROTOCOL_41 == 0 || can & SECURE == 0 {
            return Err(DbError::new("This server is too old: MySQL 5.5 or newer is needed."));
        }
        Ok(Greeting { id, salt, can, plugin, maria })
    }
}

/// Reads one packet from a connection that is not set up yet.
async fn first_packet(socket: &mut TcpStream) -> std::io::Result<Bytes> {
    let len = socket.read_u32_le().await? & 0xFF_FFFF;
    let mut body = vec![0; len.min(64 * 1024) as usize];
    socket.read_exact(&mut body).await?;
    Ok(body.into())
}

impl Client {
    /// Connects to the database, or without one to the server.
    pub async fn open(c: &Connection) -> Result<Client> {
        if c.user.trim().is_empty() {
            return Err(login("The user name is missing."));
        }
        let connect = async {
            let mut client = Client::connect(c).await?;
            client.set_up().await?;
            Ok(client)
        };
        timeout(CONNECT * 2, connect).await.unwrap_or_else(|_| Err(DbError::new("The server does not answer.")))
    }

    async fn connect(c: &Connection) -> Result<Client> {
        let (host, port) = address(&c.server, 3306);
        let mut socket = match timeout(CONNECT, TcpStream::connect((host.as_str(), port))).await {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => {
                return Err(DbError::new(format!("The server {host} cannot be reached on port {port}: {e}")));
            }
            Err(_) => return Err(DbError::new(format!("The server {host} does not answer on port {port}."))),
        };
        let io = |e: std::io::Error| DbError::new(format!("The connection to the server was lost: {e}"));
        let _ = socket.set_nodelay(true);
        let packet = first_packet(&mut socket).await.map_err(io)?;
        if packet.first() == Some(&0xFF) {
            // Too many connections, or this computer may not connect.
            return Err(server_error(packet, "").1);
        }
        let greeting = Greeting::read(packet)?;
        let wanted = FOUND_ROWS
            | LONG_FLAG
            | WITH_DATABASE
            | PROTOCOL_41
            | TLS
            | TRANSACTIONS
            | SECURE
            | MULTI_RESULTS
            | PLUGIN_AUTH;
        let mut can = wanted & greeting.can;
        if c.database.is_empty() {
            can &= !WITH_DATABASE;
        }
        let mut hello = BytesMut::new();
        hello.put_u32_le(can);
        hello.put_u32_le(1 << 30);
        // utf8mb4
        hello.put_u8(45);
        hello.put_bytes(0, 23);
        let encrypted = can & TLS != 0;
        let mut number = 1;
        let stream: Box<dyn Stream> = if encrypted {
            let mut request = BytesMut::new();
            request.put_uint_le(hello.len() as u64, 3);
            request.put_u8(number);
            request.put_slice(&hello);
            socket.write_all(&request).await.map_err(io)?;
            number += 1;
            let connector = native_tls::TlsConnector::builder()
                .danger_accept_invalid_certs(c.trust_certificate)
                .danger_accept_invalid_hostnames(c.trust_certificate)
                .build()
                .map_err(|e| DbError::new(e.to_string()))?;
            let tls = tokio_native_tls::TlsConnector::from(connector).connect(&host, socket).await;
            Box::new(tls.map_err(|e| {
                let hint = if c.trust_certificate {
                    "The encrypted connection could not be set up."
                } else {
                    "The server's certificate could not be verified. If you know this server, turn on \"Trust \
                     the server's certificate\" in the connection."
                };
                DbError::new(format!("{hint}\n{e}"))
            })?)
        } else {
            Box::new(socket)
        };
        let mut client = Client {
            stream,
            input: BytesMut::with_capacity(64 * 1024),
            connection: c.clone(),
            id: greeting.id,
            number,
            max_packet: usize::MAX,
            mode: String::new(),
            maria: greeting.maria,
            dead: false,
            in_transaction: false,
            unsure: false,
            used: Instant::now(),
            stop: Arc::default(),
            stopping: None,
            enough: None,
        };
        client.sign_in(hello, can, greeting, encrypted).await?;
        Ok(client)
    }

    async fn sign_in(&mut self, mut hello: BytesMut, can: u32, greeting: Greeting, encrypted: bool) -> Result<()> {
        let password = self.connection.password.clone().into_bytes();
        let Greeting { mut salt, mut plugin, .. } = greeting;
        let proof = |plugin: &str, salt: &[u8]| -> Option<Vec<u8>> {
            Some(match plugin {
                "mysql_native_password" | "" if password.is_empty() => Vec::new(),
                "mysql_native_password" | "" => native_password(&password, salt),
                "caching_sha2_password" if password.is_empty() => Vec::new(),
                "caching_sha2_password" => sha2_password(&password, salt),
                // The password itself; never for all to read.
                "mysql_clear_password" | "sha256_password" if encrypted => [&password[..], &[0]].concat(),
                "sha256_password" if password.is_empty() => vec![0],
                // Asks for the server's key.
                "sha256_password" => vec![1],
                "client_ed25519" => ed25519_password(&password, salt),
                // Asks how the key is made.
                "parsec" => Vec::new(),
                _ => return None,
            })
        };
        let first = match proof(&plugin, &salt) {
            Some(p) => p,
            // The server will name the one that the login uses.
            None => {
                plugin = "mysql_native_password".into();
                native_password(&password, &salt)
            }
        };
        hello.put_slice(self.connection.user.trim().as_bytes());
        hello.put_u8(0);
        hello.put_u8(first.len().min(255) as u8);
        hello.put_slice(&first[..first.len().min(255)]);
        if can & WITH_DATABASE != 0 {
            hello.put_slice(self.connection.database.as_bytes());
            hello.put_u8(0);
        }
        if can & PLUGIN_AUTH != 0 {
            hello.put_slice(plugin.as_bytes());
            hello.put_u8(0);
        }
        self.send(&hello).await?;
        loop {
            let packet = self.packet().await?;
            let body = packet.slice(1.min(packet.len())..);
            match packet.first() {
                Some(0) => return self.ok(packet).map(|_| ()),
                Some(0xFF) => {
                    let mut e = server_error(packet, "").1;
                    if password.is_empty() && e.login {
                        e.message.push_str("\nThe password is missing.");
                    }
                    return Err(e);
                }
                // The login uses another way to sign in.
                Some(0xFE) => {
                    let mut r = Reader(body);
                    plugin = string(&r.until_zero());
                    salt = r.0.to_vec();
                    salt.truncate(if matches!(&*plugin, "client_ed25519" | "parsec") { 32 } else { 20 });
                    let Some(p) = proof(&plugin, &salt) else {
                        return Err(DbError::new(format!(
                            "This login signs in with \"{plugin}\", which is not supported{}.",
                            if encrypted { "" } else { " without encryption" }
                        )));
                    };
                    self.send(&p).await?;
                }
                Some(1) => match (&*plugin, &body[..]) {
                    ("parsec", how) => {
                        let signed = parsec_password(&password, &salt, how, rand::random()).ok_or_else(unexpected)?;
                        self.send(&signed).await?;
                    }
                    // The server knew the password already.
                    ("caching_sha2_password", [3]) => {}
                    ("caching_sha2_password", [4]) if encrypted => {
                        self.send(&[&password[..], &[0]].concat()).await?;
                    }
                    ("caching_sha2_password", [4]) if !self.connection.trust_certificate => {
                        return Err(DbError::new(
                            "The server has no encryption, so nobody can tell whether it is the right one that gets \
                             the password. If you know this server, turn on \"Trust the server's certificate\" in \
                             the connection.",
                        ));
                    }
                    ("caching_sha2_password", [4]) => self.send(&[2]).await?,
                    // The server's key.
                    ("caching_sha2_password" | "sha256_password", key) if !encrypted => {
                        if !self.connection.trust_certificate {
                            return Err(DbError::new("The server has no encryption for the password."));
                        }
                        let sealed = sealed_password(&password, &salt, key).ok_or_else(unexpected)?;
                        self.send(&sealed).await?;
                    }
                    _ => return Err(unexpected()),
                },
                _ => return Err(unexpected()),
            }
        }
    }

    async fn set_up(&mut self) -> Result<()> {
        self.batch("SET NAMES utf8mb4").await?;
        let row = self.read("SELECT @@sql_mode, @@max_allowed_packet", &[]).await?.pop().unwrap_or_default();
        let [mode, max] = &row[..] else { return Err(unexpected()) };
        if let Value::Int(max) = max {
            self.max_packet = usize::try_from(*max).unwrap_or(usize::MAX);
        }
        // With these a text would mean something else than the window shows.
        let old = mode.to_text().into_owned();
        // MariaDB's names of other products bring ANSI_QUOTES with them.
        let keep = |m: &&str| {
            let quotes = ["ANSI_QUOTES", "ANSI", "ORACLE", "MSSQL", "POSTGRESQL", "DB2", "MAXDB"];
            !m.is_empty() && *m != "NO_BACKSLASH_ESCAPES" && !quotes.contains(m)
        };
        self.mode = old.split(',').filter(keep).collect::<Vec<_>>().join(",");
        if self.mode != old {
            let set = format!("SET SESSION sql_mode = {}", text(&self.mode));
            self.batch(&set).await?;
        }
        if self.connection.read_only {
            self.batch("SET SESSION TRANSACTION READ ONLY").await?;
        }
        Ok(())
    }

    fn lost(&mut self, why: impl std::fmt::Display) -> DbError {
        self.dead = true;
        DbError::new(format!("The connection to the server was lost: {why}"))
    }

    async fn send(&mut self, message: &[u8]) -> Result<()> {
        let mut rest = message;
        loop {
            let (now, later) = rest.split_at(rest.len().min(PACKET));
            let mut head = (now.len() as u32).to_le_bytes();
            head[3] = self.number;
            self.number = self.number.wrapping_add(1);
            let sent = async {
                if now.len() < 16 * 1024 {
                    self.stream.write_all(&[&head[..], now].concat()).await
                } else {
                    self.stream.write_all(&head).await?;
                    self.stream.write_all(now).await
                }
            };
            sent.await.map_err(|e| self.lost(e))?;
            rest = later;
            if now.len() < PACKET {
                break;
            }
        }
        self.stream.flush().await.map_err(|e| self.lost(e))
    }

    /// The next message, put together from its packets.
    async fn packet(&mut self) -> Result<Bytes> {
        let mut parts = BytesMut::new();
        loop {
            while self.input.len() < 4 {
                self.fill(4).await?;
            }
            let head = u32::from_le_bytes([self.input[0], self.input[1], self.input[2], self.input[3]]);
            let len = (head & 0xFF_FFFF) as usize;
            while self.input.len() < 4 + len {
                self.fill(4 + len).await?;
            }
            self.input.advance(4);
            self.number = (head >> 24) as u8;
            self.number = self.number.wrapping_add(1);
            let body = self.input.split_to(len);
            if parts.is_empty() && len < PACKET {
                return Ok(body.freeze());
            }
            parts.unsplit(body);
            if len < PACKET {
                return Ok(parts.freeze());
            }
        }
    }

    async fn fill(&mut self, wanted: usize) -> Result<()> {
        self.input.reserve(wanted.saturating_sub(self.input.len()).max(64 * 1024));
        let stop = self.stop.clone();
        let until = self.stopping.as_ref().map(|s| s.1);
        let enough = self.enough.filter(|_| until.is_none());
        if enough.is_some_and(|e| e <= Instant::now()) {
            self.interrupt();
            return Ok(());
        }
        let read = tokio::select! {
            n = self.stream.read_buf(&mut self.input) => n,
            () = stop.wait(), if until.is_none() => {
                self.interrupt();
                return Ok(());
            }
            () = sleep_until(enough.unwrap_or_else(Instant::now)), if enough.is_some() => return Ok(()),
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

    /// Asks the server to stop, over a connection of its own.
    fn interrupt(&mut self) {
        let id = self.id;
        let connection = Connection { database: String::new(), ..self.connection.clone() };
        let request: Pin<Box<dyn Future<Output = ()> + Send>> = Box::pin(async move {
            if let Ok(mut c) = Client::connect(&connection).await {
                let _ = c.batch(&format!("KILL QUERY {id}")).await;
                c.number = 0;
                let _ = c.send(&[QUIT]).await;
            }
        });
        let request = tokio::spawn(async move {
            let _ = timeout(STOP, request).await;
        });
        self.stopping = Some((request, Instant::now() + STOP));
    }

    /// After a stop: makes sure that it does not hit the next statement.
    /// After an error: asks whether the transaction is still open.
    pub async fn settle(&mut self) {
        self.enough = None;
        if let Some((request, _)) = self.stopping.take() {
            self.stop = Arc::default();
            let _ = timeout(STOP, request).await;
            for _ in 0..2 {
                // The first one may be the one that is stopped.
                if !self.dead && timeout(STOP, self.batch("DO 0")).await.is_err() {
                    self.dead = true;
                }
            }
            self.unsure = true;
        }
        if self.unsure && !self.dead {
            self.alive().await;
        }
    }

    pub async fn alive(&mut self) -> bool {
        let ping = async {
            self.number = 0;
            self.send(&[PING]).await?;
            let packet = self.packet().await?;
            if packet.first() == Some(&0) { self.ok(packet) } else { Err(unexpected()) }
        };
        let answered = timeout(STOP, ping).await;
        if !matches!(answered, Ok(Ok(_))) {
            self.dead = true;
        }
        self.unsure = false;
        !self.dead
    }

    fn status(&mut self, status: u16) {
        self.in_transaction = status & IN_TRANSACTION != 0;
    }

    /// Reads the packet that ends a statement; whether another result comes.
    fn ok(&mut self, packet: Bytes) -> Result<(Reply, bool)> {
        let mut r = Reader(packet);
        r.u8()?;
        let affected = r.number()?;
        r.number()?;
        let status = r.u16()?;
        self.status(status);
        Ok((Reply { affected, warnings: r.u16()? }, status & MORE_RESULTS != 0))
    }

    /// Runs a statement whose result does not matter.
    pub async fn batch(&mut self, sql: &str) -> Result<Reply> {
        self.query(sql, Want::ALL, &mut |_| Ok(())).await
    }

    /// Runs one statement and hands over its columns and rows.
    pub async fn execute(
        &mut self,
        sql: &str,
        params: &[Value],
        want: Want,
        each: &mut (dyn FnMut(Part) -> Result<()> + Send),
    ) -> Result<Reply> {
        if self.stop.is_set() {
            return Err(cancelled());
        }
        self.query(&with_values(sql, params), want, each).await
    }

    async fn query(
        &mut self,
        sql: &str,
        want: Want,
        each: &mut (dyn FnMut(Part) -> Result<()> + Send),
    ) -> Result<Reply> {
        if self.dead {
            return Err(DbError::new("The connection is closed."));
        }
        if sql.len() >= self.max_packet {
            return Err(DbError::new(format!(
                "The server takes at most {} MB at once (max_allowed_packet), and this is more.",
                self.max_packet >> 20
            )));
        }
        let mut message = Vec::with_capacity(sql.len() + 1);
        message.push(QUERY);
        message.extend_from_slice(sql.as_bytes());
        self.number = 0;
        self.send(&message).await?;
        loop {
            let packet = self.packet().await?;
            let (reply, more) = match packet.first() {
                Some(0) => self.ok(packet)?,
                Some(0xFF) => return Err(self.failed(packet, sql)),
                // LOAD DATA LOCAL: no file of this computer is given away.
                Some(0xFB) => {
                    self.send(&[]).await?;
                    continue;
                }
                Some(_) => match self.rows(packet, sql, want, each).await? {
                    Some(end) => end,
                    // Stopped, as there were enough rows.
                    None => return Ok(Reply::default()),
                },
                None => return Err(self.lost(unexpected())),
            };
            if !more {
                return Ok(reply);
            }
        }
    }

    fn failed(&mut self, packet: Bytes, sql: &str) -> DbError {
        self.unsure = true;
        let (code, e) = server_error(packet, sql);
        // Shut down, stopped or idle for too long.
        self.dead |= matches!(code, 1053 | 1077 | 1079 | 1080 | 1152..=1161 | 1927 | 4031);
        if code == 1317 && self.stop.is_set() { cancelled() } else { e }
    }

    /// Reads one result; None when the server was stopped early.
    async fn rows(
        &mut self,
        first: Bytes,
        sql: &str,
        want: Want,
        each: &mut (dyn FnMut(Part) -> Result<()> + Send),
    ) -> Result<Option<(Reply, bool)>> {
        let count = Reader(first).number()? as usize;
        let mut names = Vec::with_capacity(count.min(4096));
        let mut kinds = Vec::with_capacity(count.min(4096));
        for _ in 0..count {
            let mut r = Reader(self.packet().await?);
            for _ in 0..4 {
                r.text()?;
            }
            names.push(string(&r.text()?));
            r.text()?;
            r.number()?;
            let charset = r.u16()?;
            r.take(4)?;
            kinds.push(read_as(r.u8()?, charset == 63));
        }
        let end = self.packet().await?;
        if end.first() == Some(&0xFF) {
            return Err(self.failed(end, sql));
        }
        let give = |c: &mut Client, r: Result<()>| {
            // What comes after is of no use; it is not worth waiting for.
            c.dead |= r.is_err();
            r
        };
        let r = each(Part::Columns(names));
        give(self, r)?;
        let mut rows = 0;
        loop {
            let packet = self.packet().await?;
            let more = want.rows > 0 && rows > want.rows;
            match packet.first() {
                Some(0xFE) if packet.len() < 9 => {
                    let mut r = Reader(packet);
                    r.u8()?;
                    let warnings = r.u16()?;
                    let status = r.u16()?;
                    self.status(status);
                    self.enough = None;
                    let r = each(Part::End(more));
                    give(self, r)?;
                    return Ok(Some((Reply { affected: 0, warnings }, status & MORE_RESULTS != 0)));
                }
                Some(0xFF) => {
                    let e = self.failed(packet, sql);
                    if more && want.only_reads && !self.stop.is_set() && !self.dead {
                        let r = each(Part::End(true));
                        give(self, r)?;
                        return Ok(None);
                    }
                    return Err(e);
                }
                _ => {}
            }
            rows += 1;
            if want.rows > 0 && rows > want.rows {
                if want.only_reads && self.enough.is_none() {
                    self.enough = Some(Instant::now() + ENOUGH);
                }
                continue;
            }
            let mut r = Reader(packet);
            let mut row = Vec::with_capacity(kinds.len());
            for kind in &kinds {
                row.push(match r.0.first() {
                    Some(0xFB) => {
                        r.0.advance(1);
                        Value::Null
                    }
                    _ => value(&r.text()?, *kind, want.whole),
                });
            }
            let r = each(Part::Row(row));
            give(self, r)?;
        }
    }

    /// All rows of a query.
    pub async fn read(&mut self, sql: &str, params: &[Value]) -> Result<Vec<Vec<Value>>> {
        self.read_some(sql, params, true).await
    }

    pub async fn read_some(&mut self, sql: &str, params: &[Value], whole: bool) -> Result<Vec<Vec<Value>>> {
        let mut rows = Vec::new();
        self.execute(sql, params, Want { whole, ..Want::ALL }, &mut |p| {
            if let Part::Row(r) = p {
                rows.push(r);
            }
            Ok(())
        })
        .await?;
        Ok(rows)
    }
}

/// A name or text in single quotes.
pub fn text(s: &str) -> String {
    KIND.literal(&Value::text(s))
}

#[cfg(test)]
mod tests {
    use super::*;
    use dbm_core::value::{hex, unhex};

    #[test]
    fn values() {
        let v = |raw: &[u8], kind, binary| value(raw, read_as(kind, binary), false);
        assert_eq!(v(b"-5", 8, true), Value::Int(-5));
        assert_eq!(v(b"18446744073709551615", 8, true), Value::Decimal("18446744073709551615".into()));
        assert_eq!(v(b"1.50", 246, true), Value::Decimal("1.50".into()));
        assert_eq!(v(b"1e-7", 5, true), Value::Real(1e-7));
        assert_eq!(v(&[1, 2], 16, true), Value::Int(258));
        assert_eq!(v(&[0, 255], 252, true), Value::Blob(vec![0, 255]));
        assert_eq!(v(b"[1]", 245, true), Value::text("[1]"));
        assert_eq!(v(b"2024-01-31", 10, true), Value::text("2024-01-31"));
        assert_eq!(v("ä".as_bytes(), 253, false), Value::text("ä"));
    }

    #[test]
    fn parameters() {
        let sql = with_values(
            "UPDATE `a?` SET x = ? WHERE y = '?' AND z = ? -- ?",
            &[Value::text("it's \\ ?"), Value::Blob(vec![1])],
        );
        assert_eq!(sql, "UPDATE `a?` SET x = 'it''s \\\\ ?' WHERE y = '?' AND z = X'01' -- ?");
    }

    #[test]
    fn places() {
        let e = "You have an error in your SQL syntax; check the manual that … to use near 'FORM t' at line 2";
        assert_eq!(place(1064, e, "SELECT 1,\n* FORM t"), Some(12));
        assert_eq!(place(1064, "… near '' at line 1", "SELECT  "), Some(6));
        assert_eq!(place(1054, "Unknown column 'x.nam' in 'field list'", "SELECT x.nam FROM x"), Some(9));
        assert_eq!(place(1054, "Unknown column 'nam' in 'field list'", "SELECT `nam` FROM x"), Some(7));
        assert_eq!(place(1146, "Table 'db.nope' doesn't exist", "SELECT 1 FROM nope"), Some(14));
        assert_eq!(place(1305, "FUNCTION db.nope does not exist", "SELECT nope()"), Some(7));
        assert_eq!(place(1062, "Duplicate entry '1' for key 'a.b'", "INSERT"), None);
    }

    #[test]
    fn passwords() {
        // Known answers, computed with PyMySQL.
        let salt: Vec<u8> = (1..=20).collect();
        assert_eq!(hex(&native_password(b"secret", &salt)), "B32BB3A583E1340C0A1108D58B1BE49781AD8C2F");
        assert_eq!(
            hex(&sha2_password(b"secret", &salt)),
            "746EBE205D56A0707ACB3E796E834E0DD7B1D61743B26BD5202C7A623230C7C9"
        );
        // What MariaDB 12.3 keeps for the password "a" fits to what is signed.
        let fits = |public: &str, text: &[u8], signed: &[u8]| {
            let key = VerifyingKey::try_from(&unhex(public).unwrap()[..]).unwrap();
            key.verify_strict(text, &signed.try_into().unwrap()).unwrap();
        };
        let salt = [7; 32];
        let public = "1AF4668BDBA78058C90FDB0A8DAABF4F708BD4B98ED822E9CF9238DA09C1EC48";
        fits(public, &salt, &ed25519_password(b"a", &salt));
        let how = [&[b'P', 0][..], &unhex("9AA6469B5F7B7907395D9F7A8EBFC656BCE2").unwrap()].concat();
        let answer = parsec_password(b"a", &salt, &how, [9; 32]).unwrap();
        let public = "7390BE3FEC6DF55F869736D374EB3DD4E8D32804DAE5EF6B8CF0D520A8D6E7A7";
        fits(public, &[salt, [9; 32]].concat(), &answer[32..]);
        assert_eq!(parsec_password(b"a", &salt, b"X", [9; 32]), None);
    }
}
