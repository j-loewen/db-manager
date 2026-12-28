//! What is in a MySQL database, from its information schema and the texts
//! that SHOW CREATE gives.

use super::KIND;
use super::wire::{Client, text};
use crate::{DbError, Result};
use dbm_core::Value;
use dbm_core::ddl;
use dbm_core::query::is_shape;
use dbm_core::schema::{ColumnInfo, ForeignKey, Identity, IndexInfo, ObjectInfo, ObjectKind, TableInfo, TriggerInfo};
use dbm_core::sql::format::{FormatOptions, format as layout};
use dbm_core::value::Affinity;

pub fn s(v: &Value) -> String {
    v.to_text().into_owned()
}

fn opt(v: Option<&Value>) -> Option<String> {
    v.filter(|v| !v.is_null()).map(s)
}

pub async fn objects(c: &mut Client) -> Result<Vec<ObjectInfo>> {
    let sql = "SELECT CASE WHEN TABLE_TYPE LIKE '%VIEW' THEN 'v' ELSE 'r' END, TABLE_NAME, NULL, ''
         FROM information_schema.TABLES WHERE TABLE_SCHEMA = DATABASE() AND TABLE_TYPE <> 'SEQUENCE'
         UNION ALL
         SELECT 'i', INDEX_NAME, TABLE_NAME, CONCAT_WS(', ', CASE WHEN INDEX_NAME = 'PRIMARY' THEN 'primary key'
         WHEN MIN(NON_UNIQUE) = 0 THEN 'unique' END, CASE WHEN MAX(INDEX_TYPE) <> 'BTREE' THEN LOWER(MAX(INDEX_TYPE)) END)
         FROM information_schema.STATISTICS WHERE TABLE_SCHEMA = DATABASE() GROUP BY TABLE_NAME, INDEX_NAME
         UNION ALL
         SELECT 't', TRIGGER_NAME, EVENT_OBJECT_TABLE, '' FROM information_schema.TRIGGERS
         WHERE TRIGGER_SCHEMA = DATABASE()
         UNION ALL
         SELECT ROUTINE_TYPE, ROUTINE_NAME, NULL, '' FROM information_schema.ROUTINES
         WHERE ROUTINE_SCHEMA = DATABASE() AND ROUTINE_TYPE <> 'PACKAGE BODY'";
    let rows = c.read(sql, &[]).await?;
    let object = |r: &Vec<Value>| {
        let kind = match s(&r[0]).as_str() {
            "v" => ObjectKind::View,
            "i" => ObjectKind::Index,
            "t" => ObjectKind::Trigger,
            "PROCEDURE" => ObjectKind::Procedure,
            "FUNCTION" => ObjectKind::Function,
            // MariaDB's, in the language of Oracle.
            "PACKAGE" => ObjectKind::Package,
            _ => ObjectKind::Table,
        };
        let name = s(&r[1]);
        ObjectInfo {
            automatic: kind == ObjectKind::Index && name == "PRIMARY",
            kind,
            name,
            parent: opt(r.get(2)).unwrap_or_default(),
            detail: s(&r[3]),
            schema: None,
        }
    };
    let mut all: Vec<ObjectInfo> = rows.iter().map(object).collect();
    all.sort_by_cached_key(|o| (!o.automatic, o.name.to_lowercase()));
    Ok(all)
}

pub async fn referenced_by(c: &mut Client, table: &str) -> Result<Vec<String>> {
    let sql = format!(
        "SELECT DISTINCT CASE WHEN TABLE_SCHEMA = DATABASE() THEN TABLE_NAME
         ELSE CONCAT(TABLE_SCHEMA, '.', TABLE_NAME) END FROM information_schema.KEY_COLUMN_USAGE
         WHERE REFERENCED_TABLE_SCHEMA = DATABASE() AND REFERENCED_TABLE_NAME = {0}
         AND NOT (TABLE_SCHEMA = DATABASE() AND TABLE_NAME = {0}) ORDER BY 1",
        text(table)
    );
    Ok(c.read(&sql, &[]).await?.iter().map(|r| s(&r[0])).collect())
}

/// What SHOW CREATE says; the text is in another place for every kind.
async fn show_create(c: &mut Client, what: &str, name: &str, at: usize) -> Result<String> {
    let rows = c.read(&format!("SHOW CREATE {what} {}", KIND.quote(name)), &[]).await?;
    opt(rows.first().and_then(|r| r.get(at))).ok_or_else(|| {
        DbError::new(format!(
            "The login may not see the text of {name}. It needs the right SHOW_ROUTINE or must own it."
        ))
    })
}

