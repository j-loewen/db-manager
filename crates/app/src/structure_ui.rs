//! A tab with a table's structure, and the dialogs that change it.

use crate::editor_ui::Pane;
use crate::state::*;
use crate::*;
use dbm_core::ddl;
use dbm_core::replace::{replace, trigger_events};
use dbm_core::schema::{ObjectInfo, ObjectKind, TableInfo};
use dbm_core::{DbKind, schema};
use slint::{Model, ModelRc, VecModel};

pub struct StructureTab {
    /// The table or view.
    pub name: String,
    /// The index or trigger of it that is shown alone.
    pub part: Option<(ObjectKind, String)>,
    info: Option<TableInfo>,
    pub started: bool,
    error: String,
    pub pane: Pane,
    /// The SQL as it is in the database.
    original: String,
    /// Why saving failed.
    problem: String,
    saving: bool,
}

impl StructureTab {
    pub fn failed(&self) -> bool {
        self.started && !self.error.is_empty()
    }

    /// The SQL was changed and not saved.
    pub fn dirty(&self) -> bool {
        self.pane.editor.text() != self.original
    }
}

pub fn open(a: &mut App, conn: &str, name: &str) {
    open_tab(a, conn, name, None);
}

/// Opens an index or trigger of a table.
pub fn open_part(a: &mut App, conn: &str, table: &str, kind: ObjectKind, name: &str) {
    open_tab(a, conn, table, Some((kind, name.to_string())));
}

fn open_tab(a: &mut App, conn: &str, name: &str, part: Option<(ObjectKind, String)>) {
    let same = |t: &Tab| {
        t.conn == conn && matches!(&t.page, Page::Structure(s) if s.name.eq_ignore_ascii_case(name) && s.part == part)
    };
    if let Some(i) = a.tabs.iter().position(same) {
        return tabs::activate(a, i);
    }
    let title = match &part {
        Some((kind, name)) => format!("{name} ({})", kind.word()),
        None => format!("{name} (structure)"),
    };
    let tab = StructureTab {
        name: name.into(),
        part,
        info: None,
        started: false,
        error: String::new(),
        pane: Pane::new(""),
        original: String::new(),
        problem: String::new(),
        saving: false,
    };
    tabs::add(a, conn, title, Page::Structure(Box::new(tab)));
}

fn tab(a: &mut App, id: i32) -> Option<&mut StructureTab> {
    match &mut a.tab(id)?.page {
        Page::Structure(s) => Some(s),
        _ => None,
    }
}

type Part = Option<(ObjectKind, String)>;

/// The SQL of a page as it is in the database, and why it can only be read.
fn text_of(t: &TableInfo, part: &Part, kind: DbKind) -> Result<(String, &'static str), String> {
    let gone = |what: &str, name: &str| format!("There is no {what} named {name} on {} any more.", t.full_name());
    match part {
        Some((ObjectKind::Trigger, name)) => {
            let trigger = t.triggers.iter().find(|x| x.name == *name).ok_or_else(|| gone("trigger", name))?;
            let locked = if trigger.sql.is_empty() { "Its text is encrypted, or you may not see it" } else { "" };
            Ok((trigger.sql.clone(), locked))
        }
        Some((_, name)) => {
            let index = t.indexes.iter().find(|x| x.name == *name).ok_or_else(|| gone("index", name))?;
            let locked = match () {
                () if index.automatic => "Belongs to a key of the table",
                () if !index.exact => "This kind of index can only be changed with a query",
                () => "",
            };
            Ok((index.sql.clone(), locked))
        }
        None if t.kind == ObjectKind::View => {
            let hidden = t.sql.starts_with("-- The text of this view");
            let locked = match () {
                () if hidden => "Its text is encrypted, or you may not see it",
                () if t.sql.starts_with("CREATE MATERIALIZED") => "Change a materialized view with a query",
                () => "",
            };
            Ok((t.sql.clone(), locked))
        }
        None => {
            let mut sql = t.sql.clone();
            // MySQL has them in the CREATE TABLE.
            let apart = |i: &&dbm_core::schema::IndexInfo| !i.automatic && kind != DbKind::MySql;
            let indexes = t.indexes.iter().filter(apart).map(|i| &i.sql);
            // SQL Server wants a trigger alone in its batch.
            let end = if kind == DbKind::SqlServer { "\nGO\n\n" } else { ";\n\n" };
            for s in indexes.filter(|s| !s.is_empty()) {
                sql.push_str(end);
                sql.push_str(s);
            }
            let mut end = end;
            for s in t.triggers.iter().map(|t| &t.sql).filter(|s| !s.is_empty()) {
                sql.push_str(end);
                sql.push_str(s);
                if kind == DbKind::Oracle {
                    end = "\n/\n\n";
                }
            }
            Ok((sql, "Change a table in the visual editor, or with a query"))
        }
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
            loaded(a, id, &conn, r.map_err(|e| e.message));
            if a.is_current(id) {
                show(a, id);
            }
        },
    );
}

