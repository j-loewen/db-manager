//! A tab with the rows of a table: reading, filtering, editing, saving.
//! The grid itself is shared with query results.

use crate::grid::{At, Column, Grid, Source, TableRows};
use crate::state::*;
use crate::*;
use dbm_core::Value;
use dbm_core::edits::{NewRow, Origin, RowKey};
use dbm_core::export::tab_separated;
use dbm_core::filter::Filter;
use dbm_core::query::TableQuery;
use dbm_core::schema::{ObjectKind, TableInfo};
use dbm_drivers::Session;
use slint::ModelRc;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub struct TableTab {
    pub name: String,
    pub is_view: bool,
    pub session: Option<Arc<dyn Session>>,
    /// Counts rows beside the reading.
    counter: Option<Arc<dyn Session>>,
    pub grid: Option<Grid>,
    /// Was read, or is being read.
    pub started: bool,
    pub filters: Vec<String>,
    pub show_filters: bool,
    pub error: String,
    pub loading: bool,
    pub saving: bool,
    pub elapsed: Duration,
}

impl TableTab {
    pub fn changes(&self) -> usize {
        self.grid.as_ref().and_then(Grid::table).map_or(0, |t| t.edits.count())
    }

    fn rows(&mut self) -> Option<&mut TableRows> {
        self.grid.as_mut()?.table_mut()
    }
}

pub fn open(a: &mut App, conn: &str, name: &str) {
    let same = |t: &Tab| t.conn == conn && matches!(&t.page, Page::Table(t) if t.name.eq_ignore_ascii_case(name));
    if let Some(i) = a.tabs.iter().position(same) {
        return tabs::activate(a, i);
    }
    let is_view = a.conns.get(conn).is_some_and(|c| {
        c.objects.iter().any(|o| o.kind == ObjectKind::View && o.full_name().eq_ignore_ascii_case(name))
    });
    let tab = TableTab {
        name: name.into(),
        is_view,
        session: None,
        counter: None,
        grid: None,
        started: false,
        filters: Vec::new(),
        show_filters: false,
        error: String::new(),
        loading: true,
        saving: false,
        elapsed: Duration::ZERO,
    };
    tabs::add(a, conn, name.into(), Page::Table(Box::new(tab)));
}

/// Reads the table's structure and its first rows.
pub fn load(a: &mut App, id: i32) {
    let Some(conn) = a.tab(id).map(|t| t.conn.clone()) else { return };
    let info = a.connection(&conn);
    let Some(t) = a.table_tab(id) else { return };
    t.loading = true;
    t.started = true;
    let (name, session) = (t.name.clone(), t.session.clone());
    a.spawn(
        async move {
            let start = Instant::now();
            let s = match session {
                Some(s) => s,
                None => dbm_drivers::connect(&info).await?,
            };
            let table = Arc::new(s.table(&name).await?);
            let rows = s.page(&TableQuery::all(table.clone()), 0, grid::PAGE as u32).await?;
            Ok::<_, dbm_drivers::DbError>((s, table, rows, start.elapsed()))
        },
        move |a, r| {
            let Some(t) = a.table_tab(id) else { return };
            t.loading = false;
            match r {
                Ok((session, table, rows, elapsed)) => {
                    t.elapsed = elapsed;
                    let read_only = match table.editable() {
                        Err(why) => Some(why.to_string()),
                        Ok(()) if session.capabilities().read_only => Some("The database is open read-only.".into()),
                        Ok(()) => None,
                    };
                    t.session = Some(session);
                    t.error.clear();
                    t.is_view = table.kind == ObjectKind::View;
                    t.name = table.full_name();
                    let mut source = TableRows::new(TableQuery::all(table.clone()), read_only);
                    // A reload keeps the generation counting.
                    source.generation = t.rows().map_or(0, |r| r.generation + 1);
                    source.add_page(0, rows, 0);
                    let grid = Grid::new(columns(&table), Source::Table(Box::new(source)));
                    t.filters = vec![String::new(); table.columns.len()];
                    t.grid = Some(grid);
                    count(a, id);
                }
                Err(e) => {
                    t.error = e.message;
                    t.grid = None;
                }
            }
            refresh(a, id);
        },
    );
    refresh(a, id);
}