pub async fn definition(c: &mut Client, name: &str) -> Result<String> {
    let sql = format!(
        "SELECT ROUTINE_TYPE FROM information_schema.ROUTINES
         WHERE ROUTINE_SCHEMA = DATABASE() AND ROUTINE_NAME = {} ORDER BY 1",
        text(name)
    );
    let (mut parts, mut packages) = (Vec::new(), Vec::new());
    // A procedure and a function can have the same name.
    for r in c.read(&sql, &[]).await? {
        let what = s(&r[0]);
        let sql = show_create(c, &what, name, 2).await?;
        if c.maria {
            let sql = sql.trim_end().replacen("CREATE ", "CREATE OR REPLACE ", 1);
            if what.starts_with("PACKAGE") {
                packages.push(format!("{sql} //\n"));
            } else {
                parts.push(sql);
            }
            continue;
        }
        let drop = format!("DROP {what} {}", KIND.quote(name));
        parts.push(format!("-- MySQL cannot replace it: to change it, first run {drop};\n{}", sql.trim_end()));
    }
    if !packages.is_empty() {
        let text = packages.join("\n");
        parts.push(format!("SET sql_mode = 'ORACLE';\nDELIMITER //\n{text}DELIMITER ;\nSET sql_mode = DEFAULT"));
    }
    if parts.is_empty() {
        return Err(DbError::new(format!("There is no {name} any more.")));
    }
    Ok(parts.join(";\n\n"))
}

pub async fn table(c: &mut Client, name: &str) -> Result<TableInfo> {
    let sql = format!(
        "SELECT TABLE_NAME, TABLE_TYPE FROM information_schema.TABLES
         WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = {}",
        text(name)
    );
    let rows = c.read(&sql, &[]).await?;
    let Some(head) = rows.first() else {
        return Err(DbError::new(format!("There is no table or view named {name} any more.")));
    };
    let is_table = !s(&head[1]).ends_with("VIEW");
    let mut t = TableInfo {
        kind: if is_table { ObjectKind::Table } else { ObjectKind::View },
        schema: None,
        name: s(&head[0]),
        columns: columns(c, name).await?,
        identity: Identity::None("Views cannot be edited here.".into()),
        indexes: Vec::new(),
        foreign_keys: Vec::new(),
        checks: Vec::new(),
        triggers: Vec::new(),
        sql: String::new(),
    };
    if !is_table {
        t.sql = match show_create(c, "VIEW", &t.name, 1).await {
            Ok(sql) => view_lines(&sql),
            Err(e) => format!("-- The text of this view cannot be read: {}", e.message),
        };
        return Ok(t);
    }
    t.sql = show_create(c, "TABLE", &t.name, 1).await?;
    t.identity = match indexes(c, &mut t).await? {
        Some(key) => Identity::Key(key),
        None => {
            let why =
                "This table has no primary key and no unique index without NULL, so its rows cannot be told apart.";
            Identity::None(why.into())
        }
    };
    foreign_keys(c, &mut t).await?;
    t.checks = ddl::mysql_checks(&t.sql);
    triggers(c, &mut t).await?;
    Ok(t)
}

/// The server writes a view on one long line.
fn view_lines(sql: &str) -> String {
    layout(sql, KIND, &FormatOptions::default()).unwrap_or_else(|_| sql.to_string())
}

