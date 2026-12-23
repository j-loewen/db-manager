//! The menu in the title bar.

use crate::state::*;
use crate::*;
use dbm_core::settings::Theme;
use slint::Model;

/// Opens a menu, or closes it with -1.
pub fn open(a: &mut App, index: i32) {
    let ui = a.ui();
    let state = ui.global::<AppState>();
    if index >= 0 {
        if !ui.global::<DialogState>().get_open().is_empty() {
            return;
        }
        table_ui::finish_edit(a);
        state.set_tree_tip(Default::default());
        state.set_menu_current(-1);
        state.set_menu_open(index);
    } else if state.get_menu_open() >= 0 {
        state.set_menu_open(-1);
        tabs::focus(a);
    }
}

/// Alt with the first letter of a menu, or F10.
pub fn shortcut(a: &mut App, c: char, alt: bool) -> bool {
    let menus = a.ui().global::<MenuState>().get_menus();
    let index = if c == char::from(slint::platform::Key::F10) {
        Some(0)
    } else {
        menus.iter().position(|m| alt && m.title.to_lowercase().starts_with(c))
    };
    let Some(index) = index else { return false };
    open(a, index as i32);
    step(a, 1);
    true
}

/// Goes to the next entry that can be used.
fn step(a: &App, by: i32) {
    let ui = a.ui();
    let state = ui.global::<AppState>();
    let Some(menu) = ui.global::<MenuState>().get_menus().row_data(state.get_menu_open().max(0) as usize) else {
        return;
    };
    let count = menu.entries.row_count() as i32;
    let from = match state.get_menu_current() {
        -1 if by < 0 => count,
        i => i,
    };
    let usable = |i: &i32| menu.entries.row_data(*i as usize).is_some_and(|e| !e.disabled);
    if let Some(i) = (1..=count).map(|n| (from + by * n).rem_euclid(count)).find(usable) {
        state.set_menu_current(i);
    }
}

/// Keys while a menu is open.
pub fn key(a: &mut App, text: &str) {
    use slint::platform::Key;
    let Some(c) = text.chars().next() else { return };
    let is = |k: Key| c == char::from(k);
    let ui = a.ui();
    let state = ui.global::<AppState>();
    let menus = ui.global::<MenuState>().get_menus();
    let (index, count) = (state.get_menu_open(), menus.row_count() as i32);
    if is(Key::Escape) || is(Key::F10) {
        open(a, -1);
    } else if is(Key::DownArrow) {
        step(a, 1);
    } else if is(Key::UpArrow) {
        step(a, -1);
    } else if is(Key::LeftArrow) || is(Key::RightArrow) {
        let by = if is(Key::RightArrow) { 1 } else { -1 };
        state.set_menu_open((index + by).rem_euclid(count));
        state.set_menu_current(-1);
        step(a, 1);
    } else if is(Key::Return) {
        let entry = menus.row_data(index as usize).and_then(|m| m.entries.row_data(state.get_menu_current() as usize));
        if let Some(e) = entry {
            action(a, &e.action);
        }
    }
}

pub fn action(a: &mut App, what: &str) {
    open(a, -1);
    let on_text = matches!(a.current().map(|t| &t.page), Some(Page::Query(_) | Page::Structure(_)));
    match what {
        "new-query" => query_ui::new(a),
        "open-file" => tree_ui::open_file(a),
        "connect-server" => server_ui::add(a),
        "new-database" => tree_ui::new_database(a),
        "reopen" => tabs::reopen(a),
        "close-tab" => {
            if let Some(i) = a.active {
                tabs::close(a, i);
            }
        }
        "settings" => a.ui().global::<AppState>().set_settings_open(true),
        "exit" => close_window(a),
        "undo" | "redo" | "cut" | "copy" | "paste" if on_text => editor_ui::action(a, what),
        "copy" => table_ui::action(a, "copy"),
        "paste" => table_ui::action(a, "paste"),
        "format" => editor_ui::rewrite(a, true),
        "minimize" => editor_ui::rewrite(a, false),
        "filter" => table_ui::toggle_filters(a),
        "reload" => match a.current().map(|t| &t.page) {
            Some(Page::Table(_)) => table_ui::reload(a),
            Some(Page::Structure(_)) => structure_ui::reload(a),
            _ => {}
        },
        "theme-system" => theme(a, Theme::System),
        "theme-light" => theme(a, Theme::Light),
        "theme-dark" => theme(a, Theme::Dark),
        "run" => query_ui::run(a),
        "stop" => query_ui::stop(a),
        "save-query" => query_ui::save(a),
        "history" => dialogs::queries(a, 0),
        "keys" => dialogs::open(a, "keys", "Keyboard shortcuts", "", ""),
        "about" => dialogs::open(a, "about", "DB Manager", "", ""),
        _ => {}
    }
}

fn theme(a: &mut App, theme: Theme) {
    a.settings.theme = theme;
    settings_ui::show(a);
    a.save_settings();
}

/// Closes the app, after asking when something is not saved.
pub fn close_window(a: &mut App) {
    if may_close(a) {
        let _ = slint::quit_event_loop();
    }
}
