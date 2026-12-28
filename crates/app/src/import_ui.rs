//! Bringing the rows of a file into a table: choosing the file, the dialog
//! that says which column gets what, and the writing.

use crate::state::*;
use crate::*;
use dbm_core::DbKind;
use dbm_core::import::{Import, ImportFile, Source, has_default, is_automatic, is_required};
use dbm_drivers::{Session, Skipped};
use slint::{Model, ModelRc, SharedString, VecModel};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// What the dialog works on.
pub struct Importing {
    conn: String,
    import: Import,
    session: Arc<dyn Session>,
    /// The column of the file with the numbers for the automatic column.
    numbers: Option<usize>,
    /// While it writes: shows how far it is.
    timer: Option<slint::Timer>,
}

/// The table of the active tab.
pub fn current(a: &mut App) {
    if let Some((conn, name)) = active(a) {
        table(a, &conn, &name);
    }
}

/// The same with a file that is chosen already.
#[cfg_attr(not(feature = "drive"), allow(dead_code))]
pub fn current_from(a: &mut App, path: &Path) {
    if let Some((conn, name)) = active(a)
        && may(a, &conn, &name)
    {
        read(a, &conn, &name, path.into());
    }
}

fn active(a: &mut App) -> Option<(String, String)> {
    let tab = a.current()?;
    let Page::Table(t) = &tab.page else { return None };
    Some((tab.conn.clone(), t.name.clone()))
}

fn tabs_of(a: &App, conn: &str, name: &str) -> Vec<i32> {
    let same = |t: &&Tab| t.conn == conn && matches!(&t.page, Page::Table(t) if t.name.eq_ignore_ascii_case(name));
    a.tabs.iter().filter(same).map(|t| t.id).collect()
}

/// Whether rows may be added now; says why not.
fn may(a: &mut App, conn: &str, name: &str) -> bool {
    let changed = tabs_of(a, conn, name).into_iter().any(|id| a.table_tab(id).is_some_and(|t| t.changes() > 0));
    if changed {
        a.notice("Save or discard the changes of this table first; the import reads its rows again.", true);
    }
    !changed
}

pub fn table(a: &mut App, conn: &str, name: &str) {
    if !may(a, conn, name) {
        return;
    }
    let dialog = rfd::AsyncFileDialog::new()
        .set_parent(&a.ui().window().window_handle())
        .set_title(format!("Import into {name}"))
        .add_filter("CSV, JSON or SQL with INSERT", &["csv", "json", "sql", "txt", "tsv", "jsonl"])
        .add_filter("All files", &["*"]);
    let (conn, name) = (conn.to_string(), name.to_string());
    a.spawn(dialog.pick_file(), move |a, file| {
        if let Some(f) = file {
            read(a, &conn, &name, f.path().into());
        }
    });
}

/// Reads the file once and opens the dialog.
fn read(a: &mut App, conn: &str, name: &str, path: PathBuf) {
    let info = a.connection(conn);
    let file_name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    a.notice(format!("Reading {file_name} …"), false);
    let (conn, name) = (conn.to_string(), name.to_string());
    let shown = a.dialog_count;
    let work = async move {
        let file = tokio::task::spawn_blocking(move || ImportFile::open(&path)).await.map_err(|e| e.to_string())??;
        if file.count == 0 {
            return Err("The file has no rows.".to_string());
        }
        let session = dbm_drivers::connect(&info).await.map_err(|e| e.message)?;
        let table = session.table(&name).await.map_err(|e| e.message)?;
        Ok((Import::new(session.kind(), Arc::new(table), file), session))
    };
    a.spawn(work, move |a, r| match r {
        // Something else was opened in the meantime.
        Ok(_) if a.dialog_count != shown => a.notice("The import was not started, as another dialog was opened.", true),
        Ok((import, session)) => {
            a.notice("", false);
            let text = format!(
                "{file_name} · {} · {} columns",
                rows(import.file.count),
                thousands(import.file.columns.len() as u64)
            );
            let title = format!("Import into {}", import.table.full_name());
            let action = format!("Import {}", rows(import.file.count));
            dialogs::open(a, "import", &title, &text, &action);
            a.import = Some(Importing { conn, import, session, numbers: None, timer: None });
            a.dialog.accept = Some(Box::new(start));
            show(a);
        }
        Err(e) => a.error(format!("The import is not possible. {e}")),
    });
}

/// Fills the dialog.
fn show(a: &mut App) {
    let Some(i) = &mut a.import else { return };
    i.numbers = numbered(&i.import).and_then(|n| file_column(&i.import, n));
    let columns: Vec<ImportColumn> = (0..i.import.maps.len()).map(|n| column(&i.import, n)).collect();
    a.ui().global::<ImportState>().set_columns(ModelRc::new(VecModel::from(columns)));
    a.ui().global::<ImportState>().set_progress(Default::default());
    a.ui().global::<ImportState>().set_skip(false);
    check(a);
}

