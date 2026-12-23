//! A tab with a table's structure, and the dialogs that change it.

use crate::state::*;
use crate::*;
use dbm_core::ddl;
use dbm_core::schema::{ObjectInfo, ObjectKind, TableInfo};
use dbm_core::{DbKind, schema};
use slint::{Model, ModelRc, VecModel};

pub struct StructureTab {
    pub name: String,
    info: Option<TableInfo>,
    pub started: bool,
    error: String,
}

impl StructureTab {
    pub fn failed(&self) -> bool {
        self.started && !self.error.is_empty()
    }
}

pub fn open(a: &mut App, conn: &str, name: &str) {
    let same = |t: &Tab| t.conn == conn && matches!(&t.page, Page::Structure(s) if s.name.eq_ignore_ascii_case(name));
    if let Some(i) = a.tabs.iter().position(same) {
        return tabs::activate(a, i);
    }
    let tab = StructureTab { name: name.into(), info: None, started: false, error: String::new() };
    tabs::add(a, conn, format!("{name} (structure)"), Page::Structure(Box::new(tab)));
}

fn tab(a: &mut App, id: i32) -> Option<&mut StructureTab> {
    match &mut a.tab(id)?.page {
        Page::Structure(s) => Some(s),
        _ => None,
    }
}

pub fn load(a: &mut App, id: i32) {
    let Some(conn) = a.tab(id).map(|t| t.conn.clone()) else { return };
    let info = a.connection(&conn);
    let session = a.session(&conn);
    let Some(t) = tab(a, id) else { return };
    t.started = true;
    let name = t.name.clone();
    a.spawn(
        async move {
            match session {
                Some(s) => s.table(&name).await,
                None => dbm_drivers::connect(&info).await?.table(&name).await,
            }
        },
        move |a, r| {
            let Some(t) = tab(a, id) else { return };
            match r {
                Ok(info) => (t.info, t.error) = (Some(info), String::new()),
                Err(e) => (t.info, t.error) = (None, e.message),
            }
            if a.is_current(id) {
                show(a, id);
            }
        },
    );
}

pub fn show(a: &mut App, id: i32) {
    let ui = a.ui();
    let state = ui.global::<StructureState>();
    let Some(conn) = a.tab(id).map(|t| t.conn.clone()) else { return };
    let (kind, read_only) = (a.kind(&conn), a.read_only(&conn));
    let Some(t) = tab(a, id) else { return };
    state.set_error(t.error.as_str().into());
    let empty = TableInfo {
        kind: ObjectKind::Table,
        schema: None,
        name: String::new(),
        columns: vec![],
        identity: dbm_core::schema::Identity::None(String::new()),
        indexes: vec![],
        foreign_keys: vec![],
        triggers: vec![],
        sql: String::new(),
    };
    let info = t.info.as_ref().unwrap_or(&empty);
    let is_table = info.kind == ObjectKind::Table;
    let columns: Vec<StructureColumn> = info
        .columns
        .iter()
        .map(|c| StructureColumn {
            name: c.name.as_str().into(),
            r#type: c.type_name.as_str().into(),
            key: if c.key > 0 { format!("key {}", c.key).trim_end_matches(" 1").into() } else { Default::default() },
            nullable: !c.not_null && !(c.key > 0 && c.type_name.eq_ignore_ascii_case("INTEGER")),
            default: c.default.as_deref().unwrap_or_default().into(),
            note: match () {
                () if c.auto => "automatic".into(),
                () if c.generated => "computed".into(),
                () => Default::default(),
            },
        })
        .collect();
    let indexes: Vec<StructureItem> = info
        .indexes
        .iter()
        .map(|i| StructureItem {
            name: i.name.as_str().into(),
            detail: format!(
                "{}{}{}",
                i.columns.join(", "),
                if i.unique { " · unique" } else { "" },
                if i.automatic { " · made by the table's key or UNIQUE" } else { "" }
            )
            .into(),
            can_drop: !i.automatic && !read_only,
        })
        .collect();
    let rule = |what: &str, r: &str| if r == "NO ACTION" { String::new() } else { format!(" · {what} {r}") };
    let keys: Vec<StructureItem> = info
        .foreign_keys
        .iter()
        .map(|k| {
            let to: Vec<&str> = k.to_columns.iter().filter(|c| !c.is_empty()).map(String::as_str).collect();
            let to = if to.is_empty() { k.table.clone() } else { format!("{} ({})", k.table, to.join(", ")) };
            let rules = rule("on delete", &k.on_delete) + &rule("on update", &k.on_update);
            StructureItem {
                name: k.columns.join(", ").into(),
                detail: format!("→ {to}{rules}").into(),
                can_drop: false,
            }
        })
        .collect();
    let triggers: Vec<StructureItem> = info
        .triggers
        .iter()
        .map(|(name, sql)| StructureItem {
            name: name.as_str().into(),
            detail: sql.split_whitespace().take(12).collect::<Vec<_>>().join(" ").into(),
            can_drop: !read_only,
        })
        .collect();
    let mut sql = info.sql.clone();
    for s in info.indexes.iter().map(|i| &i.sql).chain(info.triggers.iter().map(|t| &t.1)).filter(|s| !s.is_empty()) {
        // SQL Server wants a trigger alone in its batch.
        sql.push_str(if kind == DbKind::SqlServer { "\nGO\n\n" } else { ";\n\n" });
        sql.push_str(s);
    }
    let (lines, width) = code::view(&sql, kind);
    state.set_columns(ModelRc::new(VecModel::from(columns)));
    state.set_indexes(ModelRc::new(VecModel::from(indexes)));
    state.set_keys(ModelRc::new(VecModel::from(keys)));
    state.set_triggers(ModelRc::new(VecModel::from(triggers)));
    state.set_sql(lines);
    state.set_sql_columns(width);
    state.set_editable(is_table && !read_only && !info.name.is_empty());
    state.set_is_table(is_table);
    let status = if info.name.is_empty() { String::new() } else { format!("{} columns", info.columns.len()) };
    tabs::status(a, status);
}

