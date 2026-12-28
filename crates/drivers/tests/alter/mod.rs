//! Changing columns, keys and checks, for every database.

use dbm_core::ddl::{
    NewColumn, NewKey, add_check, add_foreign_key, alter_column, as_new, can_alter, drop_check, drop_foreign_key,
    key_rules, script, set_primary_key,
};
use dbm_core::schema::TableInfo;
use dbm_drivers::{DbError, Session};
use std::sync::Arc;

type S = Arc<dyn Session>;

pub async fn try_alter(
    s: &S,
    table: &str,
    name: &str,
    edit: impl FnOnce(&mut NewColumn),
) -> Result<TableInfo, DbError> {
    let t = s.table(table).await.unwrap();
    let old = t.columns.iter().find(|c| c.name == name).unwrap();
    let mut new = as_new(s.kind(), &t, old);
    edit(&mut new);
    s.change_structure(alter_column(s.kind(), &t, old, &new).unwrap()).await?;
    Ok(s.table(table).await.unwrap())
}

/// The table afterwards.
pub async fn alter(s: &S, table: &str, name: &str, edit: impl FnOnce(&mut NewColumn)) -> TableInfo {
    try_alter(s, table, name, edit).await.unwrap_or_else(|e| panic!("{name}: {e}"))
}

/// Allows NULL in every column or forbids it, and takes that back: the table
/// must be as it was, with all that was not asked for.
pub async fn nothing_is_lost(s: &S, table: &str, but: &[&str]) {
    let before = s.table(table).await.unwrap();
    let mut tried = 0;
    for c in &before.columns {
        if c.key > 0 || c.auto || !can_alter(c) || but.contains(&c.name.as_str()) {
            continue;
        }
        let there = alter(s, table, &c.name, |n| n.not_null = !n.not_null).await;
        assert_ne!(there.sql, before.sql, "{}", c.name);
        let back = alter(s, table, &c.name, |n| n.not_null = !n.not_null).await;
        assert_eq!(back.sql, before.sql, "{}", c.name);
        assert_eq!((&back.columns, &back.indexes), (&before.columns, &before.indexes), "{}", c.name);
        tried += 1;
    }
    assert!(tried > 3);
}

/// Adds and drops foreign keys with every rule. `parent` has the columns `x`
/// and `y` as its key and a row (1, 1); `child` has the empty columns `a` and
/// `b`, one row and no key yet. All names are as the database keeps them.
pub async fn foreign_keys(s: &S, child: &str, parent: &str, [a, b, x, y]: [&str; 4]) {
    let kind = s.kind();
    let before = s.table(child).await.unwrap();
    let key = NewKey {
        columns: vec![a.into(), b.into()],
        table: s.table(parent).await.unwrap().full_name(),
        to_columns: vec![x.into(), y.into()],
        ..Default::default()
    };
    let (delete, update) = key_rules(kind);
    let rules = delete.iter().map(|r| (*r, "")).chain(update.iter().map(|r| ("", *r)));
    for (n, (on_delete, on_update)) in rules.enumerate() {
        let name = if n % 2 == 0 { "" } else { "my key" };
        let key = NewKey { name: name.into(), on_delete: on_delete.into(), on_update: on_update.into(), ..key.clone() };
        s.change_structure(add_foreign_key(kind, &before, &key).unwrap()).await.unwrap();
        let t = s.table(child).await.unwrap();
        assert_eq!(t.foreign_keys.len(), 1);
        let k = &t.foreign_keys[0];
        assert_eq!((&k.columns, &k.table, &k.to_columns), (&key.columns, &key.table, &key.to_columns));
        if n % 2 == 1 && kind.is_server() {
            assert_eq!(k.name, name);
        }
        // No rule and NO ACTION are the same, and in MySQL so is RESTRICT.
        let same = |now: &str, wanted: &str| match wanted {
            "" | "NO ACTION" => matches!(now, "NO ACTION" | "RESTRICT"),
            _ => now == wanted,
        };
        assert!(same(&k.on_delete, on_delete) && same(&k.on_update, on_update), "{k:?}");
        s.change_structure(drop_foreign_key(kind, &t, 0).unwrap()).await.unwrap();
        let t = s.table(child).await.unwrap();
        assert_eq!((&t.foreign_keys, &t.columns), (&before.foreign_keys, &before.columns));
    }
    // Rows that point to nothing: nothing is changed.
    let (child, a, b) = (kind.quote_table(child), kind.quote(a), kind.quote(b));
    let set = |value: u8| format!("UPDATE {child} SET {a} = {value}, {b} = {value}");
    let fill = async |value| assert_eq!(s.run(set(value), 1).await.unwrap().outcomes[0].error, None);
    fill(5).await;
    let add = || add_foreign_key(kind, &before, &key).unwrap();
    // SQLite wants to have read the table just before.
    s.table(&before.full_name()).await.unwrap();
    s.change_structure(add()).await.unwrap_err();
    assert!(s.table(&before.full_name()).await.unwrap().foreign_keys.is_empty());
    fill(1).await;
    s.table(&before.full_name()).await.unwrap();
    s.change_structure(add()).await.unwrap();
}

