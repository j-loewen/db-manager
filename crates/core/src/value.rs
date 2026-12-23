use std::borrow::Cow;

/// Text and BLOB values longer than this are not kept in the grid; it holds
/// their start ([`Value::Big`]) and the whole value is read when needed.
pub const BIG: usize = 64 * 1024;
const BIG_HEAD: usize = 256;

/// One value of a row.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Null,
    Int(i64),
    Real(f64),
    /// An exact number, as its digits.
    Decimal(String),
    Text(String),
    Blob(Vec<u8>),
    /// The start of a long text or BLOB.
    Big {
        text: bool,
        len: usize,
        head: Vec<u8>,
    },
}

impl Value {
    pub fn text(s: impl Into<String>) -> Value {
        Value::Text(s.into())
    }

    /// Shortens a long value to its start.
    pub fn shortened(text: bool, bytes: &[u8]) -> Value {
        Value::Big { text, len: bytes.len(), head: bytes[..bytes.len().min(BIG_HEAD)].to_vec() }
    }

    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }

    pub fn is_number(&self) -> bool {
        matches!(self, Value::Int(_) | Value::Real(_) | Value::Decimal(_))
    }

    pub fn is_blob(&self) -> bool {
        matches!(self, Value::Blob(_) | Value::Big { text: false, .. })
    }

    /// The whole value as text, as it is edited, copied and exported.
    pub fn to_text(&self) -> Cow<'_, str> {
        match self {
            Value::Null => "".into(),
            Value::Int(i) => i.to_string().into(),
            Value::Real(r) => real(*r).into(),
            Value::Decimal(s) | Value::Text(s) => s.as_str().into(),
            Value::Blob(b) => format!("0x{}", hex(b)).into(),
            Value::Big { text: true, head, .. } => String::from_utf8_lossy(head),
            Value::Big { text: false, head, .. } => format!("0x{}", hex(head)).into(),
        }
    }

    /// One short line for a grid cell.
    pub fn to_cell(&self) -> String {
        const MAX: usize = 300;
        match self {
            Value::Null => "NULL".into(),
            Value::Blob(b) => format!("BLOB · {}", size(b.len())),
            Value::Big { text: false, len, .. } => format!("BLOB · {}", size(*len)),
            _ => {
                let text = self.to_text();
                let mut out = String::with_capacity(text.len().min(MAX) + 3);
                for (i, c) in text.chars().enumerate() {
                    if i == MAX {
                        out.push('…');
                        break;
                    }
                    match c {
                        '\n' => out.push('¶'),
                        '\r' => {}
                        '\t' => out.push(' '),
                        c if c.is_control() => out.push('·'),
                        c => out.push(c),
                    }
                }
                out
            }
        }
    }

    /// What the user typed into a cell of a column with this affinity.
    /// `old` decides for columns without a type.
    pub fn parse(text: &str, affinity: Affinity, old: Option<&Value>) -> Value {
        let number = |real_ok: bool| -> Option<Value> {
            let t = text.trim();
            if let Ok(i) = t.parse::<i64>() {
                return Some(Value::Int(i));
            }
            let digits = t.chars().filter(char::is_ascii_digit).count();
            let plain = t.chars().all(|c| c.is_ascii_digit() || "+-.eE".contains(c));
            // More digits do not fit a double; the database gets the text.
            if !real_ok || !plain || digits == 0 || digits > 15 {
                return None;
            }
            t.parse::<f64>().ok().filter(|f| f.is_finite()).map(Value::Real)
        };
        match affinity {
            Affinity::Text => Value::text(text),
            Affinity::Integer | Affinity::Numeric | Affinity::Real if text.trim().is_empty() => Value::Null,
            Affinity::Integer | Affinity::Numeric => number(true).unwrap_or_else(|| Value::text(text)),
            Affinity::Real => match number(true) {
                Some(Value::Int(i)) if i.unsigned_abs() < (1 << 53) => Value::Real(i as f64),
                Some(v) => v,
                None => Value::text(text),
            },
            Affinity::Decimal if text.trim().is_empty() => Value::Null,
            Affinity::Decimal => {
                let t = text.trim();
                let t = t.strip_prefix('+').unwrap_or(t);
                let digits = t.strip_prefix('-').unwrap_or(t);
                let plain = digits.chars().any(|c| c.is_ascii_digit())
                    && digits.chars().all(|c| c.is_ascii_digit() || c == '.')
                    && digits.matches('.').count() < 2;
                if plain { Value::Decimal(t.into()) } else { number(true).unwrap_or_else(|| Value::text(text)) }
            }
            Affinity::Binary if text.trim().is_empty() => Value::Null,
            Affinity::Binary => {
                let t = text.trim();
                let hex = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X"));
                hex.and_then(unhex).map_or_else(|| Value::text(text), Value::Blob)
            }
            Affinity::None => match old {
                Some(Value::Text(_) | Value::Big { text: true, .. }) => Value::text(text),
                // Only what reads back the same becomes a number ("007" does not).
                _ => number(true).filter(|v| v.to_text() == text).unwrap_or_else(|| Value::text(text)),
            },
        }
    }
}