fn columns(table: &TableInfo) -> Vec<Column> {
    table
        .columns
        .iter()
        .map(|c| {
            let auto = c.auto || (c.key == 1 && c.type_name.eq_ignore_ascii_case("INTEGER"));
            Column {
                name: c.name.clone(),
                detail: c.type_name.to_lowercase(),
                width: 100.0,
                key: c.key > 0,
                affinity: c.affinity,
                generated: c.generated,
                default: match &c.default {
                    _ if c.auto => "automatic".into(),
                    _ if c.generated => "computed".into(),
                    Some(d) => d.clone(),
                    None if auto => "automatic".into(),
                    None => "NULL".into(),
                },
            }
        })
        .collect()
}

/// Reads the rows again, after the filter, the order or the data changed.
pub fn requery(a: &mut App, id: i32) {
    let Some(t) = a.table_tab(id) else { return };
    if let Some(s) = &t.session {
        s.cancel();
    }
    let filters: Vec<(usize, Filter)> = match &t.grid {
        Some(g) => t
            .filters
            .iter()
            .enumerate()
            .filter_map(|(i, f)| Some((i, Filter::parse(f, g.columns.get(i)?.affinity)?)))
            .collect(),
        None => return load(a, id),
    };
    if let Some(rows) = t.rows() {
        rows.query.filters = filters;
        rows.restart();
    }
    t.error.clear();
    refresh(a, id);
    count(a, id);
}

/// Reads the next page the view needs.
fn fetch(a: &mut App, id: i32) {
    let Some(t) = a.table_tab(id) else { return };
    let (Some(session), Some(grid)) = (t.session.clone(), &mut t.grid) else { return };
    let Some(page) = grid.missing_page() else { return };
    let near = grid.first as u64 / grid::PAGE;
    let Some(rows) = grid.table_mut().filter(|r| !r.fetching) else { return };
    rows.fetching = true;
    let (query, generation) = (rows.query.clone(), rows.generation);
    let work = async move {
        let start = Instant::now();
        let r = session.page(&query, page * grid::PAGE, grid::PAGE as u32).await;
        (r, start.elapsed())
    };
    a.spawn(work, move |a, (r, elapsed)| {
        let Some(t) = a.table_tab(id) else { return };
        let Some(rows) = t.rows().filter(|r| r.generation == generation) else { return };
        rows.fetching = false;
        match r {
            Ok(r) => {
                rows.add_page(page, r, near);
                if page == 0 {
                    t.elapsed = elapsed;
                }
            }
            Err(e) => {
                // Not again and again: an empty page ends the search.
                rows.add_page(page, Vec::new(), near);
                t.error = e.message;
            }
        }
        refresh(a, id);
    });
}

fn count(a: &mut App, id: i32) {
    let Some(conn) = a.tab(id).map(|t| t.conn.clone()) else { return };
    let info = a.connection(&conn);
    let Some(t) = a.table_tab(id) else { return };
    let counter = t.counter.clone();
    if let Some(c) = &counter {
        c.cancel();
    }
    let Some(rows) = t.rows().filter(|r| r.total.is_none()) else { return };
    let (query, generation) = (rows.query.clone(), rows.generation);
    a.spawn(
        async move {
            let s = match counter {
                Some(s) => s,
                None => dbm_drivers::connect(&info).await?,
            };
            let n = s.count(&query).await;
            Ok::<_, dbm_drivers::DbError>((s, n))
        },
        move |a, r| {
            let Some(t) = a.table_tab(id) else { return };
            let Ok((session, n)) = r else { return };
            t.counter = Some(session);
            if let (Some(rows), Ok(n)) = (t.rows().filter(|r| r.generation == generation && r.total.is_none()), n) {
                rows.total = Some(n);
                refresh(a, id);
            }
        },
    );
}

// --- Showing -----------------------------------------------------------------

/// Shows the tab if it is the active one, and reads what is missing.
pub fn refresh(a: &mut App, id: i32) {
    if a.is_current(id) {
        show(a, id);
        tabs::bar(a);
    }
}