fn loaded(a: &mut App, id: i32, conn: &str, r: Result<TableInfo, String>) {
    let (kind, read_only) = (a.kind(conn), a.read_only(conn));
    let Some(t) = tab(a, id) else { return };
    let r = r.and_then(|info| Ok((text_of(&info, &t.part, kind)?, info)));
    let ((sql, locked), info) = match r {
        Ok(r) => r,
        // What was typed stays readable.
        Err(e) if t.dirty() => return t.problem = e,
        Err(e) => {
            (t.info, t.error) = (None, e);
            return;
        }
    };
    (t.info, t.error) = (Some(info), String::new());
    let fresh = Pane::new(&sql);
    // Typed in the meantime, or nothing new: the text stays as it is.
    if !t.dirty() && fresh.editor.text() != t.original {
        t.original = fresh.editor.text().to_string();
        t.pane = fresh;
        t.problem.clear();
    }
    t.pane.locked = read_only || !locked.is_empty();
}

/// What an index or trigger is like, in words.
fn facts(t: &TableInfo, part: &Part, kind: DbKind) -> Vec<StructureItem> {
    let mut out = vec![("Table", t.full_name())];
    match part {
        Some((ObjectKind::Index, name)) => {
            let Some(i) = t.indexes.iter().find(|i| i.name == *name) else { return Vec::new() };
            let down = |n: usize| i.descending.get(n).is_some_and(|d| *d);
            let columns = i.columns.iter().enumerate();
            let columns = columns.map(|(n, c)| if down(n) { format!("{c} (descending)") } else { c.clone() });
            out.push(("Columns", columns.collect::<Vec<_>>().join(", ")));
            if !i.included.is_empty() {
                out.push(("Included columns", i.included.join(", ")));
            }
            out.push(("Unique", if i.unique { "yes" } else { "no" }.into()));
            if !i.kind.is_empty() {
                out.push(("Kind", i.kind.clone()));
            }
            if let Some(f) = &i.filter {
                out.push(("Only rows with", f.clone()));
            }
        }
        Some((_, name)) => {
            let Some(x) = t.triggers.iter().find(|x| x.name == *name) else { return Vec::new() };
            out.push(("Runs", trigger_events(kind, &x.sql)));
            // MySQL cannot disable one.
            if kind.is_server() && kind != DbKind::MySql {
                out.push(("Enabled", if x.disabled { "no" } else { "yes" }.into()));
            }
        }
        None => return Vec::new(),
    }
    out.into_iter()
        .filter(|f| !f.1.trim().is_empty())
        .map(|(name, detail)| StructureItem { name: name.into(), detail: detail.into(), ..Default::default() })
        .collect()
}

pub fn show(a: &mut App, id: i32) {
    let ui = a.ui();
    let state = ui.global::<StructureState>();
    let Some(conn) = a.tab(id).map(|t| t.conn.clone()) else { return };
    let (kind, read_only) = (a.kind(&conn), a.read_only(&conn));
    state.set_visual(a.settings.structure_visual);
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
        checks: vec![],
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
            can_open: !i.sql.is_empty(),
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
            let name = if k.name.is_empty() { String::new() } else { format!(" · {}", k.name) };
            StructureItem {
                name: k.columns.join(", ").into(),
                detail: format!("→ {to}{rules}{name}").into(),
                can_drop: !read_only,
                ..Default::default()
            }
        })
        .collect();
    let triggers: Vec<StructureItem> = info
        .triggers
        .iter()
        .map(|x| StructureItem {
            name: x.name.as_str().into(),
            detail: trigger_events(kind, &x.sql).into(),
            can_drop: !read_only,
            can_open: true,
        })
        .collect();
    state.set_columns(ModelRc::new(VecModel::from(columns)));
    state.set_indexes(ModelRc::new(VecModel::from(indexes)));
    state.set_keys(ModelRc::new(VecModel::from(keys)));
    let key = ddl::key_columns(info);
    let primary = if key.is_empty() { Vec::new() } else { vec![key.join(", ")] };
    let primary = primary.into_iter().map(|name| StructureItem { name: name.into(), ..Default::default() });
    state.set_primary(ModelRc::new(VecModel::from(primary.collect::<Vec<_>>())));
    let checks = info.checks.iter().map(|c| StructureItem {
        name: c.condition.split_whitespace().collect::<Vec<_>>().join(" ").into(),
        detail: c.name.as_str().into(),
        can_drop: !read_only,
        ..Default::default()
    });
    state.set_checks(ModelRc::new(VecModel::from(checks.collect::<Vec<_>>())));
    state.set_triggers(ModelRc::new(VecModel::from(triggers)));
    let loaded = !info.name.is_empty();
    let locked = match text_of(info, &t.part, kind) {
        _ if !loaded => "",
        _ if read_only => "The database is open read-only",
        Ok((_, why)) => why,
        Err(_) => "",
    };
    state.set_facts(ModelRc::new(VecModel::from(facts(info, &t.part, kind))));
    state.set_kind(t.part.as_ref().map_or(info.kind, |p| p.0).word().into());
    state.set_editable(is_table && !read_only && loaded);
    let automatic = |name: &str| info.indexes.iter().any(|i| i.name == name && i.automatic);
    state.set_can_drop(loaded && !read_only && t.part.as_ref().is_some_and(|p| !automatic(&p.1)));
    state.set_locked(locked.into());
    state.set_saving(t.saving);
    state.set_problem(t.problem.as_str().into());
    let status = if loaded && t.part.is_none() { format!("{} columns", info.columns.len()) } else { String::new() };
    tabs::status(a, status);
    editor_ui::draw(a);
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