/// Which kind of value a column prefers (SQLite's column affinity; the
/// typed databases map their types to it).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Affinity {
    Text,
    Integer,
    Real,
    Numeric,
    /// Exact numbers of the typed databases.
    Decimal,
    /// Bytes, typed as `0x01FF`.
    Binary,
    #[default]
    None,
}

impl Affinity {
    /// SQLite's rules, <https://sqlite.org/datatype3.html#determination_of_column_affinity>.
    pub fn of_sqlite_type(decl: &str) -> Affinity {
        let t = decl.to_ascii_uppercase();
        let has = |s: &str| t.contains(s);
        if has("INT") {
            Affinity::Integer
        } else if has("CHAR") || has("CLOB") || has("TEXT") {
            Affinity::Text
        } else if t.trim().is_empty() || has("BLOB") {
            Affinity::None
        } else if has("REAL") || has("FLOA") || has("DOUB") {
            Affinity::Real
        } else {
            Affinity::Numeric
        }
    }

    /// By the type's name, without length: `decimal`, `nvarchar`.
    pub fn of_sqlserver_type(base: &str) -> Affinity {
        match base {
            "bit" | "tinyint" | "smallint" | "int" | "bigint" => Affinity::Integer,
            "decimal" | "numeric" | "money" | "smallmoney" => Affinity::Decimal,
            "float" | "real" => Affinity::Real,
            "binary" | "varbinary" | "image" | "timestamp" | "rowversion" => Affinity::Binary,
            "sql_variant" => Affinity::None,
            _ => Affinity::Text,
        }
    }

    /// By the type's name, without length: `number`, `varchar2`.
    pub fn of_oracle_type(base: &str) -> Affinity {
        match base {
            "number" | "float" => Affinity::Decimal,
            "binary_float" | "binary_double" => Affinity::Real,
            "raw" | "blob" | "long raw" => Affinity::Binary,
            _ => Affinity::Text,
        }
    }

    /// By the type's name, without length: `integer`, `numeric`.
    pub fn of_postgres_type(base: &str) -> Affinity {
        match base {
            "smallint" | "integer" | "bigint" | "oid" => Affinity::Integer,
            "numeric" => Affinity::Decimal,
            "real" | "double precision" => Affinity::Real,
            "bytea" => Affinity::Binary,
            _ => Affinity::Text,
        }
    }