/// The line of the column that the database numbers.
fn numbered(i: &Import) -> Option<usize> {
    i.maps.iter().position(|m| is_automatic(i.kind, &i.table, m.column))
}

fn file_column(i: &Import, line: usize) -> Option<usize> {
    if let Source::File(f) = i.maps[line].source { Some(f) } else { None }
}

/// The text of the switch for it.
fn numbers_text(kind: DbKind, column: &str) -> String {
    match kind {
        DbKind::SqlServer => format!("Keep the numbers of the file for {column} (IDENTITY_INSERT)"),
        _ => format!("Keep the numbers of the file for {column}"),
    }
}

/// The automatic column gets the numbers of the file, or new ones.
pub fn toggle_numbers(a: &mut App) {
    let ui = a.ui();
    let on = ui.global::<ImportState>().get_numbers_on();
    let columns = ui.global::<ImportState>().get_columns();
    let Some(i) = &a.import else { return };
    let (Some(line), Some(file)) = (numbered(&i.import), i.numbers) else { return };
    let Some(row) = columns.row_data(line) else { return };
    columns.set_row_data(line, ImportColumn { source: if on { file as i32 + 2 } else { 0 }, ..row });
    changed(a, line as i32);
}

/// Rows that fail end the import, or are left out.
pub fn toggle_skip(a: &mut App) {
    let ui = a.ui();
    let columns = ui.global::<ImportState>().get_columns();
    let Some(i) = &mut a.import else { return };
    i.import.skip = ui.global::<ImportState>().get_skip();
    for n in 0..i.import.maps.len() {
        if let Some(row) = columns.row_data(n) {
            let problem = i.import.problem(&i.import.maps[n]).unwrap_or_default();
            if row.problem != problem {
                columns.set_row_data(n, ImportColumn { problem: problem.into(), ..row });
            }
        }
    }
    ui.global::<DialogState>().set_error(Default::default());
    check(a);
}

/// One line of the dialog.
fn column(i: &Import, n: usize) -> ImportColumn {
    let m = &i.maps[n];
    let c = &i.table.columns[m.column];
    let required = is_required(i.kind, &i.table, m.column);
    let own: String = match &c.default {
        _ if is_automatic(i.kind, &i.table, m.column) => "Automatic number".into(),
        Some(d) if has_default(c) => format!("Default: {}", d.chars().take(40).collect::<String>()),
        _ if required => "Choose …".into(),
        _ => "Nothing (NULL)".into(),
    };
    let names = i.file.columns.iter().map(|f| f.name.as_str());
    let sources: Vec<SharedString> = [own.as_str(), "Fixed value"].into_iter().chain(names).map(Into::into).collect();
    let empty = matches!(m.source, Source::File(f) if i.file.columns[f].nulls > 0);
    ImportColumn {
        name: c.name.as_str().into(),
        r#type: c.type_name.to_lowercase().into(),
        required,
        sources: ModelRc::new(VecModel::from(sources)),
        source: match m.source {
            Source::Database => 0,
            Source::Fixed => 1,
            Source::File(f) => f as i32 + 2,
        },
        value: m.value.as_str().into(),
        hint: if !c.not_null && (empty || m.source == Source::Fixed) { "NULL" } else { "" }.into(),
        sample: i.sample(m).map(|v| v.to_cell()).unwrap_or_default().into(),
        problem: i.problem(m).unwrap_or_default().into(),
    }
}

/// Something was chosen or typed in this line.
pub fn changed(a: &mut App, line: i32) {
    let columns = a.ui().global::<ImportState>().get_columns();
    let Some(i) = &mut a.import else { return };
    let n = usize::try_from(line).unwrap_or(usize::MAX);
    let (Some(now), Some(m)) = (columns.row_data(n), i.import.maps.get_mut(n)) else { return };
    let source = match now.source {
        ..=0 => Source::Database,
        1 => Source::Fixed,
        f => Source::File(f as usize - 2),
    };
    if source != m.source {
        // The old value would look as if it still counted.
        if source == Source::Database {
            m.value.clear();
        }
        m.source = source;
    } else if m.value != now.value.as_str() {
        m.value = now.value.into();
        if source == Source::Database && !m.value.is_empty() {
            m.source = Source::Fixed;
        }
    }
    if numbered(&i.import) == Some(n) {
        i.numbers = file_column(&i.import, n).or(i.numbers);
    }
    let new = column(&i.import, n);
    // The same list again would close the open one.
    columns.set_row_data(n, ImportColumn { sources: now.sources, ..new });
    a.ui().global::<DialogState>().set_error(Default::default());
    check(a);
}

