//! What is in an Oracle database, from the ALL_ views: every login may read
//! them, and they hold only what it may see.

use super::{Db, KIND};
use crate::{DbError, Result};
use dbm_core::Value;
use dbm_core::ddl;
use dbm_core::schema::{
    Check, ColumnInfo, ForeignKey, Identity, IndexInfo, Kept, ObjectInfo, ObjectKind, TableInfo, TriggerInfo,
    full_name, split_name,
};
use dbm_core::sql::token::{Token, TokenKind, tokenize};
use dbm_core::value::Affinity;
use std::fmt::Write;

fn s(v: &Value) -> String {
    v.to_text().into_owned()
}

fn opt(v: &Value) -> Option<String> {
    (!v.is_null()).then(|| s(v))
}

fn yes(v: &Value) -> bool {
    matches!(v.to_text().as_ref(), "Y" | "YES")
}

/// Schemas of people, not of Oracle itself; and always the own one.
const OWNERS: &str = "(SELECT username FROM all_users WHERE oracle_maintained = 'N' \
                      UNION ALL SELECT SYS_CONTEXT('USERENV', 'CURRENT_SCHEMA') FROM dual)";

/// Reads the ALL_ views. Oracle joins dozens of tables behind them, and would
/// spend seconds on planning the first query of each kind after its start;
/// without this one step it takes milliseconds, with the same result.
fn ask(db: &mut Db, sql: &str, params: &[Value]) -> Result<Vec<Vec<Value>>> {
    let hint = "SELECT /*+ OPT_PARAM('_optimizer_cost_based_transformation' 'off') */";
    db.read(&sql.replacen("SELECT", hint, 1), params, true)
}

pub fn objects(db: &mut Db) -> Result<Vec<ObjectInfo>> {
    let mut out = Vec::new();
    let rows = ask(
        db,
        &format!(
            "SELECT o.object_type, o.owner, o.object_name FROM all_objects o
             WHERE o.object_type IN ('TABLE', 'VIEW', 'MATERIALIZED VIEW', 'PROCEDURE', 'FUNCTION', 'PACKAGE')
             AND o.owner IN {OWNERS} AND o.secondary = 'N' AND o.object_name NOT LIKE 'BIN$%'
             ORDER BY o.owner, o.object_name, o.object_type"
        ),
        &[],
    )?;
    for r in &rows {
        let kind = match r[0].to_text().as_ref() {
            "TABLE" => ObjectKind::Table,
            "PROCEDURE" => ObjectKind::Procedure,
            "FUNCTION" => ObjectKind::Function,
            "PACKAGE" => ObjectKind::Package,
            _ => ObjectKind::View,
        };
        let materialized = s(&r[0]).starts_with("MAT");
        let detail = if materialized { "materialized" } else { "" }.to_string();
        out.push(ObjectInfo { kind, schema: opt(&r[1]), name: s(&r[2]), detail, ..Default::default() });
    }
    // A materialized view keeps its rows in a table of the same name.
    let kept: std::collections::HashSet<String> =
        out.iter().filter(|o| !o.detail.is_empty()).map(ObjectInfo::full_name).collect();
    out.retain(|o| o.kind != ObjectKind::Table || !kept.contains(&o.full_name()));

    let keys: std::collections::HashMap<[String; 3], bool> = ask(
        db,
        &format!(
            "SELECT owner, table_name, index_name, constraint_type FROM all_constraints
             WHERE owner IN {OWNERS} AND constraint_type IN ('P', 'U') AND index_name IS NOT NULL
             ORDER BY constraint_type DESC"
        ),
        &[],
    )?
    .iter()
    .map(|r| ([s(&r[0]), s(&r[1]), s(&r[2])], s(&r[3]) == "P"))
    .collect();
    let rows = ask(
        db,
        &format!(
            "SELECT i.owner, i.index_name, i.table_owner, i.table_name, i.uniqueness, i.index_type
             FROM all_indexes i WHERE i.table_owner IN {OWNERS} AND i.index_type <> 'LOB'
             AND i.table_name NOT LIKE 'BIN$%' ORDER BY i.index_name"
        ),
        &[],
    )?;
    out.extend(rows.iter().map(|r| {
        let key = keys.get(&[s(&r[2]), s(&r[3]), s(&r[1])]);
        let mut detail = Vec::new();
        if key == Some(&true) {
            detail.push("primary key");
        } else if s(&r[4]) == "UNIQUE" {
            detail.push("unique");
        }
        let kind = s(&r[5]);
        for (name, shown) in [("BITMAP", "bitmap"), ("FUNCTION", "with expressions"), ("DOMAIN", "domain")] {
            if kind.contains(name) {
                detail.push(shown);
            }
        }
        ObjectInfo {
            kind: ObjectKind::Index,
            schema: opt(&r[0]),
            name: s(&r[1]),
            parent: full_name(opt(&r[2]).as_deref(), &s(&r[3])),
            automatic: key.is_some(),
            detail: detail.join(", "),
        }
    }));

    let rows = ask(
        db,
        &format!(
            "SELECT owner, trigger_name, table_owner, table_name, status FROM all_triggers
             WHERE table_owner IN {OWNERS} AND TRIM(base_object_type) IN ('TABLE', 'VIEW')
             AND table_name NOT LIKE 'BIN$%' ORDER BY trigger_name"
        ),
        &[],
    )?;
    out.extend(rows.iter().map(|r| ObjectInfo {
        kind: ObjectKind::Trigger,
        schema: opt(&r[0]),
        name: s(&r[1]),
        parent: full_name(opt(&r[2]).as_deref(), &s(&r[3])),
        automatic: false,
        detail: if s(&r[4]) == "DISABLED" { "disabled" } else { "" }.into(),
    }));
    Ok(out)
}

