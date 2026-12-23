//! SQL for changing the structure of a database.

use crate::dialect::DbKind;
use crate::schema::{ObjectInfo, ObjectKind, full_name};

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
        || (kind == DbKind::Oracle
            && (matches!(word.as_str(), "SYSDATE" | "SYSTIMESTAMP" | "USER") || word.ends_with(".NEXTVAL")))
        || (t.len() > 1 && t.starts_with('\'') && t.ends_with('\''))
        || (t.starts_with('(') && t.ends_with(')'))
        || (kind == DbKind::Postgres
            && (matches!(word.as_str(), "CURRENT_USER" | "SESSION_USER" | "LOCALTIMESTAMP" | "LOCALTIME")
                || (t.starts_with('\'') && t.contains("'::"))))
        // GETDATE() and the like.
        || (kind.is_server()
            && t.ends_with(')')
            && t.split('(').next().is_some_and(|f| !f.is_empty() && f.chars().all(|c| c.is_alphanumeric() || c == '_')));
    // MySQL takes other functions than this one only in brackets.
    if sql && kind == DbKind::MySql && t.ends_with(')') && !t.starts_with(['(', '\'']) {
        let now = ["NOW(", "CURRENT_TIMESTAMP("].iter().any(|f| word.starts_with(f));
        return if now { t.to_string() } else { format!("({t})") };
    }
    if sql { t.to_string() } else { kind.literal(&crate::Value::text(t)) }
}

/// A name as it was typed, in quotes.
fn new_name(kind: DbKind, typed: &str) -> String {
    kind.quote(&kind.stored_name(typed))
}