/// The text was drawn; it may be different now.
pub fn touched(a: &mut App) {
    let ui = a.ui();
    let Some(Page::Structure(t)) = a.current().map(|t| &t.page) else { return };
    let (state, dirty) = (ui.global::<StructureState>(), t.dirty());
    if state.get_dirty() != dirty {
        state.set_dirty(dirty);
    }
    tabs::bar(a);
}

pub fn reload(a: &mut App) {
    let Some(id) = a.current().map(|t| t.id) else { return };
    if tab(a, id).is_some_and(|t| t.dirty()) {
        let text = "The changed SQL in this tab is not saved.";
        return dialogs::confirm(a, "Reload and lose the changes?", text, "", "Reload", true, move |a| {
            discard(a);
            load(a, id);
        });
    }
    load(a, id);
}

/// Goes back to the SQL as it is in the database.
pub fn discard(a: &mut App) {
    if let Some(Page::Structure(t)) = a.current().map(|t| &mut t.page) {
        let all = 0..t.pane.editor.text().len();
        // One step, so that it can be undone.
        t.pane.editor.replace(all, &t.original);
        t.pane.editor.move_to(0, false);
        t.pane.show_cursor();
        t.problem.clear();
        a.ui().global::<StructureState>().set_problem(Default::default());
        editor_ui::draw(a);
    }
}

pub fn toggle_visual(a: &mut App) {
    a.settings.structure_visual = !a.settings.structure_visual;
    a.ui().global::<StructureState>().set_visual(a.settings.structure_visual);
    a.save_settings();
}

/// Puts the SQL in the place of what is in the database.
pub fn save(a: &mut App) {
    let Some(id) = a.current().map(|t| t.id) else { return };
    let Some(conn) = a.tab(id).map(|t| t.conn.clone()) else { return };
    let kind = a.kind(&conn);
    let Some(t) = tab(a, id).filter(|t| t.dirty() && !t.pane.locked && !t.saving) else { return };
    let Some(info) = &t.info else { return };
    let sql = t.pane.editor.text().to_string();
    let part = t.part.as_ref().map(|p| (p.0, p.1.as_str()));
    match replace(kind, info, part, &sql) {
        Err(e) => {
            t.problem = e;
            show(a, id);
        }
        Ok(all) if part.is_some_and(|p| p.0 == ObjectKind::Index) => {
            let text = "The index is dropped and made again. On a large table this can take a while, and others may have to wait.";
            let all = all.join(";\n\n");
            dialogs::confirm(a, "Make this index again?", text, &all, "Make again", false, move |a| {
                save_now(a, id, &conn, sql)
            });
        }
        Ok(_) => save_now(a, id, &conn, sql),
    }
}

