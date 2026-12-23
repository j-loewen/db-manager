//! SQL for reading a table page by page.

use crate::dialect::DbKind;
use crate::filter::Filter;
use crate::schema::{Identity, TableInfo};
use crate::value::Value;
use std::sync::Arc;

/// SQL with the values for its parameters.
#[derive(Clone, Debug, PartialEq)]
pub struct Statement {
    pub sql: String,
    pub params: Vec<Value>,
}

/// Which rows of a table, in which order.
#[derive(Clone, Debug)]
pub struct TableQuery {
    pub table: Arc<TableInfo>,
    /// Column index and filter.
    pub filters: Vec<(usize, Filter)>,
    /// Column index, descending.
    pub sort: Option<(usize, bool)>,
}

pub fn table_name(kind: DbKind, table: &TableInfo) -> String {
    match &table.schema {
        Some(s) => format!("{}.{}", kind.quote(s), kind.quote(&table.name)),
        None => kind.quote(&table.name),
    }
}

impl TableQuery {
    pub fn all(table: Arc<TableInfo>) -> Self {
        TableQuery { table, filters: Vec::new(), sort: None }
    }

    /// Whether every row starts with the hidden row number.
    pub fn has_row_id(&self) -> bool {
        matches!(self.table.identity, Identity::RowId(_))
    }

    fn where_clause(&self, kind: DbKind, params: &mut Vec<Value>) -> String {
        let mut parts = Vec::new();
        for (col, filter) in &self.filters {
            let name = kind.quote(&self.table.columns[*col].name);
            parts.push(match filter {
                Filter::Null => format!("{name} IS NULL"),
                Filter::NotNull => format!("{name} IS NOT NULL"),
                Filter::Compare(op, v) => {
                    params.push(v.clone());
                    format!("{name} {op} {}", kind.param(params.len()))
                }
                Filter::Contains(t) => {
                    let escaped = t.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_");
                    params.push(Value::Text(format!("%{escaped}%")));
                    format!("{name} LIKE {} ESCAPE '\\'", kind.param(params.len()))
                }
            });
        }
        if parts.is_empty() { String::new() } else { format!(" WHERE {}", parts.join(" AND ")) }
    }

    fn select(&self, kind: DbKind, with_row_id: bool) -> Statement {
        let mut params = Vec::new();
        let mut cols: Vec<String> = self.table.columns.iter().map(|c| kind.quote(&c.name)).collect();
        // A stable order, so that pages do not overlap.
        let mut order: Vec<String> = Vec::new();
        if let Some((col, desc)) = self.sort {
            order.push(format!("{}{}", kind.quote(&self.table.columns[col].name), if desc { " DESC" } else { "" }));
        }
        match &self.table.identity {
            Identity::RowId(name) => {
                if with_row_id {
                    cols.insert(0, name.clone());
                }
                order.push(name.clone());
            }
            Identity::Key(key) => order.extend(
                key.iter()
                    .filter(|k| self.sort.is_none_or(|s| s.0 != **k))
                    .map(|&k| kind.quote(&self.table.columns[k].name)),
            ),
            Identity::None(_) => {}
        }
        let filter = self.where_clause(kind, &mut params);
        let order = if order.is_empty() { String::new() } else { format!(" ORDER BY {}", order.join(", ")) };
        Statement {
            sql: format!("SELECT {} FROM {}{filter}{order}", cols.join(", "), table_name(kind, &self.table)),
            params,
        }
    }

    /// All rows, without the hidden row number (export).
    pub fn rows(&self, kind: DbKind) -> Statement {
        self.select(kind, false)
    }

    pub fn page(&self, kind: DbKind, offset: u64, limit: u32) -> Statement {
        let mut s = self.select(kind, true);
        match kind {
            DbKind::SqlServer | DbKind::Oracle => {
                if !s.sql.contains(" ORDER BY ") && kind == DbKind::SqlServer {
                    s.sql.push_str(" ORDER BY (SELECT NULL)");
                }
                s.sql.push_str(&format!(" OFFSET {offset} ROWS FETCH NEXT {limit} ROWS ONLY"));
            }
            _ => s.sql.push_str(&format!(" LIMIT {limit} OFFSET {offset}")),
        }
        s
    }

    pub fn count(&self, kind: DbKind) -> Statement {
        let mut params = Vec::new();
        let filter = self.where_clause(kind, &mut params);
        Statement { sql: format!("SELECT COUNT(*) FROM {}{filter}", table_name(kind, &self.table)), params }
    }
}
