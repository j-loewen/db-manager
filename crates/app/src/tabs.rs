//! Opening, switching and closing tabs, and keeping them between starts.

use crate::state::*;
use crate::*;
use dbm_core::schema::ObjectKind;
use dbm_core::settings::{SavedTab, SavedWindow};
use slint::{ModelRc, VecModel};

pub fn add(a: &mut App, conn: &str, title: String, page: Page) -> i32 {
    let id = a.next_id;
    a.next_id += 1;
    let at = a.active.map_or(a.tabs.len(), |i| i + 1).min(a.tabs.len());
    a.tabs.insert(at, Tab { id, conn: conn.into(), home: String::new(), title, page });
    if !a.restoring {
        activate(a, at);
    }
    id
}

pub fn activate(a: &mut App, index: usize) {
    if index >= a.tabs.len() {
        return;
    }
    table_ui::finish_edit(a);
    a.active = Some(index);
    let ui = a.ui();
    ui.global::<AppState>().set_settings_open(false);
    show(a);
    focus(a);
}

/// Gives the keyboard to the tab's content.
pub fn focus(a: &mut App) {
    let ui = a.ui();
    match a.current().map(|t| &t.page) {
        Some(Page::Query(_) | Page::Structure(_)) => {
            let e = ui.global::<EditorState>();
            e.set_focus_request(e.get_focus_request() + 1);
        }
        Some(Page::Table(_)) => {
            let g = ui.global::<GridState>();
            g.set_focus_request(g.get_focus_request() + 1);
        }
        _ => ui.invoke_focus_window(),
    }
}

/// Sends the tab bar and the active tab to the window.
pub fn show(a: &mut App) {
    bar(a);
    let ui = a.ui();
    let state = ui.global::<AppState>();
    let Some(tab) = a.current() else {
        state.set_page("".into());
        status(a, String::new());
        return;
    };
    let page = match &tab.page {
        Page::Table(_) => "rows",
        Page::Query(_) => "query",
        Page::Structure(_) => "structure",
    };
    let id = tab.id;
    state.set_page(page.into());
    // The first look at a tab loads it.
    match &mut a.current().expect("checked above").page {
        Page::Table(t) if !t.started => return table_ui::load(a, id),
        Page::Structure(s) if !s.started => return structure_ui::load(a, id),
        _ => {}
    }
    match page {
        "rows" => table_ui::show(a, id),
        "query" => query_ui::show(a, id),
        _ => structure_ui::show(a, id),
    }
}

pub fn bar(a: &App) {
    let ui = a.ui();
    let items: Vec<TabItem> = a
        .tabs
        .iter()
        .map(|t| TabItem {
            id: t.id,
            title: t.title.as_str().into(),
            icon: match &t.page {
                Page::Table(t) if t.is_view => "view",
                Page::Table(_) => "table",
                Page::Query(_) => "query",
                Page::Structure(s) => s.part.as_ref().map_or("structure", |p| p.0.word()),
            }
            .into(),
            detail: tree_ui::label(a, &t.conn).into(),
            dirty: match &t.page {
                Page::Table(t) => t.changes() > 0,
                Page::Structure(s) => s.dirty(),
                Page::Query(_) => false,
            },
        })
        .collect();
    let state = ui.global::<AppState>();
    let model = state.get_tabs();
    match slint::Model::as_any(&model).downcast_ref::<VecModel<TabItem>>() {
        Some(m) => grid::sync(m, items),
        None => state.set_tabs(ModelRc::new(VecModel::from(items))),
    }
    state.set_can_reopen(!a.closed.is_empty());
    state.set_active(a.active.map_or(-1, |i| i as i32));
}

/// The status line: the database on the left, `right` on the right.
pub fn status(a: &mut App, right: String) {
    let ui = a.ui();
    let state = ui.global::<AppState>();
    let left = match a.current().map(|t| t.conn.clone()) {
        Some(id) if id.is_empty() => "Not connected".to_string(),
        Some(id) => {
            let c = a.connection(&id);
            let lock = if a.read_only(&id) { " · read-only" } else { "" };
            format!("{} · {}{lock}", c.kind.label(), c.place())
        }
        None => String::new(),
    };
    state.set_status(left.into());
    state.set_status_right(right.into());
}

pub fn close(a: &mut App, index: usize) {
    let Some(tab) = a.tabs.get(index) else { return };
    let id = tab.id;
    match &tab.page {
        Page::Table(t) if t.changes() > 0 => {
            activate(a, index);
            table_ui::guard(a, id, move |a| close_now(a, id), |_| {});
        }
        Page::Query(q) if q.in_transaction => {
            activate(a, index);
            let text = "This tab has an open transaction. Closing it takes back what the transaction changed. Run COMMIT first to keep it.";
            dialogs::confirm(a, "Close with an open transaction?", text, "", "Close anyway", true, move |a| {
                close_now(a, id)
            });
        }
        Page::Structure(s) if s.dirty() => {
            activate(a, index);
            let text = "The changed SQL in this tab is not saved.";
            dialogs::confirm(a, "Close without saving?", text, "", "Close without saving", true, move |a| {
                close_now(a, id)
            });
        }
        _ => close_now(a, id),
    }
}

