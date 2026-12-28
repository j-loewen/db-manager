//! The dialogs and what their buttons do.

use crate::state::*;
use crate::*;
use dbm_core::ddl;
use dbm_core::schema::TableInfo;
use dbm_core::value::{Affinity, size};
use dbm_core::{DbKind, Value};
use slint::{Model, ModelRc, VecModel};
use std::path::PathBuf;

/// Shows a dialog of this kind with empty fields.
pub fn open(a: &mut App, kind: &str, title: &str, text: &str, action: &str) {
    a.dialog = Dialog::default();
    a.dialog_count += 1;
    a.cell = None;
    a.import = None;
    let ui = a.ui();
    let d = ui.global::<DialogState>();
    d.set_title(title.into());
    d.set_text(text.into());
    d.set_action(action.into());
    d.set_other_action(Default::default());
    d.set_danger(false);
    d.set_busy(false);
    d.set_error(Default::default());
    d.set_name(Default::default());
    d.set_search(Default::default());
    d.set_unique(false);
    set_code(a, "", DbKind::Sqlite);
    d.set_open(kind.into());
}

pub fn close(a: &mut App) {
    a.dialog = Dialog::default();
    a.dialog_count += 1;
    a.cell = None;
    a.import = None;
    a.ui().global::<DialogState>().set_open(Default::default());
    tabs::focus(a);
}

pub fn set_code(a: &App, sql: &str, kind: DbKind) {
    let ui = a.ui();
    let d = ui.global::<DialogState>();
    let (lines, columns) = code::view(sql, kind);
    d.set_code(lines);
    d.set_code_columns(columns);
    d.set_copy_text(sql.into());
    d.set_copied(false);
}

/// Copies statements as a whole script in place of what is shown.
pub fn copies(a: &App, sql: &[String], kind: DbKind) {
    a.ui().global::<DialogState>().set_copy_text(ddl::script(kind, sql).into());
}

pub fn copy_code(a: &mut App) {
    let text = a.ui().global::<DialogState>().get_copy_text();
    let done = a.try_copy(text.into());
    a.ui().global::<DialogState>().set_copied(done);
}

pub fn accept(a: &mut App) {
    let Some(mut f) = a.dialog.accept.take() else { return };
    f(a);
    // Still open: something was missing or failed.
    if !a.ui().global::<DialogState>().get_open().is_empty() && a.dialog.accept.is_none() {
        a.dialog.accept = Some(f);
    }
}

pub fn other(a: &mut App) {
    if let Some(f) = a.dialog.other.take() {
        close(a);
        f(a);
    }
}

pub fn cancel(a: &mut App) {
    let f = a.dialog.cancel.take();
    close(a);
    if let Some(f) = f {
        f(a);
    }
}

/// Asks before something; `sql` is shown when there is some.
pub fn confirm(
    a: &mut App,
    title: &str,
    text: &str,
    sql: &str,
    action: &str,
    danger: bool,
    then: impl FnOnce(&mut App) + 'static,
) {
    open(a, "confirm", title, text, action);
    a.ui().global::<DialogState>().set_danger(danger);
    set_code(a, sql, DbKind::Sqlite);
    let mut then = Some(then);
    a.dialog.accept = Some(Box::new(move |a| {
        close(a);
        if let Some(then) = then.take() {
            then(a);
        }
    }));
}

/// Two ways to go on, or cancel.
pub fn choose(
    a: &mut App,
    title: &str,
    text: &str,
    (action, other): (&str, &str),
    accept: impl FnMut(&mut App) + 'static,
    second: impl FnOnce(&mut App) + 'static,
    cancel: impl FnOnce(&mut App) + 'static,
) {
    open(a, "confirm", title, text, action);
    a.ui().global::<DialogState>().set_other_action(other.into());
    a.dialog.accept = Some(Box::new(accept));
    a.dialog.other = Some(Box::new(second));
    a.dialog.cancel = Some(Box::new(cancel));
}

