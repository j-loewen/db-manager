//! The dialog for opening files and connecting to servers.

use crate::state::*;
use crate::*;
use dbm_core::{Connection, DbKind, conn_string};
use slint::{ModelRc, SharedString, VecModel};

/// What the dialog works on.
#[derive(Default)]
pub struct Connecting {
    /// The left side, as shown.
    items: Vec<Connection>,
    /// What the fields were filled from.
    base: Connection,
    /// `base` itself is changed, not a new one made.
    editing: bool,
}

const ROW: f32 = 42.0;
const HEADER: f32 = 28.0;

pub fn open(a: &mut App) {
    a.connecting = Connecting::default();
    show(a, "Connect", "Connect");
    let ui = a.ui();
    let s = ui.global::<ConnectState>();
    s.set_editing(false);
    s.set_filter(Default::default());
    list(a);
    if a.connecting.items.is_empty() {
        new(a);
    } else {
        pick(a, 0);
    }
}

pub fn edit(a: &mut App, id: &str) {
    let c = a.connection(server_of(id));
    if tree_ui::has_unsaved(a, &c.id) {
        return a.notice("Save or discard the changes in the tabs of this database first.", true);
    }
    a.connecting = Connecting { editing: true, ..Default::default() };
    show(a, &format!("Edit {}", c.name), "Save and connect");
    a.ui().global::<ConnectState>().set_editing(true);
    fill(a, c);
}

fn show(a: &mut App, title: &str, action: &str) {
    dialogs::open(a, "connect", title, "", action);
    let ui = a.ui();
    let s = ui.global::<ConnectState>();
    let kinds: Vec<SharedString> = DbKind::ALL.iter().map(|k| k.label().into()).collect();
    s.set_kinds(ModelRc::new(VecModel::from(kinds)));
    s.set_can_save_password(credential::supported());
    s.set_tab(0);
    a.dialog.accept = Some(Box::new(accept));
}

/// Fills the list on the left.
fn list(a: &mut App) {
    let ui = a.ui();
    let s = ui.global::<ConnectState>();
    let filter = s.get_filter().trim().to_lowercase();
    let mut items = a.connections.recent();
    items.retain(|c| {
        filter.is_empty() || format!("{} {} {}", c.name, detail(c), c.kind.label()).to_lowercase().contains(&filter)
    });
    let (mut rows, mut y, mut group) = (Vec::new(), 0.0, "");
    for c in &items {
        let new = if c.favorite { "Favourites" } else { "Recent" };
        let header = if new == group { "" } else { new };
        group = new;
        if !header.is_empty() {
            y += HEADER;
        }
        let open = is_open(a, c);
        rows.push(RecentItem {
            header: header.into(),
            icon: if c.kind.is_server() { "server" } else { "database" }.into(),
            name: c.name.as_str().into(),
            detail: detail(c).into(),
            favorite: c.favorite,
            open,
            y,
        });
        y += ROW;
    }
    s.set_items(ModelRc::new(VecModel::from(rows)));
    s.set_list_height(y);
    a.connecting.items = items;
    mark(a);
}

/// "SQL Server · box · shop · sa"
fn detail(c: &Connection) -> String {
    if !c.kind.is_server() {
        return c.place();
    }
    let who = if c.windows_login { "Windows user" } else { &c.user };
    [c.kind.label(), &c.place(), who].into_iter().filter(|p| !p.is_empty()).collect::<Vec<_>>().join(" · ")
}

fn is_open(a: &App, c: &Connection) -> bool {
    !c.id.is_empty() && a.conns.iter().any(|(id, conn)| belongs(id, &c.id) && matches!(conn.link, Link::Open(_)))
}

/// Selects the row the fields were filled from.
fn mark(a: &App) {
    let c = &a.connecting;
    let known = c.base.kind.is_server() && !c.base.server.is_empty() || !c.base.path.as_os_str().is_empty();
    let i = c.items.iter().position(|o| known && o.id == c.base.id && o.same_target(&c.base));
    a.ui().global::<ConnectState>().set_selected(i.map_or(-1, |i| i as i32));
}

pub fn filter(a: &mut App) {
    list(a);
    let selected = a.ui().global::<ConnectState>().get_selected();
    if selected < 0 && !a.connecting.items.is_empty() {
        pick(a, 0);
    }
}

pub fn pick(a: &mut App, i: i32) {
    let Some(c) = usize::try_from(i).ok().and_then(|i| a.connecting.items.get(i)).cloned() else { return };
    fill(a, c);
}

/// Up and down in the list.
pub fn step(a: &mut App, by: i32) {
    let last = a.connecting.items.len() as i32 - 1;
    let now = a.ui().global::<ConnectState>().get_selected();
    if last >= 0 {
        pick(a, (now + by).clamp(0, last));
    }
}

/// Empty fields, for the same type of database.
pub fn new(a: &mut App) {
    let kind = a.connecting.base.kind;
    fill(a, Connection { kind, save_password: true, ..Default::default() });
    let ui = a.ui();
    let s = ui.global::<ConnectState>();
    s.set_focus_request(s.get_focus_request() + 1);
}

