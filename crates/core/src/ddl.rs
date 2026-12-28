//! SQL for changing the structure of a database.

use crate::dialect::DbKind;
use crate::schema::{ColumnInfo, IndexInfo, ObjectInfo, ObjectKind, TableInfo, full_name};
use crate::sql::token::{Token, TokenKind, tokenize};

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

/// The indexes that make the values of just this column unique, without the
/// primary key.
fn unique_indexes<'a>(t: &'a TableInfo, column: &str) -> Vec<&'a IndexInfo> {
    let same = |i: &&IndexInfo| {
        i.unique && i.columns == [column] && i.filter.is_none() && !(i.automatic && i.sql.contains(" PRIMARY KEY"))
    };
    t.indexes.iter().filter(same).collect()
}

/// A column as it is, for a dialog that changes it.
pub fn as_new(t: &TableInfo, c: &ColumnInfo) -> NewColumn {
    NewColumn {
        name: c.name.clone(),
        type_name: c.type_name.clone(),
        key: c.key > 0,
        not_null: c.not_null,
        unique: !unique_indexes(t, &c.name).is_empty(),
        default: if c.auto { String::new() } else { c.default.clone().unwrap_or_default() },
    }
}

/// Whether more than the name of a column can be changed here.
pub fn can_alter(kind: DbKind, c: &ColumnInfo) -> bool {
    kind != DbKind::Sqlite && (c.auto || !c.generated)
}

/// The type has a collation, or in MySQL a character set.
fn is_text(type_name: &str) -> bool {
    let base = type_name.split(['(', '[']).next().unwrap_or_default().trim().to_lowercase();
    matches!(
        base.as_str(),
        "char" | "varchar" | "nchar" | "nvarchar" | "character" | "character varying" | "bpchar" | "citext" | "name"
    ) || base.ends_with("text")
        || matches!(base.as_str(), "enum" | "set")
}

/// A type with the collation that the column had.
fn collated(type_name: &str, c: &ColumnInfo) -> String {
    match &c.kept.collation {
        Some(name) if is_text(type_name) && !type_name.to_uppercase().contains("COLLATE") => {
            format!("{type_name} COLLATE {name}")
        }
        _ => type_name.to_string(),
    }
}

/// The statements that make a column of the table as wanted. `key` counts for
/// nothing here.
pub fn alter_column(kind: DbKind, t: &TableInfo, old: &ColumnInfo, new: &NewColumn) -> Result<Vec<String>, String> {
    let now = as_new(t, old);
    // The name as it is needs no quotes to keep its case.
    let name = if new.name.trim() == old.name { old.name.clone() } else { kind.stored_name(&new.name) };
    if name.is_empty() {
        return Err("The column needs a name.".into());
    }
    if t.columns.iter().any(|c| c.name != old.name && c.name.eq_ignore_ascii_case(&name)) {
        return Err(format!("There is already a column named {name}."));
    }
    let type_name = new.type_name.trim();
    if type_name.is_empty() {
        return Err("The column needs a type.".into());
    }
    let change = Change {
        type_name: (type_name != old.type_name).then_some(type_name),
        not_null: new.not_null,
        null_changed: new.not_null != old.not_null,
        default: new.default.trim(),
        default_changed: new.default.trim() != now.default.trim(),
        unique: (new.unique != now.unique).then_some(new.unique),
    };
    let renamed = name != old.name;
    if !renamed && !change.any() {
        return Err("Nothing is changed yet.".into());
    }
    if change.any() && !can_alter(kind, old) {
        return Err("Only the name of this column can be changed here.".into());
    }
    if old.key > 0 && !new.not_null && change.null_changed {
        return Err("The column belongs to the primary key and cannot be NULL.".into());
    }
    if old.auto && change.default_changed {
        return Err("The database numbers this column, so it cannot have a default.".into());
    }
    let mut out = Vec::new();
    if kind == DbKind::MySql && change.any() {
        return mysql_alter(t, old, &name, &change).map(|sql| vec![sql]);
    }
    let table = kind.quote_table(&t.full_name());
    let column = kind.quote(&old.name);
    if change.unique == Some(false) {
        for i in unique_indexes(t, &old.name) {
            out.push(match (i.automatic, kind) {
                // The constraint can have another name than its index.
                (true, DbKind::Oracle) => format!("ALTER TABLE {table} DROP UNIQUE ({column})"),
                (true, _) => format!("ALTER TABLE {table} DROP CONSTRAINT {}", kind.quote(&i.name)),
                _ => drop_object(
                    kind,
                    &ObjectInfo {
                        kind: ObjectKind::Index,
                        schema: t.schema.clone(),
                        name: i.name.clone(),
                        parent: t.full_name(),
                        ..Default::default()
                    },
                ),
            });
        }
    }
    match kind {
        DbKind::SqlServer => sql_server_alter(&table, &column, old, &change, &mut out),
        DbKind::Oracle => oracle_alter(&table, &column, old, &change, &mut out),
        DbKind::Postgres => postgres_alter(&table, &column, old, &change, &mut out),
        _ => {}
    }
    if change.unique == Some(true) && kind != DbKind::Oracle {
        out.push(format!("ALTER TABLE {table} ADD UNIQUE ({column})"));
    }
    if renamed {
        out.push(match kind {
            DbKind::SqlServer => sp_rename(kind, &format!("{table}.{column}"), &name, ", 'COLUMN'"),
            _ => format!("ALTER TABLE {table} RENAME COLUMN {column} TO {}", kind.quote(&name)),
        });
    }
    Ok(out)
}