/// Owner and name; without an owner the login's schema is meant.
fn owned(db: &mut Db, full: &str) -> Result<[Value; 2]> {
    let (owner, name) = split_name(full);
    let owner = match owner {
        Some(o) => Value::Text(o),
        None => ask(db, "SELECT SYS_CONTEXT('USERENV', 'CURRENT_SCHEMA') FROM dual", &[])?
            .pop()
            .and_then(|mut r| r.pop())
            .unwrap_or(Value::Null),
    };
    Ok([owner, Value::Text(name)])
}

pub fn referenced_by(db: &mut Db, table: &str) -> Result<Vec<String>> {
    let name = owned(db, table)?;
    let rows = ask(
        db,
        "SELECT DISTINCT f.owner, f.table_name FROM all_constraints k
         JOIN all_constraints f ON f.r_owner = k.owner AND f.r_constraint_name = k.constraint_name
         WHERE k.owner = :1 AND k.table_name = :2 AND k.constraint_type IN ('P', 'U') AND f.constraint_type = 'R'
         AND NOT (f.owner = k.owner AND f.table_name = k.table_name) ORDER BY 1, 2",
        &name,
    )?;
    Ok(rows.iter().map(|r| full_name(opt(&r[0]).as_deref(), &s(&r[1]))).collect())
}

/// The text of a procedure or trigger, with CREATE before it.
fn source(db: &mut Db, name: &[Value; 2], kind: &str) -> Result<String> {
    let rows = ask(
        db,
        "SELECT text FROM all_source WHERE owner = :1 AND name = :2 AND type = :3 ORDER BY line",
        &[name[0].clone(), name[1].clone(), Value::text(kind)],
    )?;
    let text: String = rows.iter().map(|r| s(&r[0])).collect();
    let text = text.trim_matches('\0').trim_end();
    if text.is_empty() {
        return Ok(String::new());
    }
    Ok(format!("CREATE OR REPLACE {}", with_owner(text, &s(&name[0]))))
}

