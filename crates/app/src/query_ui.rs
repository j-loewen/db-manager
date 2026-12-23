//! A tab with the SQL editor and its results.

use crate::grid::Grid;
use crate::state::*;
use crate::*;
use dbm_core::Value;
use dbm_core::editor::{Editor, Motion};
use dbm_core::sql::split::{Warning, add_semicolons, script};
use dbm_core::sql::token::{Token, tokenize};
use dbm_core::sql::{format::format, minimize::minimize};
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

#[derive(Default)]
struct Colours {
    version: Option<u64>,
    spans: Vec<(Range<usize>, i32)>,
    columns: usize,
}

pub struct QueryTab {
    pub editor: Editor,
    first_line: usize,
    first_column: usize,
    colours: Colours,
    pub session: Option<Arc<dyn Session>>,
    pub running: bool,
    pub in_transaction: bool,
    results: Vec<ResultSet>,
    active: usize,
    /// Byte of the last error, while the text is as it was.
    error_at: Option<(usize, u64)>,
    joined: bool,
    /// Part of the text that ran last.
    ran: Range<usize>,
    saved_as: String,
}

/// Cell size and visible part of the editor, the same for every tab.
#[derive(Clone, Copy)]
struct View {
    lines: usize,
    columns: usize,
}

thread_local! {
    static VIEW: std::cell::Cell<View> = const { std::cell::Cell::new(View { lines: 10, columns: 80 }) };
    /// Time, place and number of quick clicks at the same place.
    static CLICKS: std::cell::Cell<Option<(Instant, usize, u32)>> = const { std::cell::Cell::new(None) };
}

impl QueryTab {
    pub fn grid(&mut self) -> Option<&mut Grid> {
        self.results.get_mut(self.active)?.grid.as_mut()
    }

    fn clamp(&mut self) {
        let v = VIEW.get();
        self.first_line = self.first_line.min(self.editor.line_count().saturating_sub(v.lines.max(1)));
        self.first_column = self.first_column.min((self.colours.columns + 4).saturating_sub(v.columns));
    }

    fn show_cursor(&mut self) {
        let v = VIEW.get();
        let (line, col) = self.editor.place(self.editor.cursor());
        self.first_line = self.first_line.min(line).max((line + 1).saturating_sub(v.lines));
        if col < self.first_column {
            self.first_column = col.saturating_sub(4);
        } else if col >= self.first_column + v.columns {
            self.first_column = col + 4 - v.columns.min(col);
        }
    }

    /// What Run, Format and Minimize work on.
    fn part(&self) -> Range<usize> {
        let s = self.editor.selection();
        if self.editor.text()[s.clone()].trim().is_empty() { 0..self.editor.text().len() } else { s }
    }
}

