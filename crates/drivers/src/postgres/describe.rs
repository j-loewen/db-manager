//! What is in a PostgreSQL database, from its catalog. Most of the SQL comes
//! from the server itself.

use super::KIND;
use super::wire::{Client, text};
use crate::{DbError, Result};
use dbm_core::Value;
use dbm_core::ddl;
use dbm_core::schema::{
    Check, ColumnInfo, ForeignKey, Identity, IndexInfo, Kept, ObjectInfo, ObjectKind, TableInfo, TriggerInfo,
    full_name, split_name,
};
use dbm_core::sql::token::{TokenKind, tokenize};
use dbm_core::value::Affinity;
use std::fmt::Write;

pub fn s(v: &Value) -> String {
    v.to_text().into_owned()
}

fn opt(v: &Value) -> Option<String> {
    (!v.is_null()).then(|| s(v))
}

pub fn yes(v: &Value) -> bool {
    v.to_text() == "true"
}

/// A list the server wrote as JSON, which has clear rules for quotes.
fn list(v: &Value) -> Vec<String> {
    serde_json::from_str(&v.to_text()).unwrap_or_default()
}

/// Schemas of people, not of PostgreSQL itself.
const SCHEMAS: &str = "n.nspname NOT IN ('pg_catalog', 'information_schema') AND n.nspname !~ '^pg_(toast|temp_)' \
                       AND has_schema_privilege(n.oid, 'USAGE')";
/// Several functions can have one name; the types of the arguments tell them
/// apart.
const ROUTINE: &str = "p.proname || '(' || oidvectortypes(p.proargtypes) || ')'";

pub async fn objects(c: &mut Client) -> Result<Vec<ObjectInfo>> {
    let sql = format!(
        "SELECT c.relkind::text, n.nspname::text, c.relname::text, NULL, false,
         CASE WHEN c.relkind = 'm' THEN 'materialized' WHEN c.relkind = 'f' THEN 'foreign'
         WHEN c.relispartition THEN 'partition' ELSE '' END
         FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
         WHERE c.relkind IN ('r', 'p', 'f', 'v', 'm') AND {SCHEMAS}
         UNION ALL
         SELECT 'i', n.nspname, x.relname, t.relname,
         EXISTS (SELECT 1 FROM pg_catalog.pg_constraint k WHERE k.conindid = x.oid AND k.contype IN ('p', 'u', 'x')),
         concat_ws(', ', CASE WHEN i.indisprimary THEN 'primary key' WHEN i.indisunique THEN 'unique' END,
         CASE WHEN a.amname <> 'btree' THEN a.amname END, CASE WHEN i.indpred IS NOT NULL THEN 'filtered' END,
         CASE WHEN NOT i.indisvalid THEN 'invalid' END)
         FROM pg_catalog.pg_index i JOIN pg_catalog.pg_class x ON x.oid = i.indexrelid
         JOIN pg_catalog.pg_class t ON t.oid = i.indrelid JOIN pg_catalog.pg_am a ON a.oid = x.relam
         JOIN pg_catalog.pg_namespace n ON n.oid = t.relnamespace WHERE t.relkind IN ('r', 'p', 'm') AND {SCHEMAS}
         UNION ALL
         SELECT 't', n.nspname, g.tgname, t.relname, false, CASE WHEN g.tgenabled = 'D' THEN 'disabled' ELSE '' END
         FROM pg_catalog.pg_trigger g JOIN pg_catalog.pg_class t ON t.oid = g.tgrelid
         JOIN pg_catalog.pg_namespace n ON n.oid = t.relnamespace WHERE NOT g.tgisinternal AND {SCHEMAS}
         UNION ALL
         SELECT CASE WHEN p.prokind = 'p' THEN 'proc' ELSE 'func' END, n.nspname, {ROUTINE}, NULL, false, ''
         FROM pg_catalog.pg_proc p JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace
         WHERE p.prokind IN ('p', 'f', 'w') AND {SCHEMAS} AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_depend d
         WHERE d.classid = 'pg_catalog.pg_proc'::regclass AND d.objid = p.oid AND d.deptype = 'e')
         ORDER BY 2, 3"
    );
    let rows = c.read(&sql, &[], true).await?;
    let object = |r: &Vec<Value>| {
        let schema = opt(&r[1]);
        ObjectInfo {
            kind: match s(&r[0]).as_str() {
                "v" | "m" => ObjectKind::View,
                "i" => ObjectKind::Index,
                "t" => ObjectKind::Trigger,
                "proc" => ObjectKind::Procedure,
                "func" => ObjectKind::Function,
                _ => ObjectKind::Table,
            },
            name: s(&r[2]),
            // Both are always in the schema of their table.
            parent: opt(&r[3]).map(|p| full_name(schema.as_deref(), &p)).unwrap_or_default(),
            automatic: yes(&r[4]),
            detail: s(&r[5]),
            schema,
        }
    };
    Ok(rows.iter().map(object).collect())
}

