//! A tab with the SQL editor and its results.

use crate::editor_ui::{Pane, draw};
use crate::grid::Grid;
use crate::state::*;
use crate::*;
use dbm_core::Value;
use dbm_core::editor::Motion;
use dbm_core::sql::split::{Warning, add_semicolons, script};
use dbm_drivers::{ScriptOutcome, Session};
use slint::{ModelRc, VecModel};
use std::ops::Range;
use std::sync::Arc;
use std::time::Instant;

pub struct ResultSet {
    pub title: String,
    /// None for the messages.
    pub grid: Option<Grid>,
    pub message: String,
    pub error: bool,
    pub note: String,
    /// The query, to export all of its rows.
    pub sql: Option<String>,
}

pub struct QueryTab {
    pub pane: Pane,
    pub session: Option<Arc<dyn Session>>,
    pub running: bool,
    pub in_transaction: bool,
    results: Vec<ResultSet>,
    active: usize,
    joined: bool,
    /// Part of the text that ran last.
    ran: Range<usize>,
    saved_as: String,
}

impl QueryTab {
    pub fn grid(&mut self) -> Option<&mut Grid> {
        self.results.get_mut(self.active)?.grid.as_mut()
    }
}

pub fn open(a: &mut App, conn: &str, title: Option<String>, sql: &str) {
    let title = title.unwrap_or_else(|| {
        let taken = |n: &i32| a.tabs.iter().any(|t| t.title == format!("Query {n}"));
        let n = (1..).find(|n| !taken(n)).unwrap_or(1);
        format!("Query {n}")
    });
    let mut pane = Pane::new(sql);
    pane.editor.go(Motion::End, false);
    let tab = QueryTab {
        pane,
        session: None,
        running: false,
        in_transaction: false,
        results: Vec::new(),
        active: 0,
        joined: false,
        ran: 0..0,
        saved_as: String::new(),
    };
    tabs::add(a, conn, title, Page::Query(Box::new(tab)));
}

/// A new query for the database that is selected or used now.
pub fn new(a: &mut App) {
    let current = a.current().map(|t| t.conn.clone());
    let selected = tree_ui::selected(a).map(|n| n.conn().to_string());
    let first = || a.connections.connections.first().map(|c| c.id.clone());
    let conn = current.or(selected).or_else(first).unwrap_or_default();
    open(a, &conn, None, "");
}

// --- Showing ---------------------------------------------------------------------

/// The databases a query can use: id and name.
fn choices(a: &App) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for c in &a.connections.connections {
        let databases = a.conns.get(&c.id).map(|s| s.databases.as_slice()).unwrap_or_default();
        if !c.is_whole_server() || databases.is_empty() {
            out.push((c.id.clone(), tree_ui::label(a, &c.id)));
        }
        if c.is_whole_server() {
            out.extend(databases.iter().map(|d| (format!("{}/{}", c.id, d.name), format!("{} · {}", d.name, c.name))));
        }
    }
    // The tab's own one, while its server is not open.
    if let Some(id) = a.active.and_then(|i| a.tabs.get(i)).map(|t| t.conn.clone())
        && !out.iter().any(|c| c.0 == id)
        && a.connections.resolve(&id).is_some()
    {
        let name = tree_ui::label(a, &id);
        out.push((id, name));
    }
    out
}

pub fn show_connections(a: &mut App) {
    let ui = a.ui();
    let state = ui.global::<QueryState>();
    let choices = choices(a);
    let names: Vec<slint::SharedString> = choices.iter().map(|c| c.1.as_str().into()).collect();
    let conn = a.current().map(|t| t.conn.clone());
    let index = choices.iter().position(|c| Some(&c.0) == conn.as_ref());
    if !slint::Model::iter(&state.get_connections()).eq(names.iter().cloned()) {
        state.set_connections(ModelRc::new(VecModel::from(names)));
    }
    state.set_connection(index.map_or(-1, |i| i as i32));
}

