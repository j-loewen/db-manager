//! Everything the window knows. It lives on the UI thread; database work
//! runs elsewhere and comes back through [`App::spawn`].

use crate::grid::Shown;
use crate::query_ui::QueryTab;
use crate::structure_ui::StructureTab;
use crate::table_ui::TableTab;
use crate::*;
use dbm_core::connections::Connections;
use dbm_core::paths::AppPaths;
use dbm_core::schema::{ObjectInfo, ObjectKind};
use dbm_core::settings::{SavedTab, Settings};
use dbm_core::store::Store;
use dbm_core::{Connection, DbKind};
use dbm_drivers::{DatabaseInfo, Session};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

pub enum Link {
    Closed,
    Opening,
    Open(Arc<dyn Session>),
    Failed(String),
}

pub struct Conn {
    pub link: Link,
    pub objects: Vec<ObjectInfo>,
    /// Of a server as a whole; each has a `Conn` of its own, `c1/name`.
    pub databases: Vec<DatabaseInfo>,
    pub expanded: bool,
    pub groups: HashSet<ObjectKind>,
    /// Tables whose indexes and triggers are shown.
    pub tables: HashSet<String>,
    /// Folders below a table that were opened.
    pub folders: HashSet<(String, ObjectKind)>,
}

impl Default for Conn {
    fn default() -> Self {
        Conn {
            link: Link::Closed,
            objects: Vec::new(),
            databases: Vec::new(),
            expanded: false,
            groups: HashSet::from([ObjectKind::Table]),
            tables: HashSet::new(),
            folders: HashSet::new(),
        }
    }
}

pub enum Page {
    Table(Box<TableTab>),
    Query(Box<QueryTab>),
    Structure(Box<StructureTab>),
}

pub struct Tab {
    pub id: i32,
    pub conn: String,
    /// `Connection::key` of the database a query was written for. It counts
    /// while `conn` is empty: the database is not in the tree yet.
    pub home: String,
    pub title: String,
    pub page: Page,
}

type Action = Box<dyn FnOnce(&mut App)>;
type Accept = Box<dyn FnMut(&mut App)>;
type Preview = Box<dyn Fn(&App) -> Result<Vec<String>, String>>;

/// What the open dialog does.
#[derive(Default)]
pub struct Dialog {
    pub accept: Option<Accept>,
    pub other: Option<Action>,
    pub cancel: Option<Action>,
    /// The SQL for what is entered, or what is missing.
    pub preview: Option<Preview>,
    /// The database that the preview is for.
    pub kind: DbKind,
}

pub struct App {
    pub window: slint::Weak<MainWindow>,
    pub rt: tokio::runtime::Handle,
    pub paths: AppPaths,
    pub settings: Settings,
    pub connections: Connections,
    pub connecting: crate::connect_ui::Connecting,
    pub conns: HashMap<String, Conn>,
    pub tabs: Vec<Tab>,
    pub active: Option<usize>,
    pub next_id: i32,
    pub store: Option<Store>,
    pub shown: Shown,
    /// Room for rows in the grid on screen, whichever tab it shows.
    pub grid_size: (f32, f32),
    /// Tabs are being restored: they load when they are looked at.
    pub restoring: bool,
    pub nodes: Vec<tree_ui::Node>,
    pub dialog: Dialog,
    pub cell: Option<dialogs::CellEdit>,
    pub import: Option<import_ui::Importing>,
    pub closed: Vec<SavedTab>,
    pub notice_timer: slint::Timer,
    pub filter_timer: slint::Timer,
    pub clipboard: Option<clipboard::Clipboard>,
    pub queries: Vec<(i64, String)>,
    /// Counts opened and closed dialogs, so that late results find theirs.
    pub dialog_count: u64,
}

/// `c1` of `c1/shop`.
pub fn server_of(id: &str) -> &str {
    id.split('/').next().unwrap_or_default()
}

