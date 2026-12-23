//! The databases on the left and what is in them.

use crate::state::*;
use crate::*;
use dbm_core::ddl;
use dbm_core::schema::{ObjectInfo, ObjectKind};
use dbm_drivers::Session;
use slint::{ModelRc, VecModel};
use std::path::Path;
use std::sync::Arc;

#[derive(Clone, Debug, PartialEq)]
pub enum Node {
    Conn(String),
    Group(String, ObjectKind),
    Object(String, ObjectInfo),
    Info(String),
}

impl Node {
    pub fn conn(&self) -> &str {
        match self {
            Node::Conn(c) | Node::Group(c, _) | Node::Object(c, _) | Node::Info(c) => c,
        }
    }
}

pub fn show(a: &mut App) {
    let ui = a.ui();
    let state = ui.global::<TreeState>();
    let selected = usize::try_from(state.get_selected()).ok().and_then(|i| a.nodes.get(i)).cloned();
    let filter = state.get_filter().to_lowercase();
    let filter = filter.trim();
    let mut nodes = Vec::new();
    let mut rows = Vec::new();
    for c in &a.connections.connections {
        let empty = Conn::default();
        let s = a.conns.get(&c.id).unwrap_or(&empty);
        let open = matches!(s.link, Link::Open(_));
        if !filter.is_empty() && !open {
            continue;
        }
        let expanded = s.expanded || !filter.is_empty();
        nodes.push(Node::Conn(c.id.clone()));
        rows.push(TreeRow {
            icon: "database".into(),
            text: c.name.as_str().into(),
            detail: if a.read_only(&c.id) { "read-only".into() } else { Default::default() },
            level: 0,
            expandable: true,
            expanded,
            busy: matches!(s.link, Link::Opening),
            error: false,
            dimmed: !open,
        });
        if !expanded {
            continue;
        }
        if let Link::Failed(e) = &s.link {
            nodes.push(Node::Info(c.id.clone()));
            rows.push(TreeRow {
                icon: "info".into(),
                text: e.as_str().into(),
                level: 1,
                error: true,
                ..Default::default()
            });
        }
        if !open {
            continue;
        }
        for kind in ObjectKind::ALL {
            let all: Vec<&ObjectInfo> = s
                .objects
                .iter()
                .filter(|o| o.kind == kind && (filter.is_empty() || o.name.to_lowercase().contains(filter)))
                .collect();
            if all.is_empty() && (kind != ObjectKind::Table || !filter.is_empty()) {
                continue;
            }
            // While searching, tables and views are what is looked for.
            let expanded = s.groups.contains(&kind) || (!filter.is_empty() && kind.has_rows());
            nodes.push(Node::Group(c.id.clone(), kind));
            rows.push(TreeRow {
                icon: "folder".into(),
                text: kind.plural().into(),
                detail: all.len().to_string().into(),
                level: 1,
                expandable: true,
                expanded,
                ..Default::default()
            });
            if expanded {
                for o in all {
                    nodes.push(Node::Object(c.id.clone(), o.clone()));
                    rows.push(TreeRow {
                        icon: kind.word().into(),
                        text: o.name.as_str().into(),
                        detail: if kind.has_rows() { Default::default() } else { o.parent.as_str().into() },
                        level: 2,
                        ..Default::default()
                    });
                }
            }
        }
    }
    ui.global::<AppState>().set_tree_tip(Default::default());
    let index = selected.and_then(|s| nodes.iter().position(|n| *n == s));
    a.nodes = nodes;
    match slint::Model::as_any(&state.get_rows()).downcast_ref::<VecModel<TreeRow>>() {
        Some(m) => grid::sync(m, rows),
        None => state.set_rows(ModelRc::new(VecModel::from(rows))),
    }
    state.set_selected(index.map_or(-1, |i| i as i32));
    query_ui::show_connections(a);
}

pub fn select(a: &mut App, index: i32) {
    let ui = a.ui();
    let state = ui.global::<TreeState>();
    let Some(node) = usize::try_from(index).ok().and_then(|i| a.nodes.get(i)) else { return };
    state.set_selected(index);
    state.set_kind(
        match node {
            Node::Conn(_) => "database",
            Node::Group(..) | Node::Info(_) => "folder",
            Node::Object(_, o) => o.kind.word(),
        }
        .into(),
    );
    state.set_read_only(a.read_only(node.conn()));
    state.set_connected(a.session(node.conn()).is_some());
}

