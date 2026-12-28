//! Changing a view, trigger or index by its SQL.

use crate::ddl::drop_object;
use crate::dialect::DbKind;
use crate::schema::{IndexInfo, ObjectInfo, ObjectKind, TableInfo, full_name};
use crate::sql::batch::batches;
use crate::sql::split::{script, statements};
use crate::sql::token::{Token, TokenKind, tokenize, unquote};
use std::ops::Range;

type Name = (Option<String>, String);

/// The beginning of a CREATE statement.
struct Head {
    /// CREATE, CREATE OR ALTER or ALTER.
    verb: Range<usize>,
    what: ObjectKind,
    name: Name,
    /// The table of an index or trigger.
    on: Option<Name>,
    /// Number of the first piece after the name.
    rest: usize,
}

fn is(sql: &str, t: Option<&Token>, word: &str) -> bool {
    t.is_some_and(|t| t.kind == TokenKind::Word && t.text(sql).eq_ignore_ascii_case(word))
}

/// `a.b` from piece `i` on, and where it ends.
fn name(sql: &str, code: &[Token], mut i: usize, db: DbKind) -> Option<(Name, usize)> {
    let part = |i: usize| {
        let text = code.get(i)?.text(sql);
        if text.starts_with(['[', '"', '`', '\'']) {
            return Some(unquote(text));
        }
        (code[i].kind == TokenKind::Word).then(|| match db {
            DbKind::Postgres => text.to_lowercase(),
            _ => text.to_string(),
        })
    };
    let mut parts = vec![part(i)?];
    i += 1;
    while code.get(i).is_some_and(|t| t.text(sql) == ".") {
        parts.push(part(i + 1)?);
        i += 2;
    }
    let last = parts.pop()?;
    Some(((parts.pop(), last), i))
}

fn head(sql: &str, code: &[Token], db: DbKind) -> Option<Head> {
    let first = code.first()?;
    if !is(sql, Some(first), "CREATE") && !is(sql, Some(first), "ALTER") {
        return None;
    }
    let mut i = 1;
    if is(sql, code.get(1), "OR") {
        i = 3;
    }
    let verb = first.start..code.get(i - 1)?.end;
    // UNIQUE, CLUSTERED and the like stand before INDEX.
    let (at, what) = (i..(i + if db == DbKind::MySql { 16 } else { 4 }).min(code.len())).find_map(|n| {
        let kinds = [ObjectKind::View, ObjectKind::Trigger, ObjectKind::Index];
        kinds.into_iter().find(|k| is(sql, code.get(n), k.word())).map(|k| (n, k))
    })?;
    let mut i = at + 1;
    if is(sql, code.get(i), "IF") {
        i += 3;
    }
    let (found, rest) = name(sql, code, i, db)?;
    let on = (what != ObjectKind::View)
        .then(|| (rest..code.len()).find(|&n| is(sql, code.get(n), "ON")))
        .flatten()
        // ON ONLY: without the parts of a table.
        .map(|n| if db == DbKind::Postgres && is(sql, code.get(n + 1), "ONLY") { n + 2 } else { n + 1 })
        .and_then(|n| name(sql, code, n, db))
        .map(|n| n.0);
    Some(Head { verb, what, name: found, on, rest })
}

fn code(sql: &str, db: DbKind) -> Vec<Token> {
    tokenize(sql, db).into_iter().filter(Token::is_code).collect()
}

/// Whether both name the same; without a schema, `dbo` is meant.
fn same(db: DbKind, written: &Name, schema: Option<&str>, name: &str) -> bool {
    let equal = |a: &str, b: &str| match db {
        DbKind::Postgres => a == b,
        _ => a.to_lowercase() == b.to_lowercase(),
    };
    let default = match db {
        DbKind::SqlServer => "dbo",
        // The login's own schema, which is not known here.
        DbKind::Oracle | DbKind::Postgres => "",
        _ => "main",
    };
    equal(&written.1, name) && equal(written.0.as_deref().unwrap_or(default), schema.unwrap_or("main"))
}

/// The right name, but in Oracle it would mean the login's own schema, and in
/// PostgreSQL the first one of the search path.
fn bare(db: DbKind, written: &Name, name: &str) -> bool {
    matches!(db, DbKind::Oracle | DbKind::Postgres)
        && written.0.is_none()
        && written.1.to_lowercase() == name.to_lowercase()
}

