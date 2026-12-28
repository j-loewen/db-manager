//! Changes made in the grid that are not saved yet.

use crate::dialect::DbKind;
use crate::query::{Statement, table_name};
use crate::schema::{ColumnInfo, Identity, TableInfo};
use crate::value::{Affinity, Value};
use std::collections::{BTreeMap, HashMap};

/// A row as read: the hidden row number (if the table is identified by it)
/// and the values of all columns.
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub row_id: Option<Value>,
    pub values: Vec<Value>,
}

/// Identifies a row, whatever its position is now.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RowKey(Vec<u8>);

impl RowKey {
    pub fn of(table: &TableInfo, row: &Row) -> Option<RowKey> {
        let mut out = Vec::new();
        let parts: Vec<&Value> = match &table.identity {
            Identity::RowId(_) => vec![row.row_id.as_ref()?],
            Identity::Key(cols) => cols.iter().map(|&c| &row.values[c]).collect(),
            Identity::None(_) => return None,
        };
        for value in parts {
            let (tag, bytes): (u8, Vec<u8>) = match value {
                Value::Null => (0, Vec::new()),
                Value::Int(i) => (1, i.to_le_bytes().to_vec()),
                Value::Real(r) => (2, r.to_le_bytes().to_vec()),
                Value::Text(s) => (3, s.as_bytes().to_vec()),
                Value::Decimal(s) => (5, s.as_bytes().to_vec()),
                Value::Blob(b) => (4, b.clone()),
                // A key too long to hold cannot identify the row.
                Value::Big { .. } => return None,
            };
            out.push(tag);
            out.extend((bytes.len() as u64).to_le_bytes());
            out.extend(bytes);
        }
        Some(RowKey(out))
    }
}

/// A change to an existing row, with the row as it was read.
#[derive(Clone, Debug)]
pub struct RowEdit {
    pub original: Row,
    pub deleted: bool,
    pub set: BTreeMap<usize, Value>,
}

/// A new row; missing columns get their default.
pub type NewRow = BTreeMap<usize, Value>;

#[derive(Clone, Debug, Default)]
pub struct Edits {
    pub rows: HashMap<RowKey, RowEdit>,
    /// The order rows were first changed in, which is the order of saving.
    order: Vec<RowKey>,
    pub new_rows: Vec<NewRow>,
}

/// Where a statement comes from, to mark the row when it fails.
#[derive(Clone, Debug, PartialEq)]
pub enum Origin {
    Row(RowKey),
    New(usize),
}