fn column(kind: DbKind, c: &NewColumn, key_here: bool) -> String {
    let mut s = new_name(kind, &c.name);
    let preset = match c.default.trim() {
        "" => String::new(),
        text => format!("DEFAULT {}", default(kind, text)),
    };
    // Oracle wants the default before everything else.
    let (first, last) = if kind == DbKind::Oracle { (preset, String::new()) } else { (String::new(), preset) };
    for part in [c.type_name.trim(), &first, if key_here { "PRIMARY KEY" } else { "" }] {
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
    if !last.is_empty() {
        s.push_str(&format!(" {last}"));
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
        let names: Vec<String> = keys.iter().map(|c| new_name(kind, &c.name)).collect();
        lines.push(format!("PRIMARY KEY ({})", names.join(", ")));
    }
    Ok(format!("CREATE TABLE {} (\n\t{}\n)", kind.quote_table(&kind.stored_name(name)), lines.join(",\n\t")))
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
    if kind != DbKind::Sqlite {
        let sql = column(kind, c, c.key);
        return Ok(format!("ALTER TABLE {} ADD {sql}", kind.quote_table(table)));
    }
    Ok(format!("ALTER TABLE {} ADD COLUMN {}", kind.quote_table(table), column(kind, c, false)))
}

/// The new name is taken as it is, without quotes and schema.
fn sp_rename(kind: DbKind, old: &str, new: &str, what: &str) -> String {
    let text = |s: &str| kind.literal(&crate::Value::text(s));
    format!("EXEC sp_rename {}, {}{what}", text(old), text(new.trim()))
}

pub fn rename_column(kind: DbKind, table: &str, from: &str, to: &str) -> Result<String, String> {
    if to.trim().is_empty() {
        return Err("The column needs a name.".into());
    }
    if kind == DbKind::SqlServer {
        let old = format!("{}.{}", kind.quote_table(table), kind.quote(from));
        return Ok(sp_rename(kind, &old, to, ", 'COLUMN'"));
    }
    Ok(format!("ALTER TABLE {} RENAME COLUMN {} TO {}", kind.quote_table(table), kind.quote(from), new_name(kind, to)))
}

/// `constraint` holds the column's default and has to go first.
pub fn drop_column(kind: DbKind, table: &str, name: &str, constraint: Option<&str>) -> String {
    if let (DbKind::SqlServer, Some(c)) = (kind, constraint) {
        return format!(
            "ALTER TABLE {} DROP CONSTRAINT {}, COLUMN {}",
            kind.quote_table(table),
            kind.quote(c),
            kind.quote(name)
        );
    }
    format!("ALTER TABLE {} DROP COLUMN {}", kind.quote_table(table), kind.quote(name))
}

pub fn rename_table(kind: DbKind, from: &str, to: &str) -> Result<String, String> {
    if to.trim().is_empty() {
        return Err("The table needs a name.".into());
    }
    if kind == DbKind::SqlServer {
        return Ok(sp_rename(kind, &kind.quote_table(from), to, ""));
    }
    Ok(format!("ALTER TABLE {} RENAME TO {}", kind.quote_table(from), new_name(kind, to)))
}

pub fn drop_object(kind: DbKind, o: &ObjectInfo) -> String {
    let what = o.kind.word().to_uppercase();
    match o.kind {
        ObjectKind::Index if matches!(kind, DbKind::SqlServer | DbKind::MySql) => {
            format!("DROP INDEX {} ON {}", kind.quote(&o.name), kind.quote_table(&o.parent))
        }
        ObjectKind::Trigger if kind == DbKind::Postgres => {
            format!("DROP TRIGGER {} ON {}", kind.quote(&o.name), kind.quote_table(&o.parent))
        }
        // The types of the arguments belong to the name.
        ObjectKind::Procedure | ObjectKind::Function if kind == DbKind::Postgres => {
            let (name, arguments) = o.name.split_at(o.name.find('(').unwrap_or(o.name.len()));
            format!("DROP {what} {}{arguments}", kind.quote_table(&full_name(o.schema.as_deref(), name)))
        }
        ObjectKind::Table if o.detail == "foreign" => {
            format!("DROP FOREIGN TABLE {}", kind.quote_table(&o.full_name()))
        }
        ObjectKind::View if o.detail == "materialized" => {
            format!("DROP MATERIALIZED VIEW {}", kind.quote_table(&o.full_name()))
        }
        _ => format!("DROP {what} {}", kind.quote_table(&o.full_name())),
    }
}

pub fn create_index(kind: DbKind, name: &str, table: &str, columns: &[String], unique: bool) -> Result<String, String> {
    if name.trim().is_empty() {
        return Err("The index needs a name.".into());
    }
    if columns.is_empty() {
        return Err("Choose at least one column.".into());
    }
    let cols: Vec<String> = columns.iter().map(|c| kind.quote(c)).collect();
    // In Oracle it would else belong to the login and not to the table's owner.
    let owner = crate::schema::split_name(table).0.filter(|_| kind == DbKind::Oracle);
    let owner = owner.map(|o| kind.quote(&o) + ".").unwrap_or_default();
    Ok(format!(
        "CREATE {}INDEX {owner}{} ON {} ({})",
        if unique { "UNIQUE " } else { "" },
        new_name(kind, name),
        kind.quote_table(table),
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
        let o = |kind, name: &str| ObjectInfo {
            kind,
            schema: None,
            name: name.into(),
            parent: "dbo.t".into(),
            ..Default::default()
        };
        assert_eq!(drop_object(k, &o(ObjectKind::View, "v")), "DROP VIEW [v]");
        assert_eq!(drop_object(DbKind::SqlServer, &o(ObjectKind::Index, "i")), "DROP INDEX [i] ON [dbo].[t]");
    }

    #[test]
    fn for_sql_server() {
        let k = DbKind::SqlServer;
        let at = NewColumn {
            name: "at".into(),
            type_name: "datetime2".into(),
            not_null: true,
            default: "GETDATE()".into(),
            ..Default::default()
        };
        assert_eq!(
            add_column(k, "dbo.t", &at).unwrap(),
            "ALTER TABLE [dbo].[t] ADD [at] datetime2 NOT NULL DEFAULT GETDATE()"
        );
        assert_eq!(rename_column(k, "dbo.t", "a", "b'c").unwrap(), "EXEC sp_rename '[dbo].[t].[a]', 'b''c', 'COLUMN'");
        assert_eq!(rename_table(k, "dbo.t", "u").unwrap(), "EXEC sp_rename '[dbo].[t]', 'u'");
        assert_eq!(
            drop_column(k, "dbo.t", "a", Some("DF_1")),
            "ALTER TABLE [dbo].[t] DROP CONSTRAINT [DF_1], COLUMN [a]"
        );
    }

    #[test]
    fn postgres() {
        let k = DbKind::Postgres;
        let o = |kind, name: &str| ObjectInfo {
            kind,
            schema: Some("public".into()),
            name: name.into(),
            parent: "public.t".into(),
            ..Default::default()
        };
        assert_eq!(drop_object(k, &o(ObjectKind::Trigger, "x")), "DROP TRIGGER \"x\" ON \"public\".\"t\"");
        assert_eq!(drop_object(k, &o(ObjectKind::Index, "x")), "DROP INDEX \"public\".\"x\"");
        let f = o(ObjectKind::Function, "add(integer[], app.kind)");
        assert_eq!(drop_object(k, &f), "DROP FUNCTION \"public\".\"add\"(integer[], app.kind)");
        assert_eq!(crate::schema::split_name(&f.full_name()), (f.schema, f.name));
        let c = NewColumn {
            name: "At".into(),
            type_name: "timestamptz".into(),
            default: "now()".into(),
            ..Default::default()
        };
        assert_eq!(
            add_column(k, "public.t", &c).unwrap(),
            "ALTER TABLE \"public\".\"t\" ADD \"at\" timestamptz DEFAULT now()"
        );
    }

    #[test]
    fn mysql() {
        let k = DbKind::MySql;
        let c = |n: &str, t: &str, d: &str| NewColumn {
            name: n.into(),
            type_name: t.into(),
            default: d.into(),
            ..Default::default()
        };
        assert_eq!(
            add_column(k, "a.b", &c("X", "datetime", "now()")).unwrap(),
            "ALTER TABLE `a.b` ADD `X` datetime DEFAULT now()"
        );
        assert!(add_column(k, "t", &c("u", "char(36)", "uuid()")).unwrap().ends_with("DEFAULT (uuid())"));
        let o = ObjectInfo { kind: ObjectKind::Index, name: "i".into(), parent: "t".into(), ..Default::default() };
        assert_eq!(drop_object(k, &o), "DROP INDEX `i` ON `t`");
    }

    #[test]
    fn oracle() {
        let kind = DbKind::Oracle;
        let c = NewColumn {
            name: "made".into(),
            type_name: "DATE".into(),
            not_null: true,
            default: "sysdate".into(),
            ..Default::default()
        };
        let sql = create_table(kind, "log", std::slice::from_ref(&c)).unwrap();
        assert_eq!(sql, "CREATE TABLE \"LOG\" (\n\t\"MADE\" DATE DEFAULT sysdate NOT NULL\n)");
        assert_eq!(
            add_column(kind, "S.LOG", &c).unwrap(),
            "ALTER TABLE \"S\".\"LOG\" ADD \"MADE\" DATE DEFAULT sysdate NOT NULL"
        );
        assert_eq!(rename_table(kind, "S.LOG", "log2").unwrap(), "ALTER TABLE \"S\".\"LOG\" RENAME TO \"LOG2\"");
        assert_eq!(
            create_index(kind, "i", "S.LOG", &["MADE".into()], false).unwrap(),
            "CREATE INDEX \"S\".\"I\" ON \"S\".\"LOG\" (\"MADE\")"
        );
    }
}