/// Finds a table by its name; without a schema the search path decides.
fn named(alias: &str, name: &str) -> String {
    match split_name(name) {
        (Some(schema), name) => format!("n.nspname = {} AND {alias}.relname = {}", text(&schema), text(&name)),
        (None, name) => format!("{alias}.relname = {} AND pg_table_is_visible({alias}.oid)", text(&name)),
    }
}

pub async fn referenced_by(c: &mut Client, table: &str) -> Result<Vec<String>> {
    let sql = format!(
        "SELECT DISTINCT fn.nspname::text, f.relname::text FROM pg_catalog.pg_constraint k
         JOIN pg_catalog.pg_class t ON t.oid = k.confrelid JOIN pg_catalog.pg_namespace n ON n.oid = t.relnamespace
         JOIN pg_catalog.pg_class f ON f.oid = k.conrelid JOIN pg_catalog.pg_namespace fn ON fn.oid = f.relnamespace
         WHERE k.contype = 'f' AND k.conrelid <> k.confrelid AND NOT f.relispartition AND {} ORDER BY 1, 2",
        named("t", table)
    );
    let rows = c.read(&sql, &[], true).await?;
    Ok(rows.iter().map(|r| full_name(opt(&r[0]).as_deref(), &s(&r[1]))).collect())
}

pub async fn definition(c: &mut Client, name: &str) -> Result<String> {
    let (schema, routine) = split_name(name);
    let place = match schema {
        Some(schema) => format!("n.nspname = {}", text(&schema)),
        None => "pg_function_is_visible(p.oid)".into(),
    };
    let sql = format!(
        "SELECT pg_get_functiondef(p.oid) FROM pg_catalog.pg_proc p
         JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace
         WHERE p.prokind IN ('p', 'f', 'w') AND {place} AND {ROUTINE} = {}",
        text(&routine)
    );
    let rows = c.read(&sql, &[], true).await?;
    let found = rows.first().and_then(|r| opt(&r[0]));
    found.map(|t| t.trim_end().to_string()).ok_or_else(|| DbError::new(format!("There is no {name} any more.")))
}

/// `varchar(50)` for "character varying(50)": what people write.
fn short_type(t: &str) -> String {
    let (base, array) = match t.find("[]") {
        Some(at) => t.split_at(at),
        None => (t, ""),
    };
    let zone = |base: &str, name: &str| {
        let rest = base.strip_prefix(name)?;
        let (length, rest) = match rest.strip_prefix('(').and_then(|r| r.split_once(')')) {
            Some((n, rest)) => (format!("({n})"), rest),
            None => (String::new(), rest),
        };
        match rest {
            " without time zone" => Some(format!("{name}{length}")),
            " with time zone" => Some(format!("{name}tz{length}")),
            _ => None,
        }
    };
    let short = if let Some(rest) = base.strip_prefix("character varying") {
        format!("varchar{rest}")
    } else if let Some(rest) = base.strip_prefix("bit varying") {
        format!("varbit{rest}")
    } else if let Some(rest) = base.strip_prefix("character(") {
        format!("char({rest}")
    } else {
        zone(base, "timestamp").or_else(|| zone(base, "time")).unwrap_or_else(|| base.to_string())
    };
    short + array
}