impl Edits {
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty() && self.new_rows.is_empty()
    }

    /// Changed, deleted and new rows.
    pub fn count(&self) -> usize {
        self.rows.len() + self.new_rows.len()
    }

    pub fn clear(&mut self) {
        *self = Edits::default();
    }

    fn entry(&mut self, key: RowKey, original: &Row) -> &mut RowEdit {
        if !self.rows.contains_key(&key) {
            self.order.push(key.clone());
        }
        self.rows.entry(key).or_insert_with(|| RowEdit {
            original: original.clone(),
            deleted: false,
            set: BTreeMap::new(),
        })
    }

    fn tidy(&mut self, key: &RowKey) {
        if self.rows.get(key).is_some_and(|e| !e.deleted && e.set.is_empty()) {
            self.rows.remove(key);
            self.order.retain(|k| k != key);
        }
    }

    /// Changes a cell; setting the original value takes the change back.
    pub fn set(&mut self, key: RowKey, original: &Row, col: usize, value: Value) {
        let edit = self.entry(key.clone(), original);
        if edit.original.values[col] == value {
            edit.set.remove(&col);
        } else {
            edit.set.insert(col, value);
        }
        self.tidy(&key);
    }

    pub fn set_deleted(&mut self, key: RowKey, original: &Row, deleted: bool) {
        self.entry(key.clone(), original).deleted = deleted;
        self.tidy(&key);
    }

    pub fn revert(&mut self, key: &RowKey) {
        self.rows.remove(key);
        self.order.retain(|k| k != key);
    }

    /// The statements that write everything: deletes first, so that a new
    /// row can take over a deleted one's key.
    pub fn statements(&self, kind: DbKind, table: &TableInfo) -> Vec<(Origin, Statement)> {
        self.build(kind, table, false)
    }

    /// `preview`: with less detail, for reading.
    fn build(&self, kind: DbKind, table: &TableInfo, preview: bool) -> Vec<(Origin, Statement)> {
        let name = table_name(kind, table);
        let mut out = Vec::new();
        let edits = || self.order.iter().filter_map(|k| Some((k, self.rows.get(k)?)));
        for (key, edit) in edits().filter(|(_, e)| e.deleted) {
            let mut params = Vec::new();
            let all: Vec<usize> = (0..table.columns.len()).collect();
            let cond = condition(kind, table, &edit.original, &all, &mut params, preview);
            out.push((Origin::Row(key.clone()), Statement { sql: format!("DELETE FROM {name} WHERE {cond}"), params }));
        }
        for (key, edit) in edits().filter(|(_, e)| !e.deleted) {
            let mut params = Vec::new();
            let set: Vec<String> = edit
                .set
                .iter()
                .map(|(&c, v)| {
                    let column = &table.columns[c];
                    format!("{} = {}", kind.quote(&column.name), new_value(kind, column, v, &mut params, preview))
                })
                .collect();
            let mut changed: Vec<usize> = edit.set.keys().copied().collect();
            // Another row may have the address by now.
            if kind == DbKind::Postgres && matches!(table.identity, Identity::RowId(_)) {
                changed = (0..table.columns.len()).collect();
            }
            let cond = condition(kind, table, &edit.original, &changed, &mut params, preview);
            let sql = format!("UPDATE {name} SET {} WHERE {cond}", set.join(", "));
            out.push((Origin::Row(key.clone()), Statement { sql, params }));
        }
        for (i, row) in self.new_rows.iter().enumerate() {
            let mut params = Vec::new();
            let sql = if row.is_empty() && kind == DbKind::Oracle {
                let first = table.columns.iter().find(|c| !c.generated || c.auto).or(table.columns.first());
                let first = first.map(|c| kind.quote(&c.name)).unwrap_or_default();
                format!("INSERT INTO {name} ({first}) VALUES (DEFAULT)")
            } else if row.is_empty() && kind == DbKind::MySql {
                format!("INSERT INTO {name} () VALUES ()")
            } else if row.is_empty() {
                format!("INSERT INTO {name} DEFAULT VALUES")
            } else {
                let cols: Vec<String> = row.keys().map(|&c| kind.quote(&table.columns[c].name)).collect();
                let marks: Vec<String> =
                    row.iter().map(|(&c, v)| new_value(kind, &table.columns[c], v, &mut params, preview)).collect();
                format!("INSERT INTO {name} ({}) VALUES ({})", cols.join(", "), marks.join(", "))
            };
            out.push((Origin::New(i), Statement { sql, params }));
        }
        out
    }

    /// The same statements with their values written out, for reading.
    pub fn preview(&self, kind: DbKind, table: &TableInfo) -> String {
        let mut out = String::new();
        for (_, s) in self.build(kind, table, true) {
            out.push_str(&with_values(kind, &s));
            out.push_str(";\n");
        }
        out
    }
}

/// Adds a row with values for these columns.
pub fn insert(kind: DbKind, table: &TableInfo, columns: &[usize], row: &[Value], params: &mut Vec<Value>) -> String {
    let marks: Vec<String> =
        columns.iter().zip(row).map(|(&c, v)| new_value(kind, &table.columns[c], v, params, false)).collect();
    format!("{} ({})", insert_into(kind, table, columns), marks.join(", "))
}