fn fill(a: &mut App, mut c: Connection) {
    let mut locked = false;
    if c.password.is_empty() && c.save_password && c.kind.is_server() {
        c.password = credential::read(&c.secret()).unwrap_or_default();
        locked = c.password.is_empty() && credential::locked(&c.secret());
    }
    let ui = a.ui();
    ui.global::<ConnectState>().set_password_locked(locked);
    ui.global::<DialogState>().set_error(Default::default());
    let s = ui.global::<ConnectState>();
    s.set_name(if c.name == c.default_name() { "" } else { &c.name }.into());
    set_fields(&s, &c);
    s.set_password(c.password.as_str().into());
    s.set_save_password(c.save_password && credential::supported());
    s.set_conn_string(conn_string::write(&c).into());
    s.set_note(Default::default());
    a.connecting.base = c;
    mark(a);
}

/// The fields that a connection string has too.
fn set_fields(s: &ConnectState, c: &Connection) {
    s.set_kind(DbKind::ALL.iter().position(|k| *k == c.kind).unwrap_or(0) as i32);
    s.set_path(c.path.display().to_string().into());
    s.set_server(c.server.as_str().into());
    s.set_login(i32::from(c.windows_login));
    s.set_user(c.user.as_str().into());
    s.set_database(c.database.as_str().into());
    s.set_trust(c.trust_certificate);
    s.set_read_only(c.read_only);
}

/// What is entered now.
fn entered(a: &App) -> Connection {
    let ui = a.ui();
    let s = ui.global::<ConnectState>();
    let text = |s: SharedString| s.trim().to_string();
    let kind = usize::try_from(s.get_kind()).ok().and_then(|i| DbKind::ALL.get(i)).copied().unwrap_or_default();
    let base = &a.connecting.base;
    let mut c = Connection {
        id: base.id.clone(),
        favorite: base.favorite,
        last_used: base.last_used,
        name: text(s.get_name()),
        kind,
        read_only: s.get_read_only(),
        ..Default::default()
    };
    if kind.is_server() {
        c.server = text(s.get_server());
        c.database = text(s.get_database());
        c.trust_certificate = kind != DbKind::Oracle && s.get_trust();
        c.windows_login = kind == DbKind::SqlServer && s.get_login() == 1;
        if !c.windows_login {
            c.user = text(s.get_user());
            c.password = s.get_password().into();
            c.save_password = s.get_save_password();
        }
    } else {
        // Explorer copies paths with quotes.
        let path = text(s.get_path());
        let path = path.trim_matches('"');
        if !path.is_empty() {
            c.path = std::path::absolute(path).unwrap_or_else(|_| path.into());
        }
    }
    if c.name.is_empty() {
        c.name = c.default_name();
    }
    c
}

/// 0 the fields, 1 the connection string.
pub fn tab(a: &mut App, tab: i32) {
    let ui = a.ui();
    let s = ui.global::<ConnectState>();
    ui.global::<DialogState>().set_error(Default::default());
    if tab == 1 && s.get_tab() == 0 {
        s.set_conn_string(conn_string::write(&entered(a)).into());
        s.set_note(Default::default());
    }
    s.set_tab(tab);
}

/// Takes the connection string over into the fields.
pub fn string_edited(a: &mut App) -> Result<(), String> {
    let ui = a.ui();
    let s = ui.global::<ConnectState>();
    ui.global::<DialogState>().set_error(Default::default());
    s.set_note(Default::default());
    let before = entered(a);
    let parsed = conn_string::parse(&s.get_conn_string(), before.kind)?;
    let c = parsed.connection;
    // A password only goes to the server it was entered for.
    if !c.password.is_empty() {
        s.set_password(c.password.as_str().into());
    } else if c.secret() != before.secret() {
        s.set_password(Default::default());
    }
    // Nor does the name of another database fit.
    let base = &a.connecting.base;
    if !a.connecting.editing && !c.same_target(base) && s.get_name() == base.name.as_str() {
        s.set_name(Default::default());
    }
    set_fields(&s, &c);
    if !parsed.unused.is_empty() {
        s.set_note(format!("Not used: {}", parsed.unused.join(", ")).into());
    }
    Ok(())
}

pub fn browse(a: &mut App) {
    let n = a.dialog_count;
    let dialog = tree_ui::file_dialog(a).set_title("Open database");
    a.spawn(dialog.pick_file(), move |a, file| {
        if let Some(file) = file.filter(|_| a.dialog_count == n) {
            a.ui().global::<ConnectState>().set_path(file.path().display().to_string().into());
        }
    });
}

pub fn new_file(a: &mut App) {
    dialogs::close(a);
    tree_ui::new_database(a);
}

pub fn favorite(a: &mut App, i: i32) {
    let Some(c) = usize::try_from(i).ok().and_then(|i| a.connecting.items.get(i)).cloned() else { return };
    for o in a.connections.iter_mut().filter(|o| o.same_target(&c)) {
        o.favorite = !c.favorite;
    }
    if a.connecting.base.same_target(&c) {
        a.connecting.base.favorite = !c.favorite;
    }
    a.save_connections();
    list(a);
}