/// What is to be different about a column, besides its name.
struct Change<'a> {
    /// The new type.
    type_name: Option<&'a str>,
    not_null: bool,
    null_changed: bool,
    /// As typed; empty: none.
    default: &'a str,
    default_changed: bool,
    unique: Option<bool>,
}

impl Change<'_> {
    fn any(&self) -> bool {
        self.type_name.is_some() || self.null_changed || self.default_changed || self.unique.is_some()
    }

    /// The default as SQL; one that stays is not looked at again.
    fn default_sql(&self, kind: DbKind) -> Option<String> {
        match self.default {
            "" => None,
            d if self.default_changed => Some(default(kind, d)),
            d => Some(d.to_string()),
        }
    }
}

fn sql_server_alter(table: &str, column: &str, old: &ColumnInfo, change: &Change, out: &mut Vec<String>) {
    let kind = DbKind::SqlServer;
    // No type can be changed while a default hangs on the column.
    let again = change.default_changed || change.type_name.is_some();
    if again && let Some(name) = &old.default_name {
        out.push(format!("ALTER TABLE {table} DROP CONSTRAINT {}", kind.quote(name)));
    }
    if change.type_name.is_some() || change.null_changed {
        let same = old.kept.own_type.as_deref().unwrap_or(&old.type_name);
        // A type of the user brings its collation along and takes no other.
        let type_name = match (change.type_name, &old.kept.own_type) {
            (None, Some(own)) => own.clone(),
            (new, _) => collated(new.unwrap_or(same), old),
        };
        let sparse = if old.kept.sparse && !change.not_null { " SPARSE" } else { "" };
        let null = if change.not_null { "NOT NULL" } else { "NULL" };
        out.push(format!("ALTER TABLE {table} ALTER COLUMN {column} {type_name}{sparse} {null}"));
        if let Some(mask) = &old.kept.mask {
            // Not every mask fits every type; this one does, and hides all.
            let fits = change.type_name.is_none_or(|t| is_text(t) == is_text(&old.type_name));
            let mask = if fits { mask.replace('\'', "''") } else { "default()".into() };
            out.push(format!("ALTER TABLE {table} ALTER COLUMN {column} ADD MASKED WITH (FUNCTION = '{mask}')"));
        }
    }
    if again && let Some(d) = change.default_sql(kind) {
        let name = old.default_name.as_ref().map(|n| format!("CONSTRAINT {} ", kind.quote(n))).unwrap_or_default();
        out.push(format!("ALTER TABLE {table} ADD {name}DEFAULT {d} FOR {column}"));
    }
}

