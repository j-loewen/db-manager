//! Query history and saved queries.

use rusqlite::{Connection, OptionalExtension, params};
use std::path::Path;

const KEEP: usize = 5000;

pub struct Store {
    db: Connection,
}

#[derive(Clone, Debug, PartialEq)]
pub struct HistoryEntry {
    pub id: i64,
    /// Local time, "2026-12-23 14:05".
    pub time: String,
    pub sql: String,
    pub millis: i64,
    /// Rows returned or changed.
    pub rows: i64,
    /// Empty when it worked.
    pub error: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SavedQuery {
    pub id: i64,
    pub name: String,
    pub sql: String,
}

impl Store {
    pub fn open(path: &Path) -> rusqlite::Result<Store> {
        Self::init(Connection::open(path)?)
    }

    fn init(db: Connection) -> rusqlite::Result<Store> {
        db.busy_timeout(std::time::Duration::from_secs(2))?;
        db.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE IF NOT EXISTS history (
                id INTEGER PRIMARY KEY, connection TEXT NOT NULL, time TEXT NOT NULL, sql TEXT NOT NULL,
                millis INTEGER NOT NULL, rows INTEGER NOT NULL, error TEXT NOT NULL);
             CREATE INDEX IF NOT EXISTS history_connection ON history (connection, id);
             CREATE TABLE IF NOT EXISTS saved (
                id INTEGER PRIMARY KEY, connection TEXT NOT NULL, name TEXT NOT NULL, sql TEXT NOT NULL,
                UNIQUE (connection, name));",
        )?;
        Ok(Store { db })
    }

    /// `connection` is the file's path, so that history survives removing
    /// and opening the database again.
    pub fn add(&self, connection: &str, sql: &str, millis: i64, rows: i64, error: &str) -> rusqlite::Result<()> {
        // The same query run again moves to the top.
        let last: Option<(i64, String)> = self
            .db
            .query_row(
                "SELECT id, sql FROM history WHERE connection = ?1 ORDER BY id DESC LIMIT 1",
                [connection],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some((id, _)) = last.filter(|l| l.1 == sql) {
            self.db.execute("DELETE FROM history WHERE id = ?1", [id])?;
        }
        let time = chrono::Local::now().format("%Y-%m-%d %H:%M").to_string();
        self.db.execute(
            "INSERT INTO history (connection, time, sql, millis, rows, error) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![connection, time, sql, millis, rows, error],
        )?;
        self.db.execute(
            "DELETE FROM history WHERE connection = ?1 AND id <=
             (SELECT id FROM history WHERE connection = ?1 ORDER BY id DESC LIMIT 1 OFFSET ?2)",
            params![connection, KEEP as i64],
        )?;
        Ok(())
    }

    pub fn history(&self, connection: &str, search: &str) -> rusqlite::Result<Vec<HistoryEntry>> {
        self.db
            .prepare(
                "SELECT id, time, sql, millis, rows, error FROM history
                 WHERE connection = ?1 AND instr(lower(sql), lower(?2)) ORDER BY id DESC LIMIT 200",
            )?
            .query_map([connection, search], |r| {
                Ok(HistoryEntry {
                    id: r.get(0)?,
                    time: r.get(1)?,
                    sql: r.get(2)?,
                    millis: r.get(3)?,
                    rows: r.get(4)?,
                    error: r.get(5)?,
                })
            })?
            .collect()
    }

    pub fn clear_history(&self, connection: &str) -> rusqlite::Result<()> {
        self.db.execute("DELETE FROM history WHERE connection = ?1", [connection]).map(|_| ())
    }

    /// Saves under a name; an existing query of that name is replaced.
    pub fn save_query(&self, connection: &str, name: &str, sql: &str) -> rusqlite::Result<()> {
        self.db
            .execute(
                "INSERT INTO saved (connection, name, sql) VALUES (?1, ?2, ?3)
                 ON CONFLICT (connection, name) DO UPDATE SET sql = excluded.sql",
                [connection, name, sql],
            )
            .map(|_| ())
    }

    pub fn saved(&self, connection: &str, search: &str) -> rusqlite::Result<Vec<SavedQuery>> {
        self.db
            .prepare(
                "SELECT id, name, sql FROM saved WHERE connection = ?1
                 AND (instr(lower(name), lower(?2)) OR instr(lower(sql), lower(?2))) ORDER BY name COLLATE NOCASE",
            )?
            .query_map([connection, search], |r| Ok(SavedQuery { id: r.get(0)?, name: r.get(1)?, sql: r.get(2)? }))?
            .collect()
    }

    pub fn delete_saved(&self, id: i64) -> rusqlite::Result<()> {
        self.db.execute("DELETE FROM saved WHERE id = ?1", [id]).map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_and_saved() {
        let s = Store::init(Connection::open_in_memory().unwrap()).unwrap();
        s.add("a", "SELECT 1", 1, 1, "").unwrap();
        s.add("a", "SELECT 2", 1, 1, "").unwrap();
        s.add("a", "SELECT 2", 5, 1, "").unwrap();
        s.add("b", "SELECT 3", 1, 0, "bad").unwrap();
        let h = s.history("a", "").unwrap();
        assert_eq!(
            h.iter().map(|e| (e.sql.as_str(), e.millis)).collect::<Vec<_>>(),
            vec![("SELECT 2", 5), ("SELECT 1", 1)]
        );
        assert_eq!(s.history("a", "select 1").unwrap().len(), 1);
        s.save_query("a", "x", "1").unwrap();
        s.save_query("a", "x", "2").unwrap();
        let saved = s.saved("a", "").unwrap();
        assert_eq!((saved.len(), saved[0].sql.as_str()), (1, "2"));
        s.delete_saved(saved[0].id).unwrap();
        assert!(s.saved("a", "").unwrap().is_empty());
        s.clear_history("a").unwrap();
        assert_eq!(s.history("b", "").unwrap().len(), 1);
    }
}