/// Shows SQL with a button that does something with it.
pub fn code(a: &mut App, title: &str, text: &str, sql: &str, action: &str, accept: impl FnMut(&mut App) + 'static) {
    open(a, "code", title, text, action);
    set_code(a, sql, DbKind::Sqlite);
    a.dialog.accept = Some(Box::new(accept));
}

/// Asks for a name.
pub fn prompt(
    a: &mut App,
    title: &str,
    text: &str,
    name: &str,
    action: &str,
    accept: impl FnMut(&mut App, String) + 'static,
) {
    open(a, "prompt", title, text, action);
    a.ui().global::<DialogState>().set_name(name.into());
    let mut accept = accept;
    a.dialog.accept = Some(Box::new(move |a| {
        let name = a.ui().global::<DialogState>().get_name().trim().to_string();
        if !name.is_empty() {
            accept(a, name);
        }
    }));
}

/// Shows the SQL for what is entered now.
pub fn edited(a: &mut App) {
    let ui = a.ui();
    let d = ui.global::<DialogState>();
    d.set_error(Default::default());
    let Some(preview) = &a.dialog.preview else { return };
    // What is missing is only an error when accepting.
    match preview(a) {
        Ok(sql) => {
            set_code(a, &sql.join(";\n"), DbKind::Sqlite);
            copies(a, &sql, a.dialog.kind);
        }
        Err(missing) => {
            set_code(a, &format!("-- {missing}"), DbKind::Sqlite);
            d.set_copy_text(Default::default());
        }
    }
}

/// A dialog whose fields make SQL that changes the structure.
pub fn structure(a: &mut App, conn: &str, preview: impl Fn(&App) -> Result<String, String> + 'static) {
    structure_all(a, conn, None, move |a| preview(a).map(|sql| vec![sql]));
}

/// The same for several statements, and for a table that must still be as it
/// was.
pub fn structure_all(
    a: &mut App,
    conn: &str,
    before: Option<TableInfo>,
    preview: impl Fn(&App) -> Result<Vec<String>, String> + 'static,
) {
    a.dialog.preview = Some(Box::new(preview));
    a.dialog.kind = a.kind(conn);
    let conn = conn.to_string();
    a.dialog.accept = Some(Box::new(move |a| {
        let Some(sql) = a.dialog.preview.as_ref().map(|p| p(a)) else { return };
        match sql {
            Ok(sql) => tree_ui::change_table(a, &conn, before.clone(), sql, |_| {}),
            Err(missing) => a.ui().global::<DialogState>().set_error(missing.into()),
        }
    }));
    edited(a);
}

// --- One value ---------------------------------------------------------------

/// The cell in the value dialog.
pub struct CellEdit {
    tab: i32,
    row: usize,
    col: usize,
    affinity: Affinity,
    /// The text the dialog started with.
    text: String,
    /// What Save writes or "Save to file" stores, if the text was not touched.
    value: Value,
    touched: bool,
    /// Counts the values shown: a preview may be late.
    shown: u32,
}

