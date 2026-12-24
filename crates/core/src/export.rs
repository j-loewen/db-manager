//! Writing rows to files and the clipboard, one at a time.

use crate::dialect::DbKind;
use crate::value::{Value, hex};
use std::io::{self, Write};

/// How dates and numbers are written as text, for `ALTER SESSION`.
pub const ORACLE_FORMATS: &str = "NLS_DATE_FORMAT = 'YYYY-MM-DD HH24:MI:SS' \
     NLS_TIMESTAMP_FORMAT = 'YYYY-MM-DD HH24:MI:SS.FF' NLS_TIMESTAMP_TZ_FORMAT = 'YYYY-MM-DD HH24:MI:SS.FF TZH:TZM' \
     NLS_NUMERIC_CHARACTERS = '.,'";

/// Gets the rows of an export in order.
pub trait RowSink: Send {
    fn columns(&mut self, names: &[String]) -> io::Result<()>;
    fn row(&mut self, values: &[Value]) -> io::Result<()>;
    fn finish(&mut self) -> io::Result<()>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Csv,
    Json,
    Sql,
}

impl Format {
    pub fn extension(self) -> &'static str {
        match self {
            Format::Csv => "csv",
            Format::Json => "json",
            Format::Sql => "sql",
        }
    }

    /// `table` names the target of the INSERT statements.
    pub fn sink<W: Write + Send + 'static>(
        self,
        out: W,
        kind: DbKind,
        table: &str,
        semicolon: bool,
    ) -> Box<dyn RowSink> {
        match self {
            Format::Csv => Box::new(Csv { out, separator: if semicolon { ';' } else { ',' }, bom: true }),
            Format::Json => Box::new(Json { out, names: Vec::new(), first: true }),
            Format::Sql => Box::new(Sql { out, kind, table: kind.quote_table(table), columns: String::new() }),
        }
    }
}

struct Csv<W> {
    out: W,
    separator: char,
    /// Excel recognises UTF-8 by it.
    bom: bool,
}

impl<W: Write> Csv<W> {
    fn line<'a>(&mut self, fields: impl Iterator<Item = (std::borrow::Cow<'a, str>, bool)>) -> io::Result<()> {
        for (i, (field, empty_text)) in fields.enumerate() {
            if i > 0 {
                write!(self.out, "{}", self.separator)?;
            }
            let special = |c: char| c == self.separator || matches!(c, '"' | '\n' | '\r');
            // "" is empty text, nothing at all is NULL.
            if empty_text || field.contains(special) || field.starts_with(' ') || field.ends_with(' ') {
                write!(self.out, "\"{}\"", field.replace('"', "\"\""))?;
            } else {
                self.out.write_all(field.as_bytes())?;
            }
        }
        self.out.write_all(b"\r\n")
    }
}

impl<W: Write + Send> RowSink for Csv<W> {
    fn columns(&mut self, names: &[String]) -> io::Result<()> {
        if self.bom {
            self.out.write_all("\u{feff}".as_bytes())?;
        }
        self.line(names.iter().map(|n| (n.as_str().into(), false)))
    }

    fn row(&mut self, values: &[Value]) -> io::Result<()> {
        self.line(values.iter().map(|v| (v.to_text(), matches!(v, Value::Text(t) if t.is_empty()))))
    }

    fn finish(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}

struct Json<W> {
    out: W,
    names: Vec<String>,
    first: bool,
}

impl<W: Write + Send> RowSink for Json<W> {
    fn columns(&mut self, names: &[String]) -> io::Result<()> {
        // An object cannot have a name twice.
        for n in names {
            let mut name = n.clone();
            let mut i = 2;
            while self.names.contains(&name) {
                name = format!("{n}_{i}");
                i += 1;
            }
            self.names.push(name);
        }
        self.out.write_all(b"[")
    }