pub fn open(a: &mut App, conn: &str, title: Option<String>, sql: &str) {
    let title = title.unwrap_or_else(|| {
        let taken = |n: &i32| a.tabs.iter().any(|t| t.title == format!("Query {n}"));
        let n = (1..).find(|n| !taken(n)).unwrap_or(1);
        format!("Query {n}")
    });
    let mut editor = Editor::new(sql);
    editor.go(Motion::End, false);
    let tab = QueryTab {
        editor,
        first_line: 0,
        first_column: 0,
        colours: Colours::default(),
        session: None,
        running: false,
        in_transaction: false,
        results: Vec::new(),
        active: 0,
        error_at: None,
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
    state.set_note(result.map(|r| r.note.as_str().into()).unwrap_or_default());
    state.set_can_add_semicolons(q.joined && result.is_some_and(|r| r.error));
    grid.set_filters(false);
    grid.set_sortable(false);
    grid.set_loading(false);
    let empty = result.and_then(|r| r.grid.as_ref()).is_some_and(|g| g.total() == 0);
    grid.set_message(if empty { "No rows".into() } else { Default::default() });
    grid.set_message_error(false);
    table_ui::draw(a);
    draw(a);
    tabs::status(a, String::new());
}

/// Draws the editor of the active tab.
pub fn draw(a: &mut App) {
    let Some(tab) = a.current() else { return };
    let conn = tab.conn.clone();
    let kind = a.kind(&conn);
    let ui = a.ui();
    let state = ui.global::<EditorState>();
    let Some(Page::Query(q)) = a.current().map(|t| &mut t.page) else { return };
    if q.colours.version != Some(q.editor.version) {
        q.colours = Colours {
            version: Some(q.editor.version),
            spans: code::colours(q.editor.text(), kind),
            columns: q.editor.columns(0..q.editor.line_count()),
        };
    }
    q.clamp();
    let v = VIEW.get();
    let count = q.editor.line_count();
    let visible = q.first_line..(q.first_line + v.lines + 1).min(count);
    let lines = code::lines(&q.editor, &q.colours.spans, visible.clone(), true);
    state.set_lines(ModelRc::new(VecModel::from(lines)));
    state.set_marks(ModelRc::new(VecModel::from(code::marks(&q.editor, visible.clone()))));
    let (line, column) = q.editor.place(q.editor.cursor());
    state.set_cursor_line(if visible.contains(&line) { (line - q.first_line) as i32 } else { -1 });
    state.set_cursor_column(column as i32);
    state.set_first_line(q.first_line as i32);
    state.set_line_count(count as i32);
    state.set_page_lines(v.lines as i32);
    state.set_first_column(q.first_column as i32);
    state.set_column_count(q.colours.columns as i32 + 4);
    state.set_page_columns(v.columns as i32);
    state.set_gutter(count.max(10).ilog10() as i32 + 5);
    state.set_has_selection(!q.editor.selection().is_empty());
    state.set_can_undo(q.editor.can_undo());
    let error = q.error_at.filter(|e| e.1 == q.editor.version).map(|e| q.editor.line_at(e.0));
    state.set_error_line(error.filter(|l| visible.contains(l)).map_or(-1, |l| (l - q.first_line) as i32));
}

fn editor(a: &mut App) -> Option<&mut QueryTab> {
    match &mut a.current()?.page {
        Page::Query(q) => Some(q),
        _ => None,
    }
}

// --- Editor input ------------------------------------------------------------------

pub fn resized(a: &mut App, cell: f32, line: f32, width: f32, height: f32) {
    if cell > 0.0 && line > 0.0 {
        VIEW.set(View { lines: ((height / line) as usize).max(1), columns: ((width / cell) as usize).max(1) });
        draw(a);
    }
}

pub fn scroll(a: &mut App, to: impl FnOnce(usize, usize) -> (usize, usize)) {
    if let Some(q) = editor(a) {
        (q.first_line, q.first_column) = to(q.first_line, q.first_column);
        draw(a);
    }
}

pub fn pointer(a: &mut App, what: &str, column: f32, line: i32, shift: bool) {
    let Some(q) = editor(a) else { return };
    let line = (q.first_line as i64 + i64::from(line)).clamp(0, q.editor.line_count() as i64 - 1) as usize;
    let at = q.editor.offset(line, column);
    match what {
        "move" => {
            q.editor.move_to(at, true);
            q.show_cursor();
        }
        "right" => {
            if !q.editor.selection().contains(&at) {
                q.editor.move_to(at, false);
            }
        }
        _ => {
            let now = Instant::now();
            let quick = CLICKS.get().filter(|c| now.duration_since(c.0).as_millis() < 400 && c.1 == at);
            let n = quick.map_or(1, |c| c.2 % 3 + 1);
            CLICKS.set(Some((now, at, n)));
            match n {
                1 => q.editor.move_to(at, shift),
                2 => q.editor.select(q.editor.word_at(at)),
                _ => {
                    let l = q.editor.line(line);
                    q.editor.select(l.start..(l.end + 1).min(q.editor.text().len()));
                }
            }
        }
    }
    draw(a);
}

pub fn key(a: &mut App, text: &str, control: bool, shift: bool, alt: bool) -> bool {
    use slint::platform::Key;
    let Some(c) = text.chars().next() else { return false };
    let is = |k: Key| c == char::from(k);
    if control && !alt {
        let action = match c.to_ascii_lowercase() {
            'c' => "copy",
            'x' => "cut",
            'v' => "paste",
            'a' => "all",
            'z' if shift => "redo",
            'z' => "undo",
            'y' => "redo",
            '/' | '#' => "comment",
            '\n' => "run",
            _ => "",
        };
        if !action.is_empty() {
            self::action(a, action);
            return true;
        }
    }
    let page = VIEW.get().lines.saturating_sub(1).max(1);
    let Some(q) = editor(a) else { return false };
    let e = &mut q.editor;
    let motion = if is(Key::LeftArrow) {
        Some(if control { Motion::WordLeft } else { Motion::Left })
    } else if is(Key::RightArrow) {
        Some(if control { Motion::WordRight } else { Motion::Right })
    } else if is(Key::UpArrow) && control {
        q.first_line = q.first_line.saturating_sub(1);
        draw(a);
        return true;
    } else if is(Key::DownArrow) && control {
        q.first_line += 1;
        draw(a);
        return true;
    } else if is(Key::UpArrow) {
        Some(Motion::Up(1))
    } else if is(Key::DownArrow) {
        Some(Motion::Down(1))
    } else if is(Key::PageUp) && !control {
        Some(Motion::Up(page))
    } else if is(Key::PageDown) && !control {
        Some(Motion::Down(page))
    } else if is(Key::Home) {
        Some(if control { Motion::Start } else { Motion::LineStart })
    } else if is(Key::End) {
        Some(if control { Motion::End } else { Motion::LineEnd })
    } else {
        None
    };
    if let Some(m) = motion {
        e.go(m, shift);
    } else if is(Key::Backspace) {
        e.delete(if control { Motion::WordLeft } else { Motion::Left });
    } else if is(Key::Delete) {
        e.delete(if control { Motion::WordRight } else { Motion::Right });
    } else if is(Key::Backtab) || (is(Key::Tab) && shift) {
        e.outdent();
    } else if is(Key::Tab) && !control {
        e.indent();
    } else if c == '\n' && !alt {
        e.new_line();
    } else if control || alt || c.is_control() || ('\u{e000}'..='\u{f8ff}').contains(&c) {
        return false;
    } else {
        e.insert(text);
    }
    q.show_cursor();
    draw(a);
    true
}

pub fn action(a: &mut App, what: &str) {
    match what {
        "run" => return run(a),
        "format" => return rewrite(a, true),
        "minimize" => return rewrite(a, false),
        "paste" => {
            if let Some(t) = a.paste()
                && let Some(q) = editor(a)
            {
                q.editor.insert(&t);
            }
        }
        "copy" | "cut" => {
            let Some(q) = editor(a) else { return };
            if q.editor.selection().is_empty() {
                // Without a selection: the whole line.
                let l = q.editor.line(q.editor.line_at(q.editor.cursor()));
                q.editor.select(l.start..(l.end + 1).min(q.editor.text().len()));
            }
            let text = q.editor.selected().to_string();
            if what == "cut" {
                q.editor.insert("");
            }
            if !text.is_empty() {
                a.copy(text.replace('\n', if cfg!(windows) { "\r\n" } else { "\n" }));
            }
        }
        _ => {
            let Some(q) = editor(a) else { return };
            match what {
                "all" => q.editor.select_all(),
                "undo" => q.editor.undo(),
                "redo" => q.editor.redo(),
                "comment" => q.editor.toggle_comment(),
                _ => {}
            }
        }
    }
    if let Some(q) = editor(a)
        && what != "all"
    {
        q.show_cursor();
    }
    draw(a);
}

/// Formats or minimizes the selection or everything.
pub fn rewrite(a: &mut App, pretty: bool) {
    let Some(conn) = a.current().map(|t| t.conn.clone()) else { return };
    let kind = a.kind(&conn);
    let options = a.settings.format.clone();
    let Some(q) = editor(a) else { return };
    let part = q.part();
    let whole = part.len() == q.editor.text().len();
    let old = q.editor.text()[part.clone()].to_string();
    let new = match if pretty { format(&old, kind, &options) } else { minimize(&old, kind) } {
        Ok(new) => new,
        Err(why) => return a.notice(why.to_string(), true),
    };
    if new == old {
        return;
    }
    // The cursor stays after the same word.
    let ends = |sql: &str| -> Vec<usize> {
        tokenize(sql, kind).iter().filter(|t: &&Token| t.is_code()).map(|t| t.end).collect()
    };
    let cursor = q.editor.cursor().saturating_sub(part.start);
    let before = ends(&old).iter().filter(|e| **e <= cursor).count();
    let place = before.checked_sub(1).and_then(|n| ends(&new).get(n).copied()).unwrap_or(0);
    q.editor.replace(part.clone(), &new);
    if whole {
        q.editor.move_to(part.start + place, false);
    } else {
        q.editor.select(part.start..part.start + new.len());
    }
    q.show_cursor();
    draw(a);
    tabs::focus(a);
}

/// Puts a query from the history into the tab, or into a new one.
pub fn insert(a: &mut App, sql: &str) {
    match editor(a) {
        Some(q) => {
            if q.editor.text().trim().is_empty() {
                q.editor.select_all();
            } else {
                let end = q.editor.text().len();
                q.editor.select(end..end);
                q.editor.insert("\n\n");
            }
            let start = q.editor.selection().start;
            q.editor.insert(sql);
            // Selected, so that Run runs just this.
            let end = q.editor.cursor();
            q.editor.select(start..end);
            q.show_cursor();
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
                q.colours.version = None;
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
    let part = q.part();
    let sql = q.editor.text()[part.clone()].to_string();
    let statements = script(&sql, kind);
    if statements.is_empty() {
        return a.notice("There is nothing to run.", false);
    }
    if a.connections.resolve(&conn).is_none() {
        return a.notice("Choose a database for this query first.", true);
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
    q.error_at = None;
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
            q.error_at =
                q.error_at.or(failed.then(|| (q.ran.start + e.offset.unwrap_or(o.range.start), q.editor.version)));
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
        if let (Some(_), Some((at, _))) = (e.offset, q.error_at) {
            q.editor.move_to(at, false);
            q.show_cursor();
        }
    }
    if changed {
        tree_ui::reload(a, conn);
    }
    if a.is_current(id) {
        show(a, id);
    }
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
    let part = q.part();
    let whole = part.len() == q.editor.text().len();
    let sql = add_semicolons(&q.editor.text()[part.clone()], kind);
    q.editor.replace(part.clone(), &sql);
    if !whole {
        q.editor.select(part.start..part.start + sql.len());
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
    let sql = q.editor.text()[q.part()].trim().to_string();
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