/// `INSERT INTO t (a, b) VALUES`
pub fn insert_into(kind: DbKind, table: &TableInfo, columns: &[usize]) -> String {
    let names: Vec<String> = columns.iter().map(|&c| kind.quote(&table.columns[c].name)).collect();
    // The numbers of the file instead of the server's own.
    let always = |c: &&usize| table.columns[**c].generated && table.columns[**c].auto;
    let own =
        if kind == DbKind::Postgres && columns.iter().any(|c| always(&c)) { "OVERRIDING SYSTEM VALUE " } else { "" };
    format!("INSERT INTO {} ({}) {own}VALUES", table_name(kind, table), names.join(", "))
}

/// Reads one value of a row as a whole.
pub fn cell(kind: DbKind, table: &TableInfo, row: &Row, col: usize) -> Statement {
    let mut params = Vec::new();
    let cond = condition(kind, table, row, &[], &mut params, false);
    let name = crate::query::whole_value(kind, &table.columns[col]);
    Statement { sql: format!("SELECT {name} FROM {} WHERE {cond}", table_name(kind, table)), params }
}

/// A value to write. Typed databases reject a NULL of another type, so it
/// stands in the text.
fn new_value(kind: DbKind, column: &ColumnInfo, v: &Value, params: &mut Vec<Value>, preview: bool) -> String {
    // For Oracle, empty text is NULL.
    let empty = kind == DbKind::Oracle && matches!(v, Value::Text(t) if t.is_empty());
    if (v.is_null() || empty) && kind.is_server() {
        return "NULL".into();
    }
    params.push(v.clone());
    let p = kind.param(params.len());
    match column.base_type().as_str() {
        "xmltype" if kind == DbKind::Oracle => format!("XMLTYPE({p})"),
        "boolean" if kind == DbKind::Oracle && !preview => format!("TO_BOOLEAN({p})"),
        _ => p,
    }
}

/// `column = value` for Oracle, by the column's type; None for types that
/// cannot be compared.
fn same_oracle(
    name: &str,
    column: &ColumnInfo,
    value: &Value,
    params: &mut Vec<Value>,
    preview: bool,
) -> Option<String> {
    let base = column.base_type();
    let lob = matches!(base.as_str(), "clob" | "nclob" | "blob" | "json" | "xmltype");
    if crate::query::is_opaque(column) || base == "vector" {
        return None;
    }
    let mut param = |v: Value| {
        params.push(v);
        DbKind::Oracle.param(params.len())
    };
    if lob && !preview {
        let whole = crate::query::readable(DbKind::Oracle, column);
        // Outside of a LOB column a parameter can have 4000 bytes at most.
        return Some(match value {
            Value::Blob(b) => {
                let mut parts = vec![format!("DBMS_LOB.GETLENGTH({whole}) = {}", param(Value::Int(b.len() as i64)))];
                for (n, part) in b.chunks(2000).enumerate() {
                    let p = param(Value::Blob(part.to_vec()));
                    let (len, at) = (part.len(), n * 2000 + 1);
                    parts.push(format!("DBMS_LOB.COMPARE({whole}, TO_BLOB({p}), {len}, {at}, 1) = 0"));
                }
                parts.join(" AND ")
            }
            v => {
                let (text, mut parts) = (v.to_text(), Vec::new());
                let mut rest = text.as_ref();
                while !rest.is_empty() {
                    let (part, more) = rest.split_at(rest.floor_char_boundary(4000));
                    parts.push(format!("TO_CLOB({})", param(Value::text(part))));
                    rest = more;
                }
                format!("DBMS_LOB.COMPARE({whole}, {}) = 0", parts.join(" || "))
            }
        });
    }
    let p = &param(value.clone());
    Some(match base.as_str() {
        _ if preview => format!("{name} = {p}"),
        "binary_float" => format!("{name} = TO_BINARY_FLOAT({p})"),
        "boolean" => format!("{name} = TO_BOOLEAN({p})"),
        _ => format!("{name} = {p}"),
    })
}

