//! Connection strings: `Server=…;Database=…`, URLs, JDBC, what Oracle's
//! tools write, or a file's path.

use crate::{Connection, DbKind};
use std::path::PathBuf;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Parsed {
    pub connection: Connection,
    /// Settings that have no effect here, by name.
    pub unused: Vec<String>,
}

/// Reads a connection string. `kind` is what is chosen; the text itself
/// decides when it is clear.
pub fn parse(text: &str, kind: DbKind) -> Result<Parsed, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("Enter a connection string.".into());
    }
    let mut p = Parsed { connection: Connection { kind, ..Default::default() }, unused: Vec::new() };
    let lower = text.to_ascii_lowercase();
    // ASCII, so the positions are the same in both.
    let (text, lower) = match lower.strip_prefix("jdbc:") {
        Some(_) => (&text[5..], &lower[5..]),
        None => (text, &lower[..]),
    };
    if let Some(rest) = ["sqlite:", "file:"].iter().find_map(|s| lower.starts_with(s).then(|| &text[s.len()..])) {
        file_url(&mut p, rest)?;
        return Ok(p);
    }
    if let Some(rest) =
        ["oracle:thin:", "oracle:oci:"].iter().find_map(|s| lower.starts_with(s).then(|| &text[s.len()..]))
    {
        p.connection.kind = DbKind::Oracle;
        login_at(&mut p, rest)?;
        return Ok(p);
    }
    // user/password@host:1521/service, or a description in brackets.
    let descriptor = lower.starts_with("(description");
    if kind == DbKind::Oracle && !text.contains("://") && (descriptor || !text.contains('=') || text.contains("@(")) {
        login_at(&mut p, text)?;
        return Ok(p);
    }
    if let Some((scheme, rest)) = text.split_once("://").filter(|(s, _)| s.bytes().all(|b| b.is_ascii_alphanumeric())) {
        p.connection.kind = match scheme.to_ascii_lowercase().as_str() {
            "sqlserver" | "mssql" => DbKind::SqlServer,
            "postgres" | "postgresql" => DbKind::Postgres,
            "mysql" | "mariadb" => DbKind::MySql,
            "oracle" => DbKind::Oracle,
            other => return Err(format!("\"{other}://\" is not a known database type.")),
        };
        url(&mut p, scheme, rest)?;
        return Ok(p);
    }
    let is_path = !text.contains('=') || std::path::Path::new(text).is_file();
    if is_path {
        if kind == DbKind::Sqlite || is_file(text) {
            p.connection.kind = DbKind::Sqlite;
            p.connection.path = PathBuf::from(text.trim_matches('"'));
            return Ok(p);
        }
        return Err("This is not a connection string. It looks like: Server=name;Database=name;…".into());
    }
    let words = ["host=", "hostaddr=", "dbname="].iter().any(|k| lower.contains(k)) && !text.contains(';');
    let pairs = match words.then(|| spaced(text)).flatten() {
        Some(pairs) => pairs,
        None => pairs(text)?,
    };
    p.connection.kind = kind_of(&pairs, kind);
    for (key, value) in pairs {
        set(&mut p, &key, value)?;
    }
    if matches!(p.connection.kind, DbKind::Postgres | DbKind::MySql) {
        with_colon(&mut p.connection);
    }
    if p.connection.kind == DbKind::Oracle && !p.connection.server.is_empty() {
        let address = std::mem::take(&mut p.connection.server);
        let service = std::mem::take(&mut p.connection.database);
        oracle_address(&mut p.connection, &address.replace(',', ":"))?;
        if p.connection.database.is_empty() {
            p.connection.database = service;
        }
    }
    Ok(p)
}

/// `box,5432`, as it is collected here, the way PostgreSQL and MySQL write it.
fn with_colon(c: &mut Connection) {
    if let Some((host, port)) = c.server.rsplit_once(',') {
        let host = if host.contains(':') && !host.starts_with('[') { format!("[{host}]") } else { host.to_string() };
        c.server = format!("{}:{port}", if host.is_empty() { "localhost" } else { &host });
    }
}

