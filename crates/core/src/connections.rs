use crate::dialect::DbKind;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// A database in the tree.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Connection {
    pub id: String,
    pub name: String,
    pub kind: DbKind,
    /// The file, for SQLite.
    pub path: PathBuf,
    pub read_only: bool,
    /// `host`, `host,port` or `host\instance`, for servers; `host:port` for
    /// Oracle.
    pub server: String,
    /// Empty: all databases of the server. The service, for Oracle.
    pub database: String,
    /// Signs in as the Windows user.
    pub windows_login: bool,
    pub user: String,
    /// Accepts a certificate that no known authority signed.
    pub trust_certificate: bool,
    /// The password is kept in the system's credential store.
    pub save_password: bool,
    pub favorite: bool,
    /// When it was opened last, in seconds since 1970.
    pub last_used: u64,
    /// Only while the app runs; never written to the file.
    #[serde(skip)]
    pub password: String,
}

impl Connection {
    /// A server as a whole, whose databases are to be chosen from.
    pub fn is_whole_server(&self) -> bool {
        !self.kind.one_database() && self.database.is_empty()
    }

    /// Tells databases apart in the history and the saved tabs, also after a
    /// connection was removed and added again.
    pub fn key(&self) -> String {
        match self.kind {
            DbKind::Sqlite => self.path.display().to_string(),
            kind => format!("{}: {}/{}", kind.label(), self.server.to_lowercase(), self.database),
        }
    }

    /// Where the database is, for the status line.
    pub fn place(&self) -> String {
        match self.kind {
            DbKind::Sqlite => self.path.display().to_string(),
            _ if self.database.is_empty() => self.server.clone(),
            _ => format!("{} · {}", self.server, self.database),
        }
    }

    /// The name of its password in the credential store.
    pub fn secret(&self) -> String {
        format!("DB Manager/{}/{}/{}", self.kind.label(), self.server.to_lowercase(), self.user)
    }

    /// The name it gets when none is entered.
    pub fn default_name(&self) -> String {
        match self.kind {
            DbKind::Sqlite => self.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
            _ => self.server.clone(),
        }
    }

    /// Leads to the same database with the same login.
    pub fn same_target(&self, o: &Connection) -> bool {
        self.kind == o.kind
            && match self.kind {
                DbKind::Sqlite => same_path(&self.path, &o.path),
                _ => {
                    self.server.to_lowercase() == o.server.to_lowercase()
                        && self.database.to_lowercase() == o.database.to_lowercase()
                        && self.windows_login == o.windows_login
                        && self.user == o.user
                }
            }
    }