/// `column = value` for PostgreSQL. What has no = or a lenient one is
/// compared as text.
fn same_postgres(name: &str, column: &ColumnInfo, p: &str, key: bool, preview: bool) -> String {
    match column.base_type().as_str() {
        // A number in the SQL would be compared as a double.
        "real" if preview => format!("{name} = {p}::real"),
        _ if key => format!("{name} = {}", crate::query::postgres_parameter(column, p.to_string())),
        _ if column.affinity.is_number() || column.affinity == Affinity::Binary => format!("{name} = {p}"),
        // As text they have a length that is not shown.
        "inet" | "cidr" => format!("{name} = {p}"),
        // Whatever the column's collation.
        "text" | "varchar" if !preview => format!("{name} = {p} COLLATE \"C\""),
        "text" | "varchar" | "char" | "boolean" | "date" | "time" | "timetz" | "timestamp" | "timestamptz" | "uuid" => {
            format!("{name} = {p}")
        }
        _ => format!("{name}::text = {p}"),
    }
}

/// `column = value` for MySQL.
fn same_mysql(
    name: &str,
    column: &ColumnInfo,
    value: &Value,
    params: &mut Vec<Value>,
    key: bool,
    preview: bool,
) -> String {
    let mut param = || {
        params.push(value.clone());
        DbKind::MySql.param(params.len())
    };
    let p = param();
    match column.affinity {
        _ if column.base_type().starts_with("float") => {
            param();
            crate::query::mysql_float(name, &p)
        }
        a if key || a.is_number() || a == Affinity::Binary => format!("{name} = {p}"),
        _ if column.base_type() == "json" => format!("CAST({name} AS CHAR) = {p}"),
        _ if preview => format!("{name} = {p}"),
        _ => format!("{} = CAST({p} AS BINARY)", crate::query::mysql_bytes(name)),
    }
}

/// `column = value` for SQL Server, by the column's type; None for types that
/// cannot be compared.
fn same_sqlserver(name: &str, column: &ColumnInfo, value: &Value, p: &str, key: bool, preview: bool) -> Option<String> {
    let base = column.base_type();
    let text = matches!(value, Value::Text(_));
    Some(match base.as_str() {
        "sql_variant" | "geometry" | "geography" => return None,
        _ if preview => format!("{name} = {p}"),
        "text" | "ntext" | "xml" | "json" => format!("CAST({name} AS nvarchar(max)) = {p} COLLATE Latin1_General_BIN2"),
        "image" => format!("CAST({name} AS varbinary(max)) = {p}"),
        "real" | "hierarchyid" => format!("{name} = CAST({p} AS {base})"),
        // Compared as nvarchar, the key's index would not be used.
        "char" | "varchar" if key && text => format!("{name} = CAST({p} AS varchar(8000))"),
        "char" | "varchar" | "nchar" | "nvarchar" if !key && text => {
            format!("{name} = {p} COLLATE Latin1_General_BIN2")
        }
        _ => format!("{name} = {p}"),
    })
}