async fn columns(c: &mut Client, table: &str) -> Result<Vec<ColumnInfo>> {
    let maria = c.maria;
    // MySQL gives expressions with a backslash before each quote; MariaDB
    // gives them as they are written in SQL.
    let written = move |e: String| if maria { e } else { e.replace("\\'", "'") };
    let sql = format!(
        "SELECT COLUMN_NAME, COLUMN_TYPE, IS_NULLABLE, COLUMN_DEFAULT, EXTRA, GENERATION_EXPRESSION
         FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = {} ORDER BY ORDINAL_POSITION",
        text(table)
    );
    let column = |r: &Vec<Value>| {
        let type_name = s(&r[1]);
        let extra = s(&r[4]).to_uppercase();
        let computed = opt(r.get(5)).filter(|e| !e.is_empty());
        let affinity = Affinity::of_mysql_type(&type_name);
        let default = opt(r.get(3)).filter(|d| !maria || d != "NULL").map(|d| {
            let expression = maria
                || extra.contains("DEFAULT_GENERATED")
                || affinity.is_number()
                || d.to_uppercase().starts_with("CURRENT_TIMESTAMP");
            match () {
                () if !expression => text(&d),
                () => written(d),
            }
        });
        let mut column = ColumnInfo {
            name: s(&r[0]),
            affinity,
            not_null: s(&r[2]) == "NO",
            auto: extra.contains("AUTO_INCREMENT"),
            generated: computed.is_some(),
            default: computed.map(written).or(default),
            type_name,
            ..Default::default()
        };
        column.generated |= is_shape(&column);
        column
    };
    Ok(c.read(&sql, &[]).await?.iter().map(column).collect())
}

/// The lines of the CREATE TABLE that make indexes, by the index's name.
fn index_lines(create: &str) -> Vec<(String, String)> {
    let line = |line: &str| {
        let line = line.trim().trim_end_matches(',');
        let (words, rest) = line.split_once("KEY `")?;
        if !matches!(words, "" | "UNIQUE " | "FULLTEXT " | "SPATIAL " | "VECTOR ") {
            return None;
        }
        // The name ends at a single `.
        let mut end = 0;
        while rest[end..].starts_with("``") || !rest[end..].starts_with('`') {
            end += if rest[end..].starts_with("``") { 2 } else { rest[end..].chars().next()?.len_utf8() };
        }
        let name = rest[..end].replace("``", "`");
        Some((name, format!("CREATE {words}INDEX `{}` ON {{}} {}", &rest[..end], rest[end + 1..].trim())))
    };
    create.lines().skip(1).filter_map(line).collect()
}

/// The indexes; returns the columns of the one that tells rows apart best.
async fn indexes(c: &mut Client, t: &mut TableInfo) -> Result<Option<Vec<usize>>> {
    let full = KIND.quote(&t.name);
    let lines = index_lines(&t.sql);
    let mut unusable: Vec<String> = Vec::new();
    for r in &c.read(&format!("SHOW INDEX FROM {full}"), &[]).await? {
        let name = s(&r[2]);
        let column = opt(r.get(4));
        // MariaDB has "ignored" in this place.
        let expression = if c.maria { None } else { opt(r.get(14)) };
        let start = opt(r.get(7));
        let known = column.as_ref().and_then(|n| t.columns.iter().position(|c| c.name == *n));
        if known.is_none_or(|k| !t.columns[k].not_null) {
            unusable.push(name.clone());
        }
        let shown = match (&column, expression) {
            (Some(c), _) => start.map_or(c.clone(), |n| format!("{c}({n})")),
            (None, e) => format!("({})", e.unwrap_or_default().replace("\\'", "'")),
        };
        let descending = s(&r[5]) == "D";
        if name == "PRIMARY"
            && let Some(k) = known
        {
            t.columns[k].key = s(&r[3]).parse().unwrap_or(1);
        }
        if let Some(index) = t.indexes.iter_mut().find(|i| i.name == name) {
            index.columns.push(shown);
            index.descending.push(descending);
            continue;
        }
        let kind = s(&r[10]).to_lowercase();
        let own = lines.iter().find(|l| l.0 == name).map(|l| l.1.replacen("{}", &full, 1));
        t.indexes.push(IndexInfo {
            unique: s(&r[1]) == "0",
            automatic: name == "PRIMARY",
            exact: own.is_some(),
            descending: vec![descending],
            columns: vec![shown],
            included: Vec::new(),
            kind: if kind == "btree" { String::new() } else { kind },
            filter: None,
            sql: own.unwrap_or_default(),
            name,
        });
    }
    if let Some(primary) = t.indexes.iter_mut().find(|i| i.automatic) {
        let line = t.sql.lines().map(str::trim).find(|l| l.starts_with("PRIMARY KEY"));
        primary.sql = format!("ALTER TABLE {full} ADD {}", line.unwrap_or_default().trim_end_matches(','));
    }
    t.indexes.sort_by_cached_key(|i| (!i.automatic, i.name.to_lowercase()));
    let usable = t.indexes.iter().filter(|i| i.unique && !unusable.contains(&i.name));
    let best = usable.min_by_key(|i| (!i.automatic, i.columns.len()));
    // Without the length of a part of a text: name(10)
    let place = |shown: &String| {
        let found = |n: &str| t.columns.iter().position(|c| c.name == n);
        found(shown).or_else(|| found(shown.rsplit_once('(')?.0))
    };
    Ok(best.and_then(|i| i.columns.iter().map(place).collect()))
}