pub async fn table(c: &mut Client, name: &str) -> Result<TableInfo> {
    let sql = format!(
        "SELECT c.oid, c.relkind::text, n.nspname::text, c.relname::text, c.relpersistence::text,
         pg_get_partkeydef(c.oid), array_to_string(c.reloptions, ', '), pg_get_viewdef(c.oid, true), c.relhassubclass,
         (SELECT json_agg(quote_ident(pn.nspname) || '.' || quote_ident(p.relname) ORDER BY i.inhseqno)
         FROM pg_catalog.pg_inherits i JOIN pg_catalog.pg_class p ON p.oid = i.inhparent
         JOIN pg_catalog.pg_namespace pn ON pn.oid = p.relnamespace WHERE i.inhrelid = c.oid)::text,
         pg_get_expr(c.relpartbound, c.oid),
         (SELECT quote_ident(srvname) FROM pg_catalog.pg_foreign_table f
         JOIN pg_catalog.pg_foreign_server v ON v.oid = f.ftserver WHERE f.ftrelid = c.oid)
         FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
         WHERE c.relkind IN ('r', 'p', 'f', 'v', 'm') AND {}",
        named("c", name)
    );
    let rows = c.read(&sql, &[], true).await?;
    let Some(head) = rows.first() else {
        return Err(DbError::new(format!("There is no table or view named {name} any more.")));
    };
    let (oid, kind) = (s(&head[0]), s(&head[1]));
    let is_table = matches!(kind.as_str(), "r" | "p" | "f");
    let mut t = TableInfo {
        kind: if is_table { ObjectKind::Table } else { ObjectKind::View },
        schema: opt(&head[2]),
        name: s(&head[3]),
        columns: Vec::new(),
        identity: Identity::None(String::new()),
        indexes: Vec::new(),
        foreign_keys: Vec::new(),
        checks: Vec::new(),
        triggers: Vec::new(),
        sql: String::new(),
    };
    let mut lines = columns(c, &oid, &mut t).await?;
    if is_table {
        lines.extend(constraints(c, &oid, &mut t).await?);
    }
    let unique = if kind == "v" { None } else { indexes(c, &oid, &mut t).await? };
    let rows = c
        .read(
            &format!(
                "SELECT tgname::text, pg_get_triggerdef(oid), tgenabled = 'D' FROM pg_catalog.pg_trigger
                 WHERE tgrelid = {oid} AND NOT tgisinternal ORDER BY 1"
            ),
            &[],
            true,
        )
        .await?;
    t.triggers.extend(rows.iter().map(|r| TriggerInfo {
        name: s(&r[0]),
        sql: trigger_lines(&s(&r[1])),
        disabled: yes(&r[2]),
    }));
    t.identity = match kind.as_str() {
        "v" | "m" => Identity::None("Views cannot be edited here.".into()),
        "f" => Identity::None("The rows of this table are on another server, so they cannot be edited here.".into()),
        _ => match unique {
            Some(key) => Identity::Key(key),
            // An address counts only within one part of a table.
            None if kind == "p" || yes(&head[8]) => {
                Identity::None("This table has parts and no primary key, so its rows cannot be told apart.".into())
            }
            None => Identity::RowId("ctid".into()),
        },
    };
    let full = KIND.quote_table(&t.full_name());
    let options = opt(&head[6]).map(|o| format!(" WITH ({o})")).unwrap_or_default();
    t.sql = if is_table {
        create_table(&kind, head, &full, &lines) + &options
    } else {
        let query = s(&head[7]);
        let what = if kind == "m" { "CREATE MATERIALIZED VIEW" } else { "CREATE OR REPLACE VIEW" };
        format!("{what} {full}{options} AS\n{}", query.trim().trim_end_matches(';'))
    };
    Ok(t)
}

/// The server writes a trigger on one long line.
fn trigger_lines(sql: &str) -> String {
    let (mut out, mut from, mut depth) = (String::new(), 0, 0);
    for t in tokenize(sql, KIND) {
        match t.kind {
            TokenKind::Open => depth += 1,
            TokenKind::Close => depth -= 1,
            TokenKind::Word if depth == 0 => {
                let before = sql[..t.start].strip_suffix(' ').filter(|b| b.len() >= from);
                let starts = matches!(t.text(sql), "BEFORE" | "AFTER" | "INSTEAD" | "FOR" | "WHEN" | "EXECUTE");
                if let Some(before) = before.filter(|_| starts) {
                    out.push_str(&sql[from..before.len()]);
                    out.push('\n');
                    from = t.start;
                }
            }
            _ => {}
        }
    }
    out + &sql[from..]
}

