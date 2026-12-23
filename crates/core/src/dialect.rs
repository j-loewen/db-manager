use crate::value::{Value, hex, real};
use serde::{Deserialize, Serialize};

/// The database types DB Manager knows. Only SQLite has a driver so far; the
/// others are here because the SQL tools already tell them apart.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DbKind {
    #[default]
    Sqlite,
    SqlServer,
    Oracle,
    Postgres,
    MySql,
}

/// How a database changes the case of names written without quotes.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Fold {
    /// Names ignore case.
    No,
    Lower,
    Upper,
}

impl DbKind {
    pub fn label(self) -> &'static str {
        match self {
            DbKind::Sqlite => "SQLite",
            DbKind::SqlServer => "SQL Server",
            DbKind::Oracle => "Oracle",
            DbKind::Postgres => "PostgreSQL",
            DbKind::MySql => "MySQL",
        }
    }

    pub fn fold(self) -> Fold {
        match self {
            DbKind::Oracle => Fold::Upper,
            DbKind::Postgres => Fold::Lower,
            _ => Fold::No,
        }
    }

    /// `[x]` is a quoted name.
    pub fn brackets(self) -> bool {
        matches!(self, DbKind::Sqlite | DbKind::SqlServer)
    }

    pub fn backticks(self) -> bool {
        matches!(self, DbKind::Sqlite | DbKind::MySql)
    }

    pub fn nested_comments(self) -> bool {
        matches!(self, DbKind::SqlServer | DbKind::Postgres)
    }

    /// A name in quotes. `[x]` cannot hold a `]` in SQLite, so such names
    /// get `"x"` there.
    pub fn quote(self, name: &str) -> String {
        match self {
            DbKind::Sqlite if !name.contains(']') => format!("[{name}]"),
            DbKind::SqlServer => format!("[{}]", name.replace(']', "]]")),
            DbKind::MySql => format!("`{}`", name.replace('`', "``")),
            _ => format!("\"{}\"", name.replace('"', "\"\"")),
        }
    }

    /// The n-th parameter, from 1.
    pub fn param(self, n: usize) -> String {
        match self {
            DbKind::Sqlite => format!("?{n}"),
            DbKind::SqlServer => format!("@P{n}"),
            DbKind::Oracle => format!(":{n}"),
            DbKind::Postgres => format!("${n}"),
            DbKind::MySql => "?".into(),
        }
    }

    /// A value written into SQL text (preview, export).
    pub fn literal(self, value: &Value) -> String {
        match value {
            Value::Null => "NULL".into(),
            Value::Int(i) => i.to_string(),
            Value::Real(r) if r.is_infinite() => if *r > 0.0 { "9e999" } else { "-9e999" }.into(),
            Value::Real(r) if r.is_nan() => "NULL".into(),
            Value::Real(r) => real(*r),
            Value::Text(s) => self.string(s),
            Value::Blob(b) => self.blob(b),
            Value::Big { text: true, head, .. } => self.string(&format!("{}…", String::from_utf8_lossy(head))),
            Value::Big { text: false, head, .. } => self.blob(head),
        }
    }

    fn string(self, s: &str) -> String {
        let quoted = format!("'{}'", s.replace('\'', "''"));
        match self {
            // SQL text ends at a NUL in SQLite.
            DbKind::Sqlite if s.contains('\0') => format!("CAST(X'{}' AS TEXT)", hex(s.as_bytes())),
            DbKind::SqlServer if !s.is_ascii() => format!("N{quoted}"),
            DbKind::MySql => quoted.replace('\\', "\\\\"),
            _ => quoted,
        }
    }

    fn blob(self, b: &[u8]) -> String {
        match self {
            DbKind::SqlServer => format!("0x{}", hex(b)),
            DbKind::Oracle => format!("HEXTORAW('{}')", hex(b)),
            DbKind::Postgres => format!("'\\x{}'", hex(b)),
            _ => format!("X'{}'", hex(b)),
        }
    }

    /// Column types offered when creating a table or column.
    pub fn types(self) -> &'static [&'static str] {
        match self {
            DbKind::Sqlite => &["INTEGER", "TEXT", "REAL", "NUMERIC", "BLOB", "DATE", "DATETIME", "BOOLEAN"],
            _ => &[],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoting() {
        assert_eq!(DbKind::Sqlite.quote("my \"table\""), "[my \"table\"]");
        assert_eq!(DbKind::Sqlite.quote("a]b"), "\"a]b\"");
        assert_eq!(DbKind::SqlServer.quote("a]b"), "[a]]b]");
        assert_eq!(DbKind::Sqlite.literal(&Value::text("it's")), "'it''s'");
        assert_eq!(DbKind::Sqlite.literal(&Value::Blob(vec![0, 171])), "X'00AB'");
    }
}