fn save_now(a: &mut App, id: i32, conn: &str, sql: String) {
    let kind = a.kind(conn);
    let Some(s) = a.session(conn) else { return a.error("The database is not open.") };
    a.ui().global::<AppState>().set_notice(Default::default());
    let Some(t) = tab(a, id) else { return };
    let (name, part, original) = (t.name.clone(), t.part.clone(), t.original.clone());
    t.saving = true;
    t.pane.locked = true;
    t.problem.clear();
    if a.is_current(id) {
        show(a, id);
    }
    let (conn, text) = (conn.to_string(), sql.clone());
    let work = async move {
        // What is there now counts, not what was there when it was opened.
        let now = s.table(&name).await.map_err(|e| (e.message, None))?;
        let (old, _) = text_of(&now, &part, kind).map_err(|e| (e, None))?;
        if Pane::new(&old).editor.text() != original {
            let why = "Someone else has changed it since you opened it. Copy your text and reload (F5).";
            return Err((why.to_string(), None));
        }
        // Line breaks as they were.
        let sql = if old.contains("\r\n") { sql.replace('\n', "\r\n") } else { sql };
        let part = part.as_ref().map(|p| (p.0, p.1.as_str()));
        let all = replace(kind, &now, part, &sql).map_err(|e| (e, None))?;
        let main = all.iter().find(|s| !s.starts_with("DROP ")).cloned().unwrap_or_default();
        let Err(mut e) = s.change_structure(all).await else { return Ok(()) };
        let line = e.offset.and_then(|at| main.get(..at)).map(|s| s.matches('\n').count());
        if matches!(kind, DbKind::Oracle | DbKind::MySql) && part.is_some() {
            put_back(&*s, &now, part, &old, &mut e.message).await;
        }
        Err((e.message, line))
    };
    a.spawn(work, move |a, r| {
        let Some(t) = tab(a, id) else { return };
        t.saving = false;
        t.pane.locked = false;
        match r {
            Ok(()) => {
                t.original = text;
                let what =
                    t.part.as_ref().map_or("View", |p| if p.0 == ObjectKind::Index { "Index" } else { "Trigger" });
                a.notice(format!("{what} saved"), false);
                tree_ui::after_change(a, &conn);
            }
            Err((e, line)) => {
                t.problem = e;
                if let Some(line) = line.filter(|l| *l < t.pane.editor.line_count()) {
                    let at = t.pane.editor.line(line).start;
                    t.pane.error_at = Some((at, t.pane.editor.version));
                    t.pane.editor.move_to(at, false);
                    t.pane.show_cursor();
                }
            }
        }
        if a.is_current(id) {
            show(a, id);
        }
        tabs::bar(a);
    });
}

/// Oracle keeps a trigger with errors; there and in MySQL what was dropped is
/// gone at once: what was there before comes back.
async fn put_back(
    s: &dyn dbm_drivers::Session,
    before: &TableInfo,
    part: Option<(ObjectKind, &str)>,
    old: &str,
    message: &mut String,
) {
    let kind = s.kind();
    let all = match part {
        Some((ObjectKind::Index, _)) => vec![old.to_string()],
        _ => replace(kind, before, part, old).unwrap_or_default(),
    };
    // In MySQL the old one is dropped already.
    let all = all.into_iter().filter(|s| !s.starts_with("DROP ")).collect();
    // Fails also when nothing was changed yet, so what is there now counts.
    let _ = s.change_structure(all).await;
    let part = part.map(|p| (p.0, p.1.to_string()));
    let now = s.table(&before.full_name()).await.ok();
    let back = now.and_then(|t| text_of(&t, &part, kind).ok()).is_some_and(|t| t.0 == old);
    *message = message
        .replace("was created, but it has errors and cannot be used:", "has errors:")
        .replace("\nThe statements before this one were carried out.", "");
    message.push_str(match back {
        true => "\nIt was not saved; the version before is still in use.",
        false => "\nThe version before could not be put back. Copy your text and make it with a query.",
    });
}

pub fn open_table(a: &mut App) {
    if let Some((conn, t)) = current(a) {
        open(a, &conn, &t.full_name());
    }
}

pub fn open_index(a: &mut App, i: i32) {
    if let Some((conn, t)) = current(a)
        && let Some(x) = usize::try_from(i).ok().and_then(|i| t.indexes.get(i))
    {
        open_part(a, &conn, &t.full_name(), ObjectKind::Index, &x.name);
    }
}

pub fn open_trigger(a: &mut App, i: i32) {
    if let Some((conn, t)) = current(a)
        && let Some(x) = usize::try_from(i).ok().and_then(|i| t.triggers.get(i))
    {
        open_part(a, &conn, &t.full_name(), ObjectKind::Trigger, &x.name);
    }
}