/// `host=box dbname=shop password='a b'`, as libpq has it; None if it is not
/// that.
fn spaced(text: &str) -> Option<Vec<(String, String)>> {
    let mut out = Vec::new();
    let mut chars = text.chars().peekable();
    loop {
        while chars.next_if(|c| c.is_whitespace()).is_some() {}
        if chars.peek().is_none() {
            return Some(out);
        }
        let mut key = String::new();
        loop {
            match chars.next()? {
                '=' => break,
                c => key.push(c),
            }
        }
        if key.trim().contains(char::is_whitespace) {
            return None;
        }
        while chars.next_if(|c| c.is_whitespace()).is_some() {}
        let quoted = chars.next_if_eq(&'\'').is_some();
        let mut value = String::new();
        loop {
            match chars.next() {
                Some('\\') => value.push(chars.next()?),
                Some('\'') if quoted => break,
                Some(c) if !quoted && c.is_whitespace() => break,
                Some(c) => value.push(c),
                None if quoted => return None,
                None => break,
            }
        }
        out.push((key.trim().to_string(), value));
    }
}

/// `user/password@address`, as in SQL*Plus and JDBC.
fn login_at(p: &mut Parsed, text: &str) -> Result<(), String> {
    // The password may hold an @, the address does not.
    let (login, address) = text.rsplit_once('@').unwrap_or(("", text));
    let (user, password) = login.split_once('/').unwrap_or((login, ""));
    p.connection.user = user.to_string();
    p.connection.password = password.trim_matches('"').to_string();
    oracle_address(&mut p.connection, address)
}

/// `//host:1521/service`, `host:1521:SID` or `(DESCRIPTION=…)`.
fn oracle_address(c: &mut Connection, text: &str) -> Result<(), String> {
    let text = text.trim();
    if text.starts_with('(') {
        // ASCII, so the positions are the same in both.
        let lower = text.to_ascii_lowercase();
        let value = |name: &str| {
            lower.match_indices(name).find_map(|(at, _)| {
                let before = lower[..at].trim_end().ends_with('(');
                let rest = text[at + name.len()..].trim_start().strip_prefix('=').filter(|_| before)?;
                Some(rest.split(')').next()?.trim().to_string())
            })
        };
        if value("protocol").is_some_and(|p| !p.eq_ignore_ascii_case("tcp")) {
            return Err("Only connections over TCP are supported for Oracle.".into());
        }
        let host = value("host").ok_or("The description has no HOST.")?;
        c.server = value("port").map_or(host.clone(), |port| format!("{host}:{port}"));
        c.database = value("service_name").or_else(|| value("sid")).unwrap_or_default();
        return Ok(());
    }
    let text = match text.split_once("://") {
        Some((p, rest)) if p.eq_ignore_ascii_case("tcp") => rest,
        Some((p, _)) => return Err(format!("Oracle connections over {p} are not supported.")),
        None => text.trim_start_matches('/'),
    };
    let (address, service) = match text.split_once('/') {
        Some(parts) => parts,
        // host:port:SID
        None => match text.match_indices(':').nth(1).filter(|_| !text.starts_with('[')) {
            Some((at, _)) => (&text[..at], &text[at + 1..]),
            None => (text, ""),
        },
    };
    // "service:dedicated" and what may follow is not needed.
    let service = service.split(['?', ':', '/']).next().unwrap_or_default();
    (c.server, c.database) = (address.to_string(), service.to_string());
    if c.server.is_empty() {
        return Err("This is not a connection string. It looks like: user@host:1521/service".into());
    }
    Ok(())
}

/// Whether this names a file and not a server.
fn is_file(value: &str) -> bool {
    let v = value.trim_matches('"').to_ascii_lowercase();
    let drive = v.as_bytes().get(1) == Some(&b':') && v.as_bytes()[0].is_ascii_alphabetic();
    let ending =
        v.rsplit_once('.').is_some_and(|(_, e)| ["db", "db3", "sqlite", "sqlite3", "s3db", "sl3"].contains(&e));
    drive || ending || v.starts_with('/')
}