/// `TRIGGER t …` as `TRIGGER "S".t …`: run by another login, it would else
/// make a new one there.
fn with_owner(text: &str, owner: &str) -> String {
    let code: Vec<Token> = tokenize(text, KIND).into_iter().filter(Token::is_code).collect();
    let word = |i: usize, w: &str| {
        code.get(i).is_some_and(|t| t.kind == TokenKind::Word && t.text(text).eq_ignore_ascii_case(w))
    };
    let mut i = 1;
    while word(i - 1, "EDITIONABLE") || word(i - 1, "NONEDITIONABLE") || word(i, "BODY") {
        i += 1;
    }
    match code.get(i) {
        Some(t) if code.get(i + 1).is_none_or(|t| t.kind != TokenKind::Dot) => {
            // Oracle keeps spaces in place of the CREATE that was there.
            let head = &text[..t.start];
            let words = head.split_whitespace().collect::<Vec<_>>().join(" ") + " ";
            let head = if head.contains(['\n', '/', '-']) { head } else { &words };
            format!("{head}{}.{}", KIND.quote(owner), &text[t.start..])
        }
        _ => text.to_string(),
    }
}

/// The same for the table of a trigger.
fn on_table(sql: &str, owner: &str) -> String {
    let code: Vec<Token> = tokenize(sql, KIND).into_iter().filter(Token::is_code).collect();
    let on = code.iter().position(|t| t.kind == TokenKind::Word && t.text(sql).eq_ignore_ascii_case("ON"));
    match on.and_then(|i| Some((code.get(i + 1)?, code.get(i + 2)?))) {
        Some((t, next)) if next.kind != TokenKind::Dot && matches!(t.kind, TokenKind::Word | TokenKind::Quoted) => {
            format!("{}{}.{}", &sql[..t.start], KIND.quote(owner), &sql[t.start..])
        }
        _ => sql.to_string(),
    }
}

pub fn definition(db: &mut Db, name: &str) -> Result<String> {
    let owned = owned(db, name)?;
    let mut parts = Vec::new();
    for kind in ["PROCEDURE", "FUNCTION", "PACKAGE", "PACKAGE BODY"] {
        let text = source(db, &owned, kind)?;
        if !text.is_empty() {
            parts.push(text);
        }
    }
    match parts.len() {
        0 => Err(DbError::new(format!("The text of {name} cannot be read: the login may not see it."))),
        1 => Ok(parts.remove(0)),
        _ => Ok(parts.join("\n/\n\n") + "\n/\n"),
    }
}

/// `VARCHAR2(50 CHAR)`, `NUMBER(10,2)`, `"MDSYS"."SDO_GEOMETRY"`
fn type_text(r: &[Value]) -> String {
    let [name, owner, length, chars, used, precision, scale] = &r[1..8] else { return String::new() };
    let base = s(name);
    match base.as_str() {
        "VARCHAR2" | "CHAR" => match s(used).as_str() {
            "C" => format!("{base}({} CHAR)", s(chars)),
            _ => format!("{base}({})", s(length)),
        },
        "NVARCHAR2" | "NCHAR" => format!("{base}({})", s(chars)),
        "RAW" | "UROWID" => format!("{base}({})", s(length)),
        "NUMBER" => match (opt(precision), opt(scale).filter(|s| s != "0")) {
            (None, None) if scale.is_null() => base,
            (None, scale) => format!("NUMBER(*,{})", scale.unwrap_or("0".into())),
            (Some(p), None) => format!("NUMBER({p})"),
            (Some(p), Some(s)) => format!("NUMBER({p},{s})"),
        },
        "FLOAT" if s(precision) != "126" => format!("FLOAT({})", s(precision)),
        "XMLTYPE" => base,
        _ if !owner.is_null() => format!("{}.{}", KIND.quote(&s(owner)), KIND.quote(&base)),
        _ => base,
    }
}