/// Some names and how many there are more.
fn list(names: &[&str]) -> String {
    const MAX: usize = 10;
    let some = names[..names.len().min(MAX)].join(", ");
    if names.len() > MAX { format!("{some} and {} more", names.len() - MAX) } else { some }
}

/// What is missing, and what is good to know.
fn check(a: &App) {
    let Some(Importing { import: i, numbers: known, .. }) = &a.import else { return };
    let named = |f: &dyn Fn(&dbm_core::import::Mapping) -> bool| -> Vec<&str> {
        i.maps.iter().filter(|m| f(m)).map(|m| i.table.columns[m.column].name.as_str()).collect()
    };
    let from_file = |m: &dbm_core::import::Mapping| matches!(m.source, Source::File(_));
    let missing = named(&|m| !from_file(m) && i.problem(m).is_some());
    let empty = named(&|m| from_file(m) && i.problem(m).is_some());
    let mut text = Vec::new();
    if !missing.is_empty() {
        text.push(format!("Choose a column of the file or type a value for: {}.", list(&missing)));
    }
    if !empty.is_empty() {
        text.push(format!("Not NULL, but empty in some rows of the file; type a value for those: {}.", list(&empty)));
    }
    if let Some(e) = i.file.first_bad.as_ref().filter(|_| !i.skip) {
        let more =
            if i.file.bad > 1 { format!(" ({} rows are like that.)", thousands(i.file.bad)) } else { String::new() };
        text.push(format!("{e}{more} Turn on \"Skip rows\" to import the others."));
    }
    if text.is_empty() && !i.maps.iter().any(from_file) {
        text.push("Choose at least one column of the file.".into());
    }
    let mut note = Vec::new();
    if i.maps.iter().any(|m| is_required(i.kind, &i.table, m.column)) {
        note.push("* needs a value in every row.".to_string());
    }
    let unused = i.unused();
    if !unused.is_empty() {
        note.push(format!("Not used from the file: {}.", list(&unused)));
    }
    let gaps = named(&|m| i.leaves_gaps(m));
    if i.skip && !gaps.is_empty() {
        note.push(format!("Rows without a value for {} are skipped.", list(&gaps)));
    }
    let ui = a.ui();
    let state = ui.global::<ImportState>();
    let line = numbered(i);
    let on = line.is_some_and(|n| file_column(i, n).is_some());
    let text_of = |n: usize| numbers_text(i.kind, &i.table.columns[i.maps[n].column].name);
    state.set_numbers(line.map(text_of).unwrap_or_default().into());
    state.set_numbers_possible(known.is_some());
    state.set_numbers_on(on);
    if on {
        note.push("If the table has these numbers already, turn off \"Keep the numbers\" to get new ones.".into());
    }
    state.set_missing(text.join("\n").into());
    state.set_note(note.join(" ").into());
}

/// Writes the rows; the dialog stays until it is done.
fn start(a: &mut App) {
    let shown = a.dialog_count;
    let Some(i) = a.import.as_mut().filter(|i| i.timer.is_none()) else { return };
    let (new, skip) = (i.import.clone().rows(), i.import.skip);
    let (stop, done, total) = (new.stop.clone(), new.done.clone(), i.import.file.count);
    let timer = slint::Timer::default();
    let counter = done.clone();
    timer.start(slint::TimerMode::Repeated, Duration::from_millis(150), move || with(|a| progress(a, &counter, total)));
    i.timer = Some(timer);
    let (session, stopper) = (i.session.clone(), i.session.clone());
    let (conn, name) = (i.conn.clone(), i.import.table.full_name());
    a.dialog.cancel = Some(Box::new(move |a| {
        stop.store(true, Ordering::Relaxed);
        stopper.cancel();
        a.notice("Stopping the import …", false);
    }));
    let ui = a.ui();
    ui.global::<DialogState>().set_busy(true);
    ui.global::<DialogState>().set_error(Default::default());
    progress(a, &done, total);
    let work = async move {
        let skipped = Mutex::new(Skipped::default());
        let result = match skip {
            true => dbm_drivers::insert_or_skip(&session, new, &skipped).await,
            false => session.insert(new).await,
        };
        (result, skipped.into_inner().unwrap_or_default())
    };
    let counter = done.clone();
    a.spawn(work, move |a, (r, skipped)| {
        let open = a.dialog_count == shown;
        let mut written = r.is_ok();
        match r {
            Ok(n) if skipped.count > 0 => {
                let title = format!("{} skipped", rows(skipped.count));
                let text = format!("{} imported into {name}. The others and why they were not:", rows(n));
                if open {
                    dialogs::report(a, &title, &text, reasons(&skipped));
                } else {
                    a.notice(format!("{} imported into {name}, {title}", rows(n)), false);
                }
            }
            Ok(n) => {
                if open {
                    dialogs::close(a);
                }
                a.notice(format!("{} imported into {name}", rows(n)), false);
            }
            Err(e) => {
                // While skipping, what was written stays.
                let before = if skip { counter.load(Ordering::Relaxed) } else { 0 };
                written = e.kept || before > 0;
                let mut text = match e.rows {
                    Some((from, to)) if from == to => format!("Row {} of the file: {}", thousands(from), e.message),
                    Some((from, to)) => {
                        format!("One of the rows {} to {} of the file: {}", thousands(from), thousands(to), e.message)
                    }
                    None => e.message,
                };
                if !e.kept {
                    text.push_str(if text.ends_with(['.', '\n']) { " " } else { ". " });
                    text.push_str(&match before {
                        0 => "Nothing was imported.".to_string(),
                        n => format!("At least {} were imported before that and stay.", rows(n)),
                    });
                }
                if open {
                    let ui = a.ui();
                    ui.global::<DialogState>().set_busy(false);
                    ui.global::<DialogState>().set_error(text.into());
                    ui.global::<ImportState>().set_progress(Default::default());
                    a.dialog.cancel = None;
                    if let Some(i) = &mut a.import {
                        i.timer = None;
                    }
                } else if e.cancelled {
                    a.notice(format!("The import into {name} was stopped. {text}").replace("Cancelled. ", ""), false);
                } else {
                    a.error(text);
                }
            }
        }
        if written {
            for id in tabs_of(a, &conn, &name) {
                if a.table_tab(id).is_some_and(|t| t.started && t.changes() == 0) {
                    table_ui::requery(a, id);
                }
            }
        }
    });
}