/// Indexes with their own SQL, the one that holds the rows first: the
/// others of a view need it.
fn index_sql<'a>(indexes: impl Iterator<Item = &'a IndexInfo>) -> Result<Vec<String>, String> {
    let mut list: Vec<&IndexInfo> = indexes.collect();
    if let Some(i) = list.iter().find(|i| !i.exact) {
        return Err(format!("The index {} would be lost, and it cannot be made again here. Use a query.", i.name));
    }
    list.sort_by_key(|i| !i.kind.starts_with("clustered"));
    Ok(list.into_iter().map(|i| i.sql.clone()).collect())
}

/// The statements that put `sql` in the place of a view, or of an index or
/// trigger (`part`) of the table. They belong into one transaction.
pub fn replace(
    db: DbKind,
    table: &TableInfo,
    part: Option<(ObjectKind, &str)>,
    sql: &str,
) -> Result<Vec<String>, String> {
    let (what, old) = part.unwrap_or((table.kind, &table.name));
    if what == ObjectKind::Table {
        return Err("The SQL of a table cannot be changed directly.".into());
    }
    let sql = sql.trim_end();
    let code = code(sql, db);
    let one = match db {
        DbKind::SqlServer if what == ObjectKind::Index => {
            batches(sql, db).len() == 1 && statements(sql, &code, true, db).len() == 1
        }
        DbKind::SqlServer => batches(sql, db).len() == 1,
        _ => script(sql, db).len() == 1,
    };
    let word = what.word();
    if db == DbKind::Postgres && what == ObjectKind::View && table.sql.starts_with("CREATE MATERIALIZED") {
        return Err("A materialized view cannot be changed here. Use a query to drop it and make it again.".into());
    }
    let head = head(sql, &code, db).filter(|h| h.what == what && one);
    let Some(head) = head else {
        return Err(format!("Only one statement that creates this {word} can be saved here. Use a query for more."));
    };
    // An index has no schema of its own.
    let schema =
        if what == ObjectKind::Index && db == DbKind::SqlServer { Some("dbo") } else { table.schema.as_deref() };
    // Names of indexes and triggers have no schema in PostgreSQL.
    let own = db == DbKind::Postgres && what != ObjectKind::View && head.name == (None, old.to_string());
    // The server makes a trigger only in the database of its table.
    let own = own || (db == DbKind::MySql && what == ObjectKind::Trigger && head.name.1 == old);
    if !own && !same(db, &head.name, schema, old) {
        let alone = match db {
            DbKind::Postgres => what != ObjectKind::View,
            _ => what == ObjectKind::Index && db != DbKind::Oracle,
        };
        let shown = full_name(if alone { None } else { table.schema.as_deref() }, old);
        if bare(db, &head.name, old) {
            return Err(format!("Write the schema too: {shown}."));
        }
        return Err(format!("The name in the SQL must stay {shown}. Use a query to make another {word}."));
    }
    if let Some(on) = &head.on
        && !(db == DbKind::MySql && what == ObjectKind::Trigger && on.1 == table.name)
        && !same(db, on, table.schema.as_deref(), &table.name)
    {
        if bare(db, on, &table.name) {
            return Err(format!("Write the schema too: ON {}.", table.full_name()));
        }
        return Err(format!("The {word} must stay on {}. Use a query to make another one.", table.full_name()));
    }
    let drop = |kind, name: &str| {
        let schema = if kind == ObjectKind::Index && !matches!(db, DbKind::Oracle | DbKind::Postgres) {
            None
        } else {
            table.schema.clone()
        };
        drop_object(
            db,
            &ObjectInfo { kind, schema, name: name.into(), parent: table.full_name(), ..Default::default() },
        )
    };
    if what == ObjectKind::Index {
        let index = table.indexes.iter().find(|i| i.name == old).ok_or("There is no such index any more.")?;
        if !index.exact {
            return Err("This index cannot be made again here as it is. Use a query.".into());
        }
        let create = format!("CREATE{}", &sql[head.verb.end..]);
        let mut out = vec![drop(what, old), format!("{}{create}", &sql[..head.verb.start])];
        // Without it, a view's other indexes go too.
        if table.kind == ObjectKind::View && index.kind.starts_with("clustered") {
            out.extend(index_sql(table.indexes.iter().filter(|i| i.name != old))?);
        }
        return Ok(out);
    }
    if db == DbKind::Oracle {
        let mut out = vec![format!("{}CREATE OR REPLACE{}", &sql[..head.verb.start], &sql[head.verb.end..])];
        if table.triggers.iter().any(|t| what == ObjectKind::Trigger && t.name == old && t.disabled) {
            // It is enabled again otherwise.
            out.push(format!("ALTER TRIGGER {} DISABLE", db.quote_table(&full_name(table.schema.as_deref(), old))));
        }
        return Ok(out);
    }
    if db == DbKind::MySql && what == ObjectKind::Trigger {
        let after = |t: &&crate::schema::TriggerInfo| {
            let code = self::code(&t.sql, db);
            let at = order(&t.sql, &code).filter(|i| is(&t.sql, code.get(*i), "FOLLOWS"));
            at.and_then(|i| name(&t.sql, &code, i + 1, db)).is_some_and(|n| n.0.1 == old)
        };
        // It would run last from now on.
        let next = table.triggers.iter().find(after).map(|t| format!("PRECEDES {}", db.quote(&t.name)));
        let new = next.map_or_else(|| sql.to_string(), |next| ordered(sql, &next));
        return Ok(vec![drop(what, old), new]);
    }
    if matches!(db, DbKind::Postgres | DbKind::MySql) && what == ObjectKind::View {
        // Keeps the rights and triggers.
        return Ok(vec![format!("{}CREATE OR REPLACE{}", &sql[..head.verb.start], &sql[head.verb.end..])]);
    }
    if db == DbKind::Postgres {
        let mut out = vec![drop(what, old), sql.to_string()];
        if table.triggers.iter().any(|t| t.name == old && t.disabled) {
            out.push(format!("ALTER TABLE {} DISABLE TRIGGER {}", db.quote_table(&table.full_name()), db.quote(old)));
        }
        return Ok(out);
    }
    if db == DbKind::SqlServer {
        // ALTER keeps the permissions.
        let mut out = vec![format!("{}ALTER{}", &sql[..head.verb.start], &sql[head.verb.end..])];
        if what == ObjectKind::View {
            out.extend(index_sql(table.indexes.iter())?);
        } else if table.triggers.iter().any(|t| t.name == old && t.disabled) {
            let name = db.quote_table(&full_name(table.schema.as_deref(), old));
            out.push(format!("DISABLE TRIGGER {name} ON {}", db.quote_table(&table.full_name())));
        }
        return Ok(out);
    }
    let mut out = vec![drop(what, old), sql.to_string()];
    if what == ObjectKind::View {
        // They went with the view.
        out.extend(table.triggers.iter().map(|t| t.sql.clone()));
        // SQLite looks at the text of a view only when it is used.
        out.push(format!("SELECT * FROM {} LIMIT 0", db.quote_table(&table.full_name())));
    }
    Ok(out)
}

