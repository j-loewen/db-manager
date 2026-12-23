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
    /// `host`, `host,port` or `host\instance`, for servers.
    pub server: String,
    /// Empty: all databases of the server.
    pub database: String,
    /// Signs in as the Windows user.
    pub windows_login: bool,
    pub user: String,
    /// Accepts a certificate that no known authority signed.
    pub trust_certificate: bool,
    /// The password is kept in the system's credential store.
    pub save_password: bool,
    /// Only while the app runs; never written to the file.
    #[serde(skip)]
    pub password: String,
}

impl Connection {
    /// A server as a whole, whose databases are to be chosen from.
    pub fn is_whole_server(&self) -> bool {
        self.kind.is_server() && self.database.is_empty()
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

    pub fn needs_password(&self) -> bool {
        self.kind.is_server() && !self.windows_login && self.password.is_empty()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Connections {
    pub connections: Vec<Connection>,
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
        let same = |a: &Path, b: &Path| {
            a == b || (cfg!(windows) && a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase())
        };
        if let Some(c) = self.connections.iter().find(|c| c.kind == DbKind::Sqlite && same(&c.path, &path)) {
            return c.clone();
        }
        let base = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let c = Connection { id: self.new_id(), name: base, path, ..Default::default() };
        self.connections.push(c.clone());
        c
    }

    pub fn remove(&mut self, id: &str) {
        self.connections.retain(|c| c.id != id);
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
}