fn create_table(kind: &str, head: &[Value], full: &str, lines: &[String]) -> String {
    let what = match (kind, s(&head[4]).as_str()) {
        ("f", _) => "FOREIGN TABLE",
        (_, "u") => "UNLOGGED TABLE",
        (_, "t") => "TEMPORARY TABLE",
        _ => "TABLE",
    };
    let mut sql = format!("CREATE {what} {full} (\n\t{}\n)", lines.join(",\n\t"));
    let parents = list(&head[9]).join(", ");
    match opt(&head[10]) {
        Some(bound) => {
            sql = format!("-- A part of {parents}: {bound}\n{sql}");
        }
        None if !parents.is_empty() => {
            let _ = write!(sql, " INHERITS ({parents})");
        }
        None => {}
    }
    if let Some(key) = opt(&head[5]) {
        let _ = write!(sql, " PARTITION BY {key}");
    }
    if let Some(server) = opt(&head[11]) {
        let _ = write!(sql, " SERVER {server}");
    }
    sql
}

/// The columns, and their lines in the CREATE TABLE.
async fn columns(c: &mut Client, oid: &str, t: &mut TableInfo) -> Result<Vec<String>> {
    let sql = format!(
        "SELECT a.attname::text, format_type(a.atttypid, a.atttypmod), a.attnotnull, pg_get_expr(d.adbin, d.adrelid),
         a.attidentity::text, a.attgenerated::text,
         (SELECT quote_ident(cn.nspname) || '.' || quote_ident(l.collname) FROM pg_catalog.pg_collation l
         JOIN pg_catalog.pg_namespace cn ON cn.oid = l.collnamespace
         WHERE l.oid = a.attcollation AND a.attcollation <> y.typcollation),
         CASE WHEN y.typtype = 'd' THEN format_type(y.typbasetype, y.typtypmod) END,
         EXISTS (SELECT 1 FROM pg_catalog.pg_depend p JOIN pg_catalog.pg_class q ON q.oid = p.objid
         WHERE p.classid = 'pg_catalog.pg_class'::regclass AND p.refobjid = a.attrelid AND p.refobjsubid = a.attnum
         AND p.deptype = 'a' AND q.relkind = 'S')
         FROM pg_catalog.pg_attribute a JOIN pg_catalog.pg_type y ON y.oid = a.atttypid
         LEFT JOIN pg_catalog.pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum
         WHERE a.attrelid = {oid} AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum"
    );
    let mut lines = Vec::new();
    for r in &c.read(&sql, &[], true).await? {
        let (identity, computed) = (s(&r[4]), s(&r[5]));
        let mut col = ColumnInfo {
            name: s(&r[0]),
            type_name: short_type(&s(&r[1])),
            not_null: yes(&r[2]),
            default: opt(&r[3]),
            auto: !identity.is_empty(),
            generated: identity == "a" || !computed.is_empty(),
            kept: Kept { collation: opt(&r[6]), ..Default::default() },
            ..Default::default()
        };
        let base = opt(&r[7]).map(|b| ColumnInfo { type_name: short_type(&b), ..Default::default() });
        col.affinity = Affinity::of_postgres_type(&base.as_ref().unwrap_or(&col).base_type());
        let numbered = yes(&r[8]) && col.default.as_deref().is_some_and(|d| d.starts_with("nextval("));
        let serial = match col.type_name.as_str() {
            // One that allows NULL now is no serial any more.
            _ if !col.not_null => "",
            "smallint" => "smallserial",
            "integer" => "serial",
            "bigint" => "bigserial",
            _ => "",
        };
        let mut line = KIND.quote(&col.name);
        if numbered && !serial.is_empty() {
            let _ = write!(line, " {serial}");
        } else {
            let _ = write!(line, " {}", col.type_name);
            if let Some(name) = opt(&r[6]) {
                let _ = write!(line, " COLLATE {name}");
            }
            match (&col.default, computed.as_str(), identity.as_str()) {
                (_, _, "a") => line.push_str(" GENERATED ALWAYS AS IDENTITY"),
                (_, _, "d") => line.push_str(" GENERATED BY DEFAULT AS IDENTITY"),
                (Some(e), "s", _) => {
                    let _ = write!(line, " GENERATED ALWAYS AS ({e}) STORED");
                }
                (Some(e), "v", _) => {
                    let _ = write!(line, " GENERATED ALWAYS AS ({e}) VIRTUAL");
                }
                (Some(e), _, _) => {
                    let _ = write!(line, " DEFAULT {e}");
                }
                _ => {}
            }
        }
        if col.not_null && identity.is_empty() && !(numbered && !serial.is_empty()) {
            line.push_str(" NOT NULL");
        }
        lines.push(line);
        t.columns.push(col);
    }
    Ok(lines)
}

