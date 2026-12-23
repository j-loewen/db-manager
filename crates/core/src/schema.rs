use crate::value::Affinity;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ObjectKind {
    Table,
    View,
    Index,
    Trigger,
}

impl ObjectKind {
    pub const ALL: [ObjectKind; 4] = [ObjectKind::Table, ObjectKind::View, ObjectKind::Index, ObjectKind::Trigger];

    /// "table", as in SQL.
    pub fn word(self) -> &'static str {
        match self {
            ObjectKind::Table => "table",
            ObjectKind::View => "view",
            ObjectKind::Index => "index",
            ObjectKind::Trigger => "trigger",
        }
    }

    pub fn plural(self) -> &'static str {
        match self {
            ObjectKind::Table => "Tables",
            ObjectKind::View => "Views",
            ObjectKind::Index => "Indexes",
            ObjectKind::Trigger => "Triggers",
        }
    }

    pub fn has_rows(self) -> bool {
        matches!(self, ObjectKind::Table | ObjectKind::View)
    }
}

/// An entry of the tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObjectInfo {
    pub kind: ObjectKind,
    /// The schema, for databases that have them.
    pub schema: Option<String>,
    pub name: String,
    /// The table of an index or trigger.
    pub parent: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ColumnInfo {
    pub name: String,
    pub type_name: String,
    pub affinity: Affinity,
    pub not_null: bool,
    /// As SQL.
    pub default: Option<String>,
    /// Position in the primary key, from 1; 0: not part of it.
    pub key: u32,
    /// Computed by the database; cannot be edited.
    pub generated: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct IndexInfo {
    pub name: String,
    pub unique: bool,
    /// Made by a PRIMARY KEY or UNIQUE constraint; cannot be dropped.
    pub automatic: bool,
    pub columns: Vec<String>,
    pub sql: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ForeignKey {
    pub columns: Vec<String>,
    pub table: String,
    pub to_columns: Vec<String>,
    pub on_update: String,
    pub on_delete: String,
}

/// What tells one row from all others.
#[derive(Clone, Debug, PartialEq)]
pub enum Identity {
    /// These columns, by index.
    Key(Vec<usize>),
    /// A hidden row number under this name.
    RowId(String),
    /// Nothing, so rows cannot be edited; says why.
    None(String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct TableInfo {
    pub kind: ObjectKind,
    pub schema: Option<String>,
    pub name: String,
    pub columns: Vec<ColumnInfo>,
    pub identity: Identity,
    pub indexes: Vec<IndexInfo>,
    pub foreign_keys: Vec<ForeignKey>,
    /// Name and SQL.
    pub triggers: Vec<(String, String)>,
    /// The CREATE statement.
    pub sql: String,
}

impl TableInfo {
    pub fn editable(&self) -> Result<(), &str> {
        match &self.identity {
            Identity::None(why) => Err(why),
            _ => Ok(()),
        }
    }
}