/// The row's identity, and that `check` still has the values that were read.
fn condition(
    kind: DbKind,
    table: &TableInfo,
    row: &Row,
    check: &[usize],
    params: &mut Vec<Value>,
    preview: bool,
) -> String {
    let key: &[usize] = match &table.identity {
        Identity::Key(cols) => cols,
        _ => &[],
    };
    let mut parts = Vec::new();
    let mut same = |col: usize, params: &mut Vec<Value>| {
        let value = &row.values[col];
        let name = kind.quote(&table.columns[col].name);
        match value {
            Value::Null => parts.push(format!("{name} IS NULL")),
            // Only the start is known; the length has to do.
            Value::Big { text, len, .. } if kind == DbKind::Sqlite => {
                params.push(Value::Int(*len as i64));
                let p = kind.param(params.len());
                let expr = if *text { format!("CAST({name} AS BLOB)") } else { name };
                parts.push(format!("length({expr}) = {p}"));
            }
            Value::Big { len, .. } if kind == DbKind::SqlServer => {
                params.push(Value::Int(*len as i64));
                parts.push(format!("DATALENGTH({name}) = {}", kind.param(params.len())));
            }
            // The length of the types whose length is asked for.
            Value::Big { len, .. } if kind == DbKind::Oracle && crate::query::is_long(kind, &table.columns[col]) => {
                params.push(Value::Int(*len as i64));
                parts.push(format!("DBMS_LOB.GETLENGTH({name}) = {}", kind.param(params.len())));
            }
            Value::Big { len, .. } if kind == DbKind::Postgres && crate::query::is_long(kind, &table.columns[col]) => {
                params.push(Value::Int(*len as i64));
                let length = crate::query::postgres_length(&table.columns[col]);
                parts.push(format!("{length} = {}", kind.param(params.len())));
            }
            Value::Big { len, .. } if kind == DbKind::MySql => {
                params.push(Value::Int(*len as i64));
                parts.push(format!("LENGTH({name}) = {}", kind.param(params.len())));
            }
            Value::Big { .. } => {}
            _ if kind == DbKind::MySql => {
                let column = &table.columns[col];
                parts.push(same_mysql(&name, column, value, params, key.contains(&col), preview));
            }
            _ if kind == DbKind::Postgres => {
                params.push(value.clone());
                let p = kind.param(params.len());
                parts.push(same_postgres(&name, &table.columns[col], &p, key.contains(&col), preview));
            }
            // Not NULL, but EMPTY_CLOB(); a parameter would be NULL.
            Value::Text(t) if kind == DbKind::Oracle && t.is_empty() => {
                parts.push(format!("DBMS_LOB.GETLENGTH({name}) = 0"));
            }
            Value::Blob(b) if kind == DbKind::Oracle && b.is_empty() => {
                parts.push(format!("DBMS_LOB.GETLENGTH({name}) = 0"));
            }
            _ if kind == DbKind::Oracle => {
                parts.extend(same_oracle(&name, &table.columns[col], value, params, preview));
            }
            _ if kind == DbKind::SqlServer => {
                let p = kind.param(params.len() + 1);
                let column = &table.columns[col];
                if let Some(same) = same_sqlserver(&name, column, value, &p, key.contains(&col), preview) {
                    params.push(value.clone());
                    parts.push(same);
                }
            }
            _ => {
                params.push(value.clone());
                let p = kind.param(params.len());
                // Whatever the column's collation: "a" is not "A" here.
                let binary = kind == DbKind::Sqlite && matches!(value, Value::Text(_));
                parts.push(format!("{name} = {p}{}", if binary { " COLLATE BINARY" } else { "" }));
            }
        }
    };
    for &c in key {
        same(c, params);
    }
    for &c in check.iter().filter(|c| !key.contains(c)) {
        same(c, params);
    }
    if let (Identity::RowId(name), Some(id)) = (&table.identity, &row.row_id) {
        params.push(id.clone());
        parts.insert(0, format!("{name} = {}", kind.param(params.len())));
    }
    parts.join(" AND ")
}