pub fn cell(a: &mut App) {
    let Some(tab) = a.current().map(|t| t.id) else { return };
    let Some(g) = table_ui::current_grid(a) else { return };
    let (row, col) = g.cursor;
    if row >= g.total() || col >= g.columns.len() {
        return;
    }
    let read_only = g.locked(row, col).is_some() || !g.editable();
    let column = &g.columns[col];
    let title =
        if column.detail.is_empty() { column.name.clone() } else { format!("{} · {}", column.name, column.detail) };
    let affinity = column.affinity;
    let value = g.value(row, col).cloned();
    let whole = match (&value, g.stored_row(row), g.table()) {
        (Some(Value::Big { .. }), Some((_, r)), Some(t)) => Some((t.query.table.clone(), r.clone())),
        _ => None,
    };
    open(a, "cell", &title, "", "OK");
    a.ui().global::<DialogState>().set_read_only(read_only);
    a.cell =
        Some(CellEdit { tab, row, col, affinity, text: String::new(), value: Value::Null, touched: false, shown: 0 });
    a.dialog.accept = Some(Box::new(accept_cell));
    let session = a.table_tab(tab).and_then(|t| t.session.clone());
    if let (Some((table, r)), Some(session)) = (whole, session) {
        let ui = a.ui();
        ui.global::<DialogState>().set_busy(true);
        a.spawn(async move { session.cell(&table, &r, col).await }, move |a, v| {
            if !a.cell.as_ref().is_some_and(|c| (c.tab, c.row, c.col) == (tab, row, col)) {
                return;
            }
            a.ui().global::<DialogState>().set_busy(false);
            match v {
                Ok(Some(v)) => show_value(a, v),
                Ok(None) => a.ui().global::<DialogState>().set_error("This row does not exist any more.".into()),
                Err(e) => a.ui().global::<DialogState>().set_error(e.message.into()),
            }
        });
    } else {
        show_value(a, value.unwrap_or(Value::Null));
    }
}

/// A longer text to read, which can be saved to a file.
pub fn report(a: &mut App, title: &str, text: &str, report: String) {
    open(a, "cell", title, "", "");
    let affinity = Affinity::Text;
    a.cell = Some(CellEdit {
        tab: -1,
        row: 0,
        col: 0,
        affinity,
        text: String::new(),
        value: Value::Null,
        touched: false,
        shown: 0,
    });
    a.ui().global::<DialogState>().set_read_only(true);
    show_value(a, Value::Text(report));
    a.ui().global::<DialogState>().set_text(text.into());
}

fn show_value(a: &mut App, value: Value) {
    const MAX_HEX: usize = 4096;
    let ui = a.ui();
    let d = ui.global::<DialogState>();
    let (text, info) = match &value {
        Value::Null => (String::new(), String::new()),
        Value::Blob(b) => {
            let mut lines = String::new();
            for (i, part) in b[..b.len().min(MAX_HEX)].chunks(16).enumerate() {
                let hex: String = part.iter().map(|x| format!("{x:02X} ")).collect();
                let chars: String =
                    part.iter().map(|&x| if (32..127).contains(&x) { x as char } else { '.' }).collect();
                lines.push_str(&format!("{:08X}  {hex:<48} {chars}\n", i * 16));
            }
            let more = if b.len() > MAX_HEX { format!(", the first {}", size(MAX_HEX)) } else { String::new() };
            (lines, format!("BLOB · {}{more}", size(b.len())))
        }
        Value::Big { len, .. } => (value.to_text().into_owned(), format!("The start of {}", size(*len))),
        v => {
            let t = v.to_text().into_owned();
            let info = if t.len() > 80 {
                format!("{} characters", thousands(t.chars().count() as u64))
            } else {
                String::new()
            };
            (t, info)
        }
    };
    d.set_text(info.into());
    d.set_is_null(value.is_null());
    d.set_is_blob(value.is_blob());
    // Only the start of a value must never be written back.
    if matches!(value, Value::Big { .. }) {
        d.set_read_only(true);
    }
    d.set_value(text.as_str().into());
    if let Some(c) = &mut a.cell {
        c.text = text;
        c.value = value;
        c.touched = false;
        c.shown += 1;
    }
    show_preview(a);
}

