//! The title bar with the menu on Linux: the window has no frame of its own,
//! and the app draws the buttons, moves and resizes it itself, as programs do
//! on GNOME.

use crate::*;
use slint::winit_030::WinitWindowAccessor;
use slint::winit_030::winit::dpi::LogicalPosition;
use slint::winit_030::winit::raw_window_handle::{HasDisplayHandle, RawDisplayHandle};

/// The name of the `.desktop` file, by which the desktop finds the icon.
const APP_ID: &str = "io.github.j_loewen.DbManager";

/// Before the window is shown.
pub fn prepare(ui: &MainWindow) {
    if let Err(e) = slint::set_xdg_app_id(APP_ID) {
        tracing::warn!("app id: {e}");
    }
    let s = ui.global::<AppState>();
    s.set_frameless(true);
    s.set_own_frame(true);
    s.set_maximized(ui.window().is_maximized());
    s.set_mono_font(mono_font().into());
    s.set_ui_font(gnome_font("font-name").unwrap_or_default().into());
    s.set_password_store("the system's keyring".into());
    s.set_windows_user("Windows user (Kerberos)".into());
}

/// As soon as the window exists.
pub fn shown(a: &mut App) {
    let ui = a.ui();
    // Files can only be dropped where X11 runs the window.
    ui.global::<AppState>().set_can_drop(!is_wayland(ui.window()));
    a.clipboard = clipboard::Clipboard::new(ui.window()).ok();
}

pub fn is_wayland(window: &slint::Window) -> bool {
    let handle = window.window_handle();
    handle.display_handle().is_ok_and(|h| matches!(h.as_raw(), RawDisplayHandle::Wayland(_)))
}

/// The menu of the desktop for this window.
pub fn window_menu(ui: &MainWindow, x: f32, y: f32) {
    ui.window().with_winit_window(|w| w.show_window_menu(LogicalPosition::new(x, y)));
}

/// The font that is set in GNOME for `key`, if it is installed; Slint takes
/// the one of the system otherwise.
fn gnome_font(key: &str) -> Option<String> {
    let set = output("gsettings", &["get", "org.gnome.desktop.interface", key])?;
    // Such as 'Ubuntu Sans Mono 13'.
    let name = set.trim_matches('\'').rsplit_once(' ')?.0.to_string();
    let found = output("fc-match", &["-f", "%{family}", &name])?;
    found.split(',').any(|f| f == name).then_some(name)
}

fn mono_font() -> String {
    gnome_font("monospace-font-name")
        .or_else(|| output("fc-match", &["-f", "%{family[0]}", "monospace"]))
        .unwrap_or_else(|| "DejaVu Sans Mono".into())
}

fn output(program: &str, args: &[&str]) -> Option<String> {
    let done = std::process::Command::new(program).args(args).output().ok().filter(|o| o.status.success())?;
    String::from_utf8(done.stdout).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}
