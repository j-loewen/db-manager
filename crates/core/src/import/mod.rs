//! Puts the rows of a file into a table: which column gets which value, and
//! what the text of the file becomes in the type of the column.

mod file;

pub use file::{Cell, FileColumn, FileRows, ImportFile, RowError};

use crate::dialect::DbKind;
use crate::schema::{ColumnInfo, TableInfo};
use crate::value::{Affinity, Value, unhex};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Where the values of a column come from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Source {
    /// Nowhere: the database puts in the default, a number or NULL.
    #[default]
    Database,
    /// The same value for every row.
    Fixed,
    /// A column of the file.
    File(usize),
}

/// One column of the table.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Mapping {
    pub column: usize,
    pub source: Source,
    /// The fixed value, or what stands for the empty values of the file.
    /// `''` is empty text.
    pub value: String,
}

/// The database gives this column a number when it gets no value.
pub fn is_automatic(kind: DbKind, table: &TableInfo, column: usize) -> bool {
    let c = &table.columns[column];
    let row_id = kind == DbKind::Sqlite
        && c.key == 1
        && c.type_name.eq_ignore_ascii_case("INTEGER")
        && table.columns.iter().filter(|c| c.key > 0).count() == 1
        && !table.sql.to_uppercase().contains("WITHOUT ROWID");
    c.auto || row_id
}

pub fn has_default(c: &ColumnInfo) -> bool {
    let default = c.default.as_deref().unwrap_or("NULL").trim_matches(['(', ')', ' ']);
    !default.eq_ignore_ascii_case("NULL")
}

/// The column needs a value in every row.
pub fn is_required(kind: DbKind, table: &TableInfo, column: usize) -> bool {
    let c = &table.columns[column];
    c.not_null && !has_default(c) && !is_automatic(kind, table, column)
}

/// The columns that can be written, each with the column of the file that
/// has its name.
pub fn preselect(kind: DbKind, table: &TableInfo, file: &[FileColumn]) -> Vec<Mapping> {
    let writable = |c: &ColumnInfo| {
        // SQL Server and PostgreSQL take own numbers when asked to.
        !c.generated || (c.auto && matches!(kind, DbKind::SqlServer | DbKind::Postgres))
    };
    let mut maps: Vec<Mapping> = (0..table.columns.len())
        .filter(|&i| writable(&table.columns[i]))
        .map(|column| Mapping { column, ..Default::default() })
        .collect();
    let mut free: Vec<usize> = (0..file.len()).collect();
    let plain = |s: &str| s.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect::<String>();
    // The same name first, then without regard to case, then "customer_id"
    // for "CustomerId".
    let same = |a: &str, b: &str, how: u8| match how {
        0 => a == b,
        1 => a.to_lowercase() == b.to_lowercase(),
        _ => !plain(a).is_empty() && plain(a) == plain(b),
    };
    for how in 0..3 {
        for m in maps.iter_mut().filter(|m| m.source == Source::Database) {
            if let Some(i) = free.iter().position(|&f| same(&table.columns[m.column].name, &file[f].name, how)) {
                m.source = Source::File(free.remove(i));
            }
        }
    }
    maps
}

/// How the values of a file become those of a table.
#[derive(Clone)]
pub struct Import {
    pub kind: DbKind,
    pub table: Arc<TableInfo>,
    pub file: ImportFile,
    pub maps: Vec<Mapping>,
    /// Rows that fail are left out.
    pub skip: bool,
}

impl Import {
    pub fn new(kind: DbKind, table: Arc<TableInfo>, file: ImportFile) -> Import {
        let maps = preselect(kind, &table, &file.columns);
        Import { kind, table, file, maps, skip: false }
    }

