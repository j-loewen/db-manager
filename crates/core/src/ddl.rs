//! SQL for changing the structure of a database.

use crate::dialect::DbKind;
use crate::schema::{Check, ColumnInfo, IndexInfo, ObjectInfo, ObjectKind, TableInfo, full_name};
use crate::sql::token::{Token, TokenKind, tokenize, unquote};
use std::ops::Range;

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
    // SQLite takes every function only in brackets.
    let function = |t: &str| {
        t.ends_with(')')
            && t.split('(').next().is_some_and(|f| !f.is_empty() && f.chars().all(|c| c.is_alphanumeric() || c == '_'))
    };
    if !sql && kind == DbKind::Sqlite && function(t) {
        return format!("({t})");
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

/// The kind of an index that belongs to the primary key, where it has no SQL.
pub const PRIMARY: &str = "primary key";

/// The indexes that make the values of just this column unique, without the
/// primary key.
fn unique_indexes<'a>(t: &'a TableInfo, column: &str) -> Vec<&'a IndexInfo> {
    let same = |i: &&IndexInfo| {
        let primary = i.automatic && (i.sql.contains(" PRIMARY KEY") || i.kind == PRIMARY);
        i.unique && i.columns == [column] && i.filter.is_none() && !primary
    };
    t.indexes.iter().filter(same).collect()
}

/// SQLite tells the default `(datetime('now'))` without its brackets.
fn in_brackets(sql: &str) -> String {
    let tokens = tokenize(sql, DbKind::Sqlite);
    let code: Vec<&Token> = tokens.iter().filter(|t| t.is_code()).collect();
    let signed = matches!(code.as_slice(), [sign, _] if matches!(sign.text(sql), "+" | "-"));
    if code.len() > 1 && !signed { format!("({sql})") } else { sql.to_string() }
}

/// A column as it is, for a dialog that changes it.
pub fn as_new(kind: DbKind, t: &TableInfo, c: &ColumnInfo) -> NewColumn {
    let default = c.default.as_ref().map(|d| if kind == DbKind::Sqlite { in_brackets(d) } else { d.clone() });
    NewColumn {
        name: c.name.clone(),
        type_name: c.type_name.clone(),
        key: c.key > 0,
        not_null: c.not_null,
        unique: !unique_indexes(t, &c.name).is_empty(),
        default: default.filter(|_| !c.auto).unwrap_or_default(),
    }
}