/// In one statement where that is possible: each is permanent at once.
fn oracle_alter(table: &str, column: &str, old: &ColumnInfo, change: &Change, out: &mut Vec<String>) {
    let mut parts: Vec<String> = change.type_name.map(String::from).into_iter().collect();
    let default = change.default_sql(DbKind::Oracle);
    let on_null = old.kept.on_null;
    if change.default_changed || (on_null && change.null_changed) {
        parts.push(match &default {
            // Without ON NULL, the column would allow NULL from now on.
            Some(d) if on_null && change.not_null => format!("DEFAULT ON NULL {d}"),
            Some(d) => format!("DEFAULT {d}"),
            None => "DEFAULT NULL".into(),
        });
    }
    // What is so already is an error.
    let null = match (on_null, change.not_null) {
        (false, true) if change.null_changed => "NOT NULL",
        (false, false) if change.null_changed => "NULL",
        _ => "",
    };
    parts.extend([null, if change.unique == Some(true) { "UNIQUE" } else { "" }].map(String::from));
    parts.retain(|p| !p.is_empty());
    if !parts.is_empty() {
        out.push(format!("ALTER TABLE {table} MODIFY ({column} {})", parts.join(" ")));
    }
    if on_null && default.is_none() && change.not_null {
        // It went with ON NULL, but in the same statement that is an error.
        out.push(format!("ALTER TABLE {table} MODIFY ({column} NOT NULL)"));
    }
}

/// The text alone of `'5'::character varying`, which fits any type.
fn bare_literal(sql: &str) -> &str {
    let tokens = tokenize(sql, DbKind::Postgres);
    let code: Vec<&Token> = tokens.iter().filter(|t| t.is_code()).collect();
    match code.as_slice() {
        [text, cast, rest @ ..]
            if text.kind == TokenKind::String
                && cast.text(sql) == "::"
                && rest.iter().all(|t| !matches!(t.kind, TokenKind::Operator | TokenKind::String)) =>
        {
            text.text(sql)
        }
        _ => sql,
    }
}

fn postgres_alter(table: &str, column: &str, old: &ColumnInfo, change: &Change, out: &mut Vec<String>) {
    let mut alter = |what: String| out.push(format!("ALTER TABLE {table} ALTER COLUMN {column} {what}"));
    let had = old.default.is_some() && !old.auto;
    if had && (change.type_name.is_some() || (change.default_changed && change.default.is_empty())) {
        // The server does not convert every default.
        alter("DROP DEFAULT".into());
    }
    if let Some(new) = change.type_name {
        let base = new.split(['(', '[']).next().unwrap_or_default().trim().to_lowercase();
        // A cast cuts long texts without a word; without it they are an error.
        let cuts = is_text(new) || matches!(base.as_str(), "bit" | "varbit" | "bit varying");
        let using = if cuts { String::new() } else { format!(" USING {column}::{new}") };
        alter(format!("TYPE {}{using}", collated(new, old)));
    }
    if (change.default_changed || (had && change.type_name.is_some()))
        && let Some(d) = change.default_sql(DbKind::Postgres)
    {
        alter(format!("SET DEFAULT {}", if change.default_changed { &d } else { bare_literal(&d) }));
    }
    if change.null_changed {
        alter(format!("{} NOT NULL", if change.not_null { "SET" } else { "DROP" }));
    }
}