    /// Why this column cannot be written as it is mapped.
    pub fn problem(&self, m: &Mapping) -> Option<&'static str> {
        let c = &self.table.columns[m.column];
        let has_value = || !self.fixed(m).is_null();
        match m.source {
            Source::Database if is_required(self.kind, &self.table, m.column) => Some("needs a value"),
            Source::Fixed if c.not_null && !has_value() => Some("needs a value"),
            Source::File(_) if !self.skip && self.leaves_gaps(m) => Some("is empty in some rows of the file"),
            _ => None,
        }
    }

    /// The column needs a value, but some rows of the file have none.
    pub fn leaves_gaps(&self, m: &Mapping) -> bool {
        let c = &self.table.columns[m.column];
        let Source::File(f) = m.source else { return false };
        c.not_null && self.empties(c, &self.file.columns[f]) > 0 && self.fixed(m).is_null()
    }

    /// The rows of the file in which this column has no value for `c`.
    fn empties(&self, c: &ColumnInfo, f: &FileColumn) -> u64 {
        let blank = self.is_null(&self.value(c, &Cell::Plain(String::new())));
        f.nulls + if blank { f.blanks } else { 0 }
    }

    /// For Oracle, empty text is NULL.
    fn is_null(&self, v: &Value) -> bool {
        v.is_null() || (self.kind == DbKind::Oracle && matches!(v, Value::Text(t) if t.is_empty()))
    }

    /// The value that was typed for a column.
    fn fixed(&self, m: &Mapping) -> Value {
        let c = &self.table.columns[m.column];
        let v = match m.value.as_str() {
            "" => Value::Null,
            "''" => Value::text(""),
            text => convert(self.kind, c, &Cell::Plain(text.into()), true),
        };
        if self.is_null(&v) { Value::Null } else { v }
    }

    fn value(&self, c: &ColumnInfo, cell: &Cell) -> Value {
        convert(self.kind, c, cell, self.file.comma)
    }

    /// What the first rows of the file give for this column: the first value
    /// there is.
    pub fn sample(&self, m: &Mapping) -> Option<Value> {
        let c = &self.table.columns[m.column];
        match m.source {
            Source::Database => None,
            Source::Fixed => Some(self.fixed(m)),
            Source::File(f) => {
                let mut values = self.file.first.iter().map(|r| self.value(c, &r[f]));
                Some(values.find(|v| !self.is_null(v)).unwrap_or(Value::Null))
            }
        }
    }

    /// The columns of the file that go nowhere.
    pub fn unused(&self) -> Vec<&str> {
        let used = |i| self.maps.iter().any(|m| m.source == Source::File(i));
        self.file.columns.iter().enumerate().filter(|(i, _)| !used(*i)).map(|(_, c)| c.name.as_str()).collect()
    }

    /// All rows, ready to be written.
    pub fn rows(self) -> NewRows {
        let maps: Vec<Mapping> = self.maps.iter().filter(|m| m.source != Source::Database).cloned().collect();
        let fixed: Vec<Value> = maps.iter().map(|m| self.fixed(m)).collect();
        let table = self.table.clone();
        let columns = maps.iter().map(|m| m.column).collect();
        let mut number = 0;
        let rows = self.file.rows().map(move |row| {
            number += 1;
            let row = row?;
            maps.iter()
                .zip(&fixed)
                .map(|(m, fixed)| {
                    let c = &self.table.columns[m.column];
                    let v = match m.source {
                        Source::File(f) => self.value(c, &row[f]),
                        _ => Value::Null,
                    };
                    let v = if self.is_null(&v) { fixed.clone() } else { v };
                    if c.not_null && v.is_null() {
                        return Err(RowError { number, message: format!("{} is empty.", c.name), last: false });
                    }
                    Ok(v)
                })
                .collect()
        });
        NewRows { table, columns, rows: Box::new(rows), stop: Arc::default(), done: Arc::default(), more: false }
    }
}

/// Rows to add to a table, read while they are written.
pub struct NewRows {
    pub table: Arc<TableInfo>,
    /// The columns that get a value, in the order of the values.
    pub columns: Vec<usize>,
    pub rows: Box<dyn Iterator<Item = Result<Vec<Value>, RowError>> + Send + Sync>,
    /// Set to end it.
    pub stop: Arc<AtomicBool>,
    /// Rows written so far.
    pub done: Arc<AtomicU64>,
    /// Others follow in another call.
    pub more: bool,
}

/// About how many bytes a row has.
pub fn size_of(row: &[Value]) -> usize {
    row.iter().map(|v| if let Value::Blob(b) = v { b.len() } else { v.to_text().len() }).sum()
}