pub fn selected(a: &App) -> Option<Node> {
    let i = a.ui().global::<TreeState>().get_selected();
    a.nodes.get(usize::try_from(i).ok()?).cloned()
}

pub fn toggle(a: &mut App, index: i32) {
    let Some(node) = usize::try_from(index).ok().and_then(|i| a.nodes.get(i)).cloned() else { return };
    let conn = a.conns.entry(node.conn().to_string()).or_default();
    match node {
        Node::Conn(id) if matches!(conn.link, Link::Closed | Link::Failed(_)) => connect(a, &id, true),
        Node::Conn(_) => conn.expanded = !conn.expanded,
        Node::Group(_, kind) if conn.groups.contains(&kind) => drop(conn.groups.remove(&kind)),
        Node::Group(_, kind) => drop(conn.groups.insert(kind)),
        _ => {}
    }
    show(a);
}

pub fn activate(a: &mut App, index: i32) {
    let Some(node) = usize::try_from(index).ok().and_then(|i| a.nodes.get(i)).cloned() else { return };
    match node {
        Node::Object(c, o) if o.kind.has_rows() => table_ui::open(a, &c, &o.name),
        Node::Object(c, o) => structure_ui::open(a, &c, &o.parent),
        _ => toggle(a, index),
    }
}

/// Opens the database if it is not open yet.
pub fn connect(a: &mut App, id: &str, expand: bool) {
    let info = a.connection(id);
    let conn = a.conns.entry(id.to_string()).or_default();
    conn.expanded |= expand;
    if matches!(conn.link, Link::Open(_) | Link::Opening) {
        show(a);
        return;
    }
    conn.link = Link::Opening;
    show(a);
    let id = id.to_string();
    a.spawn(async move { load(dbm_drivers::connect(&info).await?).await }, move |a, r| connected(a, &id, r));
}

type Loaded = (Arc<dyn Session>, Vec<ObjectInfo>);

async fn load(s: Arc<dyn Session>) -> dbm_drivers::Result<Loaded> {
    let objects = s.objects().await?;
    Ok((s, objects))
}

fn connected(a: &mut App, id: &str, result: dbm_drivers::Result<Loaded>) {
    let conn = a.conns.entry(id.to_string()).or_default();
    match result {
        Ok((session, objects)) => {
            conn.link = Link::Open(session);
            conn.objects = objects;
        }
        Err(e) => {
            conn.link = Link::Failed(e.message);
            conn.expanded = true;
        }
    }
    show(a);
}

/// Reads the tables again, after something may have changed them.
pub fn reload(a: &mut App, id: &str) {
    let Some(s) = a.session(id) else { return connect(a, id, true) };
    let id = id.to_string();
    a.spawn(load(s), move |a, r| match r {
        Ok(_) => connected(a, &id, r),
        Err(e) => a.error(e),
    });
}

pub fn open_path(a: &mut App, path: &Path) {
    let known = a.connections.connections.len();
    let c = a.connections.for_file(path);
    if a.connections.connections.len() > known {
        a.save_connections();
    }
    connect(a, &c.id, true);
    if let Some(i) = a.nodes.iter().position(|n| *n == Node::Conn(c.id.clone())) {
        select(a, i as i32);
    }
}

fn file_dialog(a: &App) -> rfd::AsyncFileDialog {
    rfd::AsyncFileDialog::new()
        .set_parent(&a.ui().window().window_handle())
        .add_filter("SQLite databases", &["db", "db3", "sqlite", "sqlite3", "s3db", "sl3"])
        .add_filter("All files", &["*"])
}

pub fn open_file(a: &mut App) {
    let dialog = file_dialog(a).set_title("Open database");
    a.spawn(dialog.pick_files(), |a, files| {
        for f in files.unwrap_or_default() {
            open_path(a, f.path());
        }
    });
}

pub fn new_database(a: &mut App) {
    let dialog = file_dialog(a).set_title("New SQLite database").set_file_name("new.db");
    a.spawn(dialog.save_file(), |a, file| {
        let Some(file) = file else { return };
        let path = file.path().to_path_buf();
        if path.exists() {
            // The system dialog asked about replacing; a database is not
            // thrown away here.
            return a.error("This file exists already. Choose another name, or delete the file first.");
        }
        let c = a.connections.for_file(&path);
        a.save_connections();
        a.conns.insert(c.id.clone(), Conn { link: Link::Opening, expanded: true, ..Default::default() });
        show(a);
        let id = c.id.clone();
        a.spawn(async move { load(dbm_drivers::create(&c).await?).await }, move |a, r| connected(a, &id, r));
    });
}