/// Whether `id` is this connection or one of its databases.
pub fn belongs(id: &str, conn: &str) -> bool {
    id == conn || id.strip_prefix(conn).is_some_and(|rest| rest.starts_with('/'))
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

pub fn install(app: App) {
    APP.with(|a| *a.borrow_mut() = Some(app));
}

/// Works on the state. Not to be called from inside itself: functions get
/// `&mut App` passed on.
pub fn with<R>(f: impl FnOnce(&mut App) -> R) -> R {
    APP.with(|a| f(a.borrow_mut().as_mut().expect("the app is running")))
}

impl App {
    pub fn ui(&self) -> MainWindow {
        self.window.upgrade().expect("the window lives as long as the app")
    }

    /// Runs `work` in the background and `done` with its result here.
    pub fn spawn<T: Send + 'static>(
        &self,
        work: impl Future<Output = T> + Send + 'static,
        done: impl FnOnce(&mut App, T) + Send + 'static,
    ) {
        self.rt.spawn(async move {
            let result = work.await;
            let _ = slint::invoke_from_event_loop(move || with(|a| done(a, result)));
        });
    }

    pub fn notice(&mut self, text: impl Into<slint::SharedString>, error: bool) {
        let ui = self.ui();
        let state = ui.global::<AppState>();
        state.set_notice(text.into());
        state.set_notice_error(error);
        let time = std::time::Duration::from_secs(if error { 15 } else { 5 });
        let weak = self.window.clone();
        self.notice_timer.start(slint::TimerMode::SingleShot, time, move || {
            if let Some(ui) = weak.upgrade() {
                ui.global::<AppState>().set_notice(Default::default());
            }
        });
    }

    pub fn error(&mut self, text: impl std::fmt::Display) {
        self.notice(text.to_string(), true);
    }

    pub fn copy(&mut self, text: String) {
        self.try_copy(text);
    }

    /// Whether it worked.
    pub fn try_copy(&mut self, text: String) -> bool {
        if self.clipboard.is_none() {
            self.clipboard = clipboard::Clipboard::new(self.ui().window()).ok();
        }
        if let Some(Err(e)) = self.clipboard.as_mut().map(|c| c.set_text(text)) {
            self.error(format!("Copying failed: {e}"));
            return false;
        }
        self.clipboard.is_some()
    }

    pub fn paste(&mut self) -> Option<String> {
        if self.clipboard.is_none() {
            self.clipboard = clipboard::Clipboard::new(self.ui().window()).ok();
        }
        self.clipboard.as_mut()?.text()
    }

    pub fn connection(&self, id: &str) -> Connection {
        self.connections.resolve(id).unwrap_or_default()
    }

    pub fn kind(&self, id: &str) -> DbKind {
        self.connections.get(server_of(id)).map(|c| c.kind).unwrap_or_default()
    }

    /// The session the tree uses.
    pub fn session(&self, id: &str) -> Option<Arc<dyn Session>> {
        match &self.conns.get(id)?.link {
            Link::Open(s) => Some(s.clone()),
            _ => None,
        }
    }

    pub fn read_only(&self, id: &str) -> bool {
        self.session(id).map_or(self.connection(id).read_only, |s| s.capabilities().read_only)
    }

    pub fn tab(&mut self, id: i32) -> Option<&mut Tab> {
        self.tabs.iter_mut().find(|t| t.id == id)
    }

    pub fn current(&mut self) -> Option<&mut Tab> {
        self.tabs.get_mut(self.active?)
    }

    pub fn is_current(&self, id: i32) -> bool {
        self.active.and_then(|i| self.tabs.get(i)).is_some_and(|t| t.id == id)
    }

    pub fn table_tab(&mut self, id: i32) -> Option<&mut TableTab> {
        match &mut self.tab(id)?.page {
            Page::Table(t) => Some(t),
            _ => None,
        }
    }

    pub fn query_tab(&mut self, id: i32) -> Option<&mut QueryTab> {
        match &mut self.tab(id)?.page {
            Page::Query(q) => Some(q),
            _ => None,
        }
    }

    pub fn save_settings(&mut self) {
        if let Err(e) = dbm_core::settings::save(&self.settings, &self.paths.settings_file()) {
            self.error(format!("Settings could not be saved: {e}"));
        }
    }

    pub fn save_connections(&mut self) {
        if let Err(e) = dbm_core::settings::save(&self.connections, &self.paths.connections_file()) {
            self.error(format!("The list of databases could not be saved: {e}"));
        }
    }
}

/// "12,480"
pub fn thousands(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// "1 row", "12,480 rows"
pub fn rows(n: u64) -> String {
    if n == 1 { "1 row".into() } else { format!("{} rows", thousands(n)) }
}

/// "8 ms", "1.24 s"
pub fn duration(d: std::time::Duration) -> String {
    match d.as_millis() {
        0 => "< 1 ms".into(),
        ms @ 1..1000 => format!("{ms} ms"),
        _ => format!("{:.2} s", d.as_secs_f64()),
    }
}