fn kind_of(pairs: &[(String, String)], chosen: DbKind) -> DbKind {
    let has = |names: &[&str]| pairs.iter().any(|(k, _)| names.contains(&k.to_ascii_lowercase().as_str()));
    let source = pairs.iter().find(|(k, _)| ["data source", "datasource"].contains(&k.to_ascii_lowercase().as_str()));
    if has(&["filename"]) || source.is_some_and(|(_, v)| is_file(v)) {
        DbKind::Sqlite
    } else if chosen != DbKind::Oracle && has(&["server"]) && has(&["port", "sslmode"]) {
        // SQL Server has the port in the server's name.
        DbKind::MySql
    } else if has(&["host", "hostaddr", "dbname"]) && chosen != DbKind::MySql {
        DbKind::Postgres
    } else if chosen.is_server() || source.is_none() && !has(&["server", "address", "addr", "network address"]) {
        chosen
    } else {
        DbKind::SqlServer
    }
}

/// `key=value;…`. A value may be in quotes, or in braces as in ODBC.
fn pairs(text: &str) -> Result<Vec<(String, String)>, String> {
    let mut out = Vec::new();
    let mut rest = text.trim_start_matches(|c: char| c == ';' || c.is_whitespace());
    while !rest.is_empty() {
        let part = rest.split(';').next().unwrap_or_default();
        let Some((key, _)) = part.split_once('=') else {
            return Err(format!("\"{}\" has no value.", part.trim()));
        };
        let after = rest[key.len() + 1..].trim_start();
        let quoted = match after.chars().next() {
            Some(q @ ('"' | '\'')) => {
                Some(quoted(&after[1..], q).ok_or_else(|| format!("The value of {} has no closing {q}.", key.trim()))?)
            }
            Some('{') => quoted(&after[1..], '}'),
            _ => None,
        };
        let (value, left) = match quoted {
            Some((v, left)) => {
                let left = left.trim_start();
                if !left.is_empty() && !left.starts_with(';') {
                    return Err(format!("There is something after the closing quote of {}.", key.trim()));
                }
                (v, left)
            }
            None => {
                let end = after.find(';').unwrap_or(after.len());
                (after[..end].trim_end().to_string(), &after[end..])
            }
        };
        out.push((key.trim().to_string(), value));
        rest = left.trim_start_matches(|c: char| c == ';' || c.is_whitespace());
    }
    Ok(out)
}

/// The text up to the closing quote, which is written twice inside.
fn quoted(text: &str, quote: char) -> Option<(String, &str)> {
    let mut out = String::new();
    let mut chars = text.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if c != quote || chars.next_if(|(_, c)| *c == quote).is_some() {
            out.push(c);
        } else {
            return Some((out, &text[i + 1..]));
        }
    }
    None
}

fn yes(value: &str) -> bool {
    ["true", "yes", "1", "sspi", "mandatory"].contains(&value.trim().to_ascii_lowercase().as_str())
}