pub fn show(a: &mut App, id: i32) {
    let ui = a.ui();
    let state = ui.global::<TableState>();
    let Some(t) = a.table_tab(id) else { return };
    state.set_changes(t.changes() as i32);
    state.set_saving(t.saving);
    let read_only = t.grid.as_ref().and_then(Grid::table).and_then(|r| r.read_only.clone());
    state.set_read_only(read_only.unwrap_or_default().into());
    state.set_is_table(!t.is_view);
    state.set_can_import(t.session.as_ref().is_some_and(|s| !s.capabilities().read_only));
    let rows = t.grid.as_ref().and_then(Grid::table);
    let loading = rows.map_or(t.loading, |r| r.stored() == 0 && r.total.is_none());
    let filtered = t.filters.iter().any(|f| !f.trim().is_empty());
    let (message, is_error) = if !t.error.is_empty() {
        (t.error.clone(), true)
    } else if t.grid.as_ref().is_some_and(|g| g.total() == 0) {
        (if filtered { "No row matches the filter." } else { "This table is empty." }.to_string(), false)
    } else {
        (String::new(), false)
    };
    let elapsed = duration(t.elapsed);
    let status = match t.rows() {
        Some(r) => match r.total {
            Some(n) => format!("{}{} · {elapsed}", rows_text(n), if filtered { " match" } else { "" }),
            None if r.stored() > 0 => format!("more than {} · {elapsed}", rows_text(r.stored())),
            None => String::new(),
        },
        None => String::new(),
    };
    let grid = ui.global::<GridState>();
    grid.set_filters(t.show_filters);
    grid.set_sortable(t.grid.is_some());
    grid.set_message(message.into());
    grid.set_message_error(is_error);
    grid.set_loading(loading);
    draw(a);
    tabs::status(a, status);
}

fn rows_text(n: u64) -> String {
    crate::state::rows(n)
}

/// The grid of the active tab, whichever kind it is.
pub fn current_grid(a: &mut App) -> Option<&mut Grid> {
    match &mut a.current()?.page {
        Page::Table(t) => t.grid.as_mut(),
        Page::Query(q) => q.grid(),
        Page::Structure(_) => None,
    }
}

/// Draws the active tab's grid and reads what it is missing.
pub fn draw(a: &mut App) {
    let ui = a.ui();
    let state = ui.global::<GridState>();
    let shown = std::mem::take(&mut a.shown);
    let filters = match a.current().map(|t| &t.page) {
        Some(Page::Table(t)) => t.filters.clone(),
        _ => Vec::new(),
    };
    let size = a.grid_size;
    if let Some(g) = current_grid(a) {
        (g.width, g.height) = size;
        g.measure();
        g.clamp();
        g.draw(&filters, &shown);
        state.set_total(g.total() as i32 + 1);
        state.set_first(g.first as i32);
        state.set_page_rows(g.page_rows() as i32);
        state.set_scroll_x(g.scroll_x);
        state.set_content_width(g.content_width());
        state.set_number_width(g.number_width());
        state.set_editable(g.editable());
        state.set_editing(g.editing);
        let place = g.cursor_place();
        state.set_cursor_visible(place.is_some());
        if let Some((x, y, w)) = place {
            state.set_cursor_x(x);
            state.set_cursor_y(y);
            state.set_cursor_width(w);
        }
        state.set_row_changed(g.selected_rows().any(|r| r < g.total() && g.state(r) > 0));
    } else {
        grid::sync(&shown.cols, Vec::new());
        grid::sync(&shown.rows, Vec::new());
        state.set_total(0);
        state.set_cursor_visible(false);
        state.set_editing(false);
        state.set_editable(false);
        state.set_content_width(0.0);
    }
    state.set_cols(ModelRc::from(shown.cols.clone()));
    state.set_rows(ModelRc::from(shown.rows.clone()));
    a.shown = shown;
    if let Some(Page::Table(_)) = a.current().map(|t| &t.page) {
        let id = a.current().map_or(-1, |t| t.id);
        fetch(a, id);
    }
}

/// Draws again after a change of the data.
fn changed(a: &mut App) {
    match a.current().map(|t| (t.id, matches!(t.page, Page::Table(_)))) {
        Some((id, true)) => refresh(a, id),
        _ => draw(a),
    }
}

// --- Mouse and keyboard --------------------------------------------------------

