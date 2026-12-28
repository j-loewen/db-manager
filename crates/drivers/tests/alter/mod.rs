//! Changing columns, for every server.

use dbm_core::ddl::{NewColumn, alter_column, as_new, can_alter};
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