    /// By the type as it is written: `int unsigned`, `varchar(50)`.
    pub fn of_mysql_type(t: &str) -> Affinity {
        match t.split(['(', ' ']).next().unwrap_or_default() {
            "tinyint" | "smallint" | "mediumint" | "int" | "bigint" | "year" | "bit" => Affinity::Integer,
            "decimal" => Affinity::Decimal,
            "float" | "double" => Affinity::Real,
            "binary" | "varbinary" | "tinyblob" | "blob" | "mediumblob" | "longblob" | "vector" => Affinity::Binary,
            _ => Affinity::Text,
        }
    }

    pub fn is_number(self) -> bool {
        matches!(self, Affinity::Integer | Affinity::Real | Affinity::Numeric | Affinity::Decimal)
    }
}

/// A double that reads back as the same double, always recognisable as one.
pub fn real(r: f64) -> String {
    if r.is_nan() {
        return "NaN".into();
    }
    if r.is_infinite() {
        return if r > 0.0 { "Inf" } else { "-Inf" }.into();
    }
    let s = format!("{r:?}");
    if s.contains('e') && !s.contains('.') { s.replacen('e', ".0e", 1) } else { s }
}

pub fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(s, "{b:02X}");
    }
    s
}

/// The bytes of hexadecimal digits.
pub fn unhex(s: &str) -> Option<Vec<u8>> {
    let digits: Option<Vec<u8>> = s.chars().map(|c| c.to_digit(16).map(|d| d as u8)).collect();
    let digits = digits.filter(|d| d.len().is_multiple_of(2))?;
    Some(digits.chunks(2).map(|p| p[0] << 4 | p[1]).collect())
}

pub fn size(bytes: usize) -> String {
    match bytes {
        0..1024 => format!("{bytes} B"),
        1024..1_048_576 => format!("{:.1} KB", bytes as f64 / 1024.0),
        _ => format!("{:.1} MB", bytes as f64 / 1_048_576.0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_input() {
        use Affinity::{Integer, Numeric, Real, Text};
        let p = |t, a| Value::parse(t, a, None);
        assert_eq!(p("42", Integer), Value::Int(42));
        assert_eq!(p("", Integer), Value::Null);
        assert_eq!(p("", Text), Value::text(""));
        assert_eq!(p("42", Text), Value::text("42"));
        assert_eq!(p("1.50", Numeric), Value::Real(1.5));
        assert_eq!(p("2", Real), Value::Real(2.0));
        assert_eq!(p("2024-01-31", Numeric), Value::text("2024-01-31"));
        assert_eq!(p("9223372036854775807", Integer), Value::Int(i64::MAX));
        assert_eq!(p("12345678901234567890", Integer), Value::text("12345678901234567890"));
        assert_eq!(p("nan", Real), Value::text("nan"));
        assert_eq!(
            p(" -12345678901234567890.10 ", Affinity::Decimal),
            Value::Decimal("-12345678901234567890.10".into())
        );
        assert_eq!(p("1.2.3", Affinity::Decimal), Value::text("1.2.3"));
        assert_eq!(p("0x01ff", Affinity::Binary), Value::Blob(vec![1, 255]));
        assert_eq!(p("0x1", Affinity::Binary), Value::text("0x1"));
        assert_eq!(p("007", Affinity::None), Value::text("007"));
        assert_eq!(p("7", Affinity::None), Value::Int(7));
        assert_eq!(Value::parse("7", Affinity::None, Some(&Value::text("a"))), Value::text("7"));
    }

    #[test]
    fn display() {
        assert_eq!(Value::Real(1.0).to_text(), "1.0");
        assert_eq!(Value::Real(1e300).to_text().parse::<f64>().unwrap(), 1e300);
        assert_eq!(Value::text("a\r\nb").to_cell(), "a¶b");
        assert_eq!(Value::Blob(vec![1, 255]).to_text(), "0x01FF");
        assert_eq!(Affinity::of_sqlite_type("VARCHAR(20)"), Affinity::Text);
        assert_eq!(Affinity::of_sqlite_type("DECIMAL(10,2)"), Affinity::Numeric);
    }
}