/// Whether more than the name of a column can be changed here.
pub fn can_alter(c: &ColumnInfo) -> bool {
    c.auto || !c.generated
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
    let now = as_new(kind, t, old);
    // The name as it is needs no quotes to keep its case.
    let name = if new.name.trim() == old.name { old.name.clone() } else { kind.stored_name(&new.name) };
    if name.is_empty() {
        return Err("The column needs a name.".into());
    }
    if t.columns.iter().any(|c| c.name != old.name && c.name.eq_ignore_ascii_case(&name)) {
        return Err(format!("There is already a column named {name}."));
    }
    let type_name = new.type_name.trim();
    if type_name.is_empty() && kind != DbKind::Sqlite {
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
    if change.any() && !can_alter(old) {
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
    if kind == DbKind::Sqlite && change.any() {
        return sqlite_alter(t, old, &name, &change);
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

/// A statement that the SQLite driver runs in its own way: it fails when more
/// foreign keys point to nothing than before. Its presence also says that a
/// table is made anew, which must not have changed since it was read.
pub const KEY_CHECK: &str = "PRAGMA foreign_key_check";

/// SQLite can change next to nothing of a column: the table is made anew.
fn sqlite_alter(t: &TableInfo, old: &ColumnInfo, name: &str, change: &Change) -> Result<Vec<String>, String> {
    let kind = DbKind::Sqlite;
    let table = kind.quote(&t.name);
    let mut out = Vec::new();
    let gone = if change.unique == Some(false) { unique_indexes(t, &old.name) } else { Vec::new() };
    let in_table = gone.iter().any(|i| i.automatic);
    if change.type_name.is_some() || change.null_changed || change.default_changed || in_table {
        let (create, end) = sqlite_create(t, old, change, in_table)?;
        let retyped = change.type_name.filter(|_| old.key > 0);
        let numbered = retyped.map_or(numbers_rows(t), |new| new.eq_ignore_ascii_case("INTEGER") && one_key(t));
        sqlite_rebuild(t, create, &end, numbered, &gone, &mut out);
    } else {
        out.extend(gone.iter().map(|i| format!("DROP INDEX {}", kind.quote(&i.name))));
        if !gone.is_empty() {
            out.push(KEY_CHECK.into());
        }
    }
    if change.unique == Some(true) {
        let base = format!("{}_{name}_unique", t.name);
        let taken = |n: &str| t.indexes.iter().any(|i| i.name.eq_ignore_ascii_case(n));
        let free = (2..).map(|n| format!("{base}{n}")).find(|n| !taken(n)).unwrap_or_default();
        let index = kind.quote(if taken(&base) { &free } else { &base });
        out.push(format!("CREATE UNIQUE INDEX {index} ON {table} ({})", kind.quote(&old.name)));
    }
    if name != old.name {
        out.push(format!("ALTER TABLE {table} RENAME COLUMN {} TO {}", kind.quote(&old.name), kind.quote(name)));
    }
    Ok(out)
}

fn one_key(t: &TableInfo) -> bool {
    t.columns.iter().filter(|c| c.key > 0).count() == 1
}

/// SQLite: an "INTEGER PRIMARY KEY" is the number of the row itself.
fn numbers_rows(t: &TableInfo) -> bool {
    one_key(t) && t.columns.iter().any(|c| c.key > 0 && c.type_name.eq_ignore_ascii_case("INTEGER"))
}

/// The name a SQLite table has while it is made anew.
fn sqlite_new_name(t: &TableInfo) -> String {
    format!("dbm_new_{}", t.name)
}

/// Makes a table anew from its changed CREATE TABLE, with all rows, indexes
/// and triggers. `end`: the words after the closing bracket; `numbered`:
/// whether its key is the number of the row; `gone`: indexes that shall not
/// come back.
fn sqlite_rebuild(
    t: &TableInfo,
    create: String,
    end: &[String],
    numbered: bool,
    gone: &[&IndexInfo],
    out: &mut Vec<String>,
) {
    let kind = DbKind::Sqlite;
    let (table, new) = (kind.quote(&t.name), kind.quote(&sqlite_new_name(t)));
    let mut names: Vec<String> = t.columns.iter().filter(|c| !c.generated).map(|c| kind.quote(&c.name)).collect();
    // The hidden number of a row stays as well, where there is one.
    let taken = |n: &str| t.columns.iter().any(|c| c.name.eq_ignore_ascii_case(n));
    let hidden = ["rowid", "_rowid_", "oid"].into_iter().find(|n| !taken(n));
    if let Some(hidden) = hidden.filter(|_| !numbered && !end.iter().any(|w| w == "WITHOUT")) {
        names.insert(0, hidden.into());
    }
    let names = names.join(", ");
    let warning = if numbers_rows(t) && !numbered {
        "-- SQLite numbers new rows only while the key is one column of the type INTEGER.\n"
    } else {
        ""
    };
    // Views, triggers and keys of other tables shall go on naming this one.
    out.push(format!("{warning}PRAGMA legacy_alter_table = ON"));
    let counted = tokenize(&create, kind).iter().any(|t| t.text(&create).eq_ignore_ascii_case("AUTOINCREMENT"));
    out.push(create);
    out.push(format!("INSERT INTO {new} ({names}) SELECT {names} FROM {table}"));
    if counted {
        let text = |s: &str| kind.literal(&crate::Value::text(s));
        let (old, new) = (text(&t.name), text(&sqlite_new_name(t)));
        out.push(format!("DELETE FROM sqlite_sequence WHERE name = {new}"));
        out.push(format!(
            "INSERT INTO sqlite_sequence (name, seq) SELECT {new}, seq FROM sqlite_sequence WHERE name = {old}"
        ));
    }
    out.push(format!("DROP TABLE {table}"));
    out.push(format!("ALTER TABLE {new} RENAME TO {table}"));
    let dropped = |i: &IndexInfo| gone.iter().any(|g| g.name == i.name);
    out.extend(t.indexes.iter().filter(|i| !i.automatic && !dropped(i)).map(|i| i.sql.clone()));
    out.extend(t.triggers.iter().map(|x| x.sql.clone()));
    out.push("PRAGMA legacy_alter_table = OFF".into());
    out.push(KEY_CHECK.into());
}

/// What follows the name of a column in SQLite: the type, which may be empty,
/// then each constraint, by the numbers of the pieces.
fn sqlite_parts(sql: &str, code: &[Token]) -> Vec<Range<usize>> {
    const STARTS: [&str; 11] = [
        "CONSTRAINT",
        "PRIMARY",
        "NOT",
        "NULL",
        "UNIQUE",
        "CHECK",
        "DEFAULT",
        "COLLATE",
        "REFERENCES",
        "GENERATED",
        "AS",
    ];
    let word = |i: usize| match code.get(i) {
        Some(t) if t.kind == TokenKind::Word => t.text(sql).to_uppercase(),
        _ => String::new(),
    };
    let mut cuts = vec![1];
    let (mut depth, mut i) = (0, 1);
    while i < code.len() {
        match code[i].kind {
            TokenKind::Open => depth += 1,
            TokenKind::Close => depth -= 1,
            _ if depth > 0 => {}
            _ => {
                let now = word(i);
                // ON DELETE SET NULL, NOT DEFERRABLE
                let inside = word(i - 1) == "SET" || (now == "NOT" && word(i + 1) == "DEFERRABLE");
                if STARTS.contains(&now.as_str()) && !inside {
                    cuts.push(i);
                    // Its name, and what it is the name of.
                    if now == "CONSTRAINT" {
                        i += 2;
                    }
                    // What comes next belongs to it, whatever it is.
                    if matches!(word(i).as_str(), "NOT" | "DEFAULT")
                        && code.get(i + 1).is_some_and(|t| t.kind != TokenKind::Open)
                    {
                        i += 1;
                    }
                }
            }
        }
        i += 1;
    }
    cuts.push(code.len());
    cuts.windows(2).map(|w| w[0]..w[1]).collect()
}

/// The CREATE TABLE of a SQLite table in pieces.
struct Created<'a> {
    sql: &'a str,
    code: Vec<Token>,
    /// Where its brackets are.
    open: usize,
    close: usize,
    /// What stands between the commas: first the columns.
    items: Vec<Range<usize>>,
}

/// Places in the SQL and what comes there instead.
type SqlEdits = Vec<(Range<usize>, String)>;

const STRANGE: &str = "The SQL of this table is not understood. Use a query.";

impl<'a> Created<'a> {
    fn read(name: &str, sql: &'a str) -> Result<Created<'a>, String> {
        let code: Vec<Token> = tokenize(sql, DbKind::Sqlite).into_iter().filter(Token::is_code).collect();
        let open = code.iter().position(|t| t.kind == TokenKind::Open).ok_or(STRANGE)?;
        let mut c = Created { sql, code, open, close: 0, items: Vec::new() };
        if open < 3 || !c.is(&c.code[0], "CREATE") || !c.is(&c.code[1], "TABLE") || !c.named(&c.code[open - 1], name) {
            return Err(STRANGE.into());
        }
        let (mut from, mut depth) = (open + 1, 1);
        for (i, t) in c.code.iter().enumerate().skip(open + 1) {
            match t.kind {
                TokenKind::Open => depth += 1,
                TokenKind::Close => depth -= 1,
                _ => {}
            }
            if depth == 0 || (depth == 1 && t.kind == TokenKind::Comma) {
                if from == i {
                    return Err(STRANGE.into());
                }
                c.items.push(from..i);
                from = i + 1;
            }
            if depth == 0 {
                c.close = i;
                return Ok(c);
            }
        }
        Err(STRANGE.into())
    }

    fn is(&self, t: &Token, word: &str) -> bool {
        t.kind == TokenKind::Word && t.text(self.sql).eq_ignore_ascii_case(word)
    }

    fn named(&self, t: &Token, name: &str) -> bool {
        let text = t.text(self.sql);
        let text = if text.starts_with(['[', '"', '`', '\'']) { unquote(text) } else { text.into() };
        text.eq_ignore_ascii_case(name)
    }

    /// The place of some pieces, with the blanks before them: not a comment
    /// that stands there, nor the end of its line.
    fn without(&self, r: &Range<usize>) -> Range<usize> {
        let (before, start) = (self.code[r.start - 1].end, self.code[r.start].start);
        let blank = self.sql[before..start].trim().is_empty();
        (if blank { before } else { start })..self.code[r.end - 1].end
    }

    /// The SQL with the changes and under the new name, and the words after
    /// its closing bracket.
    fn write(&self, t: &TableInfo, mut edits: SqlEdits) -> (String, Vec<String>) {
        let name = &self.code[self.open - 1];
        edits.push((name.start..name.end, DbKind::Sqlite.quote(&sqlite_new_name(t))));
        // From the end, so that the places before stay right. What is added
        // comes after a type that is replaced.
        edits.sort_by_key(|e| (e.0.start, e.0.end));
        let mut out = self.sql.to_string();
        for (range, new) in edits.into_iter().rev() {
            out.replace_range(range, &new);
        }
        (out, self.code[self.close..].iter().map(|t| t.text(self.sql).to_uppercase()).collect())
    }

    /// Each constraint of a column or the table in the order of the text:
    /// its place, and where the word stands that says what it is.
    fn constraints(&self) -> Vec<(Range<usize>, usize)> {
        const STARTS: [&str; 5] = ["CONSTRAINT", "PRIMARY", "UNIQUE", "CHECK", "FOREIGN"];
        let starts = |i: usize| STARTS.iter().any(|w| self.is(&self.code[i], w));
        let mut places = Vec::new();
        for item in &self.items {
            if !starts(item.start) {
                let parts = sqlite_parts(self.sql, &self.code[item.clone()]);
                places.extend(parts[1..].iter().map(|r| item.start + r.start..item.start + r.end));
                continue;
            }
            // Between the constraints of a table, the commas may be missing.
            let (mut depth, mut cuts, mut i) = (0, Vec::new(), item.start);
            while i < item.end {
                match self.code[i].kind {
                    TokenKind::Open => depth += 1,
                    TokenKind::Close => depth -= 1,
                    _ if depth == 0 && starts(i) => {
                        cuts.push(i);
                        if self.is(&self.code[i], "CONSTRAINT") {
                            i += 2;
                        }
                    }
                    _ => {}
                }
                i += 1;
            }
            cuts.push(item.end);
            places.extend(cuts.windows(2).map(|w| w[0]..w[1]));
        }
        let what = |r: &Range<usize>| r.start + if self.is(&self.code[r.start], "CONSTRAINT") { 2 } else { 0 };
        places.into_iter().map(|r| (r.clone(), what(&r))).filter(|(r, at)| *at < r.end).collect()
    }

    /// Where each foreign key is written, in this order, and the table it
    /// points to.
    fn keys(&self) -> Vec<(Range<usize>, &Token)> {
        let to = |(r, at): (Range<usize>, usize)| {
            let key = ["FOREIGN", "REFERENCES"].iter().any(|w| self.is(&self.code[at], w));
            let to = (at..r.end - 1).find(|i| key && self.is(&self.code[*i], "REFERENCES"))?;
            Some((r, &self.code[to + 1]))
        };
        self.constraints().into_iter().filter_map(to).collect()
    }

    /// Where the checks are written.
    fn checks(&self) -> Vec<(Range<usize>, usize)> {
        self.constraints().into_iter().filter(|(_, at)| self.is(&self.code[*at], "CHECK")).collect()
    }

    /// The change that takes a constraint away: with the comma before it,
    /// when nothing else stands between the commas.
    fn remove(&self, place: &Range<usize>) -> (Range<usize>, String) {
        let range = match self.items.contains(place) {
            true => self.code[place.start - 1].start..self.code[place.end - 1].end,
            false => self.without(place),
        };
        (range, String::new())
    }

    /// The change that adds a constraint of the table.
    fn add(&self, sql: &str) -> (Range<usize>, String) {
        let at = self.code[self.close - 1].end;
        (at..at, format!(", {sql}"))
    }
}

/// The CREATE TABLE with the changed column under another name, all else as it
/// was written; and the words after its closing bracket.
fn sqlite_create(
    t: &TableInfo,
    old: &ColumnInfo,
    change: &Change,
    no_unique: bool,
) -> Result<(String, Vec<String>), String> {
    let created = Created::read(&t.name, &t.sql)?;
    let Created { sql, code, items, .. } = &created;
    let is = |t: &Token, word: &str| created.is(t, word);
    let named = |t: &Token, name: &str| created.named(t, name);
    let item = items.iter().find(|r| code[(*r).clone()].first().is_some_and(|t| named(t, &old.name)));
    let item = item.cloned().ok_or(STRANGE)?;
    let column = &code[item.clone()];
    let parts = sqlite_parts(sql, column);
    let mut edits = SqlEdits::new();
    let after = |i: usize| column[i - 1].end;
    // The word that says what a constraint is.
    let what = |r: &Range<usize>| {
        let at = r.start + if is(&column[r.start], "CONSTRAINT") { 2 } else { 0 };
        column.get(at).map(|t| t.text(sql).to_uppercase()).unwrap_or_default()
    };
    let without = |r: &Range<usize>| created.without(&(item.start + r.start..item.start + r.end));
    let mut added = String::new();
    let type_part = &parts[0];
    if let Some(new) = change.type_name {
        if type_part.is_empty() {
            added = format!(" {new}");
        } else {
            edits.push((column[type_part.start].start..after(type_part.end), new.to_string()));
        }
    }
    let rest = &parts[1..];
    if change.null_changed {
        let all = rest.iter().filter(|r| matches!(what(r).as_str(), "NOT" | "NULL"));
        edits.extend(all.map(|r| (without(r), String::new())));
        if change.not_null {
            added.push_str(" NOT NULL");
        }
    }
    if change.default_changed {
        edits.extend(rest.iter().filter(|r| what(r) == "DEFAULT").map(|r| (without(r), String::new())));
        if let Some(d) = change.default_sql(DbKind::Sqlite) {
            added.push_str(&format!(" DEFAULT {d}"));
        }
    }
    if no_unique {
        let before = edits.len();
        edits.extend(rest.iter().filter(|r| what(r) == "UNIQUE").map(|r| (without(r), String::new())));
        // UNIQUE (a) for the table, with the comma before it.
        for r in &items[1..] {
            let item = &code[r.clone()];
            let at = if item.first().is_some_and(|t| is(t, "CONSTRAINT")) { 2 } else { 0 };
            let Some([unique, open, column, rest @ ..]) = item.get(at..) else { continue };
            let alone = rest.iter().take_while(|t| t.kind != TokenKind::Close).all(|t| t.kind != TokenKind::Comma);
            if is(unique, "UNIQUE") && open.kind == TokenKind::Open && named(column, &old.name) && alone {
                edits.push((code[r.start - 1].start..code[r.end - 1].end, String::new()));
            }
        }
        if edits.len() == before {
            return Err(STRANGE.into());
        }
    }
    let at = after(type_part.end);
    edits.push((at..at, added));
    Ok(created.write(t, edits))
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

/// A foreign key as entered.
#[derive(Clone, Debug, Default)]
pub struct NewKey {
    /// Empty: the database finds one.
    pub name: String,
    pub columns: Vec<String>,
    /// The full name of the table it points to.
    pub table: String,
    pub to_columns: Vec<String>,
    pub on_delete: String,
    pub on_update: String,
}

const NO_ACTION: &str = "NO ACTION";

/// What can happen to the rows when the row they point to is deleted, and
/// when its key changes. The first is what happens without a rule.
pub fn key_rules(kind: DbKind) -> (&'static [&'static str], &'static [&'static str]) {
    match kind {
        DbKind::Oracle => (&[NO_ACTION, "CASCADE", "SET NULL"], &[]),
        DbKind::SqlServer => {
            let all = &[NO_ACTION, "CASCADE", "SET NULL", "SET DEFAULT"];
            (all, all)
        }
        // InnoDB refuses SET DEFAULT.
        DbKind::MySql => {
            let all = &[NO_ACTION, "RESTRICT", "CASCADE", "SET NULL"];
            (all, all)
        }
        DbKind::Postgres | DbKind::Sqlite => {
            let all = &[NO_ACTION, "RESTRICT", "CASCADE", "SET NULL", "SET DEFAULT"];
            (all, all)
        }
    }
}

pub fn add_foreign_key(kind: DbKind, t: &TableInfo, key: &NewKey) -> Result<Vec<String>, String> {
    if key.table.trim().is_empty() {
        return Err("Choose the table that the key points to.".into());
    }
    if key.columns.is_empty() || key.columns.len() != key.to_columns.len() {
        return Err("Choose at least one column.".into());
    }
    for (n, name) in key.columns.iter().enumerate() {
        if name.is_empty() || key.to_columns[n].is_empty() {
            return Err("Choose a column on both sides.".into());
        }
        let Some(c) = t.columns.iter().find(|c| c.name == *name) else {
            return Err(format!("{} has no column named {name}.", t.name));
        };
        if key.columns[..n].contains(name) || key.to_columns[..n].contains(&key.to_columns[n]) {
            return Err("Each column can be there only once.".into());
        }
        if c.not_null && [&key.on_delete, &key.on_update].iter().any(|r| *r == "SET NULL") {
            return Err(format!("SET NULL does not work, because {name} cannot be NULL."));
        }
    }
    let quoted = |names: &[String]| names.iter().map(|n| kind.quote(n)).collect::<Vec<_>>().join(", ");
    let name = match key.name.trim() {
        "" => String::new(),
        name => format!("CONSTRAINT {} ", new_name(kind, name)),
    };
    let rule = |on: &str, rule: &str| match rule {
        "" | NO_ACTION => String::new(),
        rule => format!(" ON {on} {rule}"),
    };
    let sql = format!(
        "{name}FOREIGN KEY ({}) REFERENCES {} ({}){}{}",
        quoted(&key.columns),
        kind.quote_table(&key.table),
        quoted(&key.to_columns),
        rule("DELETE", &key.on_delete),
        rule("UPDATE", &key.on_update),
    );
    if kind != DbKind::Sqlite {
        return Ok(vec![format!("ALTER TABLE {} ADD {sql}", kind.quote_table(&t.full_name()))]);
    }
    let created = Created::read(&t.name, &t.sql)?;
    let (create, end) = created.write(t, vec![created.add(&sql)]);
    let mut out = Vec::new();
    sqlite_rebuild(t, create, &end, numbers_rows(t), &[], &mut out);
    Ok(out)
}

/// `n`: which of the table's foreign keys.
pub fn drop_foreign_key(kind: DbKind, t: &TableInfo, n: usize) -> Result<Vec<String>, String> {
    let key = t.foreign_keys.get(n).ok_or("There is no such foreign key any more.")?;
    if kind != DbKind::Sqlite {
        let what = if kind == DbKind::MySql { "FOREIGN KEY" } else { "CONSTRAINT" };
        return Ok(vec![format!(
            "ALTER TABLE {} DROP {what} {}",
            kind.quote_table(&t.full_name()),
            kind.quote(&key.name)
        )]);
    }
    let created = Created::read(&t.name, &t.sql)?;
    // SQLite tells them from the last to the first.
    let mut keys = created.keys();
    keys.reverse();
    let same = keys.len() == t.foreign_keys.len()
        && keys.iter().zip(&t.foreign_keys).all(|(k, known)| created.named(k.1, &known.table));
    if !same {
        return Err(STRANGE.into());
    }
    let (create, end) = created.write(t, vec![created.remove(&keys[n].0)]);
    let mut out = Vec::new();
    sqlite_rebuild(t, create, &end, numbers_rows(t), &[], &mut out);
    Ok(out)
}

/// The index of the primary key.
fn primary(t: &TableInfo) -> Option<&IndexInfo> {
    t.indexes.iter().find(|i| i.automatic && i.sql.contains(" PRIMARY KEY"))
}

/// The names of the columns of the primary key, in its order.
pub fn key_columns(t: &TableInfo) -> Vec<String> {
    let mut key: Vec<&ColumnInfo> = t.columns.iter().filter(|c| c.key > 0).collect();
    key.sort_by_key(|c| c.key);
    key.into_iter().map(|c| c.name.clone()).collect()
}

/// Makes these columns the primary key in place of the one there is; none:
/// the table has no key afterwards.
pub fn set_primary_key(kind: DbKind, t: &TableInfo, columns: &[String]) -> Result<Vec<String>, String> {
    let now = key_columns(t);
    if now == columns {
        return Err("Nothing is changed yet.".into());
    }
    let mut new = Vec::new();
    for name in columns {
        new.push(t.columns.iter().find(|c| c.name == *name).ok_or(format!("There is no column named {name}."))?);
    }
    let list = columns.iter().map(|c| kind.quote(c)).collect::<Vec<_>>().join(", ");
    if kind == DbKind::Sqlite {
        let created = Created::read(&t.name, &t.sql)?;
        let old = created.constraints().into_iter().find(|(_, at)| created.is(&created.code[*at], "PRIMARY"));
        if old.is_some() == now.is_empty() {
            return Err(STRANGE.into());
        }
        let mut edits: SqlEdits = old.iter().map(|(place, _)| created.remove(place)).collect();
        if !new.is_empty() {
            edits.push(created.add(&format!("PRIMARY KEY ({list})")));
        }
        let (create, end) = created.write(t, edits);
        if new.is_empty() && end.iter().any(|w| w == "WITHOUT") {
            return Err("A table WITHOUT ROWID must have a primary key.".into());
        }
        let numbered = matches!(new[..], [c] if c.type_name.eq_ignore_ascii_case("INTEGER"));
        let mut out = Vec::new();
        sqlite_rebuild(t, create, &end, numbered, &[], &mut out);
        if let ([c], true) = (&new[..], numbered)
            && !c.not_null
        {
            out[0].insert_str(0, "-- Rows where the new key is NULL get a number.\n");
        }
        return Ok(out);
    }
    let table = kind.quote_table(&t.full_name());
    let old = primary(t);
    if old.is_none() && !now.is_empty() {
        return Err("The primary key of this table is not understood. Use a query.".into());
    }
    // The key keeps its name, and in SQL Server its kind.
    let add = old.and_then(|i| {
        let tokens = tokenize(&i.sql, kind);
        let key = tokens.iter().position(|t| t.text(&i.sql).eq_ignore_ascii_case("PRIMARY"))?;
        let open = tokens[key..].iter().find(|t| t.kind == TokenKind::Open)?;
        Some(format!("{}({list})", &i.sql[..open.start]))
    });
    let add = add.unwrap_or_else(|| format!("ALTER TABLE {table} ADD PRIMARY KEY ({list})"));
    let drop = old.map(|i| match kind {
        DbKind::MySql | DbKind::Oracle => format!("ALTER TABLE {table} DROP PRIMARY KEY"),
        _ => format!("ALTER TABLE {table} DROP CONSTRAINT {}", kind.quote(&i.name)),
    });
    let Some(drop) = drop else {
        let mut out = not_null(kind, t, &new)?;
        out.push(add);
        return Ok(out);
    };
    if new.is_empty() {
        return Ok(vec![drop]);
    }
    match (kind, old) {
        // One statement: a numbered column always needs its key.
        (DbKind::MySql, _) => Ok(vec![format!("{drop}, ADD PRIMARY KEY ({list})")]),
        // Each change is permanent at once, so the old key must come back when
        // the new one fails.
        (DbKind::Oracle, Some(old)) => {
            let run = |sql: &str| format!("EXECUTE IMMEDIATE '{}';", sql.replace('\'', "''"));
            Ok(vec![format!(
                "BEGIN\n\t{}\n\tBEGIN\n\t\t{}\n\tEXCEPTION WHEN OTHERS THEN\n\t\t{}\n\t\tRAISE;\n\tEND;\nEND;",
                run(&drop),
                run(&add),
                run(&old.sql)
            )])
        }
        _ => {
            let mut out = vec![drop];
            out.extend(not_null(kind, t, &new)?);
            out.push(add);
            Ok(out)
        }
    }
}

/// SQL Server makes a key only of columns that cannot be NULL; the others see
/// to that themselves.
fn not_null(kind: DbKind, t: &TableInfo, columns: &[&ColumnInfo]) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for c in columns.iter().filter(|c| kind == DbKind::SqlServer && !c.not_null) {
        out.extend(alter_column(kind, t, c, &NewColumn { not_null: true, ..as_new(kind, t, c) })?);
    }
    Ok(out)
}

/// A condition without the brackets around all of it.
pub fn bare(sql: &str, kind: DbKind) -> String {
    let mut sql = sql.trim();
    loop {
        let code: Vec<Token> = tokenize(sql, kind).into_iter().filter(Token::is_code).collect();
        let mut depth = 0;
        let end = code.iter().position(|t| {
            match t.kind {
                TokenKind::Open => depth += 1,
                TokenKind::Close => depth -= 1,
                _ => {}
            }
            depth == 0
        });
        let all = code.first().is_some_and(|t| t.kind == TokenKind::Open && t.start == 0)
            && code.last().is_some_and(|t| t.end == sql.len())
            && end == Some(code.len() - 1);
        if !all {
            return sql.to_string();
        }
        sql = sql[1..sql.len() - 1].trim();
    }
}

/// The checks in the text of a SQLite table, which tells them nowhere else.
pub fn sqlite_checks(name: &str, sql: &str) -> Vec<Check> {
    let Ok(created) = Created::read(name, sql) else { return Vec::new() };
    let check = |(place, at): (Range<usize>, usize)| {
        let name = &created.code[place.start + 1];
        let text = name.text(sql);
        let quoted = text.starts_with(['[', '"', '`', '\'']);
        let name = match at > place.start {
            true if quoted => unquote(text),
            true => text.to_string(),
            false => String::new(),
        };
        let condition = &sql[created.code[at].end..created.code[place.end - 1].end];
        Check { name, condition: bare(condition, DbKind::Sqlite), column: None }
    };
    created.checks().into_iter().map(check).collect()
}

/// The checks in MySQL's CREATE TABLE. MariaDB has some at the columns.
pub fn mysql_checks(sql: &str) -> Vec<Check> {
    let kind = DbKind::MySql;
    let mut out = Vec::new();
    for line in sql.lines().map(|l| l.trim().trim_end_matches(',')) {
        let (line, own) = match line.strip_prefix("CONSTRAINT ") {
            Some(rest) => (rest, false),
            None => (line, true),
        };
        let tokens = tokenize(line, kind);
        let Some(first) = tokens.first().filter(|t| t.start == 0 && line.starts_with('`')) else { continue };
        let name = unquote(first.text(line));
        let rest = line[first.end..].trim();
        let part = if own { mysql_parts(rest).into_iter().find(|p| p.starts_with("CHECK")) } else { Some(rest) };
        if let Some(condition) = part.and_then(|p| p.strip_prefix("CHECK")) {
            let condition = bare(condition, kind);
            out.push(match own {
                true => Check { name: String::new(), condition, column: Some(name) },
                false => Check { name, condition, column: None },
            });
        }
    }
    out
}

pub fn add_check(kind: DbKind, t: &TableInfo, name: &str, condition: &str) -> Result<Vec<String>, String> {
    let condition = condition.trim();
    let tokens = tokenize(condition, kind);
    if !tokens.iter().any(Token::is_code) {
        return Err("The condition is missing, for example: price >= 0".into());
    }
    let mut depth = 0;
    for t in &tokens {
        match t.kind {
            TokenKind::Open => depth += 1,
            TokenKind::Close => depth -= 1,
            _ => {}
        }
        if depth < 0 {
            break;
        }
    }
    if depth != 0 {
        return Err("The brackets of the condition do not match.".into());
    }
    let name = match name.trim() {
        "" => String::new(),
        name => format!("CONSTRAINT {} ", new_name(kind, name)),
    };
    // A comment to the end of the line must not hide the bracket.
    let comment = tokens.last().is_some_and(|t| !t.is_code() && !t.text(condition).starts_with("/*"));
    let sql = format!("{name}CHECK ({condition}{})", if comment { "\n" } else { "" });
    if kind != DbKind::Sqlite {
        return Ok(vec![format!("ALTER TABLE {} ADD {sql}", kind.quote_table(&t.full_name()))]);
    }
    let created = Created::read(&t.name, &t.sql)?;
    let (create, end) = created.write(t, vec![created.add(&sql)]);
    let mut out = Vec::new();
    sqlite_rebuild(t, create, &end, numbers_rows(t), &[], &mut out);
    Ok(out)
}

/// `n`: which of the table's checks.
pub fn drop_check(kind: DbKind, t: &TableInfo, n: usize) -> Result<Vec<String>, String> {
    let check = t.checks.get(n).ok_or("There is no such check any more.")?;
    let table = kind.quote_table(&t.full_name());
    if kind == DbKind::Sqlite {
        let created = Created::read(&t.name, &t.sql)?;
        let checks = created.checks();
        if checks.len() != t.checks.len() {
            return Err(STRANGE.into());
        }
        let (create, end) = created.write(t, vec![created.remove(&checks[n].0)]);
        let mut out = Vec::new();
        sqlite_rebuild(t, create, &end, numbers_rows(t), &[], &mut out);
        return Ok(out);
    }
    if let Some(column) = &check.column {
        // The column again as it is, without the check.
        let column = kind.quote(column);
        let line = t.sql.lines().find_map(|l| l.trim().strip_prefix(&column)?.strip_prefix(' '));
        let line = line.ok_or("The server's text of this table is not understood. Use a query.")?;
        let parts = mysql_parts(line.trim_end_matches(','));
        let rest: Vec<&str> = parts.into_iter().filter(|p| !p.starts_with("CHECK")).collect();
        return Ok(vec![format!("ALTER TABLE {table} MODIFY COLUMN {column} {}", rest.join(" "))]);
    }
    Ok(vec![format!("ALTER TABLE {table} DROP CONSTRAINT {}", kind.quote(&check.name))])
}

/// Structure changes as a script to run elsewhere, with what the app does
/// around them.
pub fn script(kind: DbKind, sql: &[String]) -> String {
    let ended = |s: &String| {
        let s = s.trim_end();
        let comment = tokenize(s, kind).last().is_some_and(|t| !t.is_code() && !t.text(s).starts_with("/*"));
        match () {
            // A block of PL/SQL.
            () if kind == DbKind::Oracle && s.ends_with(';') => format!("{s}\n/\n"),
            () if s.ends_with(';') && !comment => format!("{s}\n"),
            () if comment => format!("{s}\n;\n"),
            () => format!("{s};\n"),
        }
    };
    let all: String = sql.iter().map(ended).collect();
    match kind {
        // Dropping a table with the keys on would delete rows that point to it.
        DbKind::Sqlite if sql.len() > 1 || sql.iter().any(|s| s.starts_with("DROP TABLE")) => {
            let check = format!("{KEY_CHECK};\n");
            let hint = "-- If this lists rows, they would point to nothing: run ROLLBACK instead of COMMIT.\n";
            let all = all.replace(&check, &format!("{hint}{check}"));
            format!(
                "-- Stop at the first error and run ROLLBACK, or rows can be lost (sqlite3: use -bail).\n\
                 PRAGMA foreign_keys = OFF;\nBEGIN IMMEDIATE;\n{all}COMMIT;\nPRAGMA foreign_keys = ON;\n"
            )
        }
        DbKind::SqlServer if sql.len() > 1 => {
            format!("SET XACT_ABORT ON;\nBEGIN TRANSACTION;\n{all}COMMIT TRANSACTION;\n")
        }
        DbKind::Postgres if sql.len() > 1 => format!("BEGIN;\n{all}COMMIT;\n"),
        _ => all,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::ForeignKey;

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
            checks: Vec::new(),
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
        let same = as_new(k, &t, &old);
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
        let same = as_new(k, &t, &old);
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
        let same = as_new(k, &t, &old);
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
        let filled = alter_column(k, &t, &time, &NewColumn { not_null: true, ..as_new(k, &t, &time) }).unwrap();
        assert!(filled[0].starts_with("-- MariaDB writes the current time"), "{}", filled[0]);
        assert_eq!(alter(NewColumn { name: "b".into(), ..same }), "ALTER TABLE `t` RENAME COLUMN `a` TO `b`");
    }

    #[test]
    fn altering_sqlite() {
        let k = DbKind::Sqlite;
        let old = ColumnInfo {
            name: "a".into(),
            type_name: "VARCHAR(5)".into(),
            not_null: true,
            default: Some("datetime('now')".into()),
            ..Default::default()
        };
        let sql = "CREATE TABLE \"t\" (id int, -- the, number\n  a VARCHAR(5) -- NOT NULL\n  CONSTRAINT n NOT NULL ON CONFLICT \
                   IGNORE DEFAULT (datetime('now')) CONSTRAINT u UNIQUE CHECK (a <> 'x, y') REFERENCES p (x) ON DELETE SET NULL \
                   NOT DEFERRABLE COLLATE NOCASE, b, CONSTRAINT v UNIQUE (\"A\" DESC) ON CONFLICT FAIL, UNIQUE (a, b)) STRICT";
        let unique = IndexInfo { unique: true, automatic: true, columns: vec!["a".into()], ..Default::default() };
        let t = TableInfo { indexes: vec![unique], ..table(k, &old, sql) };
        let same = as_new(k, &t, &old);
        assert_eq!((same.default.as_str(), same.unique), ("(datetime('now'))", true));
        let create = |c: NewColumn| alter_column(k, &t, &old, &c).unwrap()[1].clone();
        let new = sql.replace("\"t\"", "[dbm_new_t]");
        assert_eq!(
            create(NewColumn { type_name: "TEXT".into(), ..same.clone() }),
            new.replace("a VARCHAR(5)", "a TEXT")
        );
        assert_eq!(create(NewColumn { type_name: "".into(), ..same.clone() }), new.replace("a VARCHAR(5)", "a "));
        assert_eq!(
            create(NewColumn { not_null: false, ..same.clone() }),
            new.replace("CONSTRAINT n NOT NULL ON CONFLICT IGNORE", "")
        );
        assert_eq!(
            create(NewColumn { default: "date('now')".into(), ..same.clone() }),
            new.replace(" DEFAULT (datetime('now'))", "").replace("(5) --", "(5) DEFAULT (date('now')) --")
        );
        assert_eq!(
            create(NewColumn { unique: false, ..same.clone() }),
            new.replace(" CONSTRAINT u UNIQUE", "").replace(", CONSTRAINT v UNIQUE (\"A\" DESC) ON CONFLICT FAIL", "")
        );

        // No type yet; only a name or an index needs no new table.
        let old = ColumnInfo { name: "b".into(), ..Default::default() };
        let t = table(k, &old, "CREATE TABLE t(a,b)");
        let same = as_new(k, &t, &old);
        let all = NewColumn { type_name: "INT".into(), not_null: true, default: "-1".into(), ..same.clone() };
        assert_eq!(
            alter_column(k, &t, &old, &all).unwrap()[1],
            "CREATE TABLE [dbm_new_t](a,b INT NOT NULL DEFAULT -1)"
        );
        assert_eq!(
            alter_column(k, &t, &old, &NewColumn { name: "c".into(), unique: true, ..same }).unwrap(),
            ["CREATE UNIQUE INDEX [t_c_unique] ON [t] ([b])", "ALTER TABLE [t] RENAME COLUMN [b] TO [c]"]
        );
        for (told, shown) in [("-1", "-1"), ("'a b'", "'a b'"), ("1 + 2", "(1 + 2)"), ("CURRENT_TIME", "CURRENT_TIME")]
        {
            assert_eq!(in_brackets(told), shown);
        }
    }

    #[test]
    fn foreign_keys() {
        let column = |n: &str| ColumnInfo { name: n.into(), ..Default::default() };
        let mut t = table(DbKind::Sqlite, &column("a"), "CREATE TABLE t (a, b int -- the b\n)");
        t.columns = vec![column("a"), ColumnInfo { not_null: true, ..column("b") }];
        let key = NewKey {
            columns: vec!["a".into()],
            table: "s.p".into(),
            to_columns: vec!["x y".into()],
            on_delete: "SET NULL".into(),
            on_update: NO_ACTION.into(),
            ..Default::default()
        };
        assert_eq!(
            add_foreign_key(DbKind::Sqlite, &t, &key).unwrap()[1],
            "CREATE TABLE [dbm_new_t] (a, b int, FOREIGN KEY ([a]) REFERENCES [s.p] ([x y]) ON DELETE SET NULL -- the b\n)"
        );
        let named = NewKey { name: "k".into(), ..key.clone() };
        assert_eq!(
            add_foreign_key(DbKind::SqlServer, &t, &named).unwrap(),
            ["ALTER TABLE [t] ADD CONSTRAINT [k] FOREIGN KEY ([a]) REFERENCES [s].[p] ([x y]) ON DELETE SET NULL"]
        );
        let add = |k: NewKey| add_foreign_key(DbKind::Postgres, &t, &k).unwrap_err();
        assert!(add(NewKey { columns: vec!["b".into()], ..key.clone() }).contains("cannot be NULL"));
        assert!(add(NewKey { columns: vec!["c".into()], ..key.clone() }).contains("no column named c"));
        assert!(add(NewKey { to_columns: vec!["".into()], ..key.clone() }).contains("both sides"));
        assert!(add(NewKey { table: "".into(), ..key.clone() }).contains("Choose the table"));

        // Written in every way; SQLite tells the last one first.
        let sql = "CREATE TABLE t (a int CONSTRAINT k REFERENCES p1 ON DELETE SET NULL NOT DEFERRABLE CHECK (a > 0), -- x\n \
                   b DEFAULT 'REFERENCES', FOREIGN KEY (a, b) REFERENCES \"p2\" (x, y), \
                   CONSTRAINT u UNIQUE (a) CONSTRAINT f FOREIGN KEY (b) REFERENCES p3 MATCH FULL CHECK (b <> 1))";
        let to = |table: &str| ForeignKey { table: table.into(), ..Default::default() };
        let t = TableInfo { sql: sql.into(), foreign_keys: vec![to("p3"), to("P2"), to("p1")], ..t };
        let new = sql.replace(" t (", " [dbm_new_t] (");
        for (n, gone) in [
            " CONSTRAINT f FOREIGN KEY (b) REFERENCES p3 MATCH FULL",
            ", FOREIGN KEY (a, b) REFERENCES \"p2\" (x, y)",
            " CONSTRAINT k REFERENCES p1 ON DELETE SET NULL NOT DEFERRABLE",
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(drop_foreign_key(DbKind::Sqlite, &t, n).unwrap()[1], new.replace(gone, ""));
        }
        let wrong = TableInfo { foreign_keys: vec![to("p3")], ..t.clone() };
        assert!(drop_foreign_key(DbKind::Sqlite, &wrong, 0).is_err());
        let t = TableInfo { foreign_keys: vec![ForeignKey { name: "k`".into(), ..to("p") }], ..t };
        assert_eq!(drop_foreign_key(DbKind::MySql, &t, 0).unwrap(), ["ALTER TABLE `t` DROP FOREIGN KEY `k```"]);
        assert_eq!(drop_foreign_key(DbKind::Oracle, &t, 0).unwrap(), ["ALTER TABLE \"t\" DROP CONSTRAINT \"k`\""]);
    }

    #[test]
    fn scripts() {
        let all = |n: usize| ["A", "B -- b"][..n].iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(script(DbKind::MySql, &all(2)), "A;\nB -- b\n;\n");
        assert_eq!(script(DbKind::Postgres, &all(1)), "A;\n");
        assert_eq!(script(DbKind::Postgres, &all(2)), "BEGIN;\nA;\nB -- b\n;\nCOMMIT;\n");
        assert!(script(DbKind::SqlServer, &all(2)).starts_with("SET XACT_ABORT ON;\nBEGIN TRANSACTION;\nA;"));
        assert_eq!(script(DbKind::Oracle, &["BEGIN x; END;".into()]), "BEGIN x; END;\n/\n");
        assert_eq!(script(DbKind::Sqlite, &all(1)), "A;\n");
        assert!(script(DbKind::Sqlite, &["DROP TABLE [t]".into()]).contains("foreign_keys = OFF;\nBEGIN"));
    }

    #[test]
    fn primary_keys() {
        let column = |n: &str, key| ColumnInfo { name: n.into(), key, ..Default::default() };
        let key = |sql: &str| IndexInfo { name: "k".into(), automatic: true, sql: sql.into(), ..Default::default() };
        let base =
            table(DbKind::Sqlite, &column("a", 1), "CREATE TABLE t (a int CONSTRAINT k PRIMARY KEY DESC, b) STRICT");
        let t = TableInfo { columns: vec![column("a", 1), column("b", 0)], ..base };
        let names = |all: &[&str]| all.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        let set = |kind, t: &TableInfo, all: &[&str]| set_primary_key(kind, t, &names(all)).unwrap();
        assert_eq!(
            set(DbKind::Sqlite, &t, &["b", "a"])[1],
            "CREATE TABLE [dbm_new_t] (a int, b, PRIMARY KEY ([b], [a])) STRICT"
        );
        assert_eq!(set(DbKind::Sqlite, &t, &[])[1], "CREATE TABLE [dbm_new_t] (a int, b) STRICT");
        assert!(set_primary_key(DbKind::Sqlite, &t, &names(&["a"])).is_err());
        let last = TableInfo { sql: "CREATE TABLE t (a int, b, PRIMARY KEY (a))".into(), ..t.clone() };
        assert_eq!(set(DbKind::Sqlite, &last, &["b"])[1], "CREATE TABLE [dbm_new_t] (a int, b, PRIMARY KEY ([b]))");
        let fixed = TableInfo { sql: "CREATE TABLE t (a int PRIMARY KEY, b) WITHOUT ROWID".into(), ..t.clone() };
        assert!(set_primary_key(DbKind::Sqlite, &fixed, &[]).is_err());

        let of = |sql: &str| TableInfo { indexes: vec![key(sql)], ..t.clone() };
        assert_eq!(
            set(DbKind::Postgres, &of("ALTER TABLE s.t ADD CONSTRAINT k PRIMARY KEY (a) INCLUDE (b)"), &["b"]),
            ["ALTER TABLE \"t\" DROP CONSTRAINT \"k\"", "ALTER TABLE s.t ADD CONSTRAINT k PRIMARY KEY (\"b\")"]
        );
        assert_eq!(
            set(DbKind::MySql, &of("ALTER TABLE `t` ADD PRIMARY KEY (`a`)"), &["b"]),
            ["ALTER TABLE `t` DROP PRIMARY KEY, ADD PRIMARY KEY (`b`)"]
        );
        let sql = &set(DbKind::Oracle, &of("ALTER TABLE \"t\" ADD CONSTRAINT \"it's\" PRIMARY KEY (\"a\")"), &["b"])[0];
        assert!(
            sql.contains("RAISE;") && sql.contains("'ALTER TABLE \"t\" ADD CONSTRAINT \"it''s\" PRIMARY KEY (\"a\")'")
        );
        let none = TableInfo { columns: vec![column("a", 0)], ..t.clone() };
        assert_eq!(set(DbKind::Postgres, &none, &["a"]), ["ALTER TABLE \"t\" ADD PRIMARY KEY (\"a\")"]);
    }

    #[test]
    fn checks() {
        assert_eq!(bare("((a > 0) AND (b))", DbKind::Sqlite), "(a > 0) AND (b)");
        assert_eq!(bare("(a) OR (b)", DbKind::Sqlite), "(a) OR (b)");
        let k = DbKind::Sqlite;
        let sql = "CREATE TABLE t (a int CONSTRAINT \"c 1\" CHECK (a <> ')') NOT NULL, b, CHECK (a > (b)) CONSTRAINT z CHECK (b))";
        let t = table(k, &ColumnInfo { name: "a".into(), ..Default::default() }, sql);
        let t = TableInfo { checks: sqlite_checks("t", sql), ..t };
        let all: Vec<(&str, &str)> = t.checks.iter().map(|c| (&*c.name, &*c.condition)).collect();
        assert_eq!(all, [("c 1", "a <> ')'"), ("", "a > (b)"), ("z", "b")]);
        let new = sql.replace(" t (", " [dbm_new_t] (");
        for (n, gone) in
            [" CONSTRAINT \"c 1\" CHECK (a <> ')')", " CHECK (a > (b))", " CONSTRAINT z CHECK (b)"].iter().enumerate()
        {
            assert_eq!(drop_check(k, &t, n).unwrap()[1], new.replace(gone, ""));
        }
        assert!(add_check(k, &t, "", "a > 1 -- one").unwrap()[1].ends_with(", CHECK (a > 1 -- one\n))"));
        for wrong in ["", "-- nothing", "(a", "a) OR (b", "1); DROP TABLE t; SELECT (1"] {
            assert!(add_check(DbKind::Oracle, &t, "", wrong).is_err(), "{wrong}");
        }
        assert_eq!(
            add_check(DbKind::SqlServer, &t, "n", "a > 1").unwrap(),
            ["ALTER TABLE [t] ADD CONSTRAINT [n] CHECK (a > 1)"]
        );

        let sql = "CREATE TABLE `t` (\n  `a` int(11) DEFAULT 1 CHECK (`a` > 0),\n  `c` text DEFAULT ' CHECK (1)',\n  KEY `CHECK` (`a`),\n  \
                   CONSTRAINT `n``1` CHECK ((`a` <> 5)),\n  CONSTRAINT `f` FOREIGN KEY (`a`) REFERENCES `p` (`x`)\n) ENGINE=InnoDB";
        let t = TableInfo { sql: sql.into(), checks: mysql_checks(sql), ..t };
        let all: Vec<(&str, &str)> = t.checks.iter().map(|c| (&*c.name, &*c.condition)).collect();
        assert_eq!(all, [("", "`a` > 0"), ("n`1", "`a` <> 5")]);
        assert_eq!(drop_check(DbKind::MySql, &t, 0).unwrap(), ["ALTER TABLE `t` MODIFY COLUMN `a` int(11) DEFAULT 1"]);
        assert_eq!(drop_check(DbKind::MySql, &t, 1).unwrap(), ["ALTER TABLE `t` DROP CONSTRAINT `n``1`"]);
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