/// What follows a column's name in MySQL's CREATE TABLE: the type, then each
/// property by itself.
fn mysql_parts(line: &str) -> Vec<&str> {
    const STARTS: [&str; 20] = [
        "NOT",
        "NULL",
        "DEFAULT",
        "ON",
        "COMMENT",
        "AUTO_INCREMENT",
        "CHECK",
        "GENERATED",
        "AS",
        "INVISIBLE",
        "VISIBLE",
        "COLUMN_FORMAT",
        "STORAGE",
        "WITH",
        "WITHOUT",
        "CHARACTER",
        "CHARSET",
        "COLLATE",
        "CONSTRAINT",
        "REF_SYSTEM_ID",
    ];
    let mut cuts = vec![0];
    let mut depth = 0;
    // The piece before: what follows some of them belongs to them.
    let mut before = String::new();
    for t in tokenize(line, DbKind::MySql).iter().filter(|t| t.is_code()) {
        let word = t.text(line).to_uppercase();
        match t.kind {
            TokenKind::Open => depth += 1,
            TokenKind::Close => depth -= 1,
            _ if depth > 0 || matches!(before.as_str(), "NOT" | "DEFAULT") => {}
            // Such as /*!80023 INVISIBLE */.
            TokenKind::String if word.starts_with("/*") => cuts.push(t.start),
            TokenKind::Word if STARTS.contains(&word.as_str()) => cuts.push(t.start),
            _ => {}
        }
        before = word;
    }
    cuts.push(line.len());
    cuts.windows(2).map(|w| line[w[0]..w[1]].trim()).collect()
}

