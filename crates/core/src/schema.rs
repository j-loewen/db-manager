use crate::value::Affinity;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ObjectKind {
    #[default]
    Table,
    View,
    Index,
    Trigger,
    Procedure,
    Function,
    /// Procedures and functions in one (Oracle).
    Package,
}

impl ObjectKind {
    pub const ALL: [ObjectKind; 7] = [
        ObjectKind::Table,
        ObjectKind::View,
        ObjectKind::Procedure,
        ObjectKind::Function,
        ObjectKind::Package,
        ObjectKind::Index,
        ObjectKind::Trigger,
    ];

    /// "table", as in SQL.
    pub fn word(self) -> &'static str {
        match self {
            ObjectKind::Table => "table",
            ObjectKind::View => "view",
            ObjectKind::Index => "index",
            ObjectKind::Trigger => "trigger",
            ObjectKind::Procedure => "procedure",
            ObjectKind::Function => "function",
            ObjectKind::Package => "package",
        }
    }

    pub fn plural(self) -> &'static str {
        match self {
            ObjectKind::Table => "Tables",
            ObjectKind::View => "Views",
            ObjectKind::Index => "Indexes",
            ObjectKind::Trigger => "Triggers",
            ObjectKind::Procedure => "Procedures",
            ObjectKind::Function => "Functions",
            ObjectKind::Package => "Packages",
        }
    }

    /// Has a text that is opened in a query.
    pub fn is_code(self) -> bool {
        matches!(self, ObjectKind::Procedure | ObjectKind::Function | ObjectKind::Package)
    }

    pub fn has_rows(self) -> bool {
        matches!(self, ObjectKind::Table | ObjectKind::View)
    }
}

/// An entry of the tree.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ObjectInfo {
    pub kind: ObjectKind,
    /// The schema, for databases that have them.
    pub schema: Option<String>,
    pub name: String,
    /// The table of an index or trigger, as a full name.
    pub parent: String,
    /// An index that belongs to a key or UNIQUE and cannot be dropped alone.
    pub automatic: bool,
    /// What kind of index it is, such as "unique"; or that a view is
    /// "materialized".
    pub detail: String,
}

impl ObjectInfo {
    pub fn full_name(&self) -> String {
        full_name(self.schema.as_deref(), &self.name)
    }
}

/// "dbo.Orders"; parts that hold a dot or bracket stand in brackets. This is
/// how tables are named in the window and between its parts.
pub fn full_name(schema: Option<&str>, name: &str) -> String {
    let Some(schema) = schema else { return name.to_string() };
    let plain = |s: &str| !s.contains(['.', '[', ']']);
    // A function with the types of its arguments: only the first dot counts.
    let routine = name.split_once('(').is_some_and(|(f, _)| plain(f));
    if plain(schema) && (plain(name) || routine) {
        format!("{schema}.{name}")
    } else {
        format!("[{}].[{}]", schema.replace(']', "]]"), name.replace(']', "]]"))
    }
}

/// Schema and name out of a full name.
pub fn split_name(full: &str) -> (Option<String>, String) {
    let mut parts = vec![String::new()];
    let mut quoted = false;
    let mut second = false;
    let mut chars = full.trim().chars().peekable();
    while let Some(c) = chars.next() {
        let last = parts.last_mut().expect("never empty");
        match c {
            '[' if !quoted && last.is_empty() => quoted = true,
            ']' if quoted && chars.peek() == Some(&']') => {
                chars.next();
                last.push(']');
            }
            ']' if quoted => quoted = false,
            '.' if !quoted && !second => {
                second = true;
                parts.push(String::new());
            }
            c => last.push(c),
        }
    }
    let name = parts.pop().unwrap_or_default();
    (parts.pop().filter(|s| !s.is_empty()), name)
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
    /// Numbered by the database (IDENTITY); cannot be edited either.
    pub auto: bool,
    /// The constraint that holds the default, for databases that name it.
    pub default_name: Option<String>,
    pub kept: Kept,
}