/// Where a MySQL trigger has FOLLOWS or PRECEDES, or would have it.
fn order(sql: &str, code: &[Token]) -> Option<usize> {
    (2..code.len()).find(|&i| is(sql, code.get(i - 2), "EACH") && is(sql, code.get(i - 1), "ROW"))
}

/// A MySQL trigger with its place among the others, if it has none.
pub fn ordered(sql: &str, place: &str) -> String {
    let code = code(sql, DbKind::MySql);
    let at = order(sql, &code).filter(|i| !["FOLLOWS", "PRECEDES"].iter().any(|w| is(sql, code.get(*i), w)));
    let Some(at) = at else { return sql.to_string() };
    let at = code[at - 1].end;
    format!("{} {place}{}", &sql[..at], &sql[at..])
}

/// When a trigger runs: "after insert, update".
pub fn trigger_events(db: DbKind, sql: &str) -> String {
    let code = code(sql, db);
    let Some(head) = head(sql, &code, db) else { return String::new() };
    let mut when = "before";
    let mut events = Vec::new();
    for i in head.rest..code.len() {
        let here = |w: &str| is(sql, code.get(i), w);
        let execute = is(sql, code.get(i - 1), "EXECUTE") || is(sql, code.get(i - 1), "EXEC");
        if here("BEGIN")
            || (here("AS") && !execute)
            || (db == DbKind::Oracle && (here("DECLARE") || here("WHEN")))
            || (db == DbKind::Postgres && (here("EXECUTE") || here("WHEN") || here("FOR")))
            || (db == DbKind::MySql && here("ON"))
        {
            break;
        } else if here("AFTER") || (here("FOR") && db == DbKind::SqlServer) {
            when = "after";
        } else if here("COMPOUND") {
            when = "at several points of";
            break;
        } else if here("INSTEAD") {
            when = "instead of";
        }
        for e in ["insert", "update", "delete", "truncate"] {
            if (e != "truncate" || db == DbKind::Postgres) && here(e) && !events.contains(&e) {
                events.push(e);
            }
        }
    }
    format!("{when} {}", events.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::{Identity, TriggerInfo};

    fn table(kind: ObjectKind, schema: Option<&str>, name: &str) -> TableInfo {
        let index = |name: &str, kind: &str, sql: &str| IndexInfo {
            name: name.into(),
            kind: kind.into(),
            sql: sql.into(),
            exact: true,
            ..Default::default()
        };
        TableInfo {
            kind,
            schema: schema.map(Into::into),
            name: name.into(),
            columns: vec![],
            identity: Identity::None(String::new()),
            indexes: vec![index("ix", "nonclustered", "IX"), index("cx", "clustered", "CX")],
            foreign_keys: vec![],
            checks: vec![],
            triggers: vec![TriggerInfo { name: "tr".into(), sql: "TR".into(), disabled: true }],
            sql: String::new(),
        }
    }

    #[test]
    fn on_sql_server() {
        let k = DbKind::SqlServer;
        let v = table(ObjectKind::View, Some("dbo"), "my v");
        for create in ["CREATE", "create or alter", "ALTER"] {
            let sql = format!("-- note\n{create} VIEW [my v] AS SELECT 1 AS a;\n");
            let all = replace(k, &v, None, &sql).unwrap();
            assert_eq!(all, ["-- note\nALTER VIEW [my v] AS SELECT 1 AS a;", "CX", "IX"]);
        }
        for bad in [
            "CREATE VIEW other AS SELECT 1 AS a",
            "CREATE VIEW x.[my v] AS SELECT 1 AS a",
            "CREATE VIEW [my v] AS SELECT 1 AS a\nGO\nDROP TABLE t",
            "DROP VIEW [my v]",
            "SELECT 1",
            "",
        ] {
            assert!(replace(k, &v, None, bad).is_err(), "{bad}");
        }
        let t = table(ObjectKind::Table, Some("s"), "t");
        assert!(replace(k, &t, None, "CREATE TABLE s.t (a int)").is_err());
        let tr = Some((ObjectKind::Trigger, "tr"));
        assert_eq!(
            replace(k, &t, tr, "CREATE TRIGGER s.tr ON s.t AFTER INSERT AS SELECT 1; SELECT 2").unwrap(),
            ["ALTER TRIGGER s.tr ON s.t AFTER INSERT AS SELECT 1; SELECT 2", "DISABLE TRIGGER [s].[tr] ON [s].[t]"]
        );
        assert!(replace(k, &t, tr, "CREATE TRIGGER tr ON s.t AFTER INSERT AS SELECT 1").is_err());
        assert!(replace(k, &t, tr, "CREATE TRIGGER s.tr ON s.u AFTER INSERT AS SELECT 1").is_err());
        let ix = Some((ObjectKind::Index, "ix"));
        let sql = "CREATE UNIQUE NONCLUSTERED INDEX [ix] ON [s].[t] ([a])";
        assert_eq!(replace(k, &t, ix, sql).unwrap(), ["DROP INDEX [ix] ON [s].[t]", sql]);
        assert!(replace(k, &t, ix, &format!("{sql}; DELETE FROM s.t")).is_err());
        assert!(replace(k, &t, ix, "CREATE INDEX ix ON t (a)").is_err());
    }

    #[test]
    fn on_mysql() {
        let k = DbKind::MySql;
        let v = table(ObjectKind::View, None, "v");
        let sql = "CREATE ALGORITHM=UNDEFINED DEFINER=`root`@`%` SQL SECURITY DEFINER VIEW `v` AS SELECT 1";
        assert_eq!(replace(k, &v, None, sql).unwrap(), [sql.replacen("CREATE", "CREATE OR REPLACE", 1)]);
        let mut t = table(ObjectKind::Table, None, "t");
        let sql = "CREATE DEFINER=`root`@`%` TRIGGER `tr` AFTER UPDATE ON `t` FOR EACH ROW BEGIN DELETE FROM u; SET @a = 1; END";
        let part = Some((ObjectKind::Trigger, "tr"));
        assert_eq!(replace(k, &t, part, sql).unwrap(), ["DROP TRIGGER `tr`", sql]);
        assert_eq!(trigger_events(k, sql), "after update");
        let sql2 = "CREATE TRIGGER t2 AFTER UPDATE ON t FOR EACH ROW FOLLOWS `tr` SET @a = 2";
        t.triggers.push(TriggerInfo { name: "t2".into(), sql: sql2.into(), disabled: false });
        assert!(replace(k, &t, part, sql).unwrap()[1].contains("FOR EACH ROW PRECEDES `t2` BEGIN DELETE"));
        assert_eq!(replace(k, &t, Some((ObjectKind::Trigger, "t2")), sql2).unwrap()[1], sql2);
        let sql = "CREATE FULLTEXT INDEX ix ON t (a)";
        assert_eq!(replace(k, &t, Some((ObjectKind::Index, "ix")), sql).unwrap(), ["DROP INDEX `ix` ON `t`", sql]);
    }

    #[test]
    fn on_postgres() {
        let k = DbKind::Postgres;
        let v = table(ObjectKind::View, Some("public"), "Top");
        assert_eq!(
            replace(k, &v, None, "create view public.\"Top\" as select 1;").unwrap(),
            ["CREATE OR REPLACE view public.\"Top\" as select 1;"]
        );
        for bad in ["create view public.top as select 1", "create view \"Top\" as select 1", "select 1"] {
            assert!(replace(k, &v, None, bad).is_err(), "{bad}");
        }
        let t = table(ObjectKind::Table, Some("s"), "t");
        let sql = "CREATE TRIGGER tr BEFORE INSERT OR TRUNCATE ON s.t FOR EACH STATEMENT EXECUTE FUNCTION f()";
        assert_eq!(
            replace(k, &t, Some((ObjectKind::Trigger, "tr")), sql).unwrap(),
            ["DROP TRIGGER \"tr\" ON \"s\".\"t\"", sql, "ALTER TABLE \"s\".\"t\" DISABLE TRIGGER \"tr\""]
        );
        assert_eq!(trigger_events(k, sql), "before insert, truncate");
        let sql = "CREATE UNIQUE INDEX ix ON ONLY s.t USING btree (a)";
        assert_eq!(replace(k, &t, Some((ObjectKind::Index, "ix")), sql).unwrap(), ["DROP INDEX \"s\".\"ix\"", sql]);
        assert!(replace(k, &t, Some((ObjectKind::Index, "ix")), "CREATE INDEX ix ON t (a)").is_err());
    }

    #[test]
    fn on_sqlite() {
        let k = DbKind::Sqlite;
        let v = table(ObjectKind::View, None, "v");
        let sql = "CREATE VIEW v AS SELECT 1";
        assert_eq!(replace(k, &v, None, sql).unwrap(), ["DROP VIEW [v]", sql, "TR", "SELECT * FROM [v] LIMIT 0"]);
        assert!(replace(k, &v, None, &format!("{sql}; DROP TABLE t")).is_err());
        let t = table(ObjectKind::Table, None, "t");
        let sql = "CREATE TRIGGER \"tr\" BEFORE UPDATE OF a ON t BEGIN SELECT 1; SELECT 2; END";
        assert_eq!(replace(k, &t, Some((ObjectKind::Trigger, "tr")), sql).unwrap(), ["DROP TRIGGER [tr]", sql]);
        let sql = "CREATE INDEX IF NOT EXISTS ix ON t (a)";
        assert_eq!(replace(k, &t, Some((ObjectKind::Index, "ix")), sql).unwrap(), ["DROP INDEX [ix]", sql]);
    }

    #[test]
    fn events() {
        let of = |k, sql| trigger_events(k, sql);
        let (ms, lite) = (DbKind::SqlServer, DbKind::Sqlite);
        assert_eq!(
            of(ms, "CREATE TRIGGER a ON t WITH EXECUTE AS OWNER FOR INSERT, UPDATE AS DELETE FROM u"),
            "after insert, update"
        );
        assert_eq!(of(ms, "CREATE TRIGGER a ON t INSTEAD OF DELETE AS SELECT 1"), "instead of delete");
        assert_eq!(
            of(lite, "CREATE TRIGGER a UPDATE OF b ON t FOR EACH ROW BEGIN DELETE FROM u; END"),
            "before update"
        );
    }
}