    fn row(&mut self, values: &[Value]) -> io::Result<()> {
        self.out.write_all(if self.first { b"\n  {" } else { b",\n  {" })?;
        self.first = false;
        for (i, (name, v)) in self.names.iter().zip(values).enumerate() {
            let json = match v {
                Value::Null => serde_json::Value::Null,
                Value::Int(i) => (*i).into(),
                // JSON has no word for infinity.
                Value::Real(r) if r.is_finite() => (*r).into(),
                Value::Decimal(d) if d.len() < 16 && d.parse::<i64>().is_ok_and(|i| i.to_string() == *d) => {
                    d.parse::<i64>().unwrap_or_default().into()
                }
                // As text: a JSON number would lose digits in most readers.
                Value::Blob(b) => format!("0x{}", hex(b)).into(),
                v => v.to_text().into(),
            };
            let name = serde_json::Value::from(name.as_str());
            write!(self.out, "{}{name}: {json}", if i > 0 { ", " } else { "" })?;
        }
        self.out.write_all(b"}")
    }

    fn finish(&mut self) -> io::Result<()> {
        self.out.write_all(b"\n]\n")?;
        self.out.flush()
    }
}

struct Sql<W> {
    out: W,
    kind: DbKind,
    table: String,
    columns: String,
}

impl<W: Write + Send> RowSink for Sql<W> {
    fn columns(&mut self, names: &[String]) -> io::Result<()> {
        if self.kind == DbKind::Postgres {
            writeln!(self.out, "SET standard_conforming_strings = on;")?;
        }
        if self.kind == DbKind::Oracle {
            // Dates are written as text; this says how to read them.
            writeln!(self.out, "ALTER SESSION SET {ORACLE_FORMATS};")?;
        }
        self.columns = names.iter().map(|n| self.kind.quote(n)).collect::<Vec<_>>().join(", ");
        Ok(())
    }

    fn row(&mut self, values: &[Value]) -> io::Result<()> {
        let values: Vec<String> = values.iter().map(|v| self.kind.literal(v)).collect();
        writeln!(self.out, "INSERT INTO {} ({}) VALUES ({});", self.table, self.columns, values.join(", "))
    }

    fn finish(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}

/// Cells for the clipboard, as Excel pastes them.
pub fn tab_separated<'a>(rows: impl Iterator<Item = Vec<&'a Value>>) -> String {
    let mut out = String::new();
    for (i, row) in rows.enumerate() {
        if i > 0 {
            out.push_str("\r\n");
        }
        for (j, v) in row.iter().enumerate() {
            if j > 0 {
                out.push('\t');
            }
            let text = v.to_text();
            if text.contains(['\t', '\n', '\r']) {
                out.push_str(&format!("\"{}\"", text.replace('"', "\"\"")));
            } else {
                out.push_str(&text);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct Shared(Arc<Mutex<Vec<u8>>>);

    impl Write for Shared {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn export(format: Format) -> String {
        let out = Shared::default();
        let mut s = format.sink(out.clone(), DbKind::Sqlite, "t", false);
        s.columns(&["a".into(), "ü,b".into(), "a".into()]).unwrap();
        s.row(&[Value::Int(1), Value::text("x \"y\"\r\nz"), Value::Null]).unwrap();
        s.row(&[Value::Real(2.0), Value::text(""), Value::Blob(vec![255])]).unwrap();
        s.finish().unwrap();
        String::from_utf8(out.0.lock().unwrap().clone()).unwrap()
    }

    #[test]
    fn formats() {
        assert_eq!(export(Format::Csv), "\u{feff}a,\"ü,b\",a\r\n1,\"x \"\"y\"\"\r\nz\",\r\n2.0,\"\",0xFF\r\n");
        let json: serde_json::Value = serde_json::from_str(&export(Format::Json)).unwrap();
        assert_eq!(json[0]["ü,b"], "x \"y\"\r\nz");
        assert_eq!(json[0]["a_2"], serde_json::Value::Null);
        assert_eq!(json[1]["a_2"], "0xFF");
        assert_eq!(
            export(Format::Sql),
            "INSERT INTO [t] ([a], [ü,b], [a]) VALUES (1, 'x \"y\"\r\nz', NULL);\nINSERT INTO [t] ([a], [ü,b], [a]) VALUES (2.0, '', X'FF');\n"
        );
        let v = [Value::text("a\nb"), Value::Int(2)];
        assert_eq!(tab_separated([v.iter().collect()].into_iter()), "\"a\nb\"\t2");
    }
}
