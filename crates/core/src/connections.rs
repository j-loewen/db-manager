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
        let id = (1..).map(|n| format!("c{n}")).find(|id| self.get(id).is_none()).unwrap_or_default();
        let c = Connection { id, name: base, kind: DbKind::Sqlite, path, read_only: false };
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