/// Connection, table and structure of the active tab.
fn current(a: &mut App) -> Option<(String, TableInfo)> {
    let t = a.current()?;
    let conn = t.conn.clone();
    match &t.page {
        Page::Structure(s) => Some((conn, s.info.clone()?)),
        _ => None,
    }
}

pub fn reload(a: &mut App) {
    if let Some(id) = a.current().map(|t| t.id) {
        load(a, id);
    }
}

pub fn open_rows(a: &mut App) {
    if let Some((conn, t)) = current(a) {
        table_ui::open(a, &conn, &t.full_name());
    }
}

pub fn copy_sql(a: &mut App) {
    if let Some((_, t)) = current(a) {
        a.copy(t.sql);
        a.notice("Copied", false);
    }
}

// --- Changing ------------------------------------------------------------------------

fn column(kind: DbKind) -> NewColumn {
    let text = if kind == DbKind::Sqlite { "TEXT" } else { "nvarchar(100)" };
    NewColumn { r#type: text.into(), ..Default::default() }
}

fn set_types(a: &App, conn: &str) {
    let ui = a.ui();
    let types: Vec<slint::SharedString> = a.kind(conn).types().iter().map(|t| (*t).into()).collect();
    ui.global::<DialogState>().set_types(ModelRc::new(VecModel::from(types)));
}

pub fn new_table(a: &mut App, conn: &str) {
    if a.session(conn).is_none() {
        return a.notice("Connect to the database first.", false);
    }
    dialogs::open(a, "table", "New table", "", "Create table");
    set_types(a, conn);
    let ui = a.ui();
    let d = ui.global::<DialogState>();
    d.set_single_column(false);
    let kind = a.kind(conn);
    let number = if kind == DbKind::Sqlite { "INTEGER" } else { "int" };
    let id = NewColumn { name: "id".into(), r#type: number.into(), key: true, ..Default::default() };
    d.set_columns(ModelRc::new(VecModel::from(vec![id, column(kind)])));
    dialogs::structure(a, conn, move |a| {
        let name = a.ui().global::<DialogState>().get_name();
        // An empty line at the end is not meant as a column.
        let mut columns = dialogs::new_columns(a);
        while columns.len() > 1 && columns.last().is_some_and(|c| c.name.trim().is_empty() && c.default.is_empty()) {
            columns.pop();
        }
        ddl::create_table(kind, &name, &columns)
    });
}

pub fn dialog_add_column(a: &mut App) {
    let types = a.ui().global::<DialogState>().get_types();
    let kind = if types.iter().any(|t| t == "TEXT") { DbKind::Sqlite } else { DbKind::SqlServer };
    let columns = a.ui().global::<DialogState>().get_columns();
    if let Some(m) = columns.as_any().downcast_ref::<VecModel<NewColumn>>() {
        m.push(column(kind));
    }
    dialogs::edited(a);
}

pub fn dialog_remove_column(a: &mut App, i: i32) {
    let columns = a.ui().global::<DialogState>().get_columns();
    if let (Some(m), Ok(i)) = (columns.as_any().downcast_ref::<VecModel<NewColumn>>(), usize::try_from(i))
        && i < m.row_count()
        && m.row_count() > 1
    {
        m.remove(i);
    }
    dialogs::edited(a);
}

pub fn add_column(a: &mut App) {
    let Some((conn, t)) = current(a) else { return };
    dialogs::open(a, "table", &format!("Add column to {}", t.name), "", "Add column");
    set_types(a, &conn);
    let ui = a.ui();
    let d = ui.global::<DialogState>();
    d.set_single_column(true);
    let kind = a.kind(&conn);
    d.set_columns(ModelRc::new(VecModel::from(vec![column(kind)])));
    dialogs::structure(a, &conn, move |a| {
        let columns = dialogs::new_columns(a);
        ddl::add_column(kind, &t.full_name(), columns.first().ok_or("The column needs a name.")?)
    });
}

/// A dialog that asks for the new name of something.
fn rename(a: &mut App, conn: &str, title: &str, old: &str, sql: impl Fn(&str) -> Result<String, String> + 'static) {
    dialogs::open(a, "prompt", title, "", "Rename");
    a.ui().global::<DialogState>().set_name(old.into());
    dialogs::structure(a, conn, move |a| sql(&a.ui().global::<DialogState>().get_name()));
}

pub fn rename_column(a: &mut App, i: i32) {
    let Some((conn, t)) = current(a) else { return };
    let Some(c) = usize::try_from(i).ok().and_then(|i| t.columns.get(i)).map(|c| c.name.clone()) else { return };
    let kind = a.kind(&conn);
    let old = c.clone();
    rename(a, &conn, &format!("Rename column {c}"), &c, move |new| ddl::rename_column(kind, &t.full_name(), &old, new));
}

pub fn rename_table(a: &mut App, conn: &str, name: &str) {
    let kind = a.kind(conn);
    let old = name.to_string();
    let unsaved = |t: &Tab| {
        t.conn == conn && matches!(&t.page, Page::Table(t) if t.name.eq_ignore_ascii_case(name) && t.changes() > 0)
    };
    if a.tabs.iter().any(unsaved) {
        return a.notice("Save or discard the changes in this table first.", true);
    }
    // A server keeps the table in its schema; only the name is asked for.
    let (schema, short) = if kind.is_server() { schema::split_name(name) } else { (None, name.to_string()) };
    rename(a, conn, &format!("Rename table {name}"), &short, move |new| ddl::rename_table(kind, &old, new));
    // Tabs of the old name would point to nothing.
    let (conn, old) = (conn.to_string(), name.to_string());
    let Some(mut accept) = a.dialog.accept.take() else { return };
    a.dialog.accept = Some(Box::new(move |a| {
        let new = a.ui().global::<DialogState>().get_name().trim().to_string();
        accept(a);
        if !new.is_empty() {
            let new = schema::full_name(schema.as_deref(), &new);
            for t in a.tabs.iter_mut().filter(|t| t.conn == conn) {
                match &mut t.page {
                    Page::Table(p) if p.name.eq_ignore_ascii_case(&old) => {
                        (p.name, t.title) = (new.clone(), new.clone());
                    }
                    Page::Structure(p) if p.name.eq_ignore_ascii_case(&old) => {
                        (p.name, t.title) = (new.clone(), format!("{new} (structure)"));
                    }
                    _ => {}
                }
            }
            tabs::bar(a);
        }
    }));
}

pub fn drop_column(a: &mut App, i: i32) {
    let Some((conn, t)) = current(a) else { return };
    let Some(c) = usize::try_from(i).ok().and_then(|i| t.columns.get(i)) else { return };
    let sql = ddl::drop_column(a.kind(&conn), &t.full_name(), &c.name, c.default_name.as_deref());
    let title = format!("Drop column {}?", c.name);
    let text = "The column and all its values are deleted. This cannot be undone.";
    confirm_change(a, &conn, &title, text, sql);
}

fn confirm_change(a: &mut App, conn: &str, title: &str, text: &str, sql: String) {
    let conn = conn.to_string();
    let run = sql.clone();
    dialogs::confirm(a, title, text, &sql, "Drop", true, move |a| tree_ui::change(a, &conn, vec![run], |_| {}));
}

pub fn drop(a: &mut App, conn: &str, o: &ObjectInfo) {
    let sql = tree_ui::drop_sql(a, conn, o);
    let title = format!("Drop {} {}?", o.kind.word(), o.full_name());
    if o.kind != ObjectKind::Table {
        let text = match o.kind {
            ObjectKind::View => "The view is deleted. The rows of its tables stay.",
            ObjectKind::Index => "The index is deleted. The rows stay; some queries may get slower.",
            ObjectKind::Trigger => "The trigger is deleted.",
            _ => "Queries and programs that use it stop working. This cannot be undone.",
        };
        return confirm_change(a, conn, &title, text, sql);
    }
    let Some(s) = a.session(conn) else { return };
    let (conn, name) = (conn.to_string(), o.full_name());
    let server = a.kind(&conn).is_server();
    a.spawn(async move { s.referenced_by(&name).await }, move |a, r| {
        let mut text = "The table and all its rows are deleted. This cannot be undone.".to_string();
        if let Ok(tables) = r
            && !tables.is_empty()
        {
            text.push_str(&format!(
                "\n\nThese tables have a foreign key to it and {}: {}",
                if server { "must be dropped or changed first" } else { "will point to nothing" },
                tables.join(", ")
            ));
        }
        confirm_change(a, &conn, &title, &text, sql);
    });
}

fn drop_named(a: &mut App, i: i32, kind: ObjectKind) {
    let Some((conn, t)) = current(a) else { return };
    let Ok(i) = usize::try_from(i) else { return };
    let name = match kind {
        ObjectKind::Index => t.indexes.get(i).map(|x| x.name.clone()),
        _ => t.triggers.get(i).map(|x| x.0.clone()),
    };
    if let Some(name) = name {
        drop(
            a,
            &conn,
            &ObjectInfo { kind, schema: t.schema.clone(), name, parent: t.full_name(), ..Default::default() },
        );
    }
}

pub fn drop_index(a: &mut App, i: i32) {
    drop_named(a, i, ObjectKind::Index);
}

pub fn drop_trigger(a: &mut App, i: i32) {
    drop_named(a, i, ObjectKind::Trigger);
}

pub fn add_index(a: &mut App) {
    if let Some((conn, t)) = current(a) {
        new_index(a, &conn, &t.full_name());
    }
}

pub fn new_index(a: &mut App, conn: &str, table: &str) {
    let Some(s) = a.session(conn) else { return };
    let (conn, name) = (conn.to_string(), table.to_string());
    a.spawn(async move { s.table(&name).await }, move |a, r| {
        let t = match r {
            Ok(t) => t,
            Err(e) => return a.error(e),
        };
        dialogs::open(a, "index", &format!("New index on {}", t.name), "", "Create index");
        let ui = a.ui();
        let d = ui.global::<DialogState>();
        d.set_name(format!("{}_index", t.name).into());
        let picks: Vec<PickItem> =
            t.columns.iter().map(|c| PickItem { name: c.name.as_str().into(), checked: false }).collect();
        d.set_picks(ModelRc::new(VecModel::from(picks)));
        let kind = a.kind(&conn);
        // Checked columns in the order they were checked.
        let order = std::cell::RefCell::new(Vec::<String>::new());
        dialogs::structure(a, &conn, move |a| {
            let ui = a.ui();
            let d = ui.global::<DialogState>();
            let checked: Vec<String> = d.get_picks().iter().filter(|p| p.checked).map(|p| p.name.into()).collect();
            let mut order = order.borrow_mut();
            order.retain(|c| checked.contains(c));
            for c in checked {
                if !order.contains(&c) {
                    order.push(c);
                }
            }
            ddl::create_index(kind, &d.get_name(), &t.full_name(), &order, d.get_unique())
        });
    });
}