/// Takes it off the list, and its password out of the credential store.
pub fn forget(a: &mut App, i: i32) {
    let Some(c) = usize::try_from(i).ok().and_then(|i| a.connecting.items.get(i)).cloned() else { return };
    if is_open(a, &c) {
        return;
    }
    if !c.id.is_empty() {
        tabs::close_connection(a, &c.id);
        a.conns.retain(|id, _| !belongs(id, &c.id));
    }
    a.connections.forget(&c);
    a.save_connections();
    server_ui::forget_password(a, &c);
    list(a);
    tree_ui::show(a);
    if a.connecting.base.same_target(&c) {
        if a.connecting.items.is_empty() { new(a) } else { pick(a, i.min(a.connecting.items.len() as i32 - 1)) }
    }
}

/// Connects with what is entered; only what works is kept.
fn accept(a: &mut App) {
    let ui = a.ui();
    let d = ui.global::<DialogState>();
    if ui.global::<ConnectState>().get_tab() == 1
        && let Err(e) = string_edited(a)
    {
        return d.set_error(e.into());
    }
    let mut c = entered(a);
    let n = a.dialog_count;
    let target = c.secret();
    let unlocked = move |a: &mut App| {
        // Cancelled meanwhile.
        if a.dialog_count != n {
            return;
        }
        let ui = a.ui();
        ui.global::<DialogState>().set_busy(false);
        ui.global::<ConnectState>().set_password(credential::read(&target).unwrap_or_default().into());
        accept(a);
    };
    if server_ui::unlock_first(a, &c, unlocked) {
        return d.set_busy(true);
    }
    let missing = match () {
        () if !c.kind.is_server() && c.path.as_os_str().is_empty() => "Choose a file.",
        () if !c.kind.is_server() => "",
        () if c.server.is_empty() => "Enter the server's name or address.",
        () if c.kind == DbKind::Oracle && c.database.is_empty() => "Enter the service name.",
        () if !c.windows_login && c.user.is_empty() => "Enter the user name.",
        () if c.needs_password() => "Enter the password.",
        () => "",
    };
    d.set_error(missing.into());
    if !missing.is_empty() {
        return;
    }
    if !a.connecting.editing {
        // The same database is not listed twice.
        let known = a.connections.connections.iter().find(|o| o.same_target(&c));
        c.id = known.map(|o| o.id.clone()).unwrap_or_default();
    }
    let old = a.connections.get(&c.id).cloned();
    if let Some(old) = &old
        && is_open(a, old)
    {
        let same =
            Connection { password: c.password.clone(), favorite: c.favorite, last_used: c.last_used, ..old.clone() };
        if same == c && (old.password == c.password || c.windows_login) {
            dialogs::close(a);
            return tree_ui::reveal(a, &c.id);
        }
        if tree_ui::has_unsaved(a, &old.id) {
            return d.set_error("Save or discard the changes in the tabs of this database first.".into());
        }
    }
    d.set_busy(true);
    let (n, info) = (a.dialog_count, c.clone());
    a.spawn(tree_ui::open(info), move |a, r| {
        // Cancelled meanwhile.
        if a.dialog_count != n {
            return;
        }
        let ui = a.ui();
        let d = ui.global::<DialogState>();
        d.set_busy(false);
        match r {
            Ok(loaded) => keep(a, old, c, loaded),
            Err(e) => d.set_error(e.message.into()),
        }
    });
}

fn keep(a: &mut App, old: Option<Connection>, mut c: Connection, loaded: tree_ui::Loaded) {
    dialogs::close(a);
    let remembered = a.connections.take_from_history(&c);
    match a.connections.connections.iter().position(|x| x.id == c.id) {
        Some(i) => {
            if old.as_ref().is_some_and(|o| o.key() != c.key()) {
                tabs::close_connection(a, &c.id);
            }
            a.conns.retain(|id, _| !belongs(id, &c.id));
            c.favorite = a.connections.connections[i].favorite;
            a.connections.connections[i] = c.clone();
        }
        None => {
            c.favorite = remembered.is_some_and(|r| r.favorite);
            c = a.connections.add(c);
        }
    }
    a.save_connections();
    if let Some(old) = old.filter(|o| o.secret() != c.secret()) {
        server_ui::forget_password(a, &old);
    }
    if c.kind.is_server() && !c.windows_login {
        server_ui::store(a, c.secret(), if c.save_password { c.password.clone() } else { String::new() });
    }
    a.conns.entry(c.id.clone()).or_default().expanded = true;
    tree_ui::connect_with(a, &c.id, Ok(loaded));
    tree_ui::reveal(a, &c.id);
}

/// Remembers when it was opened.
pub fn used(a: &mut App, id: &str) {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let id = server_of(id);
    if let Some(c) = a.connections.connections.iter_mut().find(|c| c.id == id) {
        c.last_used = now;
        a.save_connections();
    }
}