fn set(p: &mut Parsed, key: &str, value: String) -> Result<(), String> {
    let c = &mut p.connection;
    let file = c.kind == DbKind::Sqlite;
    // "User ID", "user_id" and "UserId" are the same.
    let name: String = key.chars().filter(|c| c.is_alphanumeric()).collect::<String>().to_ascii_lowercase();
    match name.as_str() {
        "datasource" | "filename" | "database" if file => c.path = PathBuf::from(value),
        "mode" if file => c.read_only = ["readonly", "ro"].contains(&value.to_ascii_lowercase().as_str()),
        "readonly" if file => c.read_only = yes(&value),
        "server" | "datasource" | "address" | "addr" | "networkaddress" | "host" | "hostaddr" | "servername"
            if !file =>
        {
            // A port may have been given before.
            c.server = if c.server.starts_with(',') { value + &c.server } else { value };
        }
        "port" | "portnumber" if !file => c.server = format!("{},{value}", c.server),
        "instancename" if !file => {
            let (host, port) = c.server.split_once(',').unwrap_or((&c.server, ""));
            // A port says which instance it is.
            if port.is_empty() {
                c.server = format!("{host}\\{value}");
            }
        }
        "servicename" | "sid" if c.kind == DbKind::Oracle => c.database = value,
        "database" | "initialcatalog" | "dbname" | "databasename" if !file => c.database = value,
        "userid" | "uid" | "user" | "username" if !file => c.user = value,
        "password" | "pwd" if !file => c.password = value,
        "integratedsecurity" | "trustedconnection" if !file => c.windows_login = yes(&value),
        "trustservercertificate" if !file => c.trust_certificate = yes(&value),
        // Without "verify" the certificate is not looked at.
        "sslmode" if matches!(c.kind, DbKind::Postgres | DbKind::MySql) => {
            match value.to_ascii_lowercase().replace(['-', '_', ' '], "").as_str() {
                "require" | "required" | "prefer" | "preferred" | "allow" => c.trust_certificate = true,
                "verifyca" | "verifyfull" | "verifyidentity" => c.trust_certificate = false,
                _ => p.unused.push(key.to_string()),
            }
        }
        // Always on.
        "encrypt" if !file && yes(&value) => {}
        "authentication" if !file => match value.to_ascii_lowercase().replace(' ', "").as_str() {
            "sqlpassword" | "notspecified" => {}
            "windowsauthentication" | "integrated" => c.windows_login = true,
            _ => return Err(format!("Signing in with \"{value}\" is not supported.")),
        },
        _ => p.unused.push(key.to_string()),
    }
    Ok(())
}

fn url(p: &mut Parsed, scheme: &str, rest: &str) -> Result<(), String> {
    // JDBC: sqlserver://host;name=value;…
    if let Some((address, options)) = rest.split_once(';') {
        p.connection.server = with_comma(address.trim_end_matches('/'));
        for (key, value) in pairs(options)? {
            set(p, &key, value)?;
        }
        return Ok(());
    }
    let (rest, options) = rest.split_once('?').unwrap_or((rest, ""));
    let (login, rest) = rest.rsplit_once('@').unwrap_or(("", rest));
    let (address, path) = rest.split_once('/').unwrap_or((rest, ""));
    let (user, password) = login.split_once(':').unwrap_or((login, ""));
    let c = &mut p.connection;
    c.user = decode(user);
    c.password = decode(password);
    let address = decode(address);
    c.server = if c.kind == DbKind::Oracle { address } else { with_comma(&address) };
    if matches!(c.kind, DbKind::Postgres | DbKind::MySql) {
        with_colon(c);
    }
    let path = decode(path.trim_end_matches('/'));
    if scheme.eq_ignore_ascii_case("sqlserver") && !path.is_empty() {
        let (host, port) = c.server.split_once(',').unwrap_or((&c.server, ""));
        if port.is_empty() {
            c.server = format!("{host}\\{path}");
        }
    } else {
        c.database = path;
    }
    for option in options.split('&').filter(|o| !o.is_empty()) {
        let (key, value) = option.split_once('=').unwrap_or((option, ""));
        set(p, &decode(&key.replace('+', " ")), decode(&value.replace('+', " ")))?;
    }
    Ok(())
}

