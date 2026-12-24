use crate::value::{Value, hex, real};
use serde::{Deserialize, Serialize};

/// The database types DB Manager knows.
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
    pub const ALL: [DbKind; 5] = [DbKind::Sqlite, DbKind::SqlServer, DbKind::Oracle, DbKind::Postgres, DbKind::MySql];

    pub fn label(self) -> &'static str {
        match self {
            DbKind::Sqlite => "SQLite",
            DbKind::SqlServer => "SQL Server",
            DbKind::Oracle => "Oracle",
            DbKind::Postgres => "PostgreSQL",
            DbKind::MySql => "MySQL / MariaDB",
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

    /// Reached over the network, with a login.
    pub fn is_server(self) -> bool {
        self != DbKind::Sqlite
    }

    /// Tables stand in schemas. MySQL's are its databases, and a connection
    /// here is for one of them.
    pub fn has_schemas(self) -> bool {
        !matches!(self, DbKind::Sqlite | DbKind::MySql)
    }

    /// A login is for one database and not for a server with several.
    pub fn one_database(self) -> bool {
        matches!(self, DbKind::Sqlite | DbKind::Oracle)
    }

    /// A name typed into a dialog, as the database keeps it: Oracle has
    /// ORDERS for orders and PostgreSQL orders for Orders, unless it stands
    /// in quotes.
    pub fn stored_name(self, typed: &str) -> String {
        let typed = typed.trim();
        if self.fold() == Fold::No {
            return typed.to_string();
        }
        if typed.len() > 2 && typed.starts_with('"') && typed.ends_with('"') {
            return typed[1..typed.len() - 1].to_string();
        }
        let plain = typed.starts_with(|c: char| c.is_alphabetic() || c == '_')
            && typed.chars().all(|c| c.is_alphanumeric() || matches!(c, '_' | '$' | '#' | '.'));
        match self.fold() {
            Fold::Upper if plain => typed.to_uppercase(),
            Fold::Lower if plain => typed.to_lowercase(),
            _ => typed.to_string(),
        }
    }

    /// A table as [`crate::schema::full_name`] writes it, in quotes.
    pub fn quote_table(self, full: &str) -> String {
        if !self.has_schemas() {
            return self.quote(full);
        }
        match crate::schema::split_name(full) {
            (Some(schema), name) => format!("{}.{}", self.quote(&schema), self.quote(&name)),
            (None, name) => self.quote(&name),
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
            Value::Real(r) if self == DbKind::Oracle => match r {
                r if r.is_nan() => "BINARY_DOUBLE_NAN".into(),
                r if r.is_infinite() => {
                    format!("{}BINARY_DOUBLE_INFINITY", if *r < 0.0 { "-" } else { "" })
                }
                r => format!("{}d", real(*r)),
            },
            Value::Real(r) if self == DbKind::Postgres && !r.is_finite() => {
                format!(
                    "'{}'::float8",
                    if r.is_nan() {
                        "NaN"
                    } else if *r > 0.0 {
                        "Infinity"
                    } else {
                        "-Infinity"
                    }
                )
            }
            Value::Real(r) if r.is_infinite() => if *r > 0.0 { "9e999" } else { "-9e999" }.into(),
            Value::Real(r) if r.is_nan() => "NULL".into(),
            Value::Real(r) => real(*r),
            Value::Decimal(d) => d.clone(),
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
            // Text in SQL can have 4000 bytes at most.
            DbKind::Oracle if s.len() > 4000 => {
                let (mut parts, mut part) = (Vec::new(), String::new());
                for c in s.chars() {
                    if part.len() + c.len_utf8() > 4000 {
                        parts.push(std::mem::take(&mut part));
                    }
                    part.push(c);
                }
                parts.push(part);
                parts.iter().map(|p| format!("TO_CLOB('{}')", p.replace('\'', "''"))).collect::<Vec<_>>().join(" || ")
            }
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
            DbKind::SqlServer => &[
                "int",
                "bigint",
                "nvarchar(100)",
                "nvarchar(max)",
                "varchar(100)",
                "decimal(18,2)",
                "float",
                "bit",
                "date",
                "datetime2",
                "uniqueidentifier",
                "varbinary(max)",
            ],
            DbKind::Oracle => &[
                "NUMBER",
                "NUMBER(10)",
                "NUMBER(18,2)",
                "VARCHAR2(100 CHAR)",
                "NVARCHAR2(100)",
                "CLOB",
                "DATE",
                "TIMESTAMP",
                "BINARY_DOUBLE",
                "RAW(16)",
                "BLOB",
            ],
            DbKind::Postgres => &[
                "integer",
                "bigint",
                "serial",
                "text",
                "varchar(100)",
                "numeric(18,2)",
                "double precision",
                "boolean",
                "date",
                "timestamp",
                "timestamptz",
                "uuid",
                "jsonb",
                "bytea",
            ],
            DbKind::MySql => &[
                "int",
                "int AUTO_INCREMENT",
                "bigint",
                "varchar(100)",
                "text",
                "decimal(18,2)",
                "double",
                "boolean",
                "date",
                "datetime",
                "timestamp",
                "json",
                "blob",
            ],
        }
    }

    /// The types a new table's columns begin with: a number and a text.
    pub fn usual_types(self) -> (&'static str, &'static str) {
        match self {
            DbKind::Sqlite => ("INTEGER", "TEXT"),
            DbKind::Oracle => ("NUMBER", "VARCHAR2(100 CHAR)"),
            DbKind::Postgres => ("integer", "text"),
            DbKind::MySql => ("int", "varchar(100)"),
            _ => ("int", "nvarchar(100)"),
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
        assert_eq!(DbKind::Oracle.stored_name(" orders "), "ORDERS");
        assert_eq!(DbKind::Oracle.stored_name("\"Orders\""), "Orders");
        assert_eq!(DbKind::Oracle.stored_name("Order Lines"), "Order Lines");
        assert_eq!(DbKind::Oracle.literal(&Value::Real(1e300)), "1.0e300d");
        assert_eq!(DbKind::Postgres.stored_name("Orders"), "orders");
        assert_eq!(DbKind::Postgres.stored_name("\"Orders\""), "Orders");
        assert_eq!(DbKind::Postgres.literal(&Value::Real(f64::NEG_INFINITY)), "'-Infinity'::float8");
        let long = DbKind::Oracle.literal(&Value::text("ä'".repeat(2000)));
        assert_eq!(long.matches("TO_CLOB('").count(), 2);
        assert_eq!(long.matches("''").count(), 2000);
        assert_eq!(DbKind::Sqlite.literal(&Value::Blob(vec![0, 171])), "X'00AB'");
    }
}