pub fn table(db: &mut Db, name: &str) -> Result<TableInfo> {
    let owned = owned(db, name)?;
    let kinds = ask(
        db,
        "SELECT object_type FROM all_objects WHERE owner = :1 AND object_name = :2
         AND object_type IN ('TABLE', 'VIEW', 'MATERIALIZED VIEW') ORDER BY object_type",
        &owned,
    )?;
    let Some(kind) = kinds.first().map(|r| s(&r[0])) else {
        return Err(DbError::new(format!("There is no table or view named {name} any more.")));
    };
    let mut t = TableInfo {
        kind: if kind == "TABLE" { ObjectKind::Table } else { ObjectKind::View },
        schema: opt(&owned[0]),
        name: s(&owned[1]),
        columns: Vec::new(),
        identity: Identity::None(String::new()),
        indexes: Vec::new(),
        foreign_keys: Vec::new(),
        checks: Vec::new(),
        triggers: Vec::new(),
        sql: String::new(),
    };
    let columns = ask(
        db,
        "SELECT c.column_name, c.data_type, c.data_type_owner, c.data_length, c.char_length, c.char_used,
         c.data_precision, c.data_scale, c.nullable, c.virtual_column, c.identity_column, i.generation_type,
         c.data_default, c.default_on_null FROM all_tab_cols c
         LEFT JOIN all_tab_identity_cols i ON i.owner = c.owner AND i.table_name = c.table_name
         AND i.column_name = c.column_name
         WHERE c.owner = :1 AND c.table_name = :2 AND c.hidden_column = 'NO' ORDER BY c.column_id",
        &owned,
    )?;
    // The lines of the CREATE TABLE.
    let mut lines = Vec::new();
    for r in &columns {
        // XMLTYPE counts as virtual too, but it has nothing it is computed from.
        let (is_virtual, auto) = (yes(&r[9]) && opt(&r[12]).is_some(), yes(&r[10]));
        let default = opt(&r[12]).map(|d| d.trim().to_string()).filter(|d| !auto && !d.is_empty());
        // So it is after a default was taken away.
        let default = default.filter(|d| is_virtual || !d.eq_ignore_ascii_case("NULL"));
        let on_null = default.is_some() && yes(&r[13]);
        let mut c = ColumnInfo {
            name: s(&r[0]),
            type_name: type_text(r),
            not_null: !yes(&r[8]),
            default,
            auto,
            generated: is_virtual || (auto && s(&r[11]) == "ALWAYS"),
            kept: Kept { on_null, ..Default::default() },
            ..Default::default()
        };
        c.affinity = Affinity::of_oracle_type(&c.base_type());
        c.generated |= dbm_core::query::is_opaque(&c);
        let mut line = format!("{} {}", KIND.quote(&c.name), c.type_name);
        match &c.default {
            _ if auto => {
                let _ = write!(line, " GENERATED {} AS IDENTITY", s(&r[11]));
            }
            Some(d) if is_virtual => {
                let _ = write!(line, " AS ({d})");
            }
            Some(d) => {
                let _ = write!(line, " DEFAULT {}{d}", if on_null { "ON NULL " } else { "" });
            }
            None => {}
        }
        if c.not_null && !auto {
            line.push_str(" NOT NULL");
        }
        lines.push(line);
        t.columns.push(c);
    }
    if t.kind == ObjectKind::Table {
        let keys = constraints(db, &owned, &mut t, &mut lines)?;
        indexes(db, &owned, &mut t, &keys)?;
    }
    triggers(db, &owned, &mut t)?;
    t.identity = identity(db, &owned, &t)?;
    let full = KIND.quote_table(&t.full_name());
    t.sql = match kind.as_str() {
        "TABLE" => create_table(db, &owned, &full, &lines)?,
        "VIEW" => create_view(db, &owned, &full, &t)?,
        _ => {
            let rows = ask(db, "SELECT query FROM all_mviews WHERE owner = :1 AND mview_name = :2", &owned)?;
            let text = rows.first().and_then(|r| opt(&r[0])).unwrap_or_default();
            format!("CREATE MATERIALIZED VIEW {full} AS\n{}", text.trim())
        }
    };
    Ok(t)
}