/// Keys and checks as lines of the CREATE TABLE.
async fn constraints(c: &mut Client, oid: &str, t: &mut TableInfo) -> Result<Vec<String>> {
    let names = |table: &str, columns: &str| {
        format!(
            "(SELECT json_agg(a.attname ORDER BY x.n) FROM unnest(k.{columns}) WITH ORDINALITY x (a, n)
             JOIN pg_catalog.pg_attribute a ON a.attrelid = k.{table} AND a.attnum = x.a)::text"
        )
    };
    let sql = format!(
        "SELECT k.contype::text, quote_ident(k.conname), pg_get_constraintdef(k.oid), {}, fn.nspname::text,
         f.relname::text, {}, k.confupdtype::text, k.confdeltype::text,
         k.conname::text FROM pg_catalog.pg_constraint k
         LEFT JOIN pg_catalog.pg_class f ON f.oid = k.confrelid
         LEFT JOIN pg_catalog.pg_namespace fn ON fn.oid = f.relnamespace
         WHERE k.conrelid = {oid} AND k.contype IN ('p', 'u', 'x', 'f', 'c')
         ORDER BY position(k.contype::text IN 'puxfc'), k.conname",
        names("conrelid", "conkey"),
        names("confrelid", "confkey")
    );
    let mut lines = Vec::new();
    for r in &c.read(&sql, &[], true).await? {
        let columns = list(&r[3]);
        let rule = |v: &Value| {
            let rule = match s(v).as_str() {
                "r" => "RESTRICT",
                "c" => "CASCADE",
                "n" => "SET NULL",
                "d" => "SET DEFAULT",
                _ => "NO ACTION",
            };
            rule.to_string()
        };
        match s(&r[0]).as_str() {
            "p" => {
                for (n, name) in columns.iter().enumerate() {
                    if let Some(c) = t.columns.iter_mut().find(|c| c.name == *name) {
                        c.key = n as u32 + 1;
                    }
                }
            }
            "f" => t.foreign_keys.push(ForeignKey {
                name: s(&r[9]),
                columns,
                table: full_name(opt(&r[4]).as_deref(), &s(&r[5])),
                to_columns: list(&r[6]),
                on_update: rule(&r[7]),
                on_delete: rule(&r[8]),
            }),
            "c" => {
                let sql = s(&r[2]);
                let condition = ddl::bare(sql.trim_start_matches("CHECK "), KIND);
                t.checks.push(Check { name: s(&r[9]), condition, column: None });
            }
            _ => {}
        }
        lines.push(format!("CONSTRAINT {} {}", s(&r[1]), s(&r[2])));
    }
    Ok(lines)
}