/// MySQL wants the whole column again and forgets what is not said, so it is
/// taken from the CREATE TABLE. One statement, as each is permanent at once.
fn mysql_alter(t: &TableInfo, old: &ColumnInfo, name: &str, change: &Change) -> Result<String, String> {
    let kind = DbKind::MySql;
    let (column, new_column) = (kind.quote(&old.name), kind.quote(name));
    let mut steps = Vec::new();
    if change.unique == Some(false) {
        steps.extend(unique_indexes(t, &old.name).iter().map(|i| format!("DROP INDEX {}", kind.quote(&i.name))));
    }
    if change.type_name.is_some() || change.null_changed || change.default_changed || name != old.name {
        let line = t.sql.lines().find_map(|l| l.trim().strip_prefix(&column)?.strip_prefix(' '));
        let line = line.ok_or("The server's text of this table is not understood. Use a query.")?;
        let parts = mysql_parts(line.trim_end_matches(','));
        let is = |p: &str, word: &str| p.to_uppercase().starts_with(word);
        let of_text = |p: &&&str| ["CHARACTER", "CHARSET", "COLLATE"].iter().any(|w| is(p, w));
        let mut sql = vec![change.type_name.unwrap_or(parts[0]).to_string()];
        let own = change.type_name.is_some_and(|t| {
            let t = t.to_uppercase();
            !is_text(&t) || ["CHARACTER SET", "CHARSET", "COLLATE"].iter().any(|w| t.contains(w))
        });
        if !own {
            sql.extend(parts[1..].iter().filter(of_text).map(|p| p.to_string()));
        }
        sql.push(if change.not_null { "NOT NULL" } else { "NULL" }.into());
        if change.default_changed {
            sql.extend(change.default_sql(kind).map(|d| format!("DEFAULT {d}")));
        } else if old.default.is_some() {
            sql.extend(parts[1..].iter().filter(|p| is(p, "DEFAULT")).map(|p| p.to_string()));
        }
        let done = |p: &&&str| is(p, "NOT NULL") || is(p, "NULL") || is(p, "DEFAULT") || of_text(p);
        for p in parts[1..].iter().filter(|p| !done(p)) {
            // MariaDB has the check of a column here.
            sql.push(if is(p, "CHECK") { p.replace(&column, &new_column) } else { p.to_string() });
        }
        let sql = sql.join(" ");
        steps.push(match name == old.name {
            true => format!("MODIFY COLUMN {column} {sql}"),
            false => format!("CHANGE COLUMN {column} {new_column} {sql}"),
        });
    }
    if change.unique == Some(true) {
        steps.push(format!("ADD UNIQUE ({new_column})"));
    }
    let type_name = change.type_name.unwrap_or(&old.type_name).to_lowercase();
    let warning = if change.null_changed && change.not_null && type_name.starts_with("timestamp") {
        "-- MariaDB writes the current time where the value is NULL now.\n"
    } else {
        ""
    };
    Ok(format!("{warning}ALTER TABLE {} {}", kind.quote_table(&t.full_name()), steps.join(", ")))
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

    fn table(kind: DbKind, c: &ColumnInfo, sql: &str) -> TableInfo {
        let other = ColumnInfo { name: "id".into(), type_name: "int".into(), ..Default::default() };
        TableInfo {
            kind: ObjectKind::Table,
            schema: kind.has_schemas().then(|| "s".to_string()),
            name: "t".into(),
            columns: vec![other, c.clone()],
            identity: crate::schema::Identity::None(String::new()),
            indexes: vec![],
            foreign_keys: vec![],
            triggers: vec![],
            sql: sql.into(),
        }
    }

    #[test]
    fn altering() {
        let old = ColumnInfo {
            name: "a".into(),
            type_name: "varchar(5)".into(),
            default: Some("'x'::character varying".into()),
            default_name: Some("DF".into()),
            kept: crate::schema::Kept {
                collation: Some("C".into()),
                sparse: true,
                mask: Some("partial(1,'x',1)".into()),
                ..Default::default()
            },
            ..Default::default()
        };
        let k = DbKind::Postgres;
        let t = table(k, &old, "");
        let same = as_new(&t, &old);
        let alter = |c: &NewColumn| alter_column(k, &t, &old, c);
        assert!(alter(&same).unwrap_err().contains("Nothing"));
        assert!(alter(&NewColumn { name: "ID".into(), ..same.clone() }).unwrap_err().contains("already"));
        assert!(alter(&NewColumn { type_name: " ".into(), ..same.clone() }).is_err());
        let a = "ALTER TABLE \"s\".\"t\" ALTER COLUMN \"a\"";
        let longer = NewColumn { type_name: "varchar(9)".into(), ..same.clone() };
        assert_eq!(
            alter(&longer).unwrap(),
            [format!("{a} DROP DEFAULT"), format!("{a} TYPE varchar(9) COLLATE C"), format!("{a} SET DEFAULT 'x'")]
        );
        let number = NewColumn {
            type_name: "integer".into(),
            default: "5".into(),
            not_null: true,
            unique: true,
            name: "\"B\"".into(),
            ..same.clone()
        };
        assert_eq!(
            alter(&number).unwrap(),
            [
                format!("{a} DROP DEFAULT"),
                format!("{a} TYPE integer USING \"a\"::integer"),
                format!("{a} SET DEFAULT 5"),
                format!("{a} SET NOT NULL"),
                "ALTER TABLE \"s\".\"t\" ADD UNIQUE (\"a\")".into(),
                "ALTER TABLE \"s\".\"t\" RENAME COLUMN \"a\" TO \"B\"".into(),
            ]
        );
        assert_eq!(bare_literal("'a'::text || 'b'::text"), "'a'::text || 'b'::text");

        // SQL Server: nothing that hangs on the column gets lost.
        let k = DbKind::SqlServer;
        let t = table(k, &old, "");
        let a = "ALTER TABLE [s].[t]";
        assert_eq!(
            alter_column(k, &t, &old, &longer).unwrap(),
            [
                format!("{a} DROP CONSTRAINT [DF]"),
                format!("{a} ALTER COLUMN [a] varchar(9) COLLATE C SPARSE NULL"),
                format!("{a} ALTER COLUMN [a] ADD MASKED WITH (FUNCTION = 'partial(1,''x'',1)')"),
                format!("{a} ADD CONSTRAINT [DF] DEFAULT 'x'::character varying FOR [a]"),
            ]
        );

        let k = DbKind::Oracle;
        let on_null = crate::schema::Kept { on_null: true, ..Default::default() };
        let old = ColumnInfo { not_null: true, default: Some("3".into()), kept: on_null, ..old };
        let t = table(k, &old, "");
        let same = as_new(&t, &old);
        let alter = |c: NewColumn| alter_column(k, &t, &old, &c).unwrap().join(";");
        let a = "ALTER TABLE \"s\".\"t\" MODIFY (\"a\"";
        assert_eq!(alter(NewColumn { default: "4".into(), ..same.clone() }), format!("{a} DEFAULT ON NULL 4)"));
        assert_eq!(alter(NewColumn { default: "".into(), ..same.clone() }), format!("{a} DEFAULT NULL);{a} NOT NULL)"));
        assert_eq!(alter(NewColumn { not_null: false, ..same }), format!("{a} DEFAULT 3)"));
    }

    #[test]
    fn altering_mysql() {
        let k = DbKind::MySql;
        let line = "varchar(5) CHARACTER SET latin1 COLLATE latin1_bin /*!50606 COLUMN_FORMAT DYNAMIC */ NOT NULL \
                    DEFAULT 'not null, on' COMMENT 'it''s DEFAULT' /*!80023 INVISIBLE */ CHECK (`a` <> 'x')";
        assert_eq!(mysql_parts(line).len(), 9);
        assert_eq!(
            mysql_parts("datetime(3) DEFAULT CURRENT_TIMESTAMP(3) ON UPDATE CURRENT_TIMESTAMP(3)"),
            ["datetime(3)", "DEFAULT CURRENT_TIMESTAMP(3)", "ON UPDATE CURRENT_TIMESTAMP(3)"]
        );
        assert_eq!(mysql_parts("int(10) unsigned DEFAULT NULL"), ["int(10) unsigned", "DEFAULT NULL"]);
        let old = ColumnInfo {
            name: "a".into(),
            type_name: "varchar(5)".into(),
            not_null: true,
            default: Some("'not null, on'".into()),
            ..Default::default()
        };
        let t = table(k, &old, &format!("CREATE TABLE `t` (\n  `id` int,\n  `a` {line},\n  KEY `a` (`a`)\n)"));
        let same = as_new(&t, &old);
        let alter = |c: NewColumn| alter_column(k, &t, &old, &c).unwrap().join(";");
        assert_eq!(
            alter(NewColumn { name: "b".into(), type_name: "varchar(9)".into(), not_null: false, ..same.clone() }),
            "ALTER TABLE `t` CHANGE COLUMN `a` `b` varchar(9) CHARACTER SET latin1 COLLATE latin1_bin NULL \
             DEFAULT 'not null, on' /*!50606 COLUMN_FORMAT DYNAMIC */ COMMENT 'it''s DEFAULT' /*!80023 INVISIBLE */ \
             CHECK (`b` <> 'x')"
        );
        let number = alter(NewColumn { type_name: "int".into(), default: "1".into(), unique: true, ..same.clone() });
        assert!(number.starts_with("ALTER TABLE `t` MODIFY COLUMN `a` int NOT NULL DEFAULT 1 /*!50606"), "{number}");
        assert!(number.ends_with("CHECK (`a` <> 'x'), ADD UNIQUE (`a`)"), "{number}");
        assert_eq!(alter(NewColumn { unique: true, ..same.clone() }), "ALTER TABLE `t` ADD UNIQUE (`a`)");
        let time = ColumnInfo { type_name: "timestamp".into(), not_null: false, ..old.clone() };
        let filled = alter_column(k, &t, &time, &NewColumn { not_null: true, ..as_new(&t, &time) }).unwrap();
        assert!(filled[0].starts_with("-- MariaDB writes the current time"), "{}", filled[0]);
        assert_eq!(alter(NewColumn { name: "b".into(), ..same }), "ALTER TABLE `t` RENAME COLUMN `a` TO `b`");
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