pub fn show(a: &mut App, id: i32) {
    show_connections(a);
    let ui = a.ui();
    let state = ui.global::<QueryState>();
    let grid = ui.global::<GridState>();
    let Some(q) = a.query_tab(id) else { return };
    let titles: Vec<ResultTab> =
        q.results.iter().map(|r| ResultTab { title: r.title.as_str().into(), error: r.error }).collect();
    state.set_results(ModelRc::new(VecModel::from(titles)));
    state.set_active(q.active as i32);
    state.set_running(q.running);
    state.set_in_transaction(q.in_transaction);
    let result = q.results.get(q.active);
    state.set_message(result.map(|r| r.message.as_str().into()).unwrap_or_default());
    state.set_message_error(result.is_some_and(|r| r.error));
    let note = result.map(|r| r.note.clone()).unwrap_or_default();
    state.set_can_add_semicolons(q.joined && result.is_some_and(|r| r.error));
    grid.set_filters(false);
    grid.set_sortable(false);
    grid.set_loading(false);
    let empty = result.and_then(|r| r.grid.as_ref()).is_some_and(|g| g.total() == 0);
    grid.set_message(if empty { "No rows".into() } else { Default::default() });
    grid.set_message_error(false);
    table_ui::draw(a);
    draw(a);
    tabs::status(a, note);
}

fn editor(a: &mut App) -> Option<&mut QueryTab> {
    match &mut a.current()?.page {
        Page::Query(q) => Some(q),
        _ => None,
    }
}

/// Puts a query from the history into the tab, or into a new one.
pub fn insert(a: &mut App, sql: &str) {
    match editor(a) {
        Some(q) => {
            if q.pane.editor.text().trim().is_empty() {
                q.pane.editor.select_all();
            } else {
                let end = q.pane.editor.text().len();
                q.pane.editor.select(end..end);
                q.pane.editor.insert("\n\n");
            }
            let start = q.pane.editor.selection().start;
            q.pane.editor.insert(sql);
            // Selected, so that Run runs just this.
            let end = q.pane.editor.cursor();
            q.pane.editor.select(start..end);
            q.pane.show_cursor();
            draw(a);
        }
        None => {
            let conn = a.current().map(|t| t.conn.clone()).unwrap_or_default();
            open(a, &conn, None, sql);
        }
    }
}

// --- Running -------------------------------------------------------------------------

pub fn history_key(a: &App, conn: &str) -> String {
    a.connection(conn).key()
}

pub fn pick_connection(a: &mut App, index: i32) {
    let Some((conn, _)) = usize::try_from(index).ok().and_then(|i| choices(a).into_iter().nth(i)) else { return };
    let Some(tab) = a.current() else { return };
    if tab.conn == conn {
        return;
    }
    let id = tab.id;
    let Page::Query(q) = &mut tab.page else { return };
    let go = move |a: &mut App| {
        if let Some(t) = a.tab(id) {
            t.conn = conn.clone();
            if let Page::Query(q) = &mut t.page {
                q.session = None;
                q.in_transaction = false;
                // Another database may colour the text differently.
                q.pane.recolour();
            }
        }
        tree_ui::connect(a, &conn, false);
        tabs::show(a);
    };
    if q.in_transaction {
        let text = "This tab has an open transaction. Its changes are taken back when you go on.";
        dialogs::confirm(a, "Change the database?", text, "", "Go on", true, go);
        show_connections(a);
    } else {
        go(a);
    }
}

pub fn run(a: &mut App) {
    let Some(tab) = a.current() else { return };
    let (id, conn) = (tab.id, tab.conn.clone());
    let kind = a.kind(&conn);
    let Some(q) = editor(a).filter(|q| !q.running) else { return };
    let part = q.pane.part();
    let sql = q.pane.editor.text()[part.clone()].to_string();
    let statements = script(&sql, kind);
    if statements.is_empty() {
        return a.notice("There is nothing to run.", false);
    }
    if a.connections.resolve(&conn).is_none() {
        let home = a.current().map(|t| t.home.clone()).filter(|h| !h.is_empty());
        return a.notice(
            match home {
                Some(h) => format!("Connect to {h} first (Ctrl+O), or choose another database."),
                None => "Choose a database for this query first.".into(),
            },
            true,
        );
    }
    let risky: Vec<(String, String)> = statements
        .iter()
        .filter_map(|s| {
            let what = match s.warning.as_ref()? {
                Warning::NoWhere(verb) => format!("{verb} without WHERE changes every row."),
                Warning::Drop => "DROP cannot be undone.".to_string(),
            };
            Some((what, sql[s.range.clone()].to_string()))
        })
        .collect();
    if a.settings.confirm_dangerous && !risky.is_empty() {
        let mut why: Vec<String> = risky.iter().map(|r| r.0.clone()).collect();
        why.dedup();
        let list = risky.into_iter().map(|r| r.1).collect::<Vec<_>>().join(";\n");
        let go = move |a: &mut App| start(a, id, part, sql);
        let title = format!("Run this in {}?", tree_ui::label(a, &conn));
        dialogs::confirm(a, &title, &why.join(" "), &list, "Run", true, go);
    } else {
        start(a, id, part, sql);
    }
}

