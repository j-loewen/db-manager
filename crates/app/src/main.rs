// No console window in release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod clipboard;
mod code;
mod connect_ui;
mod credential;
mod dialogs;
#[cfg(feature = "drive")]
mod drive;
mod editor_ui;
mod export_ui;
#[cfg(windows)]
mod frame;
#[cfg(target_os = "linux")]
#[path = "frame_linux.rs"]
mod frame;
mod grid;
mod import_ui;
mod menu;
mod preview;
mod query_ui;
mod server_ui;
mod settings_ui;
mod state;
mod structure_ui;
mod table_ui;
mod tabs;
mod tree_ui;

use dbm_core::paths::AppPaths;
use dbm_core::settings::{SavedWindow, Settings};
use dbm_core::store::Store;
use slint::winit_030::{EventResult, WinitWindowAccessor, winit};
use slint::{ComponentHandle, LogicalSize};
use state::{App, Page, with};
use std::path::{Path, PathBuf};
use tracing_subscriber::EnvFilter;

#[allow(clippy::all)]
mod ui {
    slint::include_modules!();
}
use ui::*;

fn init_logging(paths: &AppPaths) {
    let filter = EnvFilter::try_from_env("DB_MANAGER_LOG").unwrap_or_else(|_| EnvFilter::new("warn"));
    let _ = std::fs::create_dir_all(paths.log_dir());
    if let Ok(file) = std::fs::File::create(paths.log_dir().join("db-manager.log")) {
        tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_ansi(false)
            .with_writer(std::sync::Mutex::new(file))
            .init();
    }
}

fn main() -> anyhow::Result<()> {
    #[cfg(feature = "drive")]
    let started = std::time::Instant::now();
    let paths = AppPaths::detect()?;
    init_logging(&paths);
    let settings: Settings = dbm_core::settings::load(&paths.settings_file());
    let saved: SavedWindow = dbm_core::settings::load(&paths.session_file());
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;

    let ui = MainWindow::new()?;
    if saved.width > 200.0 && saved.height > 200.0 {
        ui.window().set_size(LogicalSize::new(saved.width, saved.height));
        ui.window().set_maximized(saved.maximized);
        ui.global::<AppState>().set_sidebar_width(saved.sidebar.clamp(140.0, 900.0));
    }
    #[cfg(target_os = "linux")]
    frame::prepare(&ui);
    ui.global::<AppState>().set_version(env!("CARGO_PKG_VERSION").into());
    let store = Store::open(&paths.database_file()).inspect_err(|e| tracing::warn!("history: {e}")).ok();
    state::install(App {
        window: ui.as_weak(),
        rt: runtime.handle().clone(),
        connections: dbm_core::settings::load(&paths.connections_file()),
        paths,
        settings,
        conns: Default::default(),
        connecting: Default::default(),
        tabs: Vec::new(),
        active: None,
        next_id: 1,
        store,
        shown: Default::default(),
        grid_size: (800.0, 400.0),
        restoring: false,
        nodes: Vec::new(),
        dialog: Default::default(),
        cell: None,
        import: None,
        closed: Vec::new(),
        notice_timer: Default::default(),
        filter_timer: Default::default(),
        clipboard: None,
        queries: Vec::new(),
        dialog_count: 0,
    });
    wire(&ui);
    let files: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    with(|a| {
        // Every start begins with nothing open; the connect dialog knows them.
        for c in a.connections.clear_tree() {
            server_ui::forget_password(a, &c);
        }
        a.save_connections();
        settings_ui::show(a);
        tree_ui::show(a);
        tabs::restore(a, saved);
        files.iter().for_each(|f| tree_ui::open_path(a, f));
    });
    #[cfg(feature = "drive")]
    drive::start(started);
    ui.run()?;
    with(tabs::save_window);
    // Ends running queries with their sessions.
    with(|a| {
        a.clipboard = None;
        a.tabs.clear();
        a.conns.clear();
    });
    runtime.shutdown_timeout(std::time::Duration::from_millis(500));
    Ok(())
}

/// Shortcuts for keys that the focused control did not use.
fn key(a: &mut App, text: &str, control: bool, shift: bool, alt: bool) -> bool {
    use slint::platform::Key;
    let Some(c) = text.chars().next() else { return false };
    let is = |k: Key| c == char::from(k);
    let lower = c.to_lowercase().next().unwrap_or(c);
    let ui = a.ui();
    if is(Key::Escape) && ui.global::<AppState>().get_settings_open() {
        ui.global::<AppState>().set_settings_open(false);
        tabs::focus(a);
        return true;
    }
    if (is(Key::F10) || (alt && !control && !shift)) && menu::shortcut(a, lower, alt) {
        return true;
    }
    if control && !alt {
        let n = a.tabs.len();
        match lower {
            'o' if shift => tree_ui::open_file(a),
            'o' => connect_ui::open(a),
            'n' => query_ui::new(a),
            't' if shift => tabs::reopen(a),
            'w' => {
                if let Some(i) = a.active {
                    tabs::close(a, i);
                }
            }
            _ if n > 0 && (is(Key::Tab) || is(Key::PageDown)) && !shift => {
                tabs::activate(a, a.active.map_or(0, |i| (i + 1) % n));
            }
            _ if n > 0 && (is(Key::Backtab) || is(Key::PageUp) || is(Key::Tab)) => {
                tabs::activate(a, a.active.map_or(0, |i| (i + n - 1) % n));
            }
            _ => return page_key(a, c, lower, control, shift, alt),
        }
        return true;
    }
    page_key(a, c, lower, control, shift, alt)
}