/// The primary key where its values can be compared as they are shown, or
/// else the row's address.
fn identity(db: &mut Db, owned: &[Value; 2], t: &TableInfo) -> Result<Identity> {
    if t.kind == ObjectKind::View {
        return Ok(Identity::None("Views cannot be edited here.".into()));
    }
    let mut key: Vec<usize> = (0..t.columns.len()).filter(|&i| t.columns[i].key > 0).collect();
    key.sort_by_key(|&i| t.columns[i].key);
    let simple = |c: &ColumnInfo| {
        let base = c.base_type();
        matches!(base.as_str(), "number" | "float" | "varchar2" | "nvarchar2" | "char" | "nchar" | "date" | "raw")
            || (base == "timestamp" && !c.type_name.contains("ZONE"))
    };
    if !key.is_empty() && key.iter().all(|&i| simple(&t.columns[i])) {
        return Ok(Identity::Key(key));
    }
    let external = ask(db, "SELECT 1 FROM all_external_tables WHERE owner = :1 AND table_name = :2", owned)?;
    Ok(match external.is_empty() {
        true => Identity::RowId("ROWID".into()),
        false => Identity::None("This table reads a file, so its rows cannot be edited.".into()),
    })
}

fn quoted<'a>(names: impl Iterator<Item = &'a String>) -> String {
    names.map(|n| KIND.quote(n)).collect::<Vec<_>>().join(", ")
}

/// Keys and checks. Returns the indexes that belong to keys, and the SQL
/// that adds each key.
fn constraints(
    db: &mut Db,
    owned: &[Value; 2],
    t: &mut TableInfo,
    lines: &mut Vec<String>,
) -> Result<Vec<(String, String)>> {
    let rows = ask(
        db,
        "SELECT constraint_name, constraint_type, status, delete_rule, index_name, r_owner, r_constraint_name,
         search_condition FROM all_constraints
         WHERE owner = :1 AND table_name = :2 AND constraint_type IN ('P', 'U', 'R', 'C')
         ORDER BY DECODE(constraint_type, 'P', 1, 'U', 2, 'R', 3, 4), constraint_name",
        owned,
    )?;
    let all_columns = ask(
        db,
        "SELECT constraint_name, column_name FROM all_cons_columns WHERE owner = :1 AND table_name = :2
         ORDER BY constraint_name, position",
        owned,
    )?;
    let table = KIND.quote_table(&t.full_name());
    let mut keys = Vec::new();
    for first in &rows {
        let name = KIND.quote(&s(&first[0]));
        let columns: Vec<String> = all_columns.iter().filter(|r| r[0] == first[0]).map(|r| s(&r[1])).collect();
        let off = if s(&first[2]) == "DISABLED" { " DISABLE" } else { "" };
        let kind = s(&first[1]);
        let line = match kind.as_str() {
            "P" | "U" => {
                let what = if kind == "P" { "PRIMARY KEY" } else { "UNIQUE" };
                if kind == "P" {
                    for (n, c) in columns.iter().enumerate() {
                        if let Some(c) = t.columns.iter_mut().find(|x| x.name == *c) {
                            // A key that is switched off tells no rows apart.
                            c.key = if off.is_empty() { n as u32 + 1 } else { 0 };
                        }
                    }
                }
                let line = format!("CONSTRAINT {name} {what} ({}){off}", quoted(columns.iter()));
                if let Some(index) = opt(&first[4]) {
                    keys.push((index, format!("ALTER TABLE {table} ADD {line}")));
                }
                line
            }
            "R" => {
                let rule = s(&first[3]);
                let to = ask(
                    db,
                    "SELECT table_name, column_name FROM all_cons_columns WHERE owner = :1 AND constraint_name = :2
                     ORDER BY position",
                    &first[5..7],
                )?;
                let k = ForeignKey {
                    name: s(&first[0]),
                    columns,
                    // Hidden from logins without rights on it.
                    table: to.first().map_or_else(|| "?".into(), |r| full_name(opt(&first[5]).as_deref(), &s(&r[0]))),
                    to_columns: to.iter().map(|r| s(&r[1])).collect(),
                    on_update: "NO ACTION".into(),
                    on_delete: rule.clone(),
                };
                let rule = if rule == "NO ACTION" { String::new() } else { format!(" ON DELETE {rule}") };
                let line = format!(
                    "CONSTRAINT {name} FOREIGN KEY ({}) REFERENCES {} ({}){rule}{off}",
                    quoted(k.columns.iter()),
                    KIND.quote_table(&k.table),
                    quoted(k.to_columns.iter())
                );
                t.foreign_keys.push(k);
                line
            }
            _ => {
                let condition = s(&first[7]);
                // NOT NULL is a check too; the column says it already.
                let null = columns.first().map(|c| format!("{} IS NOT NULL", KIND.quote(c)));
                if null.is_some_and(|n| n == condition.trim()) {
                    continue;
                }
                t.checks.push(Check { name: s(&first[0]), condition: ddl::bare(&condition, KIND), column: None });
                format!("CONSTRAINT {name} CHECK ({}){off}", condition.trim())
            }
        };
        lines.push(line);
    }
    Ok(keys)
}