fn saved(a: &App, tab: &Tab) -> Option<SavedTab> {
    let connection = if tab.conn.is_empty() { tab.home.clone() } else { a.connection(&tab.conn).key() };
    Some(match &tab.page {
        Page::Table(t) => SavedTab::Rows { connection, table: t.name.clone() },
        Page::Structure(s) => match &s.part {
            Some((kind, name)) => SavedTab::Part {
                connection,
                table: s.name.clone(),
                trigger: *kind == ObjectKind::Trigger,
                name: name.clone(),
            },
            None => SavedTab::Structure { connection, table: s.name.clone() },
        },
        Page::Query(q) if q.pane.editor.text().trim().is_empty() => return None,
        Page::Query(q) => {
            SavedTab::Query { connection, title: tab.title.clone(), sql: q.pane.editor.text().to_string() }
        }
    })
}

fn close_now(a: &mut App, id: i32) {
    let Some(index) = a.tabs.iter().position(|t| t.id == id) else { return };
    if let Some(s) = saved(a, &a.tabs[index]) {
        a.closed.push(s);
    }
    // Dropping a session stops what it is doing.
    a.tabs.remove(index);
    a.active = match a.active {
        _ if a.tabs.is_empty() => None,
        Some(i) if i > index || i == a.tabs.len() => Some(i - 1),
        i => i,
    };
    show(a);
    focus(a);
}

/// Closes all other tabs that need no question.
pub fn close_others(a: &mut App, index: usize) {
    let Some(keep) = a.tabs.get(index).map(|t| t.id) else { return };
    let ids: Vec<i32> = a
        .tabs
        .iter()
        .filter(|t| t.id != keep)
        .filter(|t| match &t.page {
            Page::Table(t) => t.changes() == 0,
            Page::Query(q) => !q.in_transaction && !q.running,
            Page::Structure(s) => !s.dirty(),
        })
        .map(|t| t.id)
        .collect();
    for id in ids {
        close_now(a, id);
    }
    if let Some(i) = a.tabs.iter().position(|t| t.id == keep) {
        activate(a, i);
    }
}

/// Closes the tabs of a connection without asking.
pub fn close_connection(a: &mut App, conn: &str) {
    close_where(a, |t| belongs(&t.conn, conn));
}

pub fn close_where(a: &mut App, which: impl Fn(&Tab) -> bool) {
    let ids: Vec<i32> = a.tabs.iter().filter(|t| which(t)).map(|t| t.id).collect();
    for id in ids {
        close_now(a, id);
    }
}

pub fn reopen(a: &mut App) {
    if let Some(tab) = a.closed.pop() {
        restore_tab(a, tab);
    }
}

fn restore_tab(a: &mut App, tab: SavedTab) {
    let mut conn = |key: &str| {
        let id = a.connections.find(key)?;
        tree_ui::connect(a, &id, false);
        Some(id)
    };
    match tab {
        SavedTab::Rows { connection, table } => {
            if let Some(c) = conn(&connection) {
                table_ui::open(a, &c, &table);
            }
        }
        SavedTab::Structure { connection, table } => {
            if let Some(c) = conn(&connection) {
                structure_ui::open(a, &c, &table);
            }
        }
        SavedTab::Part { connection, table, trigger, name } => {
            if let Some(c) = conn(&connection) {
                let kind = if trigger { ObjectKind::Trigger } else { ObjectKind::Index };
                structure_ui::open_part(a, &c, &table, kind, &name);
            }
        }
        SavedTab::Query { connection, title, sql } => {
            let c = conn(&connection).unwrap_or_default();
            query_ui::open(a, &c, Some(title), &sql);
            // Not the active one while tabs are being restored.
            let id = a.next_id - 1;
            if let Some(t) = a.tab(id) {
                t.home = connection;
            }
        }
    }
}

/// Opens the queries of the last time. They wait for their database: only
/// the user connects.
pub fn restore(a: &mut App, w: SavedWindow) {
    if a.settings.restore_tabs {
        let query = |t: &SavedTab| matches!(t, SavedTab::Query { .. });
        let active = w.tabs.iter().take(w.active).filter(|t| query(t)).count();
        a.restoring = true;
        for tab in w.tabs.into_iter().filter(query) {
            a.active = a.tabs.len().checked_sub(1);
            restore_tab(a, tab);
        }
        a.restoring = false;
        activate(a, active.min(a.tabs.len().saturating_sub(1)));
    }
    a.closed.clear();
}

/// Queries that waited for this database can use it now.
pub fn attach(a: &mut App) {
    let App { tabs, connections, .. } = a;
    let mut any = false;
    for t in tabs.iter_mut().filter(|t| t.conn.is_empty() && !t.home.is_empty()) {
        if let (Some(id), Page::Query(q)) = (connections.find(&t.home), &mut t.page) {
            t.conn = id;
            q.pane.recolour();
            any = true;
        }
    }
    if any {
        // "Connect first" is done.
        a.ui().global::<AppState>().set_notice(Default::default());
        show(a);
    }
}

pub fn save_window(a: &mut App) {
    let ui = a.ui();
    let window = ui.window();
    let size = window.size().to_logical(window.scale_factor());
    let w = SavedWindow {
        width: size.width,
        height: size.height,
        maximized: window.is_maximized(),
        sidebar: ui.global::<AppState>().get_sidebar_width(),
        active: a.active.unwrap_or(0),
        tabs: a.tabs.iter().filter_map(|t| saved(a, t)).collect(),
    };
    if let Err(e) = dbm_core::settings::save(&w, &a.paths.session_file()) {
        tracing::warn!("saving the open tabs failed: {e}");
    }
}