/// Drops the index or trigger of this tab.
pub fn drop_this(a: &mut App) {
    let Some(Page::Structure(s)) = a.current().map(|t| &t.page) else { return };
    let Some((kind, name)) = s.part.clone() else { return };
    let Some((conn, t)) = current(a) else { return };
    drop(a, &conn, &ObjectInfo { kind, schema: t.schema.clone(), name, parent: t.full_name(), ..Default::default() });
}

pub fn open_rows(a: &mut App) {
    if let Some((conn, t)) = current(a) {
        table_ui::open(a, &conn, &t.full_name());
    }
}

pub fn copy_sql(a: &mut App) {
    if let Some(Page::Structure(t)) = a.current().map(|t| &t.page) {
        let sql = t.pane.editor.text().to_string();
        a.copy(sql);
        a.notice("Copied", false);
    }
}

// --- Changing ------------------------------------------------------------------------

fn column(kind: DbKind) -> NewColumn {
    NewColumn { r#type: kind.usual_types().1.into(), ..Default::default() }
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
    d.set_existing_column(false);
    let kind = a.kind(conn);
    let id = NewColumn { name: "id".into(), r#type: kind.usual_types().0.into(), key: true, ..Default::default() };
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
    let same = |k: &DbKind| {
        k.types().iter().copied().eq(types.iter().map(|t| t.to_string()).collect::<Vec<_>>().iter().map(String::as_str))
    };
    let kind = DbKind::ALL.into_iter().find(same).unwrap_or_default();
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
    d.set_existing_column(false);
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

/// Whether the rows of a table were edited and not saved.
fn unsaved_rows(a: &App, conn: &str, name: &str) -> bool {
    let unsaved = |t: &Tab| {
        t.conn == conn && matches!(&t.page, Page::Table(t) if t.name.eq_ignore_ascii_case(name) && t.changes() > 0)
    };
    a.tabs.iter().any(unsaved)
}

const SAVE_FIRST: &str = "Save or discard the changes in this table first.";

/// Changes a column; where only its name can be changed, asks for that.
pub fn change_column(a: &mut App, i: i32) {
    let Some((conn, t)) = current(a) else { return };
    let Some(old) = usize::try_from(i).ok().and_then(|i| t.columns.get(i)).cloned() else { return };
    let kind = a.kind(&conn);
    if !ddl::can_alter(&old) {
        return rename_column(a, &conn, &t, old.name);
    }
    if unsaved_rows(a, &conn, &t.full_name()) {
        return a.notice(SAVE_FIRST, true);
    }
    let text = if kind == DbKind::Sqlite {
        "The table is made anew with all its rows, unless only the name or UNIQUE changes. \
         For a number type, text such as 007 becomes 7; what is no number stays text. \
         On a large table this can take a while."
    } else {
        "A new type converts all values: some may be rounded or lose a part, such as the time of a date. \
         On a large table this can take a while, and others may have to wait."
    };
    dialogs::open(a, "table", &format!("Change column {}", old.name), text, "Change");
    // These make a numbered column and are no types for one that exists.
    let types = kind.types().iter().filter(|t| !t.contains("AUTO") && **t != "serial");
    let types: Vec<slint::SharedString> = types.map(|t| (*t).into()).collect();
    let ui = a.ui();
    let d = ui.global::<DialogState>();
    d.set_types(ModelRc::new(VecModel::from(types)));
    d.set_single_column(true);
    d.set_existing_column(true);
    let c = ddl::as_new(kind, &t, &old);
    let shown = NewColumn {
        name: c.name.into(),
        r#type: c.type_name.into(),
        key: c.key,
        not_null: c.not_null,
        unique: c.unique,
        default: c.default.into(),
    };
    d.set_columns(ModelRc::new(VecModel::from(vec![shown])));
    dialogs::structure_all(a, &conn, Some(t.clone()), move |a| {
        let columns = dialogs::new_columns(a);
        ddl::alter_column(kind, &t, &old, columns.first().ok_or("The column needs a name.")?)
    });
}

fn rename_column(a: &mut App, conn: &str, t: &TableInfo, c: String) {
    let kind = a.kind(conn);
    let (old, table) = (c.clone(), t.full_name());
    rename(a, conn, &format!("Rename column {c}"), &c, move |new| ddl::rename_column(kind, &table, &old, new));
}

pub fn rename_table(a: &mut App, conn: &str, name: &str) {
    let kind = a.kind(conn);
    let old = name.to_string();
    if unsaved_rows(a, conn, name) {
        return a.notice(SAVE_FIRST, true);
    }
    // A server keeps the table in its schema; only the name is asked for.
    let (schema, short) = if kind.has_schemas() { schema::split_name(name) } else { (None, name.to_string()) };
    rename(a, conn, &format!("Rename table {name}"), &short, move |new| ddl::rename_table(kind, &old, new));
    // Tabs of the old name would point to nothing.
    let (conn, old) = (conn.to_string(), name.to_string());
    let Some(mut accept) = a.dialog.accept.take() else { return };
    a.dialog.accept = Some(Box::new(move |a| {
        let new = a.ui().global::<DialogState>().get_name().trim().to_string();
        accept(a);
        if !new.is_empty() {
            let new = schema::full_name(schema.as_deref(), &kind.stored_name(&new));
            for t in a.tabs.iter_mut().filter(|t| t.conn == conn) {
                match &mut t.page {
                    Page::Table(p) if p.name.eq_ignore_ascii_case(&old) => {
                        (p.name, t.title) = (new.clone(), new.clone());
                    }
                    Page::Structure(p) if p.name.eq_ignore_ascii_case(&old) => {
                        p.name = new.clone();
                        if p.part.is_none() {
                            t.title = format!("{new} (structure)");
                        }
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
    confirm_change(a, &conn, &title, text, sql, |_| {});
}

fn confirm_change(
    a: &mut App,
    conn: &str,
    title: &str,
    text: &str,
    sql: String,
    done: impl FnOnce(&mut App) + Send + 'static,
) {
    let conn = conn.to_string();
    let (kind, run) = (a.kind(&conn), vec![sql.clone()]);
    let copied = run.clone();
    dialogs::confirm(a, title, text, &sql, "Drop", true, move |a| tree_ui::change(a, &conn, run, done));
    dialogs::copies(a, &copied, kind);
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
        let (c, part) = (conn.to_string(), Some((o.kind, o.name.clone())));
        let parent = o.parent.clone();
        return confirm_change(a, conn, &title, text, sql, move |a| {
            // Its own tab has nothing to show any more.
            tabs::close_where(a, |t| {
                t.conn == c && matches!(&t.page, Page::Structure(s) if s.part == part && s.name == parent)
            });
        });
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
        confirm_change(a, &conn, &title, &text, sql, |_| {});
    });
}

fn drop_named(a: &mut App, i: i32, kind: ObjectKind) {
    let Some((conn, t)) = current(a) else { return };
    let Ok(i) = usize::try_from(i) else { return };
    let name = match kind {
        ObjectKind::Index => t.indexes.get(i).map(|x| x.name.clone()),
        _ => t.triggers.get(i).map(|x| x.name.clone()),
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

/// The checked columns in the order they were checked.
fn picked(d: &DialogState, order: &mut Vec<String>) {
    let checked: Vec<String> = d.get_picks().iter().filter(|p| p.checked).map(|p| p.name.into()).collect();
    order.retain(|c| checked.contains(c));
    for c in checked {
        if !order.contains(&c) {
            order.push(c);
        }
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
            let mut order = order.borrow_mut();
            picked(&d, &mut order);
            ddl::create_index(kind, &d.get_name(), &t.full_name(), &order, d.get_unique())
        });
    });
}

// --- Foreign keys --------------------------------------------------------------------

fn texts<'a>(all: impl IntoIterator<Item = &'a str>) -> ModelRc<slint::SharedString> {
    ModelRc::new(VecModel::from(all.into_iter().map(Into::into).collect::<Vec<_>>()))
}

pub fn add_key(a: &mut App) {
    let Some((conn, t)) = current(a) else { return };
    if unsaved_rows(a, &conn, &t.full_name()) {
        return a.notice(SAVE_FIRST, true);
    }
    let kind = a.kind(&conn);
    let text = if kind == DbKind::Sqlite { "The table is made anew with all its rows." } else { "" };
    dialogs::open(a, "key", &format!("New foreign key on {}", t.name), text, "Create key");
    let tables: Vec<String> = a.conns.get(&conn).map_or_else(Vec::new, |c| {
        c.objects.iter().filter(|o| o.kind == ObjectKind::Table).map(|o| o.full_name()).collect()
    });
    let ui = a.ui();
    let d = ui.global::<DialogState>();
    d.set_key_table(Default::default());
    d.set_key_tables(texts(tables.iter().map(String::as_str)));
    d.set_key_from(texts(t.columns.iter().map(|c| c.name.as_str())));
    d.set_key_to(texts([]));
    d.set_key_pairs(ModelRc::new(VecModel::from(vec![KeyPair::default()])));
    let (delete, update) = ddl::key_rules(kind);
    d.set_delete_rules(texts(delete.iter().copied()));
    d.set_update_rules(texts(update.iter().copied()));
    d.set_delete_rule(0);
    d.set_update_rule(0);
    dialogs::structure_all(a, &conn, Some(t.clone()), move |a| {
        let ui = a.ui();
        let d = ui.global::<DialogState>();
        let rule = |all: &[&str], i: i32| {
            usize::try_from(i).ok().and_then(|i| all.get(i)).map(|r| r.to_string()).unwrap_or_default()
        };
        let typed = d.get_key_table();
        let table = one_of(&d.get_key_tables(), &typed);
        if table.is_none() && !typed.trim().is_empty() {
            return Err(format!("There is no table named {}.", typed.trim()));
        }
        let mut key = ddl::NewKey {
            name: d.get_name().into(),
            table: table.unwrap_or_default(),
            on_delete: rule(delete, d.get_delete_rule()),
            on_update: rule(update, d.get_update_rule()),
            ..Default::default()
        };
        for pair in d.get_key_pairs().iter() {
            // An empty line is not meant as a column.
            if pair.column.trim().is_empty() && pair.to.trim().is_empty() && d.get_key_pairs().row_count() > 1 {
                continue;
            }
            let find = |all: ModelRc<slint::SharedString>, typed: &str| match one_of(&all, typed) {
                None if !typed.trim().is_empty() => Err(format!("There is no column named {}.", typed.trim())),
                found => Ok(found.unwrap_or_default()),
            };
            key.columns.push(find(d.get_key_from(), &pair.column)?);
            key.to_columns.push(find(d.get_key_to(), &pair.to)?);
        }
        ddl::add_foreign_key(kind, &t, &key)
    });
}

/// The name that was typed, as it is written in the list.
fn one_of(all: &ModelRc<slint::SharedString>, typed: &str) -> Option<String> {
    let typed = typed.trim();
    let same = all.iter().find(|n| n == typed);
    same.or_else(|| all.iter().find(|n| n.to_lowercase() == typed.to_lowercase())).map(Into::into)
}

/// Another table to point to: offers its columns and takes its key.
pub fn key_table_edited(a: &mut App) {
    let ui = a.ui();
    let d = ui.global::<DialogState>();
    d.set_key_to(texts([]));
    dialogs::edited(a);
    let Some((conn, t)) = current(a) else { return };
    let (Some(name), Some(s)) = (one_of(&d.get_key_tables(), &d.get_key_table()), a.session(&conn)) else { return };
    let (shown, wanted) = (a.dialog_count, name.clone());
    a.spawn(async move { s.table(&name).await }, move |a, r| {
        let ui = a.ui();
        let d = ui.global::<DialogState>();
        // The dialog was closed, or another table chosen meanwhile.
        if a.dialog_count != shown || one_of(&d.get_key_tables(), &d.get_key_table()).as_ref() != Some(&wanted) {
            return;
        }
        let to = match r {
            Ok(to) => to,
            Err(e) => return d.set_error(e.message.into()),
        };
        d.set_key_to(texts(to.columns.iter().map(|c| c.name.as_str())));
        let mut key: Vec<_> = to.columns.iter().filter(|c| c.key > 0).collect();
        key.sort_by_key(|c| c.key);
        if !key.is_empty() {
            // Without a likely column, what was chosen on this side stays.
            let old: Vec<KeyPair> = d.get_key_pairs().iter().collect();
            let pair = |(n, c): (usize, &&schema::ColumnInfo)| KeyPair {
                column: match likely(&t, &to.name, &c.name) {
                    Some(name) => name.into(),
                    None => old.get(n).map(|p| p.column.clone()).unwrap_or_default(),
                },
                to: c.name.as_str().into(),
            };
            let pairs: Vec<KeyPair> = key.iter().enumerate().map(pair).collect();
            d.set_key_pairs(ModelRc::new(VecModel::from(pairs)));
        }
        dialogs::edited(a);
    });
}

/// The column that by its name points to `column` of `table`: customer_id or
/// CustomerId for the id of customers, or one of the same name outside the key.
fn likely(t: &TableInfo, table: &str, column: &str) -> Option<String> {
    let plain = |s: &str| s.to_lowercase().replace(['_', ' '], "");
    let (table, column) = (plain(table), plain(column));
    let one = table.strip_suffix('s').unwrap_or(&table);
    let find = |wanted: String| t.columns.iter().find(|c| c.key == 0 && plain(&c.name) == wanted);
    find(format!("{one}{column}"))
        .or_else(|| find(format!("{table}{column}")))
        .or_else(|| find(column))
        .map(|c| c.name.clone())
}

pub fn add_pair(a: &mut App) {
    let pairs = a.ui().global::<DialogState>().get_key_pairs();
    if let Some(m) = pairs.as_any().downcast_ref::<VecModel<KeyPair>>() {
        m.push(KeyPair::default());
    }
    dialogs::edited(a);
}

pub fn remove_pair(a: &mut App, i: i32) {
    let pairs = a.ui().global::<DialogState>().get_key_pairs();
    if let (Some(m), Ok(i)) = (pairs.as_any().downcast_ref::<VecModel<KeyPair>>(), usize::try_from(i))
        && i < m.row_count()
        && m.row_count() > 1
    {
        m.remove(i);
    }
    dialogs::edited(a);
}

pub fn drop_key(a: &mut App, i: i32) {
    let Some((conn, t)) = current(a) else { return };
    let Some((i, key)) = usize::try_from(i).ok().and_then(|i| Some((i, t.foreign_keys.get(i)?.clone()))) else {
        return;
    };
    let title = format!("Drop the foreign key on {}?", key.columns.join(", "));
    let text = format!("The rows stay, but {} is no longer checked against {}.", key.columns.join(", "), key.table);
    drop_part(a, conn, t, &title, text, |kind, t| ddl::drop_foreign_key(kind, t, i));
}

// --- Primary key and checks ----------------------------------------------------------

pub fn change_primary(a: &mut App) {
    let Some((conn, t)) = current(a) else { return };
    if unsaved_rows(a, &conn, &t.full_name()) {
        return a.notice(SAVE_FIRST, true);
    }
    let kind = a.kind(&conn);
    let key = ddl::key_columns(&t);
    let mut text = "The values of these columns together tell each row from all others.".to_string();
    if !key.is_empty() {
        text.push_str(" Without any column, the key is dropped.");
    }
    if kind == DbKind::Sqlite {
        text.push_str(" The table is made anew with all its rows.");
    }
    dialogs::open(a, "primary", &format!("Primary key of {}", t.name), &text, "Change key");
    let picks = t.columns.iter().map(|c| PickItem { name: c.name.as_str().into(), checked: c.key > 0 });
    a.ui().global::<DialogState>().set_picks(ModelRc::new(VecModel::from(picks.collect::<Vec<_>>())));
    let order = std::cell::RefCell::new(key);
    dialogs::structure_all(a, &conn, Some(t.clone()), move |a| {
        let mut order = order.borrow_mut();
        picked(&a.ui().global::<DialogState>(), &mut order);
        ddl::set_primary_key(kind, &t, &order)
    });
}

pub fn add_check(a: &mut App) {
    let Some((conn, t)) = current(a) else { return };
    if unsaved_rows(a, &conn, &t.full_name()) {
        return a.notice(SAVE_FIRST, true);
    }
    let kind = a.kind(&conn);
    let text = if kind == DbKind::Sqlite { "The table is made anew with all its rows." } else { "" };
    dialogs::open(a, "check", &format!("New check on {}", t.name), text, "Create check");
    a.ui().global::<DialogState>().set_value(Default::default());
    dialogs::structure_all(a, &conn, Some(t.clone()), move |a| {
        let ui = a.ui();
        let d = ui.global::<DialogState>();
        ddl::add_check(kind, &t, &d.get_name(), &d.get_value())
    });
}

pub fn drop_check(a: &mut App, i: i32) {
    let Some((conn, t)) = current(a) else { return };
    let Some((i, check)) = usize::try_from(i).ok().and_then(|i| Some((i, t.checks.get(i)?.clone()))) else { return };
    let text = format!("New and changed rows no longer have to meet: {}", check.condition);
    drop_part(a, conn, t, "Drop this check?", text, |kind, t| ddl::drop_check(kind, t, i));
}

/// Asks before a part of a table is dropped.
fn drop_part(
    a: &mut App,
    conn: String,
    t: TableInfo,
    title: &str,
    mut text: String,
    sql: impl Fn(DbKind, &TableInfo) -> Result<Vec<String>, String>,
) {
    if unsaved_rows(a, &conn, &t.full_name()) {
        return a.notice(SAVE_FIRST, true);
    }
    let kind = a.kind(&conn);
    let sql = match sql(kind, &t) {
        Ok(sql) => sql,
        Err(e) => return a.error(e),
    };
    if kind == DbKind::Sqlite {
        text.push_str("\n\nThe table is made anew with all its rows.");
    }
    let copied = sql.clone();
    dialogs::confirm(a, title, &text, &sql.join(";\n"), "Drop", true, move |a| {
        tree_ui::change_table(a, &conn, Some(t), sql, |_| {});
    });
    dialogs::copies(a, &copied, kind);
}