impl NewRows {
    /// The next rows, not more than these and about so many bytes; none at
    /// the end.
    pub fn batch(&mut self, rows: usize, bytes: usize) -> Result<Vec<Vec<Value>>, String> {
        let mut batch = Vec::new();
        let mut size = 0;
        while batch.len() < rows.max(1) && size < bytes {
            if self.stop.load(Ordering::Relaxed) {
                return Err("Cancelled.".into());
            }
            let Some(row) = self.rows.next() else { break };
            let row = row.map_err(|e| e.to_string())?;
            size += size_of(&row);
            batch.push(row);
        }
        Ok(batch)
    }

    pub fn wrote(&self, rows: usize) {
        self.done.fetch_add(rows as u64, Ordering::Relaxed);
    }
}

/// A value of the file in the type of the column.
fn convert(kind: DbKind, c: &ColumnInfo, cell: &Cell, comma: bool) -> Value {
    let sqlite = kind == DbKind::Sqlite;
    let (text, marked) = match cell {
        Cell::Null => return Value::Null,
        Cell::Blob(b) if sqlite || c.affinity == Affinity::Binary => return Value::Blob(b.clone()),
        Cell::Blob(b) => return Value::Text(format!("0x{}", crate::value::hex(b))),
        Cell::Plain(s) => (s.as_str(), false),
        Cell::Text(s) => (s.as_str(), true),
    };
    let base = c.base_type();
    let hex = |s: &str| unhex(s.strip_prefix("0x").or(s.strip_prefix("\\x"))?);
    match c.affinity {
        Affinity::Binary => {
            // JSON of other programs has the digits alone.
            let bytes = hex(text.trim()).or_else(|| unhex(text).filter(|b| marked && !b.is_empty()));
            bytes.map_or_else(|| Value::parse(text, c.affinity, None), Value::Blob)
        }
        // A column of SQLite that can hold anything.
        Affinity::None if sqlite && hex(text).is_some() => hex(text).map_or(Value::Null, Value::Blob),
        Affinity::None if marked => Value::text(text),
        Affinity::Integer | Affinity::Numeric | Affinity::Real | Affinity::Decimal => {
            let word = text.trim();
            // Only as a word: no number is written that way.
            if c.affinity == Affinity::Real
                && word.ends_with(char::is_alphabetic)
                && let Some(f) = word.parse::<f64>().ok().filter(|f| !f.is_finite())
            {
                return Value::Real(f);
            }
            let number = match word.to_ascii_lowercase().as_str() {
                "true" => Some("1".into()),
                "false" => Some("0".into()),
                _ if comma => point(word),
                _ => None,
            };
            Value::parse(number.as_deref().unwrap_or(text), c.affinity, None)
        }
        _ if !sqlite && is_time(&base) => match text.trim() {
            "" => Value::Null,
            text => Value::Text(moment(kind, c, &base, text)),
        },
        _ => Value::parse(text, c.affinity, None),
    }
}

/// "1.234,5" as "1234.5"; None for what is no such number.
fn point(s: &str) -> Option<String> {
    let digits = s.strip_prefix(['-', '+']).unwrap_or(s);
    let (whole, part) = digits.split_once(',')?;
    let all = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let mut groups = whole.split('.');
    let first = groups.next()?;
    let grouped = groups.all(|g| g.len() == 3 && all(g)) && (first.len() <= 3 || !whole.contains('.'));
    (all(first) && grouped && all(part)).then(|| s.replace('.', "").replace(',', "."))
}

fn is_time(base: &str) -> bool {
    base.starts_with("date") || base.starts_with("timestamp") || base == "smalldatetime"
}