/// `host:1433` as SQL Server writes it.
fn with_comma(address: &str) -> String {
    match address.rsplit_once(':') {
        Some((host, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => format!("{host},{port}"),
        _ => address.to_string(),
    }
}

fn file_url(p: &mut Parsed, rest: &str) -> Result<(), String> {
    let (path, options) = rest.split_once('?').unwrap_or((rest, ""));
    let path = decode(path.strip_prefix("//").unwrap_or(path));
    // "/C:/x" and "//x" have one slash too many.
    let extra = path.starts_with("//") || path.starts_with('/') && path.as_bytes().get(2) == Some(&b':');
    p.connection.kind = DbKind::Sqlite;
    p.connection.path = PathBuf::from(if extra { &path[1..] } else { &path });
    for option in options.split('&').filter(|o| !o.is_empty()) {
        let (key, value) = option.split_once('=').unwrap_or((option, ""));
        set(p, key, decode(value))?;
    }
    Ok(())
}

/// `%40` is `@`.
fn decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = bytes.get(i + 1..i + 3).filter(|h| bytes[i] == b'%' && h.iter().all(u8::is_ascii_hexdigit));
        match hex.and_then(|h| u8::from_str_radix(std::str::from_utf8(h).ok()?, 16).ok()) {
            Some(b) => {
                out.push(b);
                i += 3;
            }
            None => {
                out.push(bytes[i]);
                i += 1;
            }
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| text.to_string())
}

/// The connection string of a connection, without its password.
pub fn write(c: &Connection) -> String {
    let mut parts: Vec<(&str, String)> = Vec::new();
    if c.kind == DbKind::Sqlite {
        if c.path.as_os_str().is_empty() {
            return String::new();
        }
        parts.push(("Data Source", c.path.display().to_string()));
        if c.read_only {
            parts.push(("Mode", "ReadOnly".into()));
        }
    } else if c.kind == DbKind::Oracle {
        if c.server.is_empty() {
            return String::new();
        }
        let service = if c.database.is_empty() { String::new() } else { format!("/{}", c.database) };
        parts.push(("Data Source", format!("{}{service}", c.server)));
        if !c.user.is_empty() {
            parts.push(("User Id", c.user.clone()));
        }
    } else if matches!(c.kind, DbKind::Postgres | DbKind::MySql) {
        let mysql = c.kind == DbKind::MySql;
        if c.server.is_empty() {
            return String::new();
        }
        let port = c.server.rsplit_once(':').filter(|(h, p)| {
            !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) && (!h.contains(':') || h.ends_with(']'))
        });
        let (host, port) = port.unwrap_or((&c.server, ""));
        parts.push((if mysql { "Server" } else { "Host" }, host.to_string()));
        for (name, value) in
            [("Port", port), ("Database", &c.database), (if mysql { "Uid" } else { "Username" }, &c.user)]
        {
            if !value.is_empty() {
                parts.push((name, value.to_string()));
            }
        }
        match () {
            () if mysql => {
                parts.push(("SslMode", if c.trust_certificate { "Required" } else { "VerifyFull" }.into()));
            }
            () if c.trust_certificate => parts.push(("Trust Server Certificate", "true".into())),
            () => {}
        }
    } else {
        if c.server.is_empty() {
            return String::new();
        }
        parts.push(("Server", c.server.clone()));
        if !c.database.is_empty() {
            parts.push(("Database", c.database.clone()));
        }
        if c.windows_login {
            parts.push(("Integrated Security", "True".into()));
        } else if !c.user.is_empty() {
            parts.push(("User Id", c.user.clone()));
        }
        if c.trust_certificate {
            parts.push(("TrustServerCertificate", "True".into()));
        }
    }
    let plain = |v: &str| v.trim() == v && !v.contains([';', '"', '\'']) && !v.starts_with('{');
    let value = |v: String| if plain(&v) { v } else { format!("\"{}\"", v.replace('"', "\"\"")) };
    parts.into_iter().map(|(k, v)| format!("{k}={}", value(v))).collect::<Vec<_>>().join(";")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(text: &str, kind: DbKind) -> Parsed {
        parse(text, kind).unwrap_or_else(|e| panic!("{text}: {e}"))
    }

    fn server(text: &str) -> (String, String, String, String) {
        let c = ok(text, DbKind::Sqlite).connection;
        assert_eq!(c.kind, DbKind::SqlServer, "{text}");
        (c.server, c.database, c.user, c.password)
    }

    fn four(a: &str, b: &str, c: &str, d: &str) -> (String, String, String, String) {
        (a.into(), b.into(), c.into(), d.into())
    }

    #[test]
    fn sql_server() {
        let all = four("box,1433", "shop", "sa", "a;b\"c");
        assert_eq!(server("Server=box,1433;Database=shop;User Id=sa;Password=\"a;b\"\"c\";"), all);
        assert_eq!(server("data source = box,1433 ; Initial Catalog=shop;UID=sa;pwd='a;b\"c'"), all);
        assert_eq!(
            server("Driver={ODBC Driver 18 for SQL Server};Server=box,1433;Database=shop;Uid=sa;Pwd={a;b\"c}"),
            all
        );
        assert_eq!(server("jdbc:sqlserver://box:1433;databaseName=shop;user=sa;password={a;b\"c}"), all);
        assert_eq!(server("mssql://sa:a%3Bb%22c@box:1433/shop"), all);
        assert_eq!(server("sqlserver://sa:x@box/sales?database=shop"), four("box\\sales", "shop", "sa", "x"));
        assert_eq!(server("Server=box;Password=a=b==;User ID=me"), four("box", "", "me", "a=b=="));
        let p = ok(
            "Server=.\\SQLEXPRESS;Trusted_Connection=yes;TrustServerCertificate=true;Encrypt=False;App=x",
            DbKind::SqlServer,
        );
        assert!(p.connection.windows_login && p.connection.trust_certificate);
        assert_eq!(p.unused, ["Encrypt", "App"]);
    }

    #[test]
    fn sqlite() {
        let file = |text: &str| {
            let c = ok(text, DbKind::SqlServer).connection;
            assert_eq!(c.kind, DbKind::Sqlite, "{text}");
            (c.path.to_string_lossy().into_owned(), c.read_only)
        };
        let path = |p: &str, read_only| (p.to_string(), read_only);
        assert_eq!(file("Data Source=C:\\my data\\shop.db;Mode=ReadOnly"), path("C:\\my data\\shop.db", true));
        assert_eq!(file("Data Source=shop.sqlite;Read Only=True;Version=3"), path("shop.sqlite", true));
        assert_eq!(file("sqlite:///C:/x.db"), path("C:/x.db", false));
        assert_eq!(file("sqlite:////home/x.db"), path("/home/x.db", false));
        assert_eq!(file("jdbc:sqlite:C:\\x.db"), path("C:\\x.db", false));
        assert_eq!(file("file:shop%20a.db?mode=ro"), path("shop a.db", true));
        assert_eq!(file("\"C:\\my data\\x.db\""), path("C:\\my data\\x.db", false));
    }

    #[test]
    fn other_types_are_recognised() {
        let c = ok("postgres://me:pw@box:5432/shop?sslmode=require", DbKind::Sqlite).connection;
        assert_eq!((c.kind, c.database.as_str(), c.user.as_str()), (DbKind::Postgres, "shop", "me"));
        assert_eq!(ok("mysql://box/shop", DbKind::SqlServer).connection.kind, DbKind::MySql);
    }

    #[test]
    fn postgres() {
        for text in [
            "postgres://me:p%40w@box:5433/shop?sslmode=require",
            "jdbc:postgresql://box:5433/shop?user=me&password=p%40w&sslmode=prefer",
            "Host=box;Port=5433;Database=shop;Username=me;Password=p@w;Trust Server Certificate=true",
            "port=5433 host=box dbname = shop user=me password='p@w' sslmode=require",
        ] {
            for kind in [DbKind::Sqlite, DbKind::SqlServer, DbKind::Postgres] {
                let p = ok(text, kind);
                let c = p.connection;
                assert_eq!((c.kind, &*c.server, &*c.database), (DbKind::Postgres, "box:5433", "shop"), "{text}");
                assert_eq!((&*c.user, &*c.password, c.trust_certificate), ("me", "p@w", true), "{text}");
                assert!(p.unused.is_empty());
                let again = ok(&write(&c), DbKind::Sqlite).connection;
                assert_eq!(again, Connection { password: String::new(), ..c });
            }
        }
        assert_eq!(ok("host=box user=me password='a b\\'c'", DbKind::Sqlite).connection.password, "a b'c");
    }

    #[test]
    fn mysql() {
        for text in [
            "mysql://me:p%40w@box:3307/shop?ssl-mode=REQUIRED",
            "jdbc:mysql://box:3307/shop?user=me&password=p%40w&sslMode=PREFERRED",
            "Server=box;Port=3307;Database=shop;Uid=me;Pwd=p@w;SslMode=Required",
            "Driver={MySQL ODBC 8.4 Unicode Driver};Server=box;Port=3307;Database=shop;User=me;Password=p@w;SslMode=preferred",
        ] {
            for kind in [DbKind::Sqlite, DbKind::SqlServer, DbKind::MySql] {
                let c = ok(text, kind).connection;
                assert_eq!((c.kind, &*c.server, &*c.database), (DbKind::MySql, "box:3307", "shop"), "{text}");
                assert_eq!((&*c.user, &*c.password, c.trust_certificate), ("me", "p@w", true), "{text}");
                for trust_certificate in [true, false] {
                    let c = Connection { password: String::new(), trust_certificate, ..c.clone() };
                    assert_eq!(ok(&write(&c), DbKind::Sqlite).connection, c);
                }
            }
        }
    }

    #[test]
    fn mistakes() {
        for text in ["", "hello", "Server=x;hello", "Server=x;Password=\"abc", "Server=x;Pwd='a'b", "ftp://x/y"] {
            assert!(parse(text, DbKind::SqlServer).is_err(), "{text}");
        }
        assert!(parse("Server=x;Authentication=Active Directory Interactive", DbKind::SqlServer).is_err());
    }

    #[test]
    fn written_and_read_again() {
        let c = Connection {
            kind: DbKind::SqlServer,
            server: "box\\sales".into(),
            database: "a;\"b".into(),
            user: "me ".into(),
            trust_certificate: true,
            ..Default::default()
        };
        assert_eq!(ok(&write(&c), DbKind::Sqlite).connection, c);
        let secret = Connection { password: "secret".into(), ..c };
        assert!(!write(&secret).contains("secret"));
        let c = Connection { path: "C:\\a;b\\x.db".into(), read_only: true, ..Default::default() };
        assert_eq!(ok(&write(&c), DbKind::SqlServer).connection, c);
    }

    #[test]
    fn oracle() {
        for text in [
            "oracle://me:p%40w@box:1521/shop",
            "jdbc:oracle:thin:me/p@w@//box:1521/shop",
            "jdbc:oracle:thin:me/p@w@box:1521:shop",
            "me/p@w@box:1521/shop",
            "me/p@w@//box:1521/shop:dedicated",
            "me/p@w@(DESCRIPTION=(ADDRESS=(PROTOCOL=TCP)(HOST = box)(PORT=1521))(CONNECT_DATA=(SERVICE_NAME=shop)))",
            "Data Source=box:1521/shop;User Id=me;Password=p@w",
            "Data Source=(DESCRIPTION=(ADDRESS=(PROTOCOL=TCP)(HOST=box)(PORT=1521))(CONNECT_DATA=(SID=shop)));\
             User Id=me;Password=p@w",
        ] {
            let c = ok(text, DbKind::Oracle).connection;
            assert_eq!((c.kind, &*c.server, &*c.database), (DbKind::Oracle, "box:1521", "shop"), "{text}");
            assert_eq!((&*c.user, &*c.password), ("me", "p@w"), "{text}");
            let again = ok(&write(&c), DbKind::Oracle).connection;
            assert_eq!(again, Connection { password: String::new(), ..c });
        }
        assert_eq!(ok("jdbc:oracle:thin:@box:1521:x", DbKind::Sqlite).connection.kind, DbKind::Oracle);
        assert_eq!(ok("box", DbKind::Oracle).connection.server, "box");
        assert!(parse("tcps://box:2484/shop", DbKind::Oracle).is_err());
        assert_eq!(ok("Server=x;Database=y", DbKind::SqlServer).connection.kind, DbKind::SqlServer);
    }
}