fn indexes(db: &mut Db, owned: &[Value; 2], t: &mut TableInfo, keys: &[(String, String)]) -> Result<()> {
    let rows = ask(
        db,
        "SELECT i.owner, i.index_name, i.uniqueness, i.index_type, i.partitioned, i.compression, i.prefix_length,
         i.visibility, i.status, c.column_name, c.descend, e.column_expression
         FROM all_indexes i
         JOIN all_ind_columns c ON c.index_owner = i.owner AND c.index_name = i.index_name
         LEFT JOIN all_ind_expressions e ON e.index_owner = i.owner AND e.index_name = i.index_name
         AND e.column_position = c.column_position
         WHERE i.table_owner = :1 AND i.table_name = :2 AND i.index_type <> 'LOB'
         ORDER BY i.index_name, c.column_position",
        owned,
    )?;
    let table = KIND.quote_table(&t.full_name());
    for part in rows.chunk_by(|a, b| a[0] == b[0] && a[1] == b[1]) {
        let first = &part[0];
        let name = s(&first[1]);
        let unique = s(&first[2]) == "UNIQUE";
        let kind = s(&first[3]);
        let key = keys.iter().find(|k| k.0 == name);
        let mut columns = Vec::new();
        let mut list = Vec::new();
        for r in part {
            let down = if s(&r[10]) == "DESC" { " DESC" } else { "" };
            // A column sorted downwards counts as an expression.
            let what = opt(&r[11]).map(|e| e.trim().to_string());
            let plain =
                what.as_deref().and_then(|e| e.strip_prefix('"')?.strip_suffix('"')).filter(|n| !n.contains('"'));
            match (&what, plain) {
                (_, Some(n)) => {
                    columns.push(n.to_string());
                    list.push(KIND.quote(n) + down);
                }
                (Some(e), None) => {
                    columns.push(e.clone());
                    list.push(format!("{e}{down}"));
                }
                (None, _) => {
                    columns.push(s(&r[9]));
                    list.push(KIND.quote(&s(&r[9])) + down);
                }
            }
        }
        let bitmap = kind.contains("BITMAP");
        let what = if bitmap {
            "BITMAP "
        } else if unique {
            "UNIQUE "
        } else {
            ""
        };
        let owner = opt(&first[0]);
        let mut sql = format!(
            "CREATE {what}INDEX {} ON {table} ({})",
            KIND.quote_table(&full_name(owner.as_deref(), &name)),
            list.join(", ")
        );
        if s(&first[5]) == "ENABLED" && !first[6].is_null() {
            let _ = write!(sql, " COMPRESS {}", s(&first[6]));
        }
        if kind.ends_with("/REV") {
            sql.push_str(" REVERSE");
        }
        if s(&first[7]) == "INVISIBLE" {
            sql.push_str(" INVISIBLE");
        }
        let usual = matches!(
            kind.as_str(),
            "NORMAL" | "NORMAL/REV" | "BITMAP" | "FUNCTION-BASED NORMAL" | "FUNCTION-BASED BITMAP"
        );
        t.indexes.push(IndexInfo {
            unique,
            automatic: key.is_some(),
            exact: key.is_none()
                && usual
                && !yes(&first[4])
                && matches!(s(&first[5]).as_str(), "DISABLED" | "ENABLED")
                && s(&first[8]) == "VALID"
                && owner == t.schema,
            descending: part.iter().map(|r| s(&r[10]) == "DESC").collect(),
            included: Vec::new(),
            kind: if kind == "NORMAL" { String::new() } else { kind.to_lowercase() },
            filter: None,
            columns,
            sql: key.map_or(sql, |k| k.1.clone()),
            name,
        });
    }
    // The key first.
    t.indexes.sort_by_key(|i| !(i.automatic && i.sql.contains(" PRIMARY KEY ")));
    Ok(())
}