/// Shows the file that a BLOB holds, if it is one that can be shown.
fn show_preview(a: &mut App) {
    let ui = a.ui();
    let d = ui.global::<DialogState>();
    d.set_preview_kind(Default::default());
    d.set_preview_image(Default::default());
    d.set_preview_text(Default::default());
    let Some(CellEdit { value: Value::Blob(bytes), shown, .. }) = &a.cell else { return };
    let length = size(bytes.len());
    let Some(format) = preview::picture_format(bytes) else {
        if let Some((text, cut)) = preview::text(bytes) {
            d.set_preview_text(text.into());
            d.set_preview_info(format!("Text · {length}{}", if cut { ", the start" } else { "" }).into());
            d.set_preview_kind("text".into());
        }
        return;
    };
    let (bytes, dialog, shown) = (bytes.clone(), a.dialog_count, *shown);
    let work = async move { tokio::task::spawn_blocking(move || preview::picture(&bytes, format)).await };
    a.spawn(work, move |a, r| {
        if a.dialog_count != dialog || a.cell.as_ref().is_none_or(|c| c.shown != shown) {
            return;
        }
        // A broken picture stays as it is: bytes.
        let Ok(Ok(p)) = r else { return };
        let pixels = slint::SharedPixelBuffer::clone_from_slice(&p.pixels, p.shown.0, p.shown.1);
        let ui = a.ui();
        let d = ui.global::<DialogState>();
        d.set_preview_image(slint::Image::from_rgba8(pixels));
        d.set_preview_info(format!("{} · {} × {} · {length}", p.format, p.size.0, p.size.1).into());
        d.set_preview_kind("image".into());
    });
}

fn current_value(a: &App) -> Option<Value> {
    let c = a.cell.as_ref()?;
    let ui = a.ui();
    let d = ui.global::<DialogState>();
    let text = d.get_value();
    Some(if d.get_is_null() {
        Value::Null
    } else if text.as_str() == c.text && (!c.value.is_null() || !c.touched) {
        c.value.clone()
    } else {
        Value::parse(&text, c.affinity, Some(&c.value))
    })
}

fn accept_cell(a: &mut App) {
    if a.ui().global::<DialogState>().get_busy() {
        return;
    }
    let (Some(value), Some(c)) = (current_value(a), a.cell.take()) else { return };
    close(a);
    if let Some(g) = a.table_tab(c.tab).and_then(|t| t.grid.as_mut())
        && g.value(c.row, c.col) != Some(&value)
        && !(g.value(c.row, c.col).is_none() && value.is_null() && !c.touched)
        && !matches!((g.value(c.row, c.col), &value), (Some(Value::Big { .. }), v) if *v == c.value && !c.touched)
    {
        g.set(c.row, c.col, value);
    }
    table_ui::refresh(a, c.tab);
}

pub fn cell_touched(a: &mut App) {
    if let Some(c) = &mut a.cell {
        c.touched = true;
    }
}

pub fn set_null(a: &mut App) {
    show_value(a, Value::Null);
    cell_touched(a);
}

pub fn load_file(a: &mut App) {
    let dialog =
        rfd::AsyncFileDialog::new().set_parent(&a.ui().window().window_handle()).set_title("Load a value from a file");
    let read = async move {
        let f = dialog.pick_file().await?;
        Some(tokio::task::spawn_blocking(move || std::fs::read(f.path())).await)
    };
    a.spawn(read, |a, r| {
        let Some(affinity) = a.cell.as_ref().map(|c| c.affinity) else { return };
        match r {
            None => {}
            Some(Ok(Ok(bytes))) => {
                // Text files go into text columns as text.
                let value = match String::from_utf8(bytes) {
                    Ok(t) if affinity == Affinity::Text => Value::Text(t),
                    Ok(t) => Value::Blob(t.into_bytes()),
                    Err(e) => Value::Blob(e.into_bytes()),
                };
                show_value(a, value);
                cell_touched(a);
            }
            Some(Ok(Err(e))) => a.ui().global::<DialogState>().set_error(format!("Reading failed: {e}").into()),
            Some(Err(e)) => a.ui().global::<DialogState>().set_error(e.to_string().into()),
        }
    });
}