fn has_unsaved(a: &App, conn: &str) -> bool {
    a.tabs.iter().any(|t| {
        t.conn == conn
            && match &t.page {
                Page::Table(t) => t.changes() > 0,
                Page::Query(q) => q.in_transaction,
                _ => false,
            }
    })
}

/// Closes the connection with its tabs, then goes on.
fn disconnect(a: &mut App, conn: &str, then: impl FnOnce(&mut App) + 'static) {
    let id = conn.to_string();
    let go = move |a: &mut App| {
        tabs::close_connection(a, &id);
        a.conns.remove(&id);
        then(a);
        show(a);
    };
    if has_unsaved(a, conn) {
        let text = "Some of its tabs have changes that are not saved. They will be lost.";
        dialogs::confirm(a, "Close the tabs of this database?", text, "", "Close tabs", true, go);
    } else {
        go(a);
    }
}

pub fn action(a: &mut App, action: &str) {
    let Some(node) = selected(a) else { return };
    let conn = node.conn().to_string();
    match (action, node) {
        ("open", Node::Object(_, o)) => table_ui::open(a, &conn, &o.name),
        ("structure", Node::Object(_, o)) => {
            structure_ui::open(a, &conn, if o.kind.has_rows() { &o.name } else { &o.parent });
        }
        ("select", Node::Object(_, o)) => {
            let sql = format!("SELECT\n\t*\nFROM\n\t{}", a.kind(&conn).quote(&o.name));
            query_ui::open(a, &conn, None, &sql);
        }
        ("query", _) => query_ui::open(a, &conn, None, ""),
        ("export", Node::Object(_, o)) => export_ui::table(a, &conn, &o.name),
        ("rename", Node::Object(_, o)) => structure_ui::rename_table(a, &conn, &o.name),
        ("drop", Node::Object(_, o)) => structure_ui::drop(a, &conn, &o),
        ("new-table", _) => structure_ui::new_table(a, &conn),
        ("new-index", Node::Object(_, o)) => structure_ui::new_index(a, &conn, &o.name),
        ("copy", Node::Object(_, o)) => a.copy(o.name),
        ("copy", _) => {
            let path = a.connection(&conn).path.display().to_string();
            a.copy(path);
        }
        ("connect", _) => connect(a, &conn, true),
        ("reload", _) => reload(a, &conn),
        ("disconnect", _) => disconnect(a, &conn, |_| {}),
        ("remove", _) => {
            let id = conn.clone();
            disconnect(a, &conn, move |a| {
                a.connections.remove(&id);
                a.save_connections();
            });
        }
        ("read-only", _) => {
            let id = conn.clone();
            let was_open = a.session(&conn).is_some();
            disconnect(a, &conn, move |a| {
                if let Some(c) = a.connections.connections.iter_mut().find(|c| c.id == id) {
                    c.read_only = !c.read_only;
                }
                a.save_connections();
                if was_open {
                    connect(a, &id, true);
                }
            });
        }
        _ => {}
    }
}

/// Runs structure changes and shows what is different afterwards.
pub fn change(a: &mut App, conn: &str, sql: Vec<String>, done: impl FnOnce(&mut App) + Send + 'static) {
    let Some(s) = a.session(conn) else { return a.error("The database is not open.") };
    let ui = a.ui();
    ui.global::<DialogState>().set_busy(true);
    let conn = conn.to_string();
    a.spawn(async move { s.change_structure(sql).await }, move |a, r| {
        let ui = a.ui();
        let d = ui.global::<DialogState>();
        d.set_busy(false);
        match r {
            Ok(()) => {
                dialogs::close(a);
                done(a);
                after_change(a, &conn);
            }
            Err(e) if d.get_open().is_empty() => a.error(e),
            Err(e) => d.set_error(e.message.into()),
        }
    });
}

/// The structure may be different now.
pub fn after_change(a: &mut App, conn: &str) {
    reload(a, conn);
    let ids: Vec<i32> = a.tabs.iter().filter(|t| t.conn == conn).map(|t| t.id).collect();
    for id in ids {
        match a.tab(id).map(|t| &t.page) {
            Some(Page::Structure(s)) if s.started => structure_ui::load(a, id),
            Some(Page::Table(t)) if t.started && t.changes() == 0 => table_ui::load(a, id),
            _ => {}
        }
    }
}

/// `ddl::drop_object` for the dialogs.
pub fn drop_sql(a: &App, conn: &str, o: &ObjectInfo) -> String {
    ddl::drop_object(a.kind(conn), o.kind, &o.name)
}
