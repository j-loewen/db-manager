//! Changing columns and foreign keys, for every database.

use dbm_core::ddl::{NewColumn, NewKey, add_foreign_key, alter_column, as_new, can_alter, drop_foreign_key, key_rules};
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