    pub fn needs_password(&self) -> bool {
        // These can let someone in without one, and say when not.
        let may_go_without = self.windows_login || matches!(self.kind, DbKind::Postgres | DbKind::MySql);
        self.kind.is_server() && !may_go_without && self.password.is_empty()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Connections {
    pub connections: Vec<Connection>,
    /// Used before, but no longer in the tree. They have no id.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub history: Vec<Connection>,
}

/// So many are remembered; favourites stay in any case.
const HISTORY: usize = 100;

fn same_path(a: &Path, b: &Path) -> bool {
    a == b || (cfg!(windows) && a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase())
}

impl Connections {
    pub fn get(&self, id: &str) -> Option<&Connection> {
        self.connections.iter().find(|c| c.id == id)
    }

    pub fn new_id(&self) -> String {
        (1..).map(|n| format!("c{n}")).find(|id| self.get(id).is_none()).unwrap_or_default()
    }

    /// The connection by its id; `c1/shop` is the database `shop` of the
    /// server `c1`.
    pub fn resolve(&self, id: &str) -> Option<Connection> {
        let Some((server, database)) = id.split_once('/') else { return self.get(id).cloned() };
        let mut c = self.get(server)?.clone();
        c.id = id.into();
        c.database = database.into();
        Some(c)
    }

    /// The id of the database with this [`Connection::key`].
    pub fn find(&self, key: &str) -> Option<String> {
        if let Some(c) = self.connections.iter().find(|c| c.key() == key) {
            return Some(c.id.clone());
        }
        let whole = self.connections.iter().filter(|c| c.is_whole_server());
        whole.filter_map(|c| Some(format!("{}/{}", c.id, key.strip_prefix(&c.key())?))).next()
    }

    /// The connection for a file, new if there is none yet.
    pub fn for_file(&mut self, path: &Path) -> Connection {
        let path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        let mut c = Connection { path, ..Default::default() };
        if let Some(known) = self.connections.iter().find(|o| o.same_target(&c)) {
            return known.clone();
        }
        c.name = c.default_name();
        let c = self.take_from_history(&c).unwrap_or(c);
        self.add(c)
    }

    /// Puts it into the tree, under a new id.
    pub fn add(&mut self, mut c: Connection) -> Connection {
        c.id = self.new_id();
        self.connections.push(c.clone());
        c
    }

    pub fn take_from_history(&mut self, c: &Connection) -> Option<Connection> {
        let i = self.history.iter().position(|o| o.same_target(c))?;
        Some(self.history.remove(i))
    }

    /// Takes it out of the tree but remembers it. What had to be forgotten
    /// for it is returned.
    pub fn remove(&mut self, id: &str) -> Vec<Connection> {
        let Some(i) = self.connections.iter().position(|c| c.id == id) else { return Vec::new() };
        let c = self.connections.remove(i);
        if self.connections.iter().any(|o| o.same_target(&c)) {
            return Vec::new();
        }
        self.take_from_history(&c);
        self.history.push(Connection { id: String::new(), password: String::new(), ..c });
        self.history.sort_by_key(|c| (std::cmp::Reverse(c.favorite), std::cmp::Reverse(c.last_used)));
        let favorites = self.history.iter().filter(|c| c.favorite).count();
        self.history.split_off(self.history.len().min(HISTORY.max(favorites)))
    }

    /// Empties the tree. All of it stays in the history, except for what
    /// had to be forgotten.
    pub fn clear_tree(&mut self) -> Vec<Connection> {
        let ids: Vec<String> = self.connections.iter().map(|c| c.id.clone()).collect();
        ids.iter().flat_map(|id| self.remove(id)).collect()
    }

    /// Forgets it everywhere.
    pub fn forget(&mut self, c: &Connection) {
        self.connections.retain(|o| !o.same_target(c));
        self.history.retain(|o| !o.same_target(c));
    }

    /// Everything known: favourites first, then what was used last.
    pub fn recent(&self) -> Vec<Connection> {
        let mut all: Vec<Connection> = self.connections.iter().chain(&self.history).cloned().collect();
        all.sort_by_key(|c| (std::cmp::Reverse(c.favorite), std::cmp::Reverse(c.last_used)));
        all
    }

    pub fn iter_mut(&mut self) -> impl Iterator<Item = &mut Connection> {
        self.connections.iter_mut().chain(&mut self.history)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn databases_of_a_server() {
        let mut all = Connections::default();
        let c = Connection {
            id: "c1".into(),
            name: "test".into(),
            kind: DbKind::SqlServer,
            server: "Box,1433".into(),
            password: "secret".into(),
            ..Default::default()
        };
        all.connections.push(c);
        let shop = all.resolve("c1/my/shop").unwrap();
        assert_eq!((shop.database.as_str(), shop.password.as_str()), ("my/shop", "secret"));
        assert_eq!(all.find(&shop.key()).as_deref(), Some("c1/my/shop"));
        assert_eq!(all.find("SQL Server: other/x"), None);
        assert!(!toml::to_string(&all).unwrap().contains("secret"), "never in the file");
    }

    #[test]
    fn one_connection_per_file() {
        let mut all = Connections::default();
        let a = all.for_file(Path::new("shop.db"));
        assert_eq!((a.name.as_str(), a.id.as_str()), ("shop.db", "c1"));
        assert_eq!(all.for_file(Path::new("shop.db")), a);
        assert_eq!(all.for_file(Path::new("other.db")).id, "c2");
        all.remove("c1");
        assert_eq!(all.for_file(Path::new("third.db")).id, "c1");
    }

    #[test]
    fn removed_ones_are_remembered() {
        let mut all = Connections::default();
        for i in 0..HISTORY as u64 + 5 {
            let id = all.for_file(Path::new(&format!("{i}.db"))).id;
            let c = all.connections.last_mut().unwrap();
            (c.last_used, c.favorite, c.read_only) = (i, i == 0, true);
            let gone = all.remove(&id);
            assert_eq!(gone.len(), usize::from(i >= HISTORY as u64), "{i}");
        }
        assert_eq!(all.history.len(), HISTORY);
        let names: Vec<String> = all.recent().into_iter().map(|c| c.name).take(3).collect();
        assert_eq!(names, ["0.db", "104.db", "103.db"]);
        let text = toml::to_string(&all).unwrap();
        assert_eq!(toml::from_str::<Connections>(&text).unwrap(), all);
        // Opened again, with its settings, and in one place only.
        assert!(all.for_file(Path::new("104.db")).read_only);
        assert_eq!((all.connections.len(), all.history.len()), (1, HISTORY - 1));
        all.for_file(Path::new("new.db"));
        assert!(all.clear_tree().iter().all(|c| c.last_used == 0));
        assert_eq!((all.connections.len(), all.history.len()), (0, HISTORY));
        let c = all.for_file(Path::new("104.db"));
        all.forget(&c);
        assert!(all.connections.is_empty() && !all.history.iter().any(|o| o.same_target(&c)));
    }
}