pub fn resized(a: &mut App, width: f32, height: f32) {
    // While a page is being built it has no size yet.
    if width > 0.0 && height > 0.0 && a.grid_size != (width, height) {
        a.grid_size = (width, height);
        draw(a);
    }
}

pub fn scroll(a: &mut App, first: impl FnOnce(&Grid) -> usize) {
    finish_edit(a);
    if let Some(g) = current_grid(a) {
        g.first = first(g);
        draw(a);
    }
}

pub fn scroll_left(a: &mut App, x: f32) {
    finish_edit(a);
    if let Some(g) = current_grid(a) {
        g.scroll_x = x.max(0.0);
        draw(a);
    }
}

pub fn pointer(a: &mut App, what: &str, x: f32, y: f32, shift: bool, _control: bool) {
    if what != "move" {
        finish_edit(a);
    }
    let Some(g) = current_grid(a) else { return };
    let (row, col) = g.hit(x, y);
    if what != "move" && row >= g.total() {
        return;
    }
    let inside = g.selected_rows().contains(&row) && g.selected_columns().contains(&col);
    match what {
        "double" => return start_edit(a, None),
        // The menu acts on the selection that was clicked.
        "right" if inside => {}
        "move" => {
            if (row, col) == g.cursor {
                return;
            }
            let whole = g.whole_rows;
            g.go(row, col, true);
            g.whole_rows = whole;
            g.show_cursor();
        }
        _ => g.go(row, col, shift),
    }
    draw(a);
}

pub fn number_pointer(a: &mut App, y: f32, extend: bool, right: bool) {
    finish_edit(a);
    let Some(g) = current_grid(a) else { return };
    let (row, _) = g.hit(0.0, y);
    if row >= g.total() && !extend {
        return;
    }
    if !(right && g.whole_rows && g.selected_rows().contains(&row)) {
        let col = g.cursor.1;
        g.go(row, col, extend);
        g.whole_rows = true;
        if extend {
            let scroll = g.scroll_x;
            g.show_cursor();
            g.scroll_x = scroll;
        }
    }
    draw(a);
}

pub fn key(a: &mut App, text: &str, control: bool, shift: bool, alt: bool) -> bool {
    use slint::platform::Key;
    let Some(c) = text.chars().next() else { return false };
    let is = |k: Key| c == char::from(k);
    let editable = current_grid(a).is_some_and(|g| g.editable());
    let Some(g) = current_grid(a) else { return false };
    let (row, col) = g.cursor;
    let (last_row, last_col) = (g.total().saturating_sub(1), g.columns.len().saturating_sub(1));
    let page = g.page_rows();
    let target = if is(Key::UpArrow) {
        (if control { 0 } else { row.saturating_sub(1) }, col)
    } else if is(Key::DownArrow) {
        (if control { last_row } else { row + 1 }, col)
    } else if is(Key::PageUp) && !control {
        (row.saturating_sub(page), col)
    } else if is(Key::PageDown) && !control {
        (row + page, col)
    } else if is(Key::LeftArrow) || is(Key::Backtab) {
        (row, if control { 0 } else { col.saturating_sub(1) })
    } else if is(Key::RightArrow) || (is(Key::Tab) && !control) {
        (row, if control { last_col } else { col + 1 })
    } else if is(Key::Home) {
        (if control { 0 } else { row }, 0)
    } else if is(Key::End) {
        (if control { last_row } else { row }, last_col)
    } else {
        match c {
            'c' | 'C' if control => copy(a, shift),
            'a' if control => {
                g.anchor = (0, 0);
                g.cursor = (last_row, last_col);
                g.whole_rows = true;
                draw(a);
            }
            'v' if control && editable => paste(a),
            '0' if control && editable => set_null(a),
            _ if is(Key::F2) => start_edit(a, None),
            '\n' if control => return false,
            '\n' if editable => start_edit(a, None),
            '\n' => dialogs::cell(a),
            _ if is(Key::Delete) && editable => delete_rows(a),
            _ if is(Key::Insert) && editable => add_row(a),
            _ if !control && !alt && editable && !c.is_control() && !('\u{e000}'..='\u{f8ff}').contains(&c) => {
                start_edit(a, Some(text.to_string()));
            }
            _ => return false,
        }
        return true;
    };
    let extend = shift && !is(Key::Backtab);
    let whole = g.whole_rows && extend;
    g.go(target.0.min(last_row), target.1.min(last_col), extend);
    g.whole_rows = whole;
    g.show_cursor();
    draw(a);
    true
}

