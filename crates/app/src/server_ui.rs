//! The password of a server.

use crate::state::*;
use crate::*;
use dbm_core::Connection;

/// Deletes the stored password, unless another connection uses it.
pub fn forget_password(a: &App, c: &Connection) {
    let mut all = a.connections.connections.iter().chain(&a.connections.history);
    if c.kind.is_server() && !c.windows_login && !all.any(|o| o.secret() == c.secret() && o.save_password) {
        let _ = credential::write(&c.secret(), "");
    }
}

/// Makes sure that the password is known; false when it has to be asked for.
pub fn has_password(a: &mut App, id: &str) -> bool {
    let id = server_of(id);
    let Some(c) = a.connections.connections.iter_mut().find(|c| c.id == id) else { return true };
    let unknown = c.kind.is_server() && !c.windows_login && c.password.is_empty();
    if unknown && c.save_password {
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
    if c.save_password && !c.password.is_empty() && stored.as_ref() != Some(&c.password) {
        if let Err(e) = credential::write(&c.secret(), &c.password) {
            a.error(format!("The password was not saved: {e}"));
        }
        a.save_connections();
    }
}