/// Moves, drops and makes the primary key. The table has the columns `a`, `b`
/// and `c` that can all be a key, `a` is it, and `n` with twice the same value.
pub async fn primary_keys(s: &S, table: &str, [a, b, c, n]: [&str; 4]) {
    let kind = s.kind();
    let key = |t: &TableInfo| {
        let mut key: Vec<_> = t.columns.iter().filter(|c| c.key > 0).map(|c| (c.key, c.name.clone())).collect();
        key.sort();
        key.into_iter().map(|k| k.1).collect::<Vec<_>>()
    };
    let set = async |to: &[&str]| {
        let t = s.table(table).await.unwrap();
        let to: Vec<String> = to.iter().map(|n| n.to_string()).collect();
        s.change_structure(set_primary_key(kind, &t, &to).unwrap()).await
    };
    let first = s.table(table).await.unwrap();
    assert_eq!(key(&first), [a]);
    for to in [&[c, a][..], &[b], &[], &[b, c], &[], &[a]] {
        set(to).await.unwrap_or_else(|e| panic!("{to:?}: {e}"));
        assert_eq!(key(&s.table(table).await.unwrap()), to);
    }
    // The script to copy does the same.
    for to in [vec![c.to_string(), a.to_string()], vec![a.to_string()]] {
        let sql = script(kind, &set_primary_key(kind, &s.table(table).await.unwrap(), &to).unwrap());
        let done = s.run(sql.clone(), 10).await.unwrap();
        assert!(done.outcomes.iter().all(|o| o.error.is_none()) && !done.in_transaction, "{sql}\n{:?}", done.outcomes);
        assert_eq!(key(&s.table(table).await.unwrap()), to);
    }
    // What fails changes nothing.
    let before = s.table(table).await.unwrap();
    set(&[n]).await.unwrap_err();
    assert_eq!(s.table(table).await.unwrap(), before);
}

/// Adds and drops checks of a table with the number `a`, which is 4 in every row.
pub async fn checks(s: &S, table: &str, a: &str) {
    let kind = s.kind();
    let a = kind.quote(a);
    let before = s.table(table).await.unwrap();
    let add = async |name: &str, condition: &str| {
        let t = s.table(table).await.unwrap();
        s.change_structure(add_check(kind, &t, name, condition).unwrap()).await
    };
    add("my check", &format!("{a} > 0 AND ({a} < 9 OR {a} = 50)")).await.unwrap();
    add("", &format!("({a} <> 7) -- not seven")).await.unwrap();
    add("", &format!("{a} > 5")).await.unwrap_err();
    let t = s.table(table).await.unwrap();
    assert_eq!(t.checks.len(), before.checks.len() + 2, "{:?}", t.checks);
    let own = t.checks.iter().find(|c| c.name == "my check").unwrap();
    assert!(own.condition.contains("50") && own.condition.ends_with(['0', ')']), "{own:?}");
    let set = async |value: u8| {
        let sql = format!("UPDATE {} SET {a} = {value}", kind.quote_table(table));
        s.run(sql, 1).await.unwrap().outcomes[0].error.is_some()
    };
    assert!(set(7).await && set(10).await);
    loop {
        let t = s.table(table).await.unwrap();
        let old = |c: &dbm_core::schema::Check| before.checks.contains(c);
        let Some(n) = t.checks.iter().position(|c| !old(c)) else { break };
        s.change_structure(drop_check(kind, &t, n).unwrap()).await.unwrap();
        assert_eq!(s.table(table).await.unwrap().checks.len(), t.checks.len() - 1);
    }
    assert!(!set(7).await);
    // Also those that were there from the start.
    for left in (0..before.checks.len()).rev() {
        let t = s.table(table).await.unwrap();
        s.change_structure(drop_check(kind, &t, 0).unwrap()).await.unwrap_or_else(|e| panic!("{:?}: {e}", t.checks[0]));
        let now = s.table(table).await.unwrap();
        assert_eq!((now.checks.len(), &now.columns), (left, &t.columns));
    }
}