pub fn resize_column(a: &mut App, col: usize, width: Option<f32>) {
    if let Some(g) = current_grid(a)
        && col < g.columns.len()
    {
        match width {
            Some(w) => g.columns[col].width = w.clamp(36.0, 2000.0),
            None => g.fit(col),
        }
        draw(a);
    }
}

pub fn action(a: &mut App, what: &str) {
    match what {
        "dialog" => dialogs::cell(a),
        "null" => set_null(a),
        "copy" => copy(a, false),
        "copy-headers" => copy(a, true),
        "paste" => paste(a),
        "add" => add_row(a),
        "duplicate" => {
            if let Some(g) = current_grid(a) {
                let row = g.cursor.0;
                g.duplicate(row);
                changed(a);
            }
        }
        "delete" => delete_rows(a),
        "revert" => {
            if let Some(g) = current_grid(a) {
                g.revert_selected();
                changed(a);
            }
        }
        "filter-value" => filter_by_value(a),
        _ => {}
    }
}

// --- Editing -------------------------------------------------------------------

fn start_edit(a: &mut App, typed: Option<String>) {
    let Some(g) = current_grid(a) else { return };
    if !g.editable() {
        return dialogs::cell(a);
    }
    let (row, col) = g.cursor;
    if let Some(why) = g.locked(row, col) {
        return a.notice(why, false);
    }
    let old = g.value(row, col);
    // Long, binary and multi-line values need more room than a cell.
    let big = match old {
        Some(Value::Big { .. } | Value::Blob(_)) => true,
        Some(Value::Text(t)) => t.contains(['\n', '\r']) || t.len() > 2000,
        _ => false,
    };
    if big {
        return dialogs::cell(a);
    }
    let text = old.map(|v| v.to_text().into_owned()).unwrap_or_default();
    g.anchor = g.cursor;
    g.whole_rows = false;
    g.editing = true;
    g.show_cursor();
    let ui = a.ui();
    let state = ui.global::<GridState>();
    state.set_edit_select(typed.is_none());
    state.set_edit_text(typed.unwrap_or(text).into());
    draw(a);
}

/// Takes over what is being typed, if anything.
pub fn finish_edit(a: &mut App) {
    let ui = a.ui();
    let text = ui.global::<GridState>().get_edit_text();
    let Some(g) = current_grid(a).filter(|g| g.editing) else { return };
    g.editing = false;
    let (row, col) = g.cursor;
    let old = g.value(row, col);
    // An untouched NULL stays NULL, and a number keeps its type.
    if old.map(|v| v.to_text().into_owned()).unwrap_or_default() != text.as_str() {
        let value = g.parse(row, col, &text);
        g.set(row, col, value);
    }
    changed(a);
}

pub fn commit(a: &mut App, then: i32) {
    finish_edit(a);
    if let Some(g) = current_grid(a) {
        let (row, col) = g.cursor;
        let (rows, cols) = (g.total(), g.columns.len());
        match then {
            1 if row + 1 < rows => g.go(row + 1, col, false),
            2 if col + 1 < cols => g.go(row, col + 1, false),
            2 if row + 1 < rows => g.go(row + 1, 0, false),
            3 if col > 0 => g.go(row, col - 1, false),
            _ => {}
        }
        g.show_cursor();
        draw(a);
    }
    tabs::focus(a);
}

pub fn cancel_edit(a: &mut App) {
    if let Some(g) = current_grid(a) {
        g.editing = false;
    }
    draw(a);
    tabs::focus(a);
}

fn set_null(a: &mut App) {
    let Some(g) = current_grid(a) else { return };
    for row in g.selected_rows() {
        for col in g.selected_columns() {
            g.set(row, col, Value::Null);
        }
    }
    changed(a);
}

pub fn add_row(a: &mut App) {
    finish_edit(a);
    let Some(g) = current_grid(a) else { return };
    if g.table().is_some_and(|t| t.total.is_none()) {
        return a.notice("The rows are still being counted. Try again in a moment.", false);
    }
    g.add_row(NewRow::new());
    changed(a);
    tabs::focus(a);
}

