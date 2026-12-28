//! The databases on the left and what is in them.

use crate::state::*;
use crate::*;
use dbm_core::Connection;
use dbm_core::ddl;
use dbm_core::schema::{ObjectInfo, ObjectKind, TableInfo};
use dbm_drivers::{DatabaseInfo, Session};
use slint::{ModelRc, VecModel};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

#[derive(Clone, Debug, PartialEq)]
pub enum Node {
    Conn(String),
    Group(String, ObjectKind),
    /// The indexes or triggers of a table.
    Below(String, String, ObjectKind),
    Object(String, ObjectInfo),
    Info(String),
}

impl Node {
    pub fn conn(&self) -> &str {
        match self {
            Node::Conn(c) | Node::Group(c, _) | Node::Below(c, ..) | Node::Object(c, _) | Node::Info(c) => c,
        }
    }
}

/// "shop.db", or "shop · server" for a database on a server.
pub fn label(a: &App, id: &str) -> String {
    let c = a.connection(id);
    if c.kind.is_server() && !c.database.is_empty() { format!("{} · {}", c.database, c.name) } else { c.name }
}

/// The rows of the tree while it is put together.
struct Rows<'a> {
    a: &'a App,
    filter: String,
    nodes: Vec<Node>,
    rows: Vec<TreeRow>,
}

impl Rows<'_> {
    fn add(&mut self, node: Node, row: TreeRow) {
        self.nodes.push(node);
        self.rows.push(row);
    }

    /// Whether something in it is found.
    fn matches(&self, s: &Conn) -> bool {
        s.objects.iter().any(|o| o.full_name().to_lowercase().contains(&self.filter))
    }

    /// A connection, or a database of a server, with what is below it.
    fn conn(&mut self, id: &str, name: &str, icon: &str, level: i32, system: bool) {
        let empty = Conn::default();
        let s = self.a.conns.get(id).unwrap_or(&empty);
        let open = matches!(s.link, Link::Open(_));
        let searching = !self.filter.is_empty();
        let child = |name: &str| format!("{id}/{name}");
        let inside =
            |r: &Self| s.databases.iter().any(|d| r.a.conns.get(&child(&d.name)).is_some_and(|c| r.matches(c)));
        if searching && (!open || (level > 0 && !self.matches(s)) || (!s.databases.is_empty() && !inside(self))) {
            return;
        }
        let expanded = s.expanded || searching;
        let read_only = level == 0 && self.a.read_only(id);
        self.add(
            Node::Conn(id.into()),
            TreeRow {
                icon: icon.into(),
                text: name.into(),
                detail: if read_only { "read-only" } else { "" }.into(),
                level,
                expandable: true,
                expanded,
                busy: matches!(s.link, Link::Opening),
                error: false,
                dimmed: if level == 0 { !open } else { system },
            },
        );
        if !expanded {
            return;
        }
        if let Link::Failed(e) = &s.link {
            let row = TreeRow {
                icon: "info".into(),
                text: e.as_str().into(),
                level: level + 1,
                error: true,
                ..Default::default()
            };
            self.add(Node::Info(id.into()), row);
        }
        if !open {
            return;
        }
        for d in &s.databases {
            self.conn(&child(&d.name), &d.name, "database", level + 1, d.system);
        }
        if s.databases.is_empty() {
            self.objects(id, s, level + 1);
        }
    }

    fn found(&self, o: &ObjectInfo) -> bool {
        self.filter.is_empty() || o.full_name().to_lowercase().contains(&self.filter)
    }

    fn folder(&mut self, node: Node, kind: ObjectKind, count: usize, level: i32, expanded: bool) {
        self.add(
            node,
            TreeRow {
                icon: "folder".into(),
                text: kind.plural().into(),
                detail: count.to_string().into(),
                level,
                expandable: true,
                expanded,
                ..Default::default()
            },
        );
    }

    fn objects(&mut self, id: &str, s: &Conn, level: i32) {
        let searching = !self.filter.is_empty();
        // Indexes and triggers stand below their table.
        let tables: HashSet<String> =
            s.objects.iter().filter(|o| o.kind.has_rows()).map(|o| o.full_name().to_lowercase()).collect();
        let mut below: HashMap<String, Vec<&ObjectInfo>> = HashMap::new();
        for o in s.objects.iter().filter(|o| !o.kind.has_rows() && !o.parent.is_empty()) {
            let parent = o.parent.to_lowercase();
            if tables.contains(&parent) {
                below.entry(parent).or_default().push(o);
            }
        }
        for kind in ObjectKind::ALL {
            // What is below each, and whether that is what was looked for.
            let mut all: Vec<(&ObjectInfo, Vec<&ObjectInfo>, bool)> = Vec::new();
            for o in s.objects.iter().filter(|o| o.kind == kind) {
                if !kind.has_rows() {
                    if self.found(o) && !tables.contains(&o.parent.to_lowercase()) {
                        all.push((o, Vec::new(), false));
                    }
                    continue;
                }
                let children = below.remove(&o.full_name().to_lowercase()).unwrap_or_default();
                if self.found(o) {
                    all.push((o, children, false));
                } else {
                    let children: Vec<_> = children.into_iter().filter(|c| self.found(c)).collect();
                    if !children.is_empty() {
                        all.push((o, children, true));
                    }
                }
            }
            if all.is_empty() && (kind != ObjectKind::Table || searching) {
                continue;
            }
            // While searching, tables and views are what is looked for.
            let expanded = s.groups.contains(&kind) || (searching && kind.has_rows());
            self.folder(Node::Group(id.into(), kind), kind, all.len(), level, expanded);
            for (o, children, found_below) in all.into_iter().filter(|_| expanded) {
                let name = o.full_name();
                let open = !children.is_empty() && (found_below || s.tables.contains(&name));
                let row = TreeRow {
                    icon: kind.word().into(),
                    text: name.as_str().into(),
                    // SQLite gives a table itself as its parent.
                    detail: if kind.has_rows() { "" } else { &o.parent }.into(),
                    level: level + 1,
                    expandable: !children.is_empty(),
                    expanded: open,
                    ..Default::default()
                };
                self.add(Node::Object(id.into(), o.clone()), row);
                if open {
                    self.below(id, s, &name, &children, level + 2, found_below);
                }
            }
        }
    }

    /// The indexes and triggers of a table.
    fn below(&mut self, id: &str, s: &Conn, table: &str, children: &[&ObjectInfo], level: i32, found: bool) {
        for kind in [ObjectKind::Index, ObjectKind::Trigger] {
            let mut all: Vec<&ObjectInfo> = children.iter().copied().filter(|o| o.kind == kind).collect();
            if all.is_empty() {
                continue;
            }
            // The keys first.
            all.sort_by_key(|o| (!o.automatic, o.name.to_lowercase()));
            let expanded = found || s.folders.contains(&(table.to_string(), kind));
            self.folder(Node::Below(id.into(), table.into(), kind), kind, all.len(), level, expanded);
            for o in all.into_iter().filter(|_| expanded) {
                let row = TreeRow {
                    icon: if o.automatic { "key" } else { kind.word() }.into(),
                    text: o.name.as_str().into(),
                    detail: o.detail.as_str().into(),
                    level: level + 1,
                    ..Default::default()
                };
                self.add(Node::Object(id.into(), o.clone()), row);
            }
        }
    }
}

