//! SQL for reading a table page by page.

use crate::dialect::DbKind;
use crate::filter::Filter;
use crate::schema::{ColumnInfo, Identity, TableInfo};
use crate::value::{BIG, Value};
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

/// SQL Server types whose values can be very long.
fn is_long(c: &ColumnInfo) -> bool {
    matches!(c.base_type().as_str(), "text" | "ntext" | "image" | "xml" | "json")
        || c.type_name.to_lowercase().ends_with("(max)")
}

/// The columns of a page that are followed by their length at the end of the
/// row, so that the driver can tell a shortened value from a whole one.
pub fn long_columns(kind: DbKind, table: &TableInfo) -> Vec<usize> {
    if kind != DbKind::SqlServer {
        return Vec::new();
    }
    (0..table.columns.len()).filter(|&i| is_long(&table.columns[i])).collect()
}

/// A column as an expression that can be read, compared and cut.
fn readable(kind: DbKind, c: &ColumnInfo) -> String {
    let name = kind.quote(&c.name);
    if kind != DbKind::SqlServer {
        return name;
    }
    match c.base_type().as_str() {
        "text" | "ntext" | "xml" | "json" => format!("CAST({name} AS nvarchar(max))"),
        "image" => format!("CAST({name} AS varbinary(max))"),
        "geometry" | "geography" | "hierarchyid" => format!("{name}.ToString()"),
        _ => name,
    }
}

pub(crate) fn whole_value(kind: DbKind, c: &ColumnInfo) -> String {
    let e = readable(kind, c);
    let name = kind.quote(&c.name);
    if e == name { name } else { format!("{e} AS {name}") }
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
            let column = &self.table.columns[*col];
            let name = readable(kind, column);
            parts.push(match filter {
                Filter::Null => format!("{name} IS NULL"),
                Filter::NotNull => format!("{name} IS NOT NULL"),
                Filter::Compare(op, v) => {
                    params.push(v.clone());
                    format!("{name} {op} {}", kind.param(params.len()))
                }
                Filter::Contains(t) => {
                    let mut escaped = t.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_");
                    let mut name = name;
                    if kind == DbKind::SqlServer {
                        escaped = escaped.replace('[', "\\[");
                        // As it is shown, not in the server's language.
                        name = match column.base_type().as_str() {
                            "date" | "time" | "datetime" | "datetime2" | "smalldatetime" | "datetimeoffset" => {
                                format!("CONVERT(varchar(40), {name}, 121)")
                            }
                            "binary" | "varbinary" | "image" | "timestamp" | "rowversion" => {
                                format!("CONVERT(varchar(max), {name}, 1)")
                            }
                            _ => name,
                        };
                    }
                    params.push(Value::Text(format!("%{escaped}%")));
                    format!("{name} LIKE {} ESCAPE '\\'", kind.param(params.len()))
                }
            });
        }
        if parts.is_empty() { String::new() } else { format!(" WHERE {}", parts.join(" AND ")) }
    }

    fn select(&self, kind: DbKind, page: bool) -> Statement {
        let mut params = Vec::new();
        let mut cols: Vec<String> = self.table.columns.iter().map(|c| whole_value(kind, c)).collect();
        if page {
            // Long values stay on the server; the grid shows their start.
            for i in long_columns(kind, &self.table) {
                let c = &self.table.columns[i];
                let (name, e) = (kind.quote(&c.name), readable(kind, c));
                cols[i] =
                    format!("CASE WHEN DATALENGTH({name}) > {BIG} THEN SUBSTRING({e}, 1, 128) ELSE {e} END AS {name}");
                cols.push(format!("DATALENGTH({name})"));
            }
        }
        // A stable order, so that pages do not overlap.
        let mut order: Vec<String> = Vec::new();
        if let Some((col, desc)) = self.sort {
            order.push(format!("{}{}", kind.quote(&self.table.columns[col].name), if desc { " DESC" } else { "" }));
        }
        match &self.table.identity {
            Identity::RowId(name) => {
                if page {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::ObjectKind;

    #[test]
    fn long_values_stay_on_the_server() {
        let col = |n: &str, t: &str| ColumnInfo { name: n.into(), type_name: t.into(), ..Default::default() };
        let table = TableInfo {
            kind: ObjectKind::Table,
            schema: Some("dbo".into()),
            name: "t".into(),
            columns: vec![col("id", "int"), col("note", "nvarchar(max)"), col("at", "datetime")],
            identity: Identity::Key(vec![0]),
            indexes: vec![],
            foreign_keys: vec![],
            triggers: vec![],
            sql: String::new(),
        };
        let mut q = TableQuery::all(Arc::new(table));
        assert_eq!(
            q.page(DbKind::SqlServer, 500, 500).sql,
            "SELECT [id], CASE WHEN DATALENGTH([note]) > 65536 THEN SUBSTRING([note], 1, 128) ELSE [note] END AS [note], \
             [at], DATALENGTH([note]) FROM [dbo].[t] ORDER BY [id] OFFSET 500 ROWS FETCH NEXT 500 ROWS ONLY"
        );
        assert_eq!(q.rows(DbKind::SqlServer).sql, "SELECT [id], [note], [at] FROM [dbo].[t] ORDER BY [id]");
        q.filters = vec![(2, Filter::Contains("2024[".into()))];
        let s = q.count(DbKind::SqlServer);
        assert!(s.sql.ends_with("WHERE CONVERT(varchar(40), [at], 121) LIKE @P1 ESCAPE '\\'"), "{}", s.sql);
        assert_eq!(s.params, vec![Value::text("%2024\\[%")]);
    }
}