pub fn delete_rows(a: &mut App) {
    finish_edit(a);
    if let Some(g) = current_grid(a) {
        g.delete_selected();
        changed(a);
    }
}

fn copy(a: &mut App, headers: bool) {
    const MAX: usize = 100_000;
    let Some(g) = current_grid(a) else { return };
    if g.total() == 0 {
        return;
    }
    let (rows, cols) = (g.selected_rows(), g.selected_columns());
    let count = rows.end() - rows.start() + 1;
    if count > MAX {
        return a.notice("That is too much for the clipboard. Use Export instead.", true);
    }
    if rows.clone().any(|r| matches!(g.at(r), At::Stored(_)) && g.value(r, 0).is_none()) {
        return a.notice("Not all of these rows are loaded. Use Export for large parts of a table.", true);
    }
    let null = Value::Null;
    let mut text = tab_separated(rows.map(|r| cols.clone().map(|c| g.value(r, c).unwrap_or(&null)).collect()));
    if headers {
        let names: Vec<&str> = cols.map(|c| g.columns[c].name.as_str()).collect();
        text = format!("{}\r\n{text}", names.join("\t"));
    }
    a.copy(text);
}

/// Cells as Excel and this grid copy them.
fn parse_cells(text: &str) -> Vec<Vec<String>> {
    let mut rows = vec![vec![String::new()]];
    let mut chars = text.trim_end_matches(['\r', '\n']).chars().peekable();
    let mut quoted = false;
    while let Some(c) = chars.next() {
        let row = rows.last_mut().expect("never empty");
        let cell = row.last_mut().expect("never empty");
        match c {
            '"' if quoted && chars.peek() == Some(&'"') => {
                chars.next();
                cell.push('"');
            }
            '"' if quoted => quoted = false,
            _ if quoted => cell.push(c),
            '"' if cell.is_empty() => quoted = true,
            '\t' => row.push(String::new()),
            '\r' => {}
            '\n' => rows.push(vec![String::new()]),
            _ => cell.push(c),
        }
    }
    rows
}

fn paste(a: &mut App) {
    let Some(text) = a.paste().filter(|t| !t.is_empty()) else { return };
    let Some(g) = current_grid(a) else { return };
    if g.total() == 0 {
        return;
    }
    let cells = parse_cells(&text);
    let (row, col) = (*g.selected_rows().start(), *g.selected_columns().start());
    // One value fills the whole selection.
    if let [one] = &cells[..]
        && let [text] = &one[..]
    {
        for r in g.selected_rows() {
            for c in g.selected_columns() {
                let v = g.parse(r, c, text);
                g.set(r, c, v);
            }
        }
    } else {
        for (r, line) in cells.iter().enumerate() {
            for (c, text) in line.iter().enumerate() {
                let (r, c) = (row + r, col + c);
                if r < g.total() && c < g.columns.len() {
                    let v = g.parse(r, c, text);
                    g.set(r, c, v);
                }
            }
        }
    }
    changed(a);
}

// --- Order and filter ------------------------------------------------------------

/// Goes on when the tab has no unsaved changes, or after asking.
pub fn guard(a: &mut App, id: i32, then: impl FnOnce(&mut App) + 'static, no: impl FnOnce(&mut App) + 'static) {
    finish_edit(a);
    let Some(t) = a.table_tab(id) else { return };
    let n = t.changes();
    if n == 0 {
        return then(a);
    }
    let name = t.name.clone();
    let what = if n == 1 { "One changed row is".to_string() } else { format!("{n} changed rows are") };
    let then = std::rc::Rc::new(std::cell::RefCell::new(Some(then)));
    let other = then.clone();
    dialogs::choose(
        a,
        &format!("Save the changes in {name}?"),
        &format!("{what} not saved yet."),
        ("Save", "Discard changes"),
        move |a| {
            dialogs::close(a);
            if let Some(then) = then.borrow_mut().take() {
                save(a, id, then);
            }
        },
        move |a| {
            if let Some(rows) = a.table_tab(id).and_then(TableTab::rows) {
                rows.edits.clear();
            }
            refresh(a, id);
            if let Some(then) = other.borrow_mut().take() {
                then(a);
            }
        },
        no,
    );
}

