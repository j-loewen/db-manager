//! SQL for changing the structure of a database.

use crate::dialect::DbKind;
use crate::schema::ObjectKind;

/// A column in the "New table" and "Add column" dialogs.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct NewColumn {
    pub name: String,
    pub type_name: String,
    pub key: bool,
    pub not_null: bool,
    pub unique: bool,
    /// As typed: a number, a word in quotes, or an expression.
    pub default: String,
}

/// A default as SQL: numbers, quoted text, keywords and brackets as they
/// are, everything else as text.
fn default(kind: DbKind, text: &str) -> String {
    let t = text.trim();
    let word = t.to_uppercase();
    let sql = t.parse::<f64>().is_ok_and(f64::is_finite)
        || matches!(word.as_str(), "NULL" | "TRUE" | "FALSE" | "CURRENT_TIMESTAMP" | "CURRENT_DATE" | "CURRENT_TIME")
        || (t.len() > 1 && t.starts_with('\'') && t.ends_with('\''))
        || (t.starts_with('(') && t.ends_with(')'));
    if sql { t.to_string() } else { kind.literal(&crate::Value::text(t)) }
}

fn column(kind: DbKind, c: &NewColumn, key_here: bool) -> String {
    let mut s = kind.quote(c.name.trim());
    for part in [c.type_name.trim(), if key_here { "PRIMARY KEY" } else { "" }] {
        if !part.is_empty() {
            s.push(' ');
            s.push_str(part);
        }
    }
    if c.not_null {
        s.push_str(" NOT NULL");
    }
    if c.unique && !key_here {
        s.push_str(" UNIQUE");
    }
    if !c.default.trim().is_empty() {
        s.push_str(&format!(" DEFAULT {}", default(kind, &c.default)));
    }
    s
}

fn check_names(columns: &[NewColumn]) -> Result<(), String> {
    for (i, c) in columns.iter().enumerate() {
        let name = c.name.trim();
        if name.is_empty() {
            return Err(format!("Column {} needs a name.", i + 1));
        }
        if columns[..i].iter().any(|o| o.name.trim().eq_ignore_ascii_case(name)) {
            return Err(format!("There are two columns named {name}."));
        }
    }
    Ok(())
}

pub fn create_table(kind: DbKind, name: &str, columns: &[NewColumn]) -> Result<String, String> {
    if name.trim().is_empty() {
        return Err("The table needs a name.".into());
    }
    if columns.is_empty() {
        return Err("The table needs a column.".into());
    }
    check_names(columns)?;
    let keys: Vec<&NewColumn> = columns.iter().filter(|c| c.key).collect();
    let mut lines: Vec<String> = columns.iter().map(|c| column(kind, c, c.key && keys.len() == 1)).collect();
    if keys.len() > 1 {
        let names: Vec<String> = keys.iter().map(|c| kind.quote(c.name.trim())).collect();
        lines.push(format!("PRIMARY KEY ({})", names.join(", ")));
    }
    Ok(format!("CREATE TABLE {} (\n\t{}\n)", kind.quote(name.trim()), lines.join(",\n\t")))
}

pub fn add_column(kind: DbKind, table: &str, c: &NewColumn) -> Result<String, String> {
    check_names(std::slice::from_ref(c))?;
    if kind == DbKind::Sqlite {
        if c.key || c.unique {
            return Err("SQLite cannot add a key or unique column to an existing table.".into());
        }
        let empty = c.default.trim().is_empty() || c.default.trim().eq_ignore_ascii_case("null");
        if c.not_null && empty {
            return Err("A column that must not be NULL needs a default for the existing rows.".into());
        }
    }
    Ok(format!("ALTER TABLE {} ADD COLUMN {}", kind.quote(table), column(kind, c, false)))
}

pub fn rename_column(kind: DbKind, table: &str, from: &str, to: &str) -> Result<String, String> {
    if to.trim().is_empty() {
        return Err("The column needs a name.".into());
    }
    Ok(format!("ALTER TABLE {} RENAME COLUMN {} TO {}", kind.quote(table), kind.quote(from), kind.quote(to.trim())))
}

pub fn drop_column(kind: DbKind, table: &str, name: &str) -> String {
    format!("ALTER TABLE {} DROP COLUMN {}", kind.quote(table), kind.quote(name))
}

pub fn rename_table(kind: DbKind, from: &str, to: &str) -> Result<String, String> {
    if to.trim().is_empty() {
        return Err("The table needs a name.".into());
    }
    Ok(format!("ALTER TABLE {} RENAME TO {}", kind.quote(from), kind.quote(to.trim())))
}

pub fn drop_object(kind: DbKind, object: ObjectKind, name: &str) -> String {
    format!("DROP {} {}", object.word().to_uppercase(), kind.quote(name))
}

pub fn create_index(kind: DbKind, name: &str, table: &str, columns: &[String], unique: bool) -> Result<String, String> {
    if name.trim().is_empty() {
        return Err("The index needs a name.".into());
    }
    if columns.is_empty() {
        return Err("Choose at least one column.".into());
    }
    let cols: Vec<String> = columns.iter().map(|c| kind.quote(c)).collect();
    Ok(format!(
        "CREATE {}INDEX {} ON {} ({})",
        if unique { "UNIQUE " } else { "" },
        kind.quote(name.trim()),
        kind.quote(table),
        cols.join(", ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tables_and_columns() {
        let k = DbKind::Sqlite;
        let col = |n: &str, t: &str| NewColumn { name: n.into(), type_name: t.into(), ..Default::default() };
        let id = NewColumn { key: true, ..col("id", "INTEGER") };
        let city = NewColumn { not_null: true, default: "Köln's".into(), ..col("city", "TEXT") };
        assert_eq!(
            create_table(k, "t", &[id.clone(), city.clone()]).unwrap(),
            "CREATE TABLE [t] (\n\t[id] INTEGER PRIMARY KEY,\n\t[city] TEXT NOT NULL DEFAULT 'Köln''s'\n)"
        );
        let two = [id.clone(), NewColumn { key: true, ..col("b", "") }];
        assert!(create_table(k, "t", &two).unwrap().ends_with("[id] INTEGER,\n\t[b],\n\tPRIMARY KEY ([id], [b])\n)"));
        assert!(create_table(k, "t", &[id.clone(), col("ID", "")]).is_err());
        assert_eq!(
            add_column(k, "t", &city).unwrap(),
            "ALTER TABLE [t] ADD COLUMN [city] TEXT NOT NULL DEFAULT 'Köln''s'"
        );
        assert!(add_column(k, "t", &NewColumn { default: String::new(), ..city }).is_err());
        assert_eq!(default(k, "0"), "0");
        assert_eq!(default(k, "(datetime('now'))"), "(datetime('now'))");
        assert_eq!(
            create_index(k, "i", "t", &["a".into(), "b".into()], true).unwrap(),
            "CREATE UNIQUE INDEX [i] ON [t] ([a], [b])"
        );
        assert_eq!(drop_object(k, ObjectKind::View, "v"), "DROP VIEW [v]");
    }
}