/// Shortcuts of the active tab.
fn page_key(a: &mut App, c: char, lower: char, control: bool, shift: bool, alt: bool) -> bool {
    use slint::platform::Key;
    let f5 = c == char::from(Key::F5);
    match a.current().map(|t| &t.page) {
        Some(Page::Query(_)) => match lower {
            _ if f5 => query_ui::run(a),
            '\n' if control => query_ui::run(a),
            's' if control => query_ui::save(a),
            'h' if control => dialogs::queries(a, 0),
            'f' if shift && alt => editor_ui::rewrite(a, true),
            'm' if shift && alt => editor_ui::rewrite(a, false),
            _ => return false,
        },
        Some(Page::Table(_)) => match lower {
            _ if f5 => table_ui::reload(a),
            's' if control => table_ui::save_current(a),
            'f' if control => table_ui::toggle_filters(a),
            _ => return false,
        },
        Some(Page::Structure(_)) => match lower {
            _ if f5 => structure_ui::reload(a),
            's' if control => structure_ui::save(a),
            'f' if shift && alt => editor_ui::rewrite(a, true),
            'm' if shift && alt => editor_ui::rewrite(a, false),
            _ => return false,
        },
        _ => return false,
    }
    true
}

/// Asks before closing the window with unsaved work.
fn may_close(a: &mut App) -> bool {
    table_ui::finish_edit(a);
    let changes: usize = a.tabs.iter().map(|t| if let Page::Table(t) = &t.page { t.changes() } else { 0 }).sum();
    let open = a.tabs.iter().any(|t| matches!(&t.page, Page::Query(q) if q.in_transaction));
    let sql = a.tabs.iter().filter(|t| matches!(&t.page, Page::Structure(s) if s.dirty())).count();
    if changes == 0 && sql == 0 && !open {
        return true;
    }
    let mut text = String::new();
    if changes > 0 {
        text.push_str(&format!(
            "{} not saved. ",
            if changes == 1 { "1 changed row is".into() } else { format!("{changes} changed rows are") }
        ));
    }
    if sql > 0 {
        text.push_str("Changed SQL of a view, index or trigger is not saved. ");
    }
    if open {
        text.push_str("A query tab has an open transaction, whose changes are taken back. ");
    }
    dialogs::confirm(a, "Close DB Manager without saving?", text.trim(), "", "Close without saving", true, |a| {
        a.tabs.retain(|t| !matches!(&t.page, Page::Table(t) if t.changes() > 0));
        a.active = a.active.map(|i| i.min(a.tabs.len().saturating_sub(1)));
        let _ = slint::quit_event_loop();
    });
    false
}

/// Index from the window; -1 is none.
fn at(i: i32) -> usize {
    usize::try_from(i).unwrap_or(usize::MAX)
}

