//! Connecting to a server: its dialog, and the password.

use crate::state::*;
use crate::*;
use dbm_core::{Connection, DbKind};

pub fn add(a: &mut App) {
    let c = Connection { kind: DbKind::SqlServer, save_password: true, ..Default::default() };
    show(a, c, "Connect to SQL Server", "Connect");
}

pub fn edit(a: &mut App, id: &str) {
    let c = a.connection(server_of(id));
    let unsaved = tree_ui::has_unsaved(a, &c.id);
    if unsaved {
        return a.notice("Save or discard the changes in the tabs of this server first.", true);
    }
    let title = format!("Edit {}", c.name);
    show(a, c, &title, "Save and connect");
}

fn show(a: &mut App, mut c: Connection, title: &str, action: &str) {
    if c.password.is_empty() && !c.id.is_empty() {
        c.password = credential::read(&c.secret()).unwrap_or_default();
    }
    dialogs::open(a, "server", title, "", action);
    let ui = a.ui();
    let d = ui.global::<DialogState>();
    d.set_name(if c.name == c.server { "" } else { &c.name }.into());
    d.set_server(c.server.as_str().into());
    d.set_login(i32::from(c.windows_login));
    d.set_user(c.user.as_str().into());
    d.set_password(c.password.as_str().into());
    d.set_save_password(c.save_password && credential::SUPPORTED);
    d.set_can_save_password(credential::SUPPORTED);
    d.set_database(c.database.as_str().into());
    d.set_trust(c.trust_certificate);
    d.set_read_only(c.read_only);
    a.dialog.accept = Some(Box::new(move |a| accept(a, &c)));
}

/// Connects with what is entered; only what works is kept.
fn accept(a: &mut App, old: &Connection) {
    let ui = a.ui();
    let d = ui.global::<DialogState>();
    let field = |s: slint::SharedString| s.trim().to_string();
    let server = field(d.get_server());
    let windows_login = d.get_login() == 1;
    let c = Connection {
        name: Some(field(d.get_name())).filter(|n| !n.is_empty()).unwrap_or_else(|| server.clone()),
        server,
        windows_login,
        user: if windows_login { String::new() } else { field(d.get_user()) },
        password: if windows_login { String::new() } else { d.get_password().into() },
        save_password: d.get_save_password() && !windows_login,
        database: field(d.get_database()),
        trust_certificate: d.get_trust(),
        read_only: d.get_read_only(),
        ..old.clone()
    };
    let missing = match () {
        () if c.server.is_empty() => "Enter the server's name or address.",
        () if !windows_login && c.user.is_empty() => "Enter the user name.",
        () if c.needs_password() => "Enter the password.",
        () => "",
    };
    d.set_error(missing.into());
    if !missing.is_empty() {
        return;
    }
    d.set_busy(true);
    let (n, old, info) = (a.dialog_count, old.clone(), c.clone());
    a.spawn(tree_ui::open(info), move |a, r| {
        // Cancelled meanwhile.
        if a.dialog_count != n {
            return;
        }
        let ui = a.ui();
        let d = ui.global::<DialogState>();
        d.set_busy(false);
        match r {
            Ok(loaded) => keep(a, &old, c, loaded),
            Err(e) => d.set_error(e.message.into()),
        }
    });
}

fn keep(a: &mut App, old: &Connection, mut c: Connection, loaded: tree_ui::Loaded) {
    dialogs::close(a);
    let known = a.connections.connections.iter().position(|x| x.id == c.id && !c.id.is_empty());
    match known {
        Some(i) => {
            if old.key() != c.key() {
                tabs::close_connection(a, &c.id);
            }
            a.conns.retain(|id, _| !belongs(id, &c.id));
            a.connections.connections[i] = c.clone();
        }
        None => {
            c.id = a.connections.new_id();
            a.connections.connections.push(c.clone());
        }
    }
    a.save_connections();
    if known.is_some() && old.secret() != c.secret() {
        forget_password(a, old);
    }
    let result = credential::write(&c.secret(), if c.save_password { &c.password } else { "" });
    if let Err(e) = result.or_else(|e| if c.save_password { Err(e) } else { Ok(()) }) {
        a.error(format!("The password was not saved: {e}"));
    }
    tree_ui::connect_with(a, &c.id, Ok(loaded));
}

/// Deletes the stored password, unless another connection uses it.
pub fn forget_password(a: &App, c: &Connection) {
    if c.kind.is_server() && !a.connections.connections.iter().any(|o| o.secret() == c.secret() && o.save_password) {
        let _ = credential::write(&c.secret(), "");
    }
}

/// Makes sure that the password is known; false when it has to be asked for.
pub fn has_password(a: &mut App, id: &str) -> bool {
    let id = server_of(id);
    let Some(c) = a.connections.connections.iter_mut().find(|c| c.id == id) else { return true };
    if c.needs_password() && c.save_password {
        c.password = credential::read(&c.secret()).unwrap_or_default();
    }
    !c.needs_password()
}

/// Asks for the password and connects again.
pub fn ask(a: &mut App, id: &str, error: &str) {
    let c = a.connection(server_of(id));
    if !a.ui().global::<DialogState>().get_open().is_empty() {
        return;
    }
    dialogs::open(a, "password", &format!("Password for {}", c.name), &format!("User {}", c.user), "Connect");
    let ui = a.ui();
    let d = ui.global::<DialogState>();
    d.set_password(Default::default());
    d.set_can_save_password(credential::SUPPORTED);
    d.set_save_password(c.save_password);
    d.set_error(error.into());
    let id = id.to_string();
    a.dialog.accept = Some(Box::new(move |a| {
        let ui = a.ui();
        let d = ui.global::<DialogState>();
        let (password, save) = (d.get_password().to_string(), d.get_save_password());
        if password.is_empty() {
            return;
        }
        dialogs::close(a);
        let server = server_of(&id);
        if let Some(c) = a.connections.connections.iter_mut().find(|c| c.id == server) {
            c.password = password;
            c.save_password = save;
        }
        tree_ui::connect(a, &id, true);
    }));
}

/// The password worked, or did not.
pub fn after_login(a: &mut App, id: &str, worked: bool) {
    let id = server_of(id);
    let Some(c) = a.connections.connections.iter_mut().find(|c| c.id == id) else { return };
    if !c.kind.is_server() || c.windows_login {
        return;
    }
    if !worked {
        c.password.clear();
        return;
    }
    let c = c.clone();
    let stored = credential::read(&c.secret());
    if c.save_password && stored.as_ref() != Some(&c.password) {
        if let Err(e) = credential::write(&c.secret(), &c.password) {
            a.error(format!("The password was not saved: {e}"));
        }
        a.save_connections();
    }
}
