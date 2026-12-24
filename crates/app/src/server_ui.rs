//! The password of a server.

use crate::state::*;
use crate::*;
use dbm_core::Connection;
use std::cell::Cell;

/// Deletes the stored password, unless another connection uses it.
pub fn forget_password(a: &App, c: &Connection) {
    let mut all = a.connections.connections.iter().chain(&a.connections.history);
    if c.kind.is_server() && !c.windows_login && !all.any(|o| o.secret() == c.secret() && o.save_password) {
        store(a, c.secret(), String::new());
    }
}

/// In the background, because the desktop may ask for the password of its
/// keyring first. An empty one deletes it.
pub fn store(a: &App, target: String, password: String) {
    let write = move || {
        // Unchanged: the store is left alone.
        if !password.is_empty() && credential::read(&target).as_ref() == Some(&password) {
            return None;
        }
        credential::write(&target, &password).err().filter(|_| !password.is_empty())
    };
    a.spawn(async { tokio::task::spawn_blocking(write).await.ok().flatten() }, |a, failed| {
        if let Some(e) = failed {
            a.error(format!("The password was not saved: {e}"));
        }
    });
}

thread_local! {
    /// While `then` of `unlock_first` runs: the desktop asks only once.
    static ASKED: Cell<bool> = const { Cell::new(false) };
}

/// When the password is in a keyring that is still locked, the desktop asks for
/// that one; `then` runs afterwards, also when it was refused.
/// False when there is nothing to wait for.
pub fn unlock_first(a: &App, c: &Connection, then: impl FnOnce(&mut App) + Send + 'static) -> bool {
    let unknown = c.kind.is_server() && !c.windows_login && c.password.is_empty() && c.save_password;
    let target = c.secret();
    if !unknown || ASKED.get() || !credential::locked(&target) {
        return false;
    }
    let unlock = move || credential::unlock(&target).inspect_err(|e| tracing::warn!("the keyring: {e}"));
    a.spawn(async { drop(tokio::task::spawn_blocking(unlock).await) }, |a, ()| {
        ASKED.set(true);
        then(a);
        ASKED.set(false);
    });
    true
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
    d.set_can_save_password(credential::supported());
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
    if c.save_password && !c.password.is_empty() {
        store(a, c.secret(), c.password);
        a.save_connections();
    }
}