fn wire(ui: &MainWindow) {
    ui.window().on_close_requested(|| {
        if with(may_close) {
            slint::CloseRequestResponse::HideWindow
        } else {
            slint::CloseRequestResponse::KeepWindowShown
        }
    });
    let mut framed = false;
    ui.window().on_winit_window_event(move |_, event| {
        // The first event shows that the window exists now.
        if !std::mem::replace(&mut framed, true) {
            slint::Timer::single_shot(std::time::Duration::ZERO, || {
                #[cfg(target_os = "linux")]
                with(frame::shown);
                #[cfg(windows)]
                if !frame::install(&with(|a| a.ui())) {
                    tracing::warn!("the menu could not be put into the title bar");
                }
            });
        }
        #[cfg(target_os = "linux")]
        if let winit::event::WindowEvent::Resized(_) = event {
            slint::Timer::single_shot(std::time::Duration::ZERO, || {
                let ui = with(|a| a.ui());
                ui.global::<AppState>().set_maximized(ui.window().is_maximized());
            });
        }
        if let winit::event::WindowEvent::DroppedFile(path) = event {
            let path: PathBuf = Path::new(path).into();
            // Not inside the event itself: the window may be drawing.
            slint::Timer::single_shot(std::time::Duration::ZERO, move || with(|a| tree_ui::open_path(a, &path)));
        }
        EventResult::Propagate
    });

    let s = ui.global::<AppState>();
    s.on_new_database(|| with(tree_ui::new_database));
    s.on_connect(|| with(connect_ui::open));
    s.on_new_query(|| with(query_ui::new));
    s.on_activate_tab(|i| with(|a| tabs::activate(a, at(i))));
    s.on_close_tab(|i| with(|a| tabs::close(a, at(i))));
    s.on_close_others(|i| with(|a| tabs::close_others(a, at(i))));
    s.on_open_menu(|i| with(|a| menu::open(a, i)));
    s.on_menu_key(|t| with(|a| menu::key(a, &t)));
    s.on_menu_action(|what| with(|a| menu::action(a, &what)));
    s.on_minimize_window(|| with(|a| a.ui().window().set_minimized(true)));
    s.on_toggle_maximized(|| {
        let ui = with(|a| a.ui());
        ui.window().set_maximized(!ui.window().is_maximized());
    });
    #[cfg(target_os = "linux")]
    s.on_window_menu(|x, y| frame::window_menu(&with(|a| a.ui()), x, y));
    s.on_close_window(|| with(menu::close_window));
    s.on_dismiss_notice(|| with(|a| a.ui().global::<AppState>().set_notice(Default::default())));
    s.on_key(|t, c, s, al| with(|a| key(a, &t, c, s, al)));

    let s = ui.global::<TreeState>();
    s.on_filter_changed(|| with(tree_ui::show));
    s.on_clicked(|i| with(|a| tree_ui::select(a, i)));
    s.on_activated(|i| with(|a| tree_ui::activate(a, i)));
    s.on_toggled(|i| with(|a| tree_ui::toggle(a, i)));
    s.on_action(|what| with(|a| tree_ui::action(a, &what)));

    let s = ui.global::<GridState>();
    s.on_resized(|w, h| with(|a| table_ui::resized(a, w, h)));
    s.on_scroll_rows(|n| with(|a| table_ui::scroll(a, |g| g.first.saturating_add_signed(n as isize))));
    s.on_scroll_to(|n| with(|a| table_ui::scroll(a, |_| n.max(0) as usize)));
    s.on_scroll_left(|x| with(|a| table_ui::scroll_left(a, x)));
    s.on_pointer(|what, x, y, s, c| with(|a| table_ui::pointer(a, &what, x, y, s, c)));
    s.on_number_pointer(|y, extend, right| with(|a| table_ui::number_pointer(a, y, extend, right)));
    s.on_key(|t, c, s, al| with(|a| table_ui::key(a, &t, c, s, al)));
    s.on_sort(|c| with(|a| table_ui::sort(a, at(c))));
    s.on_resize_column(|c, w| with(|a| table_ui::resize_column(a, at(c), Some(w))));
    s.on_fit_column(|c| with(|a| table_ui::resize_column(a, at(c), None)));
    s.on_filter_edited(|c, t| with(|a| table_ui::filter_edited(a, at(c), &t)));
    s.on_commit(|then| with(|a| table_ui::commit(a, then)));
    s.on_cancel_edit(|| with(table_ui::cancel_edit));
    s.on_action(|what| with(|a| table_ui::action(a, &what)));

    let s = ui.global::<TableState>();
    s.on_save(|| with(table_ui::save_current));
    s.on_discard(|| with(table_ui::discard));
    s.on_preview(|| with(table_ui::preview));
    s.on_refresh(|| with(table_ui::reload));
    s.on_toggle_filters(|| with(table_ui::toggle_filters));
    s.on_add_row(|| with(table_ui::add_row));
    s.on_delete_rows(|| with(table_ui::delete_rows));
    s.on_export(|| with(export_ui::current));
    s.on_import(|| with(import_ui::current));

    let s = ui.global::<ImportState>();
    s.on_changed(|i| with(|a| import_ui::changed(a, i)));
    s.on_numbers_toggled(|| with(import_ui::toggle_numbers));
    s.on_skip_toggled(|| with(import_ui::toggle_skip));

    let s = ui.global::<EditorState>();
    s.on_resized(|c, l, w, h| with(|a| editor_ui::resized(a, c, l, w, h)));
    s.on_scroll(|lines, columns| {
        with(|a| {
            editor_ui::scroll(a, |l, c| {
                (l.saturating_add_signed(lines as isize), c.saturating_add_signed(columns as isize))
            })
        })
    });
    s.on_scroll_to(|l, c| with(|a| editor_ui::scroll(a, |_, _| (l.max(0) as usize, c.max(0) as usize))));
    s.on_pointer(|what, c, l, s| with(|a| editor_ui::pointer(a, &what, c, l, s)));
    s.on_key(|t, c, s, al| with(|a| editor_ui::key(a, &t, c, s, al)));
    s.on_action(|what| with(|a| editor_ui::action(a, &what)));

    let s = ui.global::<QueryState>();
    s.on_run(|| with(query_ui::run));
    s.on_stop(|| with(query_ui::stop));
    s.on_format(|| with(|a| editor_ui::rewrite(a, true)));
    s.on_end_transaction(|keep| with(|a| query_ui::end_transaction(a, keep)));
    s.on_minimize(|| with(|a| editor_ui::rewrite(a, false)));
    s.on_history(|| with(|a| dialogs::queries(a, 0)));
    s.on_save(|| with(query_ui::save));
    s.on_activate(|i| with(|a| query_ui::activate(a, i)));
    s.on_export(|| with(export_ui::current));
    s.on_add_semicolons(|| with(query_ui::semicolons_and_run));
    s.on_connection_picked(|i| with(|a| query_ui::pick_connection(a, i)));

    let s = ui.global::<StructureState>();
    s.on_open_rows(|| with(structure_ui::open_rows));
    s.on_refresh(|| with(structure_ui::reload));
    s.on_add_column(|| with(structure_ui::add_column));
    s.on_change_column(|i| with(|a| structure_ui::change_column(a, i)));
    s.on_drop_column(|i| with(|a| structure_ui::drop_column(a, i)));
    s.on_add_index(|| with(structure_ui::add_index));
    s.on_drop_index(|i| with(|a| structure_ui::drop_index(a, i)));
    s.on_drop_trigger(|i| with(|a| structure_ui::drop_trigger(a, i)));
    s.on_add_key(|| with(structure_ui::add_key));
    s.on_change_primary(|| with(structure_ui::change_primary));
    s.on_add_check(|| with(structure_ui::add_check));
    s.on_drop_check(|i| with(|a| structure_ui::drop_check(a, i)));
    s.on_drop_key(|i| with(|a| structure_ui::drop_key(a, i)));
    s.on_copy_sql(|| with(structure_ui::copy_sql));
    s.on_save(|| with(structure_ui::save));
    s.on_discard(|| with(structure_ui::discard));
    s.on_format(|| with(|a| editor_ui::rewrite(a, true)));
    s.on_toggle_visual(|| with(structure_ui::toggle_visual));
    s.on_open_table(|| with(structure_ui::open_table));
    s.on_drop_this(|| with(structure_ui::drop_this));
    s.on_open_index(|i| with(|a| structure_ui::open_index(a, i)));
    s.on_open_trigger(|i| with(|a| structure_ui::open_trigger(a, i)));

    let s = ui.global::<DialogState>();
    s.on_accept(|| with(dialogs::accept));
    s.on_other(|| with(dialogs::other));
    s.on_cancel(|| with(dialogs::cancel));
    s.on_edited(|| {
        with(|a| {
            dialogs::cell_touched(a);
            dialogs::edited(a);
        })
    });
    s.on_copy_code(|| with(dialogs::copy_code));
    s.on_add_column(|| with(structure_ui::dialog_add_column));
    s.on_remove_column(|i| with(|a| structure_ui::dialog_remove_column(a, i)));
    s.on_key_table_edited(|| with(structure_ui::key_table_edited));
    s.on_add_pair(|| with(structure_ui::add_pair));
    s.on_remove_pair(|i| with(|a| structure_ui::remove_pair(a, i)));
    s.on_set_null(|| with(dialogs::set_null));
    s.on_load_file(|| with(dialogs::load_file));
    s.on_save_file(|| with(dialogs::save_file));
    s.on_search_changed(|| with(dialogs::find_queries));
    s.on_pick_query(|i| with(|a| dialogs::pick_query(a, i)));
    s.on_delete_query(|i| with(|a| dialogs::delete_query(a, i)));
    s.on_clear_history(|| with(dialogs::clear_history));

    let s = ui.global::<ConnectState>();
    s.on_filter_changed(|| with(connect_ui::filter));
    s.on_pick(|i| with(|a| connect_ui::pick(a, i)));
    s.on_step(|by| with(|a| connect_ui::step(a, by)));
    s.on_new_connection(|| with(connect_ui::new));
    s.on_toggle_favorite(|i| with(|a| connect_ui::favorite(a, i)));
    s.on_forget(|i| with(|a| connect_ui::forget(a, i)));
    s.on_choose_tab(|i| with(|a| connect_ui::tab(a, i)));
    s.on_string_edited(|| {
        with(|a| {
            // Half-typed text is no mistake yet.
            let _ = connect_ui::string_edited(a);
        })
    });
    s.on_browse(|| with(connect_ui::browse));
    s.on_new_file(|| with(connect_ui::new_file));

    let s = ui.global::<SettingsState>();
    s.on_changed(|| with(settings_ui::changed));
    s.on_reset_format(|| with(settings_ui::reset_format));
}