pub fn show(a: &mut App) {
    let ui = a.ui();
    let state = ui.global::<TreeState>();
    let selected = usize::try_from(state.get_selected()).ok().and_then(|i| a.nodes.get(i)).cloned();
    let filter = state.get_filter().trim().to_lowercase();
    let mut tree = Rows { a, filter, nodes: Vec::new(), rows: Vec::new() };
    for c in &a.connections.connections {
        tree.conn(&c.id, &c.name, if c.kind.is_server() { "server" } else { "database" }, 0, false);
    }
    let Rows { nodes, rows, .. } = tree;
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
    let info = a.connection(node.conn());
    state.set_whole_server(info.is_whole_server());
    state.set_kind(
        match node {
            Node::Conn(id) if id.contains('/') => "server-database",
            Node::Conn(_) if info.kind.is_server() => "server",
            Node::Conn(_) => "database",
            Node::Group(..) | Node::Below(..) | Node::Info(_) => "folder",
            // Goes only together with its key.
            Node::Object(_, o) if o.automatic => "key",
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
        Node::Below(_, table, kind) => {
            let folder = (table, kind);
            if !conn.folders.remove(&folder) {
                conn.folders.insert(folder);
            }
        }
        Node::Object(_, o) if o.kind.has_rows() => {
            let name = o.full_name();
            if !conn.tables.remove(&name) {
                conn.tables.insert(name);
            }
        }
        _ => {}
    }
    show(a);
}

pub fn activate(a: &mut App, index: i32) {
    let Some(node) = usize::try_from(index).ok().and_then(|i| a.nodes.get(i)).cloned() else { return };
    match node {
        Node::Object(c, o) if o.kind.has_rows() => table_ui::open(a, &c, &o.full_name()),
        Node::Object(c, o) if o.kind.is_code() => {
            open_definition(a, &c, &o);
        }
        Node::Object(c, o) => structure_ui::open_part(a, &c, &o.parent, o.kind, &o.name),
        _ => toggle(a, index),
    }
}

/// Opens the text of a procedure or function in a query tab.
fn open_definition(a: &mut App, conn: &str, o: &ObjectInfo) {
    let Some(s) = a.session(conn) else { return };
    let (conn, name) = (conn.to_string(), o.full_name());
    let title = o.name.clone();
    a.spawn(async move { s.definition(&name).await }, move |a, r| match r {
        Ok(sql) => query_ui::open(a, &conn, Some(title), &sql.replace("\r\n", "\n")),
        Err(e) => a.error(e),
    });
}

/// Opens the database if it is not open yet.
pub fn connect(a: &mut App, id: &str, expand: bool) {
    // A database is found below its server.
    if id.contains('/') && !matches!(a.conns.get(server_of(id)).map(|c| &c.link), Some(Link::Open(_) | Link::Opening)) {
        connect(a, server_of(id), true);
    }
    let conn = a.conns.entry(id.to_string()).or_default();
    conn.expanded |= expand;
    if matches!(conn.link, Link::Open(_) | Link::Opening) {
        show(a);
        return;
    }
    let (info, again) = (a.connection(server_of(id)), id.to_string());
    if server_ui::unlock_first(a, &info, move |a| {
        a.conns.entry(again.clone()).or_default().link = Link::Closed;
        connect(a, &again, expand);
    }) {
        a.conns.entry(id.to_string()).or_default().link = Link::Opening;
        return show(a);
    }
    if !server_ui::has_password(a, id) {
        a.conns.entry(id.to_string()).or_default().link = Link::Failed("The password is missing.".into());
        show(a);
        return server_ui::ask(a, id, "");
    }
    let info = a.connection(id);
    a.conns.entry(id.to_string()).or_default().link = Link::Opening;
    show(a);
    let id = id.to_string();
    a.spawn(open(info), move |a, r| connect_with(a, &id, r));
}

/// A session, and what is in its database or on its server.
pub struct Loaded {
    session: Arc<dyn Session>,
    objects: Vec<ObjectInfo>,
    databases: Vec<DatabaseInfo>,
}

pub async fn open(info: Connection) -> dbm_drivers::Result<Loaded> {
    let s = dbm_drivers::connect(&info).await?;
    load(info, s).await
}

async fn load(info: Connection, session: Arc<dyn Session>) -> dbm_drivers::Result<Loaded> {
    let (mut objects, mut databases) = (Vec::new(), Vec::new());
    if info.is_whole_server() {
        databases = session.databases().await?;
    } else {
        objects = session.objects().await?;
    }
    Ok(Loaded { session, objects, databases })
}

/// Goes on when a connection was opened, or was not.
pub fn connect_with(a: &mut App, id: &str, result: dbm_drivers::Result<Loaded>) {
    if a.connections.resolve(id).is_none() {
        return;
    }
    let conn = a.conns.entry(id.to_string()).or_default();
    let mut ask = None;
    match result {
        Ok(l) => {
            let first = !matches!(conn.link, Link::Open(_));
            conn.link = Link::Open(l.session);
            conn.objects = l.objects;
            conn.databases = l.databases;
            if first {
                conn.expanded |= !conn.databases.is_empty();
                server_ui::after_login(a, id, true);
                connect_ui::used(a, id);
                tabs::attach(a);
                retry_tabs(a, id);
            }
        }
        Err(e) => {
            if e.login && !a.connection(id).windows_login {
                ask = Some(e.message.clone());
            }
            let conn = a.conns.entry(id.to_string()).or_default();
            conn.link = Link::Failed(e.message);
            conn.expanded = true;
        }
    }
    show(a);
    if let Some(e) = ask {
        server_ui::after_login(a, id, false);
        server_ui::ask(a, id, &e);
    }
}

/// Tabs that could not be read before the connection was there.
fn retry_tabs(a: &mut App, conn: &str) {
    let ids: Vec<i32> = a.tabs.iter().filter(|t| t.conn == conn).map(|t| t.id).collect();
    for id in ids {
        match a.tab(id).map(|t| &t.page) {
            Some(Page::Table(t)) if t.started && !t.error.is_empty() && t.grid.is_none() => table_ui::load(a, id),
            Some(Page::Structure(s)) if s.failed() => structure_ui::load(a, id),
            _ => {}
        }
    }
}

/// Reads the tables again, after something may have changed them.
pub fn reload(a: &mut App, id: &str) {
    let Some(s) = a.session(id) else { return connect(a, id, true) };
    let (id, info) = (id.to_string(), a.connection(id));
    a.spawn(load(info, s), move |a, r| match r {
        Ok(_) => connect_with(a, &id, r),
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
    reveal(a, &c.id);
}

/// Selects it in the tree.
pub fn reveal(a: &mut App, id: &str) {
    if let Some(i) = a.nodes.iter().position(|n| matches!(n, Node::Conn(c) if c == id)) {
        select(a, i as i32);
    }
}

pub fn file_dialog(a: &App) -> rfd::AsyncFileDialog {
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
        let create = async move {
            let s = dbm_drivers::create(&c).await?;
            load(c, s).await
        };
        a.spawn(create, move |a, r| connect_with(a, &id, r));
    });
}

pub fn has_unsaved(a: &App, conn: &str) -> bool {
    a.tabs.iter().any(|t| {
        belongs(&t.conn, conn)
            && match &t.page {
                Page::Table(t) => t.changes() > 0,
                Page::Query(q) => q.in_transaction,
                Page::Structure(s) => s.dirty(),
            }
    })
}

/// Closes the connection with its tabs, then goes on.
fn disconnect(a: &mut App, conn: &str, then: impl FnOnce(&mut App) + 'static) {
    let id = conn.to_string();
    let go = move |a: &mut App| {
        tabs::close_connection(a, &id);
        a.conns.retain(|c, _| !belongs(c, &id));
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
        ("open", Node::Object(_, o)) => table_ui::open(a, &conn, &o.full_name()),
        ("structure", Node::Object(_, o)) => {
            let full = o.full_name();
            structure_ui::open(a, &conn, if o.kind.has_rows() { &full } else { &o.parent });
        }
        ("open-part", Node::Object(_, o)) => structure_ui::open_part(a, &conn, &o.parent, o.kind, &o.name),
        ("select", Node::Object(_, o)) => {
            let sql = format!("SELECT\n\t*\nFROM\n\t{}", a.kind(&conn).quote_table(&o.full_name()));
            query_ui::open(a, &conn, None, &sql);
        }
        ("query", _) => query_ui::open(a, &conn, None, ""),
        ("export", Node::Object(_, o)) => export_ui::table(a, &conn, &o.full_name()),
        ("import", Node::Object(_, o)) => import_ui::table(a, &conn, &o.full_name()),
        ("rename", Node::Object(_, o)) => structure_ui::rename_table(a, &conn, &o.full_name()),
        ("drop", Node::Object(_, o)) => structure_ui::drop(a, &conn, &o),
        ("new-table", _) => structure_ui::new_table(a, &conn),
        ("new-index", Node::Object(_, o)) => structure_ui::new_index(a, &conn, &o.full_name()),
        ("copy", Node::Object(_, o)) => a.copy(o.full_name()),
        ("definition", Node::Object(_, o)) => open_definition(a, &conn, &o),
        ("edit", _) => connect_ui::edit(a, &conn),
        ("copy", _) => {
            let c = a.connection(&conn);
            a.copy(match () {
                () if conn.contains('/') => c.database,
                () if c.kind.is_server() => c.server,
                () => c.path.display().to_string(),
            });
        }
        ("connect", _) => connect(a, &conn, true),
        ("reload", _) => reload(a, &conn),
        ("disconnect", _) => disconnect(a, &conn, |_| {}),
        ("remove", _) => {
            let id = conn.clone();
            disconnect(a, &conn, move |a| {
                // It stays in the list of the connect dialog.
                let forgotten = a.connections.remove(&id);
                a.save_connections();
                for c in forgotten {
                    server_ui::forget_password(a, &c);
                }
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
    change_table(a, conn, None, sql, done);
}

/// The same, but only while the table is as it was when the SQL was made from
/// it: what others changed since would be lost.
pub fn change_table(
    a: &mut App,
    conn: &str,
    before: Option<TableInfo>,
    sql: Vec<String>,
    done: impl FnOnce(&mut App) + Send + 'static,
) {
    let Some(s) = a.session(conn) else { return a.error("The database is not open.") };
    let ui = a.ui();
    ui.global::<DialogState>().set_busy(true);
    let conn = conn.to_string();
    let work = async move {
        if let Some(t) = before
            && !s.table(&t.full_name()).await?.same_structure(&t)
        {
            let why = "Someone else has changed this table since you opened it. Close this, reload (F5) and try again.";
            return Err(dbm_drivers::DbError::new(why));
        }
        s.change_structure(sql).await
    };
    a.spawn(work, move |a, r| {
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
            Some(Page::Structure(s)) if s.started && !s.dirty() => structure_ui::load(a, id),
            Some(Page::Table(t)) if t.started && t.changes() == 0 => table_ui::load(a, id),
            _ => {}
        }
    }
}

/// `ddl::drop_object` for the dialogs.
pub fn drop_sql(a: &App, conn: &str, o: &ObjectInfo) -> String {
    ddl::drop_object(a.kind(conn), o)
}