fn start(a: &mut App, id: i32, part: Range<usize>, sql: String) {
    let limit = a.settings.result_limit;
    let Some(conn) = a.tab(id).map(|t| t.conn.clone()) else { return };
    let info = a.connection(&conn);
    let Some(q) = a.query_tab(id) else { return };
    q.running = true;
    q.results.clear();
    q.active = 0;
    q.pane.error_at = None;
    q.joined = false;
    q.ran = part;
    let session = q.session.clone();
    let text = sql.clone();
    let start = Instant::now();
    let work = async move {
        let s = match session {
            Some(s) => s,
            None => dbm_drivers::connect(&info).await?,
        };
        // Stop needs the session while the script runs.
        let running = s.clone();
        let _ = slint::invoke_from_event_loop(move || {
            with(|a| {
                if let Some(q) = a.query_tab(id) {
                    q.session = Some(running);
                }
            })
        });
        let r = s.run(text, limit).await?;
        Ok::<_, dbm_drivers::DbError>(r)
    };
    a.spawn(work, move |a, r| finished(a, id, &conn, &sql, start, r));
    show(a, id);
}

fn finished(a: &mut App, id: i32, conn: &str, sql: &str, start: Instant, r: dbm_drivers::Result<ScriptOutcome>) {
    let elapsed = start.elapsed();
    let kind = a.kind(conn);
    let r = r.unwrap_or_else(|e| ScriptOutcome {
        outcomes: vec![dbm_drivers::Outcome { error: Some(e), ..Default::default() }],
        ..Default::default()
    });
    let error = r.outcomes.iter().find_map(|o| o.error.clone());
    // USE went to another database; the tab goes along.
    let info = a.connection(conn);
    if let Some(database) = r.database.filter(|d| info.kind.is_server() && *d != info.database) {
        let server = server_of(conn);
        let whole = a.connections.get(server).is_some_and(|c| c.is_whole_server());
        if let Some(t) = a.tab(id).filter(|_| whole) {
            t.conn = format!("{server}/{database}");
            tabs::bar(a);
        }
    }
    let stopped = error.as_ref().is_some_and(|e| e.cancelled);
    let failed = error.is_some() && !stopped;
    let count: u64 = r.outcomes.iter().map(|o| o.affected.unwrap_or(o.rows.len() as u64)).sum();
    if let Some(store) = &a.store {
        let message = error.as_ref().map(|e| e.message.clone()).unwrap_or_default();
        let key = history_key(a, conn);
        if let Err(e) = store.add(&key, sql.trim(), elapsed.as_millis() as i64, count as i64, &message) {
            tracing::warn!("history: {e}");
        }
    }
    let changed = r.outcomes.iter().any(|o| !o.reads_only && o.affected.is_none() && o.error.is_none());
    let joined = script(sql, kind).iter().any(|s| s.joined);
    let Some(q) = a.query_tab(id) else { return };
    q.running = false;
    q.in_transaction = r.in_transaction;
    let mut messages = Vec::new();
    for o in r.outcomes {
        let text = sql.get(o.range.clone()).unwrap_or_default();
        let time = duration(o.elapsed);
        if let Some(e) = &o.error {
            messages.push(e.message.clone());
            q.joined = joined && !e.cancelled;
            q.pane.error_at = q
                .pane
                .error_at
                .or(failed.then(|| (q.ran.start + e.offset.unwrap_or(o.range.start), q.pane.editor.version)));
        } else if let Some(note) = &o.note {
            messages.push(format!("{note} · {time}"));
        } else if o.columns.is_empty() {
            let what: String = text.split_whitespace().take(3).collect::<Vec<_>>().join(" ");
            let effect = o.affected.map_or("done".to_string(), |n| format!("{} changed", rows(n)));
            messages.push(format!("{what} …  {effect} · {time}"));
        } else {
            let n = q.results.len() + 1;
            let more = if o.truncated { "the first " } else { "" };
            q.results.push(ResultSet {
                title: format!("Result {n}"),
                note: format!("{more}{} · {time}", rows(o.rows.len() as u64)),
                grid: Some(Grid::of_result(&o.columns, o.rows)),
                message: String::new(),
                error: false,
                sql: o.reads_only.then(|| text.to_string()),
            });
        }
    }
    if !messages.is_empty() {
        q.results.push(ResultSet {
            title: if failed { "Error" } else { "Messages" }.into(),
            grid: None,
            message: messages.join("\n"),
            error: failed,
            note: duration(elapsed),
            sql: None,
        });
    }
    if let Some(e) = &error {
        q.active = q.results.len() - 1;
        if let (Some(_), Some((at, _))) = (e.offset, q.pane.error_at) {
            q.pane.editor.move_to(at, false);
            q.pane.show_cursor();
        }
    }
    if changed {
        tree_ui::reload(a, conn);
    }
    if a.is_current(id) {
        show(a, id);
    }
}