/// A date with or without a time, as this column can read it.
fn moment(kind: DbKind, c: &ColumnInfo, base: &str, text: &str) -> String {
    let (day, rest) = text.split_at(text.find(['T', ' ']).unwrap_or(text.len()));
    let mut parts = day.split('.');
    // As Excel writes it in German: 31.12.2024
    let day = match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some(d), Some(m), Some(y), None)
            if (1..3).contains(&d.len())
                && (1..3).contains(&m.len())
                && y.len() == 4
                && day.bytes().all(|b| b.is_ascii_digit() || b == b'.') =>
        {
            format!("{y}-{m:0>2}-{d:0>2}")
        }
        _ => day.to_string(),
    };
    let b = day.as_bytes();
    if !(b.len() == 10 && b[4] == b'-' && b[7] == b'-') {
        return text.into();
    }
    let mut time = rest.get(1..).unwrap_or_default().trim().to_string();
    let kind_of_time = c.type_name.to_lowercase();
    let zoned = ["zone", "tz", "offset"].iter().any(|w| kind_of_time.contains(w)) && !kind_of_time.contains("without");
    if let Some(utc) = time.strip_suffix('Z') {
        time = if zoned { format!("{utc} +00:00") } else { utc.into() };
    }
    // These types refuse more decimals than they have.
    let decimals = match (kind, base) {
        (DbKind::SqlServer, "datetime") => 3,
        (DbKind::SqlServer, "smalldatetime") | (DbKind::Oracle, "date") => 0,
        _ => 9,
    };
    if let Some(dot) = time.find('.') {
        let end = time[dot + 1..].find(|c: char| !c.is_ascii_digit()).map_or(time.len(), |n| dot + 1 + n);
        if end - dot - 1 > decimals {
            time.replace_range(if decimals == 0 { dot } else { dot + 1 + decimals }..end, "");
        }
    }
    if time.is_empty() { day } else { format!("{day} {time}") }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::{Identity, ObjectKind};

    fn col(name: &str, type_name: &str, affinity: Affinity) -> ColumnInfo {
        ColumnInfo { name: name.into(), type_name: type_name.into(), affinity, ..Default::default() }
    }

    fn import(kind: DbKind, columns: Vec<ColumnInfo>, csv: &str) -> Import {
        let table = TableInfo {
            kind: ObjectKind::Table,
            schema: None,
            name: "t".into(),
            columns,
            identity: Identity::None(String::new()),
            indexes: vec![],
            foreign_keys: vec![],
            checks: vec![],
            triggers: vec![],
            sql: String::new(),
        };
        Import::new(kind, Arc::new(table), ImportFile::read(csv.into(), "csv").unwrap())
    }

    #[test]
    fn names_are_matched() {
        let columns = vec![
            ColumnInfo { auto: true, generated: true, ..col("Id", "int", Affinity::Integer) },
            col("CustomerId", "int", Affinity::Integer),
            col("name", "varchar(9)", Affinity::Text),
            col("Name", "varchar(9)", Affinity::Text),
            ColumnInfo { generated: true, ..col("Total", "money", Affinity::Decimal) },
            col("City", "varchar(9)", Affinity::Text),
        ];
        let i = import(DbKind::SqlServer, columns.clone(), "Name,customer_id,ID,Total,Zip\n1,2,3,4,5\n");
        let found: Vec<_> = i.maps.iter().map(|m| (m.column, m.source)).collect();
        assert_eq!(
            found,
            [
                (0, Source::File(2)),
                (1, Source::File(1)),
                // "Name" belongs to the one that is written like it.
                (2, Source::Database),
                (3, Source::File(0)),
                (5, Source::Database)
            ]
        );
        assert_eq!(i.unused(), ["Total", "Zip"]);
        // Oracle and MySQL refuse numbers for such a column.
        assert_eq!(import(DbKind::Oracle, columns, "Id\n1\n").maps[0].column, 1);
    }

    #[test]
    fn required_columns_need_a_value() {
        let must = |c: ColumnInfo| ColumnInfo { not_null: true, ..c };
        let columns = vec![
            ColumnInfo { auto: true, ..must(col("id", "int", Affinity::Integer)) },
            must(col("a", "varchar(9)", Affinity::Text)),
            ColumnInfo { default: Some("((0))".into()), ..must(col("b", "int", Affinity::Integer)) },
            must(col("n", "int", Affinity::Integer)),
            col("c", "int", Affinity::Integer),
        ];
        let mut i = import(DbKind::MySql, columns.clone(), "n;x\n1,5;\"\"\n;y\n");
        let problems = |i: &Import| i.maps.iter().map(|m| i.problem(m).is_some()).collect::<Vec<_>>();
        assert_eq!(problems(&i), [false, true, false, true, false]);
        i.maps[3].value = "7".into();
        i.maps[1].source = Source::Fixed;
        assert_eq!(problems(&i), [false, true, false, false, false]);
        i.maps[1].value = "''".into();
        assert_eq!(problems(&i), [false; 5]);
        // Empty text is a value for a text column.
        i.maps[1] = Mapping { column: 1, source: Source::File(1), value: String::new() };
        assert_eq!(problems(&i), [false; 5]);
        assert_eq!(i.sample(&i.maps[3]), Some(Value::Real(1.5)));
        let mut skipping = Import { skip: true, ..i.clone() };
        skipping.maps[3].value.clear();
        assert_eq!(problems(&skipping), [false; 5]);
        let all: Vec<_> = skipping.rows().rows.collect();
        assert_eq!(
            (all[0].is_ok(), all[1].as_ref().unwrap_err().to_string()),
            (true, "Row 2 of the file: n is empty.".into())
        );
        let mut rows = i.clone().rows();
        assert_eq!(rows.columns, [1, 3]);
        let all = rows.batch(10, 1 << 20).unwrap();
        assert_eq!(all, [[Value::text(""), Value::Real(1.5)], [Value::text("y"), Value::Int(7)]]);
        assert!(rows.batch(10, 1 << 20).unwrap().is_empty());
        // But not for Oracle.
        i.kind = DbKind::Oracle;
        assert!(i.problem(&i.maps[1]).is_some());
        let mut rows = i.rows();
        rows.stop.store(true, Ordering::Relaxed);
        assert!(rows.batch(1, 1).is_err());
    }

    #[test]
    fn values_fit_the_column() {
        let v = |kind, t: &str, a, cell: Cell| convert(kind, &col("c", t, a), &cell, true);
        let p = |s: &str| Cell::Plain(s.into());
        let t = |s: &str| Cell::Text(s.into());
        use Affinity::*;
        use DbKind::*;
        assert_eq!(v(SqlServer, "decimal(18,2)", Decimal, p("1.234,50")), Value::Decimal("1234.50".into()));
        assert_eq!(v(SqlServer, "decimal(18,2)", Decimal, p("-0,5")), Value::Decimal("-0.5".into()));
        assert_eq!(v(SqlServer, "decimal(18,2)", Decimal, p("1.5")), Value::Decimal("1.5".into()));
        assert_eq!(v(SqlServer, "bit", Integer, p("true")), Value::Int(1));
        assert_eq!(v(Postgres, "boolean", Text, p("true")), Value::text("true"));
        assert_eq!(v(SqlServer, "varbinary(9)", Binary, p("0x01FF")), Value::Blob(vec![1, 255]));
        assert_eq!(v(Postgres, "bytea", Binary, t("\\x01ff")), Value::Blob(vec![1, 255]));
        assert_eq!(v(Oracle, "RAW(9)", Binary, t("01FF")), Value::Blob(vec![1, 255]));
        assert_eq!(v(Sqlite, "BLOB", None, t("0xFF")), Value::Blob(vec![255]));
        assert_eq!(v(Postgres, "real", Real, t("-Infinity")), Value::Real(f64::NEG_INFINITY));
        assert_eq!(v(Sqlite, "", None, t("5")), Value::text("5"));
        assert_eq!(v(Sqlite, "", None, p("5")), Value::Int(5));
        assert_eq!(v(Sqlite, "TEXT", Text, p("007")), Value::text("007"));
        let time = |kind, ty: &str, s: &str| v(kind, ty, Text, p(s)).to_text().into_owned();
        assert_eq!(time(SqlServer, "datetime", "2024-01-31T10:00:00.1234567"), "2024-01-31 10:00:00.123");
        assert_eq!(time(SqlServer, "smalldatetime", "2024-01-31 10:00:00.5"), "2024-01-31 10:00:00");
        assert_eq!(time(Oracle, "DATE", "31.12.2024 09:30"), "2024-12-31 09:30");
        assert_eq!(time(MySql, "date", "1.2.2024"), "2024-02-01");
        assert_eq!(time(Postgres, "timestamp with time zone", "2024-01-31T10:00:00Z"), "2024-01-31 10:00:00 +00:00");
        assert_eq!(time(Postgres, "timestamp without time zone", "2024-01-31T10:00:00Z"), "2024-01-31 10:00:00");
        assert_eq!(time(Postgres, "date", "infinity"), "infinity");
        assert_eq!(v(SqlServer, "datetime", Text, p(" ")), Value::Null);
    }

    #[test]
    fn numbers_with_a_comma() {
        assert_eq!(point("12.345.678,9").as_deref(), Some("12345678.9"));
        for no in ["1,2,3", "1234.567,8", "a,5", "5", ",5", "1,"] {
            assert_eq!(point(no), None, "{no}");
        }
    }
}
