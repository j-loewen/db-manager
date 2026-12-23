//! Writing tables and results to files.

use crate::state::*;
use crate::*;
use dbm_core::export::{Format, RowSink};
use dbm_core::query::{Statement, TableQuery};
use dbm_core::{DbKind, Value};
use dbm_drivers::{DbError, Session};
use std::path::{Path, PathBuf};
use std::sync::Arc;

enum What {
    Table(dbm_core::Connection, String),
    Query(dbm_core::Connection, Statement),
    Session(Arc<dyn Session>, Statement),
    Rows(Vec<String>, Vec<Vec<Value>>),
}

/// The active table with its filter and order, or the active result.
pub fn current(a: &mut App) {
    let Some(tab) = a.current() else { return };
    let conn = tab.conn.clone();
    let (info, kind) = (a.connection(&conn), a.kind(&conn));
    let Some(tab) = a.current() else { return };
    if let Page::Table(t) = &tab.page {
        if t.changes() > 0 {
            return a.notice("Save or discard the changes first; the export reads the rows from the database.", true);
        }
        let Some(rows) = t.grid.as_ref().and_then(grid::Grid::table) else { return };
        let (statement, name) = (rows.query.rows(kind), t.name.clone());
        return ask(a, kind, name, What::Query(info, statement));
    }
    let Some((source, names, rows)) = query_ui::result_to_export(a) else { return };
    let what = match source {
        Some((s, sql)) => What::Session(s, Statement { sql, params: Vec::new() }),
        None => What::Rows(names, rows),
    };
    ask(a, kind, "result".into(), what);
}

pub fn table(a: &mut App, conn: &str, name: &str) {
    let what = What::Table(a.connection(conn), name.to_string());
    ask(a, a.kind(conn), name.to_string(), what);
}

fn ask(a: &mut App, kind: DbKind, name: String, what: What) {
    let safe: String = name.chars().map(|c| if "<>:\"/\\|?*[].".contains(c) { '_' } else { c }).collect();
    let dialog = rfd::AsyncFileDialog::new()
        .set_parent(&a.ui().window().window_handle())
        .set_title("Export: choose the format below the file name")
        .set_file_name(safe)
        .add_filter("CSV, for Excel", &["csv"])
        .add_filter("JSON", &["json"])
        .add_filter("SQL, INSERT statements", &["sql"]);
    let semicolon = a.settings.csv_semicolon;
    a.spawn(dialog.save_file(), move |a, file| {
        let Some(mut path) = file.map(|f| f.path().to_path_buf()) else { return };
        let extension = path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
        let format = match extension.as_str() {
            "json" => Format::Json,
            "sql" => Format::Sql,
            _ => Format::Csv,
        };
        if extension.is_empty() {
            path.set_extension(format.extension());
        }
        a.notice(format!("Exporting to {} …", path.display()), false);
        let target = path.clone();
        a.spawn(async move { write(&target, format, kind, &name, semicolon, what).await }, move |a, r| match r {
            Ok(n) => a.notice(format!("{} exported to {}", rows(n), path.display()), false),
            Err(e) => a.error(format!("The export failed. {e}")),
        });
    });
}

/// Writes next to the target first, so that a failed export never leaves
/// half a file under its name.
async fn write(
    path: &Path,
    format: Format,
    kind: DbKind,
    table: &str,
    semicolon: bool,
    what: What,
) -> Result<u64, DbError> {
    let io = |e: std::io::Error| DbError::new(e.to_string());
    let mut part = path.as_os_str().to_owned();
    part.push(".part");
    let part = PathBuf::from(part);
    let file = std::fs::File::create(&part).map_err(io)?;
    let sink = format.sink(std::io::BufWriter::with_capacity(1 << 16, file), kind, table, semicolon);
    let result = send(what, sink).await;
    if result.is_err() {
        let _ = std::fs::remove_file(&part);
        return result;
    }
    std::fs::rename(&part, path).map_err(io)?;
    result
}

async fn send(what: What, mut sink: Box<dyn RowSink>) -> Result<u64, DbError> {
    match what {
        What::Session(s, q) => s.export(q, sink).await,
        What::Query(c, q) => dbm_drivers::connect(&c).await?.export(q, sink).await,
        What::Table(c, name) => {
            let s = dbm_drivers::connect(&c).await?;
            let table = Arc::new(s.table(&name).await?);
            s.export(TableQuery::all(table).rows(c.kind), sink).await
        }
        What::Rows(names, rows) => tokio::task::spawn_blocking(move || {
            sink.columns(&names)?;
            for r in &rows {
                sink.row(r)?;
            }
            sink.finish()?;
            Ok(rows.len() as u64)
        })
        .await
        .map_err(|e| DbError::new(e.to_string()))?
        .map_err(|e: std::io::Error| DbError::new(e.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn whole_files_only() {
        let path = std::env::temp_dir().join(format!("dbm-export-ui-{}.csv", std::process::id()));
        let rows = What::Rows(vec!["a".into()], vec![vec![Value::Int(1)], vec![Value::Null]]);
        assert_eq!(write(&path, Format::Csv, DbKind::Sqlite, "t", false, rows).await.unwrap(), 2);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "\u{feff}a\r\n1\r\n\r\n");
        // A failing export leaves the old file as it was.
        let gone = dbm_core::Connection { path: "does-not-exist.db".into(), ..Default::default() };
        let what = What::Table(gone, "t".into());
        assert!(write(&path, Format::Csv, DbKind::Sqlite, "t", false, what).await.is_err());
        assert!(std::fs::read_to_string(&path).unwrap().contains('1'));
        assert!(!path.with_extension("csv.part").exists());
        std::fs::remove_file(path).unwrap();
    }
}