/// COMMIT or ROLLBACK by button; the results stay.
pub fn end_transaction(a: &mut App, keep: bool) {
    let Some(id) = a.current().map(|t| t.id) else { return };
    let Some(q) = editor(a).filter(|q| !q.running) else { return };
    let Some(session) = q.session.clone() else { return };
    q.running = true;
    let sql = if keep { "COMMIT" } else { "ROLLBACK" };
    let work = async move { session.run(sql.into(), 1).await };
    a.spawn(work, move |a, r: dbm_drivers::Result<ScriptOutcome>| {
        let Some(q) = a.query_tab(id) else { return };
        q.running = false;
        let error = match r {
            Ok(r) => {
                q.in_transaction = r.in_transaction;
                r.outcomes.into_iter().find_map(|o| o.error)
            }
            Err(e) => Some(e),
        };
        match error {
            Some(e) => a.notice(e.message, true),
            None => a.notice(if keep { "Changes committed" } else { "Changes taken back" }, false),
        }
        if a.is_current(id) {
            show(a, id);
        }
    });
    show(a, id);
}

pub fn stop(a: &mut App) {
    if let Some(q) = editor(a).filter(|q| q.running)
        && let Some(s) = &q.session
    {
        s.cancel();
    }
}

pub fn semicolons_and_run(a: &mut App) {
    let Some(conn) = a.current().map(|t| t.conn.clone()) else { return };
    let kind = a.kind(&conn);
    let Some(q) = editor(a) else { return };
    let part = q.pane.part();
    let whole = part.len() == q.pane.editor.text().len();
    let sql = add_semicolons(&q.pane.editor.text()[part.clone()], kind);
    q.pane.editor.replace(part.clone(), &sql);
    if !whole {
        q.pane.editor.select(part.start..part.start + sql.len());
    }
    run(a);
}

pub fn activate(a: &mut App, index: i32) {
    let Some(id) = a.current().map(|t| t.id) else { return };
    if let Some(q) = editor(a)
        && let Ok(i) = usize::try_from(index)
        && i < q.results.len()
    {
        q.active = i;
        show(a, id);
    }
}

pub fn save(a: &mut App) {
    let Some(q) = editor(a) else { return };
    let sql = q.pane.editor.text()[q.pane.part()].trim().to_string();
    if sql.is_empty() {
        return a.notice("There is no query to save.", false);
    }
    let name = q.saved_as.clone();
    let text = "Saved queries are under History. An existing query with this name is replaced.";
    dialogs::prompt(a, "Save query", text, &name, "Save", move |a, name| {
        let Some(conn) = a.current().map(|t| t.conn.clone()) else { return };
        let key = history_key(a, &conn);
        let result = a.store.as_ref().map(|s| s.save_query(&key, &name, &sql));
        dialogs::close(a);
        match result {
            Some(Ok(())) => {
                if let Some(t) = a.current() {
                    t.title = name.clone();
                    if let Page::Query(q) = &mut t.page {
                        q.saved_as = name.clone();
                    }
                }
                tabs::bar(a);
                a.notice(format!("Saved as {name}"), false);
            }
            Some(Err(e)) => a.error(format!("Saving failed: {e}")),
            None => a.error("Saving failed: the data folder cannot be written."),
        }
    });
}

/// The active result for an export: its query, or the rows themselves.
#[allow(clippy::type_complexity)]
pub fn result_to_export(a: &mut App) -> Option<(Option<(Arc<dyn Session>, String)>, Vec<String>, Vec<Vec<Value>>)> {
    let q = editor(a)?;
    let r = q.results.get(q.active)?;
    let grid = r.grid.as_ref()?;
    let names = grid.columns.iter().map(|c| c.name.clone()).collect();
    if let (Some(s), Some(sql)) = (&q.session, &r.sql) {
        return Some((Some((s.clone(), sql.clone())), names, Vec::new()));
    }
    let grid::Source::Rows(rows) = &grid.source else { return None };
    Some((None, names, rows.clone()))
}