async fn foreign_keys(c: &mut Client, t: &mut TableInfo) -> Result<()> {
    let sql = format!(
        "SELECT k.CONSTRAINT_NAME, k.COLUMN_NAME, CASE WHEN k.REFERENCED_TABLE_SCHEMA = k.TABLE_SCHEMA
         THEN k.REFERENCED_TABLE_NAME ELSE CONCAT(k.REFERENCED_TABLE_SCHEMA, '.', k.REFERENCED_TABLE_NAME) END,
         k.REFERENCED_COLUMN_NAME, r.UPDATE_RULE, r.DELETE_RULE FROM information_schema.KEY_COLUMN_USAGE k
         JOIN information_schema.REFERENTIAL_CONSTRAINTS r ON r.CONSTRAINT_SCHEMA = k.CONSTRAINT_SCHEMA
         AND r.CONSTRAINT_NAME = k.CONSTRAINT_NAME AND r.TABLE_NAME = k.TABLE_NAME
         WHERE k.TABLE_SCHEMA = DATABASE() AND k.TABLE_NAME = {} AND k.REFERENCED_TABLE_NAME IS NOT NULL
         ORDER BY k.CONSTRAINT_NAME, k.ORDINAL_POSITION",
        text(&t.name)
    );
    let mut last = String::new();
    for r in &c.read(&sql, &[]).await? {
        let name = s(&r[0]);
        if name != last {
            t.foreign_keys.push(ForeignKey {
                name: name.clone(),
                columns: Vec::new(),
                table: s(&r[2]),
                to_columns: Vec::new(),
                on_update: s(&r[4]),
                on_delete: s(&r[5]),
            });
            last = name;
        }
        if let Some(k) = t.foreign_keys.last_mut() {
            k.columns.push(s(&r[1]));
            k.to_columns.push(s(&r[3]));
        }
    }
    Ok(())
}

async fn triggers(c: &mut Client, t: &mut TableInfo) -> Result<()> {
    let sql = format!(
        "SELECT TRIGGER_NAME, CONCAT(ACTION_TIMING, EVENT_MANIPULATION) FROM information_schema.TRIGGERS
         WHERE EVENT_OBJECT_SCHEMA = DATABASE() AND EVENT_OBJECT_TABLE = {} ORDER BY 2, ACTION_ORDER",
        text(&t.name)
    );
    let mut before: Option<(String, String)> = None;
    for r in &c.read(&sql, &[]).await? {
        let (name, when) = (s(&r[0]), s(&r[1]));
        let sql = match show_create(c, "TRIGGER", &name, 2).await {
            Ok(sql) => {
                // The server tells the order only by a number.
                let after = before.as_ref().filter(|b| b.1 == when);
                match after {
                    Some((b, _)) => dbm_core::replace::ordered(&sql, &format!("FOLLOWS {}", KIND.quote(b))),
                    None => sql,
                }
            }
            Err(e) => format!("-- {}", e.message),
        };
        t.triggers.push(TriggerInfo { name: name.clone(), sql: sql.trim_end().to_string(), disabled: false });
        before = Some((name, when));
    }
    t.triggers.sort_by_cached_key(|t| t.name.to_lowercase());
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn indexes() {
        let sql = "CREATE TABLE `t` (\n  `KEY ``x` int,\n  PRIMARY KEY (`a`),\n  UNIQUE KEY `u``q` (`n`(5) DESC) COMMENT 'h,i',\n  \
                   KEY `fx` ((lower(`n`))) /*!80000 INVISIBLE */,\n  CONSTRAINT `k` FOREIGN KEY (`a`) REFERENCES `b` (`a`)\n)";
        let found = super::index_lines(sql);
        assert_eq!(
            found,
            [
                ("u`q".to_string(), "CREATE UNIQUE INDEX `u``q` ON {} (`n`(5) DESC) COMMENT 'h,i'".to_string()),
                ("fx".to_string(), "CREATE INDEX `fx` ON {} ((lower(`n`))) /*!80000 INVISIBLE */".to_string()),
            ]
        );
    }
}
