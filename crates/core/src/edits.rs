//! Changes made in the grid that are not saved yet.

use crate::dialect::DbKind;
use crate::query::{Statement, table_name};
use crate::schema::{Identity, TableInfo};
use crate::value::Value;
use std::collections::{BTreeMap, HashMap};

/// A row as read: the hidden row number (if the table is identified by it)
/// and the values of all columns.
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub row_id: Option<i64>,
    pub values: Vec<Value>,
}

/// Identifies a row, whatever its position is now.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RowKey(Vec<u8>);

impl RowKey {
    pub fn of(table: &TableInfo, row: &Row) -> Option<RowKey> {
        let mut out = Vec::new();
        match &table.identity {
            Identity::RowId(_) => out.extend(row.row_id?.to_le_bytes()),
            Identity::Key(cols) => {
                for &c in cols {
                    let (tag, bytes): (u8, Vec<u8>) = match &row.values[c] {
                        Value::Null => (0, Vec::new()),
                        Value::Int(i) => (1, i.to_le_bytes().to_vec()),
                        Value::Real(r) => (2, r.to_le_bytes().to_vec()),
                        Value::Text(s) => (3, s.as_bytes().to_vec()),
                        Value::Blob(b) => (4, b.clone()),
                        // A key too long to hold cannot identify the row.
                        Value::Big { .. } => return None,
                    };
                    out.push(tag);
                    out.extend((bytes.len() as u64).to_le_bytes());
                    out.extend(bytes);
                }
            }
            Identity::None(_) => return None,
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
        let name = table_name(kind, table);
        let mut out = Vec::new();
        let edits = || self.order.iter().filter_map(|k| Some((k, self.rows.get(k)?)));
        for (key, edit) in edits().filter(|(_, e)| e.deleted) {
            let mut params = Vec::new();
            let all: Vec<usize> = (0..table.columns.len()).collect();
            let cond = condition(kind, table, &edit.original, &all, &mut params);
            out.push((Origin::Row(key.clone()), Statement { sql: format!("DELETE FROM {name} WHERE {cond}"), params }));
        }
        for (key, edit) in edits().filter(|(_, e)| !e.deleted) {
            let mut params = Vec::new();
            let set: Vec<String> = edit
                .set
                .iter()
                .map(|(&c, v)| {
                    params.push(v.clone());
                    format!("{} = {}", kind.quote(&table.columns[c].name), kind.param(params.len()))
                })
                .collect();
            let changed: Vec<usize> = edit.set.keys().copied().collect();
            let cond = condition(kind, table, &edit.original, &changed, &mut params);
            let sql = format!("UPDATE {name} SET {} WHERE {cond}", set.join(", "));
            out.push((Origin::Row(key.clone()), Statement { sql, params }));
        }
        for (i, row) in self.new_rows.iter().enumerate() {
            let sql = if row.is_empty() {
                format!("INSERT INTO {name} DEFAULT VALUES")
            } else {
                let cols: Vec<String> = row.keys().map(|&c| kind.quote(&table.columns[c].name)).collect();
                let marks: Vec<String> = (1..=row.len()).map(|n| kind.param(n)).collect();
                format!("INSERT INTO {name} ({}) VALUES ({})", cols.join(", "), marks.join(", "))
            };
            out.push((Origin::New(i), Statement { sql, params: row.values().cloned().collect() }));
        }
        out
    }

    /// The same statements with their values written out, for reading.
    pub fn preview(&self, kind: DbKind, table: &TableInfo) -> String {
        let mut out = String::new();
        for (_, s) in self.statements(kind, table) {
            out.push_str(&with_values(kind, &s));
            out.push_str(";\n");
        }
        out
    }
}

/// Reads one value of a row as a whole.
pub fn cell(kind: DbKind, table: &TableInfo, row: &Row, col: usize) -> Statement {
    let mut params = Vec::new();
    let cond = condition(kind, table, row, &[], &mut params);
    let name = kind.quote(&table.columns[col].name);
    Statement { sql: format!("SELECT {name} FROM {} WHERE {cond}", table_name(kind, table)), params }
}

/// The row's identity, and that `check` still has the values that were read.
fn condition(kind: DbKind, table: &TableInfo, row: &Row, check: &[usize], params: &mut Vec<Value>) -> String {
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
            Value::Big { .. } => {}
            _ => {
                params.push(value.clone());
                let p = kind.param(params.len());
                // Whatever the column's collation: "a" is not "A" here.
                let binary = kind == DbKind::Sqlite && matches!(value, Value::Text(_));
                parts.push(format!("{name} = {p}{}", if binary { " COLLATE BINARY" } else { "" }));
            }
        }
    };
    let key: &[usize] = match &table.identity {
        Identity::Key(cols) => cols,
        _ => &[],
    };
    for &c in key {
        same(c, params);
    }
    for &c in check.iter().filter(|c| !key.contains(c)) {
        same(c, params);
    }
    if let (Identity::RowId(name), Some(id)) = (&table.identity, row.row_id) {
        params.push(Value::Int(id));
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
    use crate::schema::{ColumnInfo, ObjectKind};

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
            triggers: vec![],
            sql: String::new(),
        }
    }

    fn row(id: i64) -> Row {
        Row { row_id: Some(id), values: vec![Value::Int(id), Value::text("it's"), Value::Null] }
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
    fn hidden_row_number() {
        let t = table(Identity::RowId("rowid".into()));
        let mut e = Edits::default();
        let r = row(7);
        e.set(RowKey::of(&t, &r).unwrap(), &r, 2, Value::Int(1));
        assert_eq!(e.preview(DbKind::Sqlite, &t), "UPDATE [t] SET [city] = 1 WHERE rowid = 7 AND [city] IS NULL;\n");
    }
}