pub fn save_file(a: &mut App) {
    let bytes = match current_value(a) {
        Some(Value::Blob(b)) => b,
        Some(v) => v.to_text().into_owned().into_bytes(),
        None => return,
    };
    let dialog = rfd::AsyncFileDialog::new()
        .set_parent(&a.ui().window().window_handle())
        .set_title("Save the value to a file")
        .set_file_name(if a.ui().global::<DialogState>().get_is_blob() { "value.bin" } else { "value.txt" });
    let write = async move {
        let path: PathBuf = dialog.save_file().await?.path().into();
        Some(tokio::task::spawn_blocking(move || std::fs::write(&path, bytes)).await)
    };
    a.spawn(write, |a, r| {
        if let Some(Ok(Err(e))) = r {
            a.ui().global::<DialogState>().set_error(format!("Saving failed: {e}").into());
        }
    });
}

// --- History and saved queries -------------------------------------------------

pub fn queries(a: &mut App, tab: i32) {
    open(a, "queries", "Queries of this database", "", "Insert");
    let ui = a.ui();
    ui.global::<DialogState>().set_query_tab(tab);
    a.dialog.accept = Some(Box::new(|a| {
        let i = a.ui().global::<DialogState>().get_query_selected();
        let Some((_, sql)) = usize::try_from(i).ok().and_then(|i| a.queries.get(i)).cloned() else { return };
        close(a);
        query_ui::insert(a, &sql);
    }));
    find_queries(a);
}

fn history_key(a: &mut App) -> String {
    let conn = a.current().map(|t| t.conn.clone()).unwrap_or_default();
    query_ui::history_key(a, &conn)
}

pub fn find_queries(a: &mut App) {
    let key = history_key(a);
    let ui = a.ui();
    let d = ui.global::<DialogState>();
    let search = d.get_search().to_string();
    let one_line = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(120).collect::<String>();
    let Some(store) = &a.store else { return };
    let mut items = Vec::new();
    let mut found = Vec::new();
    if d.get_query_tab() == 0 {
        for h in store.history(&key, &search).unwrap_or_default() {
            let detail = if h.error.is_empty() {
                format!(
                    "{} · {} · {}",
                    h.time,
                    rows(h.rows as u64),
                    duration(std::time::Duration::from_millis(h.millis as u64))
                )
            } else {
                format!("{} · {}", h.time, one_line(&h.error))
            };
            items.push(QueryItem { title: one_line(&h.sql).into(), detail: detail.into(), error: !h.error.is_empty() });
            found.push((h.id, h.sql));
        }
    } else {
        for q in store.saved(&key, &search).unwrap_or_default() {
            items.push(QueryItem { title: q.name.into(), detail: one_line(&q.sql).into(), error: false });
            found.push((q.id, q.sql));
        }
    }
    a.queries = found;
    d.set_queries(ModelRc::new(VecModel::from(items)));
    pick_query(a, 0);
}

pub fn pick_query(a: &mut App, i: i32) {
    let ui = a.ui();
    let d = ui.global::<DialogState>();
    let sql = usize::try_from(i).ok().and_then(|i| a.queries.get(i)).map(|q| q.1.clone());
    d.set_query_selected(if sql.is_some() { i } else { -1 });
    set_code(a, &sql.unwrap_or_default(), DbKind::Sqlite);
}

pub fn delete_query(a: &mut App, i: i32) {
    if let (Some(q), Some(store)) = (usize::try_from(i).ok().and_then(|i| a.queries.get(i)), &a.store) {
        let _ = store.delete_saved(q.0);
    }
    find_queries(a);
}

pub fn clear_history(a: &mut App) {
    let key = history_key(a);
    if let Some(store) = &a.store {
        let _ = store.clear_history(&key);
    }
    find_queries(a);
}

/// The columns entered in the "New table" dialog.
pub fn new_columns(a: &App) -> Vec<dbm_core::ddl::NewColumn> {
    let columns = a.ui().global::<DialogState>().get_columns();
    columns
        .iter()
        .map(|c| dbm_core::ddl::NewColumn {
            name: c.name.into(),
            type_name: c.r#type.into(),
            key: c.key,
            not_null: c.not_null,
            unique: c.unique,
            default: c.default.into(),
        })
        .collect()
}