/// Writes the values into the statement in place of the parameters.
pub fn with_values(kind: DbKind, s: &Statement) -> String {
    use crate::sql::token::{TokenKind, tokenize};
    let mut out = String::new();
    let mut next = 0;
    for t in tokenize(&s.sql, kind) {
        if t.kind == TokenKind::Param {
            let n = t.text(&s.sql)[1..].trim_start_matches(['P', 'p']).parse::<usize>().unwrap_or(next + 1);
            next = n;
            out.push_str(&s.params.get(n - 1).map(|v| kind.literal(v)).unwrap_or_default());
        } else {
            out.push_str(t.text(&s.sql));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::ObjectKind;

    fn table(identity: Identity) -> TableInfo {
        let col = |n: &str| ColumnInfo { name: n.into(), ..Default::default() };
        TableInfo {
            kind: ObjectKind::Table,
            schema: None,
            name: "t".into(),
            columns: vec![col("id"), col("name"), col("city")],
            identity,
            indexes: vec![],
            foreign_keys: vec![],
            checks: vec![],
            triggers: vec![],
            sql: String::new(),
        }
    }

    fn row(id: i64) -> Row {
        Row { row_id: Some(Value::Int(id)), values: vec![Value::Int(id), Value::text("it's"), Value::Null] }
    }

    #[test]
    fn preview_in_order() {
        let t = table(Identity::Key(vec![0]));
        let mut e = Edits::default();
        let (r1, r2) = (row(1), row(2));
        let (k1, k2) = (RowKey::of(&t, &r1).unwrap(), RowKey::of(&t, &r2).unwrap());
        e.set(k1.clone(), &r1, 1, Value::text("x"));
        e.set(k1.clone(), &r1, 2, Value::Int(5));
        e.set_deleted(k2, &r2, true);
        e.new_rows.push(NewRow::from([(1, Value::text("new"))]));
        e.new_rows.push(NewRow::new());
        assert_eq!(
            e.preview(DbKind::Sqlite, &t),
            "DELETE FROM [t] WHERE [id] = 2 AND [name] = 'it''s' COLLATE BINARY AND [city] IS NULL;\n\
             UPDATE [t] SET [name] = 'x', [city] = 5 WHERE [id] = 1 AND [name] = 'it''s' COLLATE BINARY AND [city] IS NULL;\n\
             INSERT INTO [t] ([name]) VALUES ('new');\n\
             INSERT INTO [t] DEFAULT VALUES;\n"
        );
        assert_eq!(e.count(), 4);
        // Back to the original value: no change left.
        e.set(k1.clone(), &r1, 1, Value::text("it's"));
        e.set(k1.clone(), &r1, 2, Value::Null);
        assert!(!e.rows.contains_key(&k1));
    }

    #[test]
    fn typed_comparisons() {
        let mut t = table(Identity::Key(vec![0]));
        t.schema = Some("dbo".into());
        for (c, ty) in t.columns.iter_mut().zip(["varchar(20)", "nvarchar(50)", "real"]) {
            c.type_name = ty.into();
        }
        let r = Row { row_id: None, values: vec![Value::text("k"), Value::text("a"), Value::Real(0.1)] };
        let mut e = Edits::default();
        let k = RowKey::of(&t, &r).unwrap();
        e.set(k.clone(), &r, 1, Value::Null);
        e.set(k, &r, 2, Value::Real(0.5));
        let s = &e.statements(DbKind::SqlServer, &t)[0].1;
        assert_eq!(
            s.sql,
            "UPDATE [dbo].[t] SET [name] = NULL, [city] = @P1 WHERE [id] = CAST(@P2 AS varchar(8000)) \
             AND [name] = @P3 COLLATE Latin1_General_BIN2 AND [city] = CAST(@P4 AS real)"
        );
        assert_eq!(s.params.len(), 4);
        assert_eq!(
            e.preview(DbKind::SqlServer, &t),
            "UPDATE [dbo].[t] SET [name] = NULL, [city] = 0.5 WHERE [id] = 'k' AND [name] = 'a' AND [city] = 0.1;\n"
        );
    }

    #[test]
    fn hidden_row_number() {
        let t = table(Identity::RowId("rowid".into()));
        let mut e = Edits::default();
        let r = row(7);
        e.set(RowKey::of(&t, &r).unwrap(), &r, 2, Value::Int(1));
        assert_eq!(e.preview(DbKind::Sqlite, &t), "UPDATE [t] SET [city] = 1 WHERE rowid = 7 AND [city] IS NULL;\n");
    }
}