/// The indexes; returns the columns of the one that tells rows apart best.
async fn indexes(c: &mut Client, oid: &str, t: &mut TableInfo) -> Result<Option<Vec<usize>>> {
    let part = "SELECT json_agg({} ORDER BY g.n) FROM generate_series(1, {}) g (n)
                LEFT JOIN pg_catalog.pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = i.indkey[g.n - 1]
                AND a.attnum > 0";
    let part = |what: &str, to: &str| part.replacen("{}", what, 1).replacen("{}", to, 1);
    let name = "COALESCE(a.attname::text, pg_get_indexdef(i.indexrelid, g.n, true))";
    let sql = format!(
        "SELECT x.relname::text, i.indisunique, i.indisprimary, m.amname::text, pg_get_indexdef(i.indexrelid),
         pg_get_expr(i.indpred, i.indrelid), i.indisvalid AND NOT x.relispartition AND NOT i.indisreplident,
         (SELECT 'ALTER TABLE ' || quote_ident(tn.nspname) || '.' || quote_ident(t.relname) || ' ADD CONSTRAINT '
         || quote_ident(k.conname) || ' ' || pg_get_constraintdef(k.oid) FROM pg_catalog.pg_constraint k
         WHERE k.conindid = i.indexrelid AND k.contype IN ('p', 'u', 'x') LIMIT 1),
         ({})::text, ({})::text, i.indnkeyatts,
         i.indisunique AND i.indisvalid AND i.indimmediate AND i.indpred IS NULL AND i.indexprs IS NULL,
         i.indnatts
         FROM pg_catalog.pg_index i JOIN pg_catalog.pg_class x ON x.oid = i.indexrelid
         JOIN pg_catalog.pg_am m ON m.oid = x.relam JOIN pg_catalog.pg_class t ON t.oid = i.indrelid
         JOIN pg_catalog.pg_namespace tn ON tn.oid = t.relnamespace
         WHERE i.indrelid = {oid} ORDER BY NOT i.indisprimary, x.relname",
        part(name, "i.indnatts"),
        part("(i.indoption[g.n - 1] & 1) = 1", "i.indnkeyatts"),
    );
    let mut best: Option<(bool, Vec<usize>)> = None;
    for r in &c.read(&sql, &[], true).await? {
        let mut columns = list(&r[8]);
        let count = s(&r[10]).parse().unwrap_or(columns.len()).min(columns.len());
        let included = columns.split_off(count);
        let constraint = opt(&r[7]);
        let method = s(&r[3]);
        if yes(&r[11]) {
            let found: Vec<usize> =
                columns.iter().filter_map(|n| t.columns.iter().position(|c| c.name == *n && c.not_null)).collect();
            let primary = yes(&r[2]);
            let better = best.as_ref().is_none_or(|b| !b.0 && found.len() < b.1.len());
            if found.len() == columns.len() && (primary || better) {
                best = Some((primary, found));
            }
        }
        t.indexes.push(IndexInfo {
            name: s(&r[0]),
            unique: yes(&r[1]),
            automatic: constraint.is_some(),
            exact: constraint.is_none() && yes(&r[6]),
            descending: serde_json::from_str(&s(&r[9])).unwrap_or_default(),
            columns,
            included,
            kind: if method == "btree" { String::new() } else { method },
            filter: opt(&r[5]),
            sql: constraint.unwrap_or_else(|| s(&r[4])),
        });
    }
    Ok(best.map(|b| b.1))
}

#[cfg(test)]
mod tests {
    #[test]
    fn triggers() {
        let sql =
            "CREATE TRIGGER t BEFORE UPDATE ON s.o FOR EACH ROW WHEN ((new.a FOR 1)) EXECUTE FUNCTION s.f('x WHEN')";
        let lines = "CREATE TRIGGER t\nBEFORE UPDATE ON s.o\nFOR EACH ROW\nWHEN ((new.a FOR 1))\nEXECUTE FUNCTION s.f('x WHEN')";
        assert_eq!(super::trigger_lines(sql), lines);
    }

    #[test]
    fn types() {
        for (long, short) in [
            ("character varying(50)", "varchar(50)"),
            ("character varying(50)[]", "varchar(50)[]"),
            ("character(5)", "char(5)"),
            ("timestamp without time zone", "timestamp"),
            ("timestamp(3) with time zone", "timestamptz(3)"),
            ("time with time zone[]", "timetz[]"),
            ("double precision", "double precision"),
            ("numeric(10,2)", "numeric(10,2)"),
            ("app.timestamps", "app.timestamps"),
        ] {
            assert_eq!(super::short_type(long), short);
        }
    }
}