/// What a column has besides, and would lose without a word when it is
/// changed.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Kept {
    /// The type as it was declared, if `type_name` does not say all: a type of
    /// the user (SQL Server).
    pub own_type: Option<String>,
    /// As SQL, if it is not the usual one.
    pub collation: Option<String>,
    /// SQL Server.
    pub sparse: bool,
    /// The function that hides the values from others (SQL Server).
    pub mask: Option<String>,
    /// DEFAULT ON NULL (Oracle).
    pub on_null: bool,
}

impl ColumnInfo {
    /// "nvarchar" of "nvarchar(50)", in small letters.
    pub fn base_type(&self) -> String {
        // An array is a type of its own.
        if self.type_name.ends_with("[]") {
            return self.type_name.to_lowercase();
        }
        self.type_name.split('(').next().unwrap_or_default().trim().to_lowercase()
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct IndexInfo {
    pub name: String,
    pub unique: bool,
    /// Made by a PRIMARY KEY or UNIQUE constraint; cannot be dropped.
    pub automatic: bool,
    pub columns: Vec<String>,
    /// For each column, whether it is sorted downwards.
    pub descending: Vec<bool>,
    /// Columns that are only stored in it.
    pub included: Vec<String>,
    /// "clustered", where the database tells kinds apart.
    pub kind: String,
    /// The rows it is limited to, as SQL.
    pub filter: Option<String>,
    /// The CREATE INDEX statement; for keys what adds them, where known.
    pub sql: String,
    /// The SQL makes just this index again.
    pub exact: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct TriggerInfo {
    pub name: String,
    pub sql: String,
    pub disabled: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ForeignKey {
    /// Empty in SQLite, which does not tell it.
    pub name: String,
    pub columns: Vec<String>,
    pub table: String,
    pub to_columns: Vec<String>,
    pub on_update: String,
    pub on_delete: String,
}

/// A condition that every row must meet.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Check {
    /// Empty: it has none, or the database does not tell it.
    pub name: String,
    pub condition: String,
    /// The column it is written at, where it cannot be dropped by its name.
    pub column: Option<String>,
}

/// What tells one row from all others.
#[derive(Clone, Debug, PartialEq)]
pub enum Identity {
    /// These columns, by index.
    Key(Vec<usize>),
    /// A hidden row number or address under this name.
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
    pub checks: Vec<Check>,
    pub triggers: Vec<TriggerInfo>,
    /// The CREATE statement.
    pub sql: String,
}

impl TableInfo {
    /// Whether nobody changed the structure in between. MySQL's text also has
    /// the next number, which every new row changes.
    pub fn same_structure(&self, other: &TableInfo) -> bool {
        let fixed = |t: &TableInfo| {
            let sql = match t.sql.rsplit_once(" AUTO_INCREMENT=") {
                Some((head, tail)) => format!("{head}{}", tail.trim_start_matches(|c: char| c.is_ascii_digit())),
                None => t.sql.clone(),
            };
            TableInfo { sql, ..t.clone() }
        };
        fixed(self) == fixed(other)
    }

    pub fn full_name(&self) -> String {
        full_name(self.schema.as_deref(), &self.name)
    }

    pub fn editable(&self) -> Result<(), &str> {
        match &self.identity {
            Identity::None(why) => Err(why),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_names() {
        for (schema, name, full) in [
            (Some("dbo"), "Orders", "dbo.Orders"),
            (Some("dbo"), "a.b", "[dbo].[a.b]"),
            (Some("my schema"), "x]y", "[my schema].[x]]y]"),
        ] {
            assert_eq!(full_name(schema, name), full);
            assert_eq!(split_name(full), (schema.map(String::from), name.to_string()));
        }
        assert_eq!(split_name("Orders"), (None, "Orders".into()));
        assert_eq!(full_name(None, "a.b"), "a.b");
        assert_eq!(crate::DbKind::SqlServer.quote_table("dbo.Order Lines"), "[dbo].[Order Lines]");
        assert_eq!(crate::DbKind::Sqlite.quote_table("a.b"), "[a.b]");
    }
}