/// The skipped rows, one per line.
fn reasons(s: &Skipped) -> String {
    let one = |(n, why): &(u64, String)| format!("Row {n}: {}", why.lines().collect::<Vec<_>>().join(" "));
    let mut first: Vec<_> = s.first.iter().collect();
    first.sort_by_key(|f| f.0);
    let mut lines: Vec<String> = first.into_iter().map(one).collect();
    let more = s.count - lines.len() as u64;
    if more > 0 {
        lines.push(format!("… and {} more", rows(more)));
    }
    lines.join("\n")
}

fn progress(a: &App, done: &AtomicU64, total: u64) {
    let done = done.load(Ordering::Relaxed);
    let text = format!("{} of {} written", thousands(done), rows(total));
    a.ui().global::<ImportState>().set_progress(text.into());
}

#[cfg(test)]
mod tests {
    use super::*;
    use dbm_core::schema::{ColumnInfo, Identity, ObjectKind, TableInfo};

    #[test]
    fn lines_of_the_dialog() {
        let col = |name: &str, default: Option<&str>, not_null, auto| ColumnInfo {
            name: name.into(),
            default: default.map(Into::into),
            not_null,
            auto,
            ..Default::default()
        };
        let table = TableInfo {
            kind: ObjectKind::Table,
            schema: None,
            name: "t".into(),
            columns: vec![
                col("id", None, true, true),
                col("a", Some("'x'"), true, false),
                col("b", None, true, false),
                col("c", None, false, false),
            ],
            identity: Identity::None(String::new()),
            indexes: vec![],
            foreign_keys: vec![],
            checks: vec![],
            triggers: vec![],
            sql: String::new(),
        };
        let file = ImportFile::read("C,z\n,1\n2,\n".into(), "csv").unwrap();
        let i = Import::new(DbKind::MySql, Arc::new(table), file);
        let first = |n| column(&i, n).sources.row_data(0).unwrap().to_string();
        assert_eq!([0, 1, 2, 3].map(first), ["Automatic number", "Default: 'x'", "Choose …", "Nothing (NULL)"]);
        let (b, c) = (column(&i, 2), column(&i, 3));
        assert_eq!((b.required, b.source, b.problem.as_str()), (true, 0, "needs a value"));
        assert_eq!((c.source, c.sources.row_count(), c.sample.as_str(), c.hint.as_str()), (2, 4, "2", "NULL"));
        assert_eq!((numbered(&i), file_column(&i, 0), file_column(&i, 3)), (Some(0), None, Some(0)));
        assert!(numbers_text(DbKind::SqlServer, "Id").contains("IDENTITY_INSERT"));
        let skipped = Skipped { count: 5, first: vec![(7, "c".into()), (1, "a\nb".into())] };
        assert_eq!(reasons(&skipped), "Row 1: a b\nRow 7: c\n… and 3 rows more");
        assert_eq!(list(&["a"; 12]), "a, a, a, a, a, a, a, a, a, a and 2 more");
    }
}