pub fn sort(a: &mut App, col: usize) {
    let Some(id) = a.current().map(|t| t.id) else { return };
    let go = move |a: &mut App| {
        if let Some(r) = a.table_tab(id).and_then(TableTab::rows) {
            r.query.sort = match r.query.sort {
                Some((c, false)) if c == col => Some((col, true)),
                Some((c, true)) if c == col => None,
                _ => Some((col, false)),
            };
        }
        if let Some(g) = a.table_tab(id).and_then(|t| t.grid.as_mut()) {
            g.first = 0;
            g.go(0, col, false);
        }
        requery(a, id);
    };
    guard(a, id, go, |_| {});
}

pub fn toggle_filters(a: &mut App) {
    let Some(tab) = a.current() else { return };
    let id = tab.id;
    let Page::Table(t) = &mut tab.page else { return };
    if t.show_filters && t.filters.iter().any(|f| !f.is_empty()) {
        // Hidden filters would be a trap: closing the row removes them.
        guard(
            a,
            id,
            move |a| {
                if let Some(t) = a.table_tab(id) {
                    t.filters.iter_mut().for_each(String::clear);
                    t.show_filters = false;
                }
                requery(a, id);
                crate::tabs::focus(a);
            },
            |_| {},
        );
    } else {
        t.show_filters = !t.show_filters;
        // The next letters belong into the filter, not into a cell.
        let col = t.grid.as_ref().filter(|_| t.show_filters).map_or(-1, |g| g.cursor.1 as i32);
        a.ui().global::<GridState>().set_focus_filter(col);
        refresh(a, id);
        if col < 0 {
            crate::tabs::focus(a);
        }
    }
}

pub fn filter_edited(a: &mut App, col: usize, text: &str) {
    let Some(tab) = a.current() else { return };
    let id = tab.id;
    let Page::Table(t) = &mut tab.page else { return };
    let Some(f) = t.filters.get_mut(col) else { return };
    let before = std::mem::replace(f, text.to_string());
    a.filter_timer.start(slint::TimerMode::SingleShot, Duration::from_millis(250), move || {
        with(|a| {
            let before = before.clone();
            guard(
                a,
                id,
                move |a| top(a, id),
                move |a| {
                    if let Some(f) = a.table_tab(id).and_then(|t| t.filters.get_mut(col)) {
                        *f = before;
                    }
                    refresh(a, id);
                },
            );
        });
    });
    draw(a);
}

fn top(a: &mut App, id: i32) {
    if let Some(g) = a.table_tab(id).and_then(|t| t.grid.as_mut()) {
        g.first = 0;
        g.cursor.0 = 0;
        g.anchor.0 = 0;
    }
    requery(a, id);
}

fn filter_by_value(a: &mut App) {
    let Some(tab) = a.current() else { return };
    let id = tab.id;
    let Page::Table(t) = &mut tab.page else { return };
    let Some(g) = &t.grid else { return };
    let (row, col) = g.cursor;
    let text = match g.value(row, col) {
        None | Some(Value::Null) => "null".to_string(),
        Some(v) if v.is_blob() => return a.notice("BLOBs cannot be used as a filter.", false),
        Some(v) => format!("={}", v.to_text()),
    };
    guard(
        a,
        id,
        move |a| {
            if let Some(t) = a.table_tab(id) {
                t.show_filters = true;
                if let Some(f) = t.filters.get_mut(col) {
                    *f = text;
                }
            }
            top(a, id);
        },
        |_| {},
    );
}

pub fn reload(a: &mut App) {
    let Some(id) = a.current().map(|t| t.id) else { return };
    guard(a, id, move |a| requery(a, id), |_| {});
}

// --- Saving ----------------------------------------------------------------------

pub fn preview(a: &mut App) {
    finish_edit(a);
    let Some(tab) = a.current() else { return };
    let conn = tab.conn.clone();
    let kind = a.kind(&conn);
    let Some(Page::Table(t)) = a.current().map(|t| &t.page) else { return };
    let Some(rows) = t.grid.as_ref().and_then(Grid::table) else { return };
    let sql = rows.edits.preview(kind, &rows.query.table);
    dialogs::code(a, "SQL of the changes", "Save runs these statements in one transaction.", &sql, "Save", |a| {
        dialogs::close(a);
        save_current(a);
    });
}