fn triggers(db: &mut Db, owned: &[Value; 2], t: &mut TableInfo) -> Result<()> {
    let rows = ask(
        db,
        "SELECT owner, trigger_name, status FROM all_triggers WHERE table_owner = :1 AND table_name = :2
         ORDER BY trigger_name",
        owned,
    )?;
    for r in &rows {
        t.triggers.push(TriggerInfo {
            name: s(&r[1]),
            sql: on_table(&source(db, &[r[0].clone(), r[1].clone()], "TRIGGER")?, &s(&owned[0])),
            disabled: s(&r[2]) == "DISABLED",
        });
    }
    Ok(())
}

fn create_table(db: &mut Db, owned: &[Value; 2], full: &str, lines: &[String]) -> Result<String> {
    let rows = ask(
        db,
        "SELECT temporary, duration, iot_type, partitioned FROM all_tables WHERE owner = :1 AND table_name = :2",
        owned,
    )?;
    let empty = vec![Value::Null; 4];
    let r = rows.first().unwrap_or(&empty);
    let temporary = yes(&r[0]);
    let mut sql = format!(
        "CREATE {}TABLE {full} (\n\t{}\n)",
        if temporary { "GLOBAL TEMPORARY " } else { "" },
        lines.join(",\n\t")
    );
    if temporary {
        let rows = if s(&r[1]).contains("SESSION") { "PRESERVE" } else { "DELETE" };
        let _ = write!(sql, " ON COMMIT {rows} ROWS");
    }
    if s(&r[2]) == "IOT" {
        sql.push_str(" ORGANIZATION INDEX");
    }
    if yes(&r[3]) {
        sql.push_str(" -- it has partitions, which are not shown here");
    }
    Ok(sql)
}

fn create_view(db: &mut Db, owned: &[Value; 2], full: &str, t: &TableInfo) -> Result<String> {
    let rows = ask(
        db,
        "SELECT v.read_only, (SELECT MIN(c.constraint_name) FROM all_constraints c WHERE c.owner = v.owner
         AND c.table_name = v.view_name AND c.constraint_type = 'V'), v.text
         FROM all_views v WHERE v.owner = :1 AND v.view_name = :2",
        owned,
    )?;
    let Some((r, text)) = rows.first().and_then(|r| Some((r, opt(&r[2])?))) else {
        return Ok("-- The text of this view cannot be read.".into());
    };
    let text = text.trim().trim_end_matches(';');
    // Its own names for the columns, when the query has others.
    let names = db.names(text);
    let same = names.is_some_and(|n| n.iter().eq(t.columns.iter().map(|c| &c.name)));
    let list = if same { String::new() } else { format!(" ({})", quoted(t.columns.iter().map(|c| &c.name))) };
    let end = match () {
        () if yes(&r[0]) => "\nWITH READ ONLY",
        () if !r[1].is_null() => "\nWITH CHECK OPTION",
        () => "",
    };
    Ok(format!("CREATE OR REPLACE VIEW {full}{list} AS\n{text}{end}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owners() {
        assert_eq!(with_owner("TRIGGER    t BEFORE", "S"), "TRIGGER \"S\".t BEFORE");
        assert_eq!(with_owner("package body k is", "S"), "package body \"S\".k is");
        assert_eq!(
            on_table("TRIGGER a.t AFTER UPDATE OF x ON b FOR", "S"),
            "TRIGGER a.t AFTER UPDATE OF x ON \"S\".b FOR"
        );
        assert_eq!(on_table("TRIGGER a.t AFTER INSERT ON s.b", "S"), "TRIGGER a.t AFTER INSERT ON s.b");
        assert_eq!(with_owner("FUNCTION a.b RETURN", "S"), "FUNCTION a.b RETURN");
        assert_eq!(with_owner("TRIGGER \"T\"\nAFTER", "S"), "TRIGGER \"S\".\"T\"\nAFTER");
    }
}