pub fn discard(a: &mut App) {
    let Some(tab) = a.current() else { return };
    let id = tab.id;
    if let Some(g) = current_grid(a) {
        g.editing = false;
        if let Some(rows) = g.table_mut() {
            rows.edits.clear();
            rows.conflict = None;
        }
    }
    refresh(a, id);
    tabs::focus(a);
}

pub fn save_current(a: &mut App) {
    if let Some(id) = a.current().map(|t| t.id) {
        save(a, id, |_| {});
    }
}

/// Writes all changes, or none; then goes on if that worked.
fn save(a: &mut App, id: i32, then: impl FnOnce(&mut App) + 'static) {
    finish_edit(a);
    let Some(conn) = a.tab(id).map(|t| t.conn.clone()) else { return };
    let kind = a.kind(&conn);
    let Some(t) = a.table_tab(id) else { return };
    let (Some(session), n) = (t.session.clone(), t.changes()) else { return };
    if n == 0 || t.saving {
        return;
    }
    let Some(rows) = t.rows() else { return };
    let statements = rows.edits.statements(kind, &rows.query.table);
    rows.conflict = None;
    t.saving = true;
    refresh(a, id);
    // `then` stays on this thread.
    let then = Pinned::new(then);
    a.spawn(async move { session.apply(statements).await }, move |a, r| {
        let Some(t) = a.table_tab(id) else { return };
        t.saving = false;
        match r {
            Ok(()) => {
                if let Some(rows) = t.rows() {
                    rows.edits.clear();
                }
                a.notice(if n == 1 { "1 row saved".to_string() } else { format!("{n} rows saved") }, false);
                requery(a, id);
                (then.take())(a);
            }
            Err(e) => {
                if let Some(rows) = t.rows() {
                    rows.conflict = e.origin.clone();
                }
                if let Some(origin) = &e.origin {
                    go_to(a, id, origin);
                }
                refresh(a, id);
                let hint = if e.conflict {
                    " Take back the changes of the marked row (right-click), reload, and enter them again."
                } else {
                    ""
                };
                a.error(format!("Nothing was saved. {}{hint}", e.message));
            }
        }
    });
}

/// Shows the row that could not be saved, if it is loaded.
fn go_to(a: &mut App, id: i32, origin: &Origin) {
    let Some(g) = a.table_tab(id).and_then(|t| t.grid.as_mut()) else { return };
    let is = |g: &Grid, row: usize, key: &RowKey| g.stored_row(row).is_some_and(|(k, _)| k == *key);
    let row = match origin {
        Origin::New(i) => g.table().map(|t| t.stored() as usize + i),
        Origin::Row(key) => (0..g.total()).find(|&r| is(g, r, key)),
    };
    if let Some(row) = row {
        g.go(row, g.cursor.1, false);
        g.show_cursor();
    }
}

/// Carries something that belongs to the UI thread through a background task
/// and back; only the thread that made it can use it.
pub struct Pinned<T> {
    value: Option<T>,
    thread: std::thread::ThreadId,
}

// SAFETY: `take` and `drop` touch the value only on the thread it came from.
unsafe impl<T> Send for Pinned<T> {}

impl<T> Pinned<T> {
    pub fn new(value: T) -> Self {
        Pinned { value: Some(value), thread: std::thread::current().id() }
    }

    pub fn take(mut self) -> T {
        assert_eq!(self.thread, std::thread::current().id());
        self.value.take().expect("taken once")
    }
}

impl<T> Drop for Pinned<T> {
    fn drop(&mut self) {
        if self.thread != std::thread::current().id() {
            // At exit the task may be dropped elsewhere: leak it.
            std::mem::forget(self.value.take());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pasted_cells() {
        assert_eq!(parse_cells("a\tb\r\n\"x\ny\"\t\"q\"\"\"\r\n"), vec![vec!["a", "b"], vec!["x\ny", "q\""]]);
        assert_eq!(parse_cells("5\" pipe"), vec![vec!["5\" pipe"]]);
    }
}
