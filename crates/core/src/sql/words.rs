//! What a word in SQL is: keyword, function, type or name.

use super::split::{Verb, statements};
use super::token::{Token, TokenKind};
use crate::dialect::DbKind;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Keyword,
    Function,
    Type,
    /// A table, column or other name; can be put in quotes.
    Name,
    /// A word that must stay as it is (pragma names, collations).
    Plain,
    /// Not a word.
    Other,
}

/// Always keywords, wherever they stand.
const RESERVED: &[&str] = &[
    "ADD",
    "ALL",
    "ALTER",
    "AND",
    "ANY",
    "AS",
    "ASC",
    "AUTOINCREMENT",
    "BETWEEN",
    "BY",
    "CASE",
    "CHECK",
    "COLLATE",
    "COMMIT",
    "CONSTRAINT",
    "CREATE",
    "CROSS",
    "CURRENT_DATE",
    "CURRENT_TIME",
    "CURRENT_TIMESTAMP",
    "DEFAULT",
    "DELETE",
    "DESC",
    "DISTINCT",
    "DROP",
    "ELSE",
    "ESCAPE",
    "EXCEPT",
    "EXISTS",
    "FALSE",
    "FOREIGN",
    "FROM",
    "FULL",
    "GLOB",
    "GROUP",
    "HAVING",
    "IN",
    "INDEX",
    "INNER",
    "INSERT",
    "INTERSECT",
    "INTO",
    "IS",
    "ISNULL",
    "JOIN",
    "LEFT",
    "LIKE",
    "ILIKE",
    "LIMIT",
    "MERGE",
    "MINUS",
    "NATURAL",
    "NOT",
    "NOTNULL",
    "NULL",
    "ON",
    "OR",
    "ORDER",
    "OUTER",
    "PRIMARY",
    "REFERENCES",
    "REGEXP",
    "RETURNING",
    "RIGHT",
    "SELECT",
    "SET",
    "TABLE",
    "THEN",
    "TO",
    "TRANSACTION",
    "TRIGGER",
    "TRUE",
    "UNION",
    "UNIQUE",
    "UPDATE",
    "USING",
    "VALUES",
    "VIEW",
    "WHEN",
    "WHERE",
    "WITH",
];

/// Reserved only in SQL Server.
const TSQL_RESERVED: &[&str] = &[
    "BEGIN",
    "CLUSTERED",
    "DECLARE",
    "EXEC",
    "EXECUTE",
    "FOR",
    "FUNCTION",
    "HOLDLOCK",
    "IDENTITY",
    "IF",
    "NONCLUSTERED",
    "OPTION",
    "PERCENT",
    "PIVOT",
    "PRINT",
    "PROC",
    "PROCEDURE",
    "RETURN",
    "TABLESAMPLE",
    "TOP",
    "TRAN",
    "TRANSACTION",
    "TRUNCATE",
    "UNPIVOT",
    "USE",
    "WHILE",
];

/// Keywords that are also used as names: (word, words before, words after).
/// `*` stands for any; one side is enough when the other is empty.
const SOFT: &[(&str, &[&str], &[&str])] = &[
    ("ABORT", &["OR", "CONFLICT", "("], &[]),
    ("ACTION", &["NO"], &[]),
    ("ALWAYS", &["GENERATED"], &[]),
    ("ANALYZE", &[";"], &[]),
    ("APPLY", &["CROSS", "OUTER"], &[]),
    ("ATTACH", &[";"], &[]),
    ("BEGIN", &[";"], &["TRANSACTION", "IMMEDIATE", "EXCLUSIVE", "DEFERRED", ";"]),
    ("CASCADE", &["DELETE", "UPDATE"], &[]),
    ("COLUMN", &["ADD", "DROP", "RENAME", "ALTER"], &[]),
    ("CONFLICT", &["ON"], &[]),
    ("CURRENT", &["AND", "BETWEEN", "ROWS", "RANGE", "GROUPS"], &["ROW"]),
    ("DATABASE", &["ATTACH", "DETACH", "CREATE", "DROP"], &[]),
    ("DEFERRED", &["BEGIN", "INITIALLY"], &[]),
    ("DETACH", &[";"], &[]),
    ("DO", &[], &["NOTHING", "UPDATE"]),
    ("END", &["*"], &[]),
    ("EXCLUDE", &[], &["CURRENT", "GROUP", "TIES", "NO"]),
    ("EXCLUSIVE", &["BEGIN"], &[]),
    ("EXPLAIN", &[";"], &[]),
    ("FAIL", &["OR", "CONFLICT", "("], &[]),
    ("FETCH", &[], &["FIRST", "NEXT"]),
    ("FILTER", &[")"], &[]),
    ("FIRST", &["NULLS", "FETCH"], &[]),
    ("FOLLOWING", &["UNBOUNDED", "#"], &[]),
    ("GENERATED", &[], &["ALWAYS"]),
    ("GROUPS", &[], &["BETWEEN", "UNBOUNDED", "CURRENT"]),
    ("IF", &["TABLE", "VIEW", "INDEX", "TRIGGER"], &[]),
    ("IGNORE", &["OR", "CONFLICT", "("], &[]),
    ("IMMEDIATE", &["BEGIN", "INITIALLY"], &[]),
    ("INDEXED", &[], &["BY"]),
    ("INITIALLY", &["DEFERRABLE"], &[]),
    ("DEFERRABLE", &[], &["INITIALLY"]),
    ("KEY", &["PRIMARY", "FOREIGN", "DUPLICATE"], &[]),
    ("LAST", &["NULLS"], &[]),
    ("MATCH", &["*"], &["#", "'", "?"]),
    ("MATERIALIZED", &["AS", "NOT", "CREATE"], &[]),
    ("NEXT", &["FETCH"], &[]),
    ("NO", &["DELETE", "UPDATE", "EXCLUDE"], &[]),
    ("NOTHING", &["DO"], &[]),
    ("NULLS", &[], &["FIRST", "LAST"]),
    ("OFFSET", &["#", "?", ")"], &[]),
    ("ONLY", &["ROWS", "ROW"], &[]),
    ("OVER", &[")"], &[]),
    ("PARTITION", &["("], &["BY"]),
    ("PLAN", &["QUERY"], &[]),
    ("PRAGMA", &[";"], &[]),
    ("PRECEDING", &["UNBOUNDED", "#"], &[]),
    ("QUERY", &["EXPLAIN"], &[]),
    ("RAISE", &[], &["("]),
    ("RANGE", &[], &["BETWEEN", "UNBOUNDED", "CURRENT"]),
    ("RECURSIVE", &["WITH"], &[]),
    ("REINDEX", &[";"], &[]),
    ("RELEASE", &[";"], &[]),
    ("RENAME", &[], &["TO", "COLUMN"]),
    ("REPLACE", &["OR", "CONFLICT"], &["INTO"]),
    ("RESTRICT", &["DELETE", "UPDATE"], &[]),
    ("ROLLBACK", &[";", "OR", "CONFLICT", "("], &[]),
    ("ROW", &["CURRENT"], &["ONLY"]),
    ("ROWS", &["#", "?"], &["BETWEEN", "UNBOUNDED", "CURRENT", "ONLY"]),
    ("SAVEPOINT", &[";", "RELEASE", "TO"], &[]),
    ("STORED", &[")"], &[]),
    ("STRICT", &[")", ","], &[]),
    ("TEMP", &["CREATE"], &[]),
    ("TEMPORARY", &["CREATE"], &[]),
    ("TOP", &["SELECT", "DISTINCT"], &[]),
    ("UNBOUNDED", &[], &["PRECEDING", "FOLLOWING"]),
    ("VACUUM", &[";"], &[]),
    ("VIRTUAL", &[")", "CREATE"], &[]),
    ("WINDOW", &[], &["*AS"]),
    ("WITHOUT", &[")", ","], &["ROWID"]),
    ("ROWID", &["WITHOUT"], &[]),
    // Trigger headers.
    ("AFTER", &["*TRIGGER"], &[]),
    ("BEFORE", &["*TRIGGER"], &[]),
    ("INSTEAD", &["*TRIGGER"], &[]),
    ("OF", &["*TRIGGER"], &[]),
    ("FOR", &["*TRIGGER"], &["UPDATE", "XML", "JSON", "SYSTEM_TIME"]),
    ("EACH", &["*TRIGGER"], &[]),
    ("ROW", &["*TRIGGER"], &[]),
];

const TYPES: &[&str] = &[
    "BIGINT",
    "BINARY",
    "BIT",
    "BLOB",
    "BOOL",
    "BOOLEAN",
    "BYTEA",
    "CHAR",
    "CHARACTER",
    "CLOB",
    "DATE",
    "DATETIME",
    "DATETIME2",
    "DECIMAL",
    "DOUBLE",
    "FLOAT",
    "INT",
    "INTEGER",
    "JSON",
    "JSONB",
    "MONEY",
    "NCHAR",
    "NUMBER",
    "NUMERIC",
    "NVARCHAR",
    "REAL",
    "SERIAL",
    "SMALLINT",
    "TEXT",
    "TIME",
    "TIMESTAMP",
    "TINYINT",
    "UNIQUEIDENTIFIER",
    "UUID",
    "VARBINARY",
    "VARCHAR",
    "VARCHAR2",
    "XML",
];

/// What `V$RESERVED_WORDS` has: never a name without quotes.
const ORACLE_RESERVED: &[&str] = &[
    "ALL",
    "ALTER",
    "AND",
    "ANY",
    "AS",
    "ASC",
    "BETWEEN",
    "BY",
    "CHAR",
    "CHECK",
    "CLUSTER",
    "COMPRESS",
    "CONNECT",
    "CREATE",
    "DATE",
    "DECIMAL",
    "DEFAULT",
    "DELETE",
    "DESC",
    "DISTINCT",
    "DROP",
    "ELSE",
    "EXCEPT",
    "EXCLUSIVE",
    "EXISTS",
    "FLOAT",
    "FOR",
    "FROM",
    "GRANT",
    "GROUP",
    "HAVING",
    "IDENTIFIED",
    "IN",
    "INDEX",
    "INSERT",
    "INTEGER",
    "INTERSECT",
    "INTO",
    "IS",
    "LIKE",
    "LOCK",
    "LONG",
    "MINUS",
    "MODE",
    "NOCOMPRESS",
    "NOT",
    "NOWAIT",
    "NULL",
    "NUMBER",
    "OF",
    "ON",
    "OPTION",
    "OR",
    "ORDER",
    "PCTFREE",
    "PRIOR",
    "PUBLIC",
    "RAW",
    "RENAME",
    "RESOURCE",
    "REVOKE",
    "SELECT",
    "SET",
    "SHARE",
    "SIZE",
    "SMALLINT",
    "START",
    "SYNONYM",
    "TABLE",
    "THEN",
    "TO",
    "TRIGGER",
    "UNION",
    "UNIQUE",
    "UPDATE",
    "VALUES",
    "VARCHAR",
    "VARCHAR2",
    "VIEW",
    "WHERE",
    "WITH",
];

pub fn is_reserved_in(word: &str, kind: DbKind) -> bool {
    let more = match kind {
        DbKind::SqlServer => TSQL_RESERVED,
        DbKind::Oracle => ORACLE_RESERVED,
        _ => &[],
    };
    is_reserved(word) || more.iter().any(|r| r.eq_ignore_ascii_case(word))
}

pub fn is_reserved(word: &str) -> bool {
    RESERVED.iter().any(|r| r.eq_ignore_ascii_case(word))
}

/// Whether a name can stand without quotes anywhere.
pub fn is_plain_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !is_reserved(name)
        && !SOFT.iter().any(|s| s.0.eq_ignore_ascii_case(name))
}

/// The roles of code tokens (no spaces, no comments).
pub fn roles(sql: &str, code: &[Token], kind: DbKind) -> Vec<Role> {
    let mut out = vec![Role::Other; code.len()];
    for s in statements(sql, code, true, kind) {
        let r = s.range.clone();
        statement_roles(sql, &code[r.clone()], s.verb, &mut out[r], kind);
    }
    out
}

fn statement_roles(sql: &str, code: &[Token], verb: Verb, out: &mut [Role], kind: DbKind) {
    let tsql = kind == DbKind::SqlServer;
    let upper: Vec<String> = code
        .iter()
        .map(|t| match t.kind {
            TokenKind::Word => t.text(sql).to_uppercase(),
            TokenKind::Number => "#".into(),
            TokenKind::String => "'".into(),
            TokenKind::Param => "?".into(),
            _ => t.text(sql).to_string(),
        })
        .collect();
    let at = |i: usize| upper.get(i).map_or(";", String::as_str);
    // Open brackets: whether each belongs to CAST.
    let mut casts: Vec<bool> = Vec::new();
    // The part of a trigger before BEGIN.
    let mut header = verb == Verb::CreateTrigger;
    let mut list_item = false;
    // SQL Server: the bracket depth of WITH (…) or OPTION (…), and FOR XML.
    let mut hints: Option<usize> = None;
    let mut for_xml = false;
    for i in 0..code.len() {
        let prev = if i == 0 { ";" } else { at(i - 1) };
        let next = at(i + 1);
        match code[i].kind {
            TokenKind::Open => {
                casts.push(prev == "CAST" || prev == "TRY_CAST");
                if tsql && hints.is_none() && matches!(prev, "WITH" | "OPTION") {
                    hints = Some(casts.len());
                }
            }
            TokenKind::Close => {
                if hints == Some(casts.len()) {
                    hints = None;
                }
                casts.pop();
            }
            TokenKind::Quoted => out[i] = Role::Name,
            _ => {}
        }
        // At the start of a column definition.
        list_item = match code[i].kind {
            TokenKind::Open => casts.len() == 1,
            TokenKind::Comma => casts.len() == 1,
            _ => list_item,
        };
        if matches!(code[i].kind, TokenKind::Open | TokenKind::Comma) {
            continue;
        }
        let was_item = std::mem::take(&mut list_item);
        if code[i].kind != TokenKind::Word {
            continue;
        }
        let w = upper[i].as_str();
        let depth = casts.len();
        if header && w == "BEGIN" {
            header = false;
            out[i] = Role::Keyword;
            continue;
        }
        if kind == DbKind::Oracle
            && let Some(role) = oracle_role(prev, w, next)
        {
            out[i] = role;
            continue;
        }
        if prev == "." || next == "." {
            out[i] = if next == "(" { Role::Function } else { Role::Name };
            continue;
        }
        if tsql {
            for_xml |= prev == "FOR" && matches!(w, "XML" | "JSON");
            let word = TSQL_RESERVED.contains(&w)
                || match (prev, w, next) {
                    ("WHEN" | "NOT", "MATCHED", _) | ("MATCHED", "BY", _) => true,
                    ("BY", "TARGET" | "SOURCE", "THEN" | "AND") => true,
                    ("WITH", "SCHEMABINDING" | "TIES", _) | ("FOR", "SYSTEM_TIME", _) => true,
                    ("AS", "OF", _) => i > 1 && at(i - 2) == "SYSTEM_TIME",
                    (_, "OUTPUT", "INSERTED" | "DELETED" | "?") => true,
                    (_, "OFFSET", "#" | "?" | "(") | (_, "GROUPING", "SETS") | ("GROUPING", "SETS", _) => true,
                    (")", "INCLUDE", "(") => true,
                    _ => false,
                };
            if word || for_xml || hints.is_some() {
                out[i] = match () {
                    () if word || is_reserved(w) => Role::Keyword,
                    () if TYPES.contains(&w) => Role::Type,
                    () => Role::Plain,
                };
                continue;
            }
        }
        if is_reserved(w) {
            let function = next == "(" && matches!(w, "LEFT" | "RIGHT");
            out[i] = if function { Role::Function } else { Role::Keyword };
            continue;
        }
        let soft = SOFT.iter().filter(|s| s.0 == w).any(|(_, before, after)| {
            before.iter().any(|b| match *b {
                "*" => prev != "AS" && prev != "," && prev != "SELECT",
                "*TRIGGER" => header,
                b => b == prev,
            }) || after.iter().any(|a| match *a {
                "*AS" => at(i + 2) == "AS",
                a => a == next,
            })
        });
        if soft && !(verb == Verb::CreateTable && was_item && w != "WITHOUT" && w != "STRICT") {
            out[i] = Role::Keyword;
            continue;
        }
        if prev == "COLLATE" {
            out[i] = Role::Plain;
            continue;
        }
        let known_type = TYPES.contains(&w);
        if (casts.last() == Some(&true) && (prev == "AS" || out[i - 1] == Role::Type)) || prev == "::" {
            out[i] = Role::Type;
            continue;
        }
        out[i] = match verb {
            Verb::Other => {
                if next == "(" {
                    Role::Function
                } else {
                    Role::Plain
                }
            }
            Verb::CreateTable | Verb::Alter if depth <= 1 => {
                let after_name = i > 0 && matches!(out[i - 1], Role::Name | Role::Type);
                let names =
                    ["TABLE", "EXISTS", "REFERENCES", "CONSTRAINT", "COLUMN", "TO", "ADD", "DROP", "RENAME", "INTO"];
                if (depth == 1 && was_item && verb == Verb::CreateTable) || names.contains(&prev) {
                    Role::Name
                } else if after_name || known_type {
                    Role::Type
                } else {
                    Role::Plain
                }
            }
            _ if next == "(" => {
                let table = matches!(prev, "INTO" | "VIEW" | "EXISTS" | "TABLE" | "REFERENCES" | "WITH" | "RECURSIVE")
                    || (verb == Verb::CreateIndex && prev == "ON")
                    || (prev == "," && depth == 0 && cte_columns(&upper, i + 1));
                if table { Role::Name } else { Role::Function }
            }
            _ => Role::Name,
        };
        if kind == DbKind::Oracle && out[i] == Role::Name && ORACLE_RESERVED.contains(&w) {
            out[i] = Role::Keyword;
        }
    }
}

/// Words that Oracle has beside the usual ones. In quotes they would be
/// names, which do not exist.
fn oracle_role(prev: &str, w: &str, next: &str) -> Option<Role> {
    if matches!(w, "NEXTVAL" | "CURRVAL") && prev == "." {
        return Some(Role::Function);
    }
    if prev == "." && w != "ROWID" || next == "." {
        return None;
    }
    let value = matches!(
        w,
        "SYSDATE"
            | "SYSTIMESTAMP"
            | "LOCALTIMESTAMP"
            | "SESSIONTIMEZONE"
            | "DBTIMEZONE"
            | "ROWNUM"
            | "ROWID"
            | "LEVEL"
            | "USER"
            | "UID"
            | "ORA_ROWSCN"
            | "CONNECT_BY_ISLEAF"
            | "CONNECT_BY_ISCYCLE"
            | "COLUMN_VALUE"
            | "OBJECT_VALUE"
    );
    if value && prev != "AS" {
        return Some(Role::Function);
    }
    let unit = |w: &str| matches!(w, "YEAR" | "MONTH" | "DAY" | "HOUR" | "MINUTE" | "SECOND");
    let word = match (prev, w, next) {
        (_, "CONNECT", "BY") | (_, "START", "WITH") | (_, "SIBLINGS", "BY") => true,
        (_, "OFFSET", "#" | "?" | "(") => true,
        (_, "PRIOR" | "NOCYCLE" | "CONNECT_BY_ROOT" | "MINUS", _) => true,
        (_, "PIVOT" | "UNPIVOT" | "KEEP", "(") | ("PIVOT", "XML", _) | (_, "WITHIN", "GROUP") => true,
        ("UPDATE" | ")" | "OF", "NOWAIT" | "WAIT", _) | (_, "SKIP", "LOCKED") | ("SKIP", "LOCKED", _) => true,
        (_, "DATE" | "TIMESTAMP" | "INTERVAL", "'") => true,
        ("'", w, _) | ("TO", w, _) if unit(w) => true,
        ("(", w, "FROM") if unit(w) || w.starts_with("TIMEZONE_") => true,
        ("(", "BOTH" | "LEADING" | "TRAILING", _) => true,
        (_, "AT", "TIME" | "LOCAL") | ("AT", "TIME" | "LOCAL", _) | ("TIME", "ZONE", _) => true,
        (_, "GROUPING", "SETS") | ("GROUPING", "SETS", _) | ("CROSS" | "OUTER", "APPLY", _) => true,
        (_, "LATERAL", "(") | ("WITH", "TIES", _) | ("WHEN" | "NOT", "MATCHED", _) => true,
        ("UNPIVOT", "INCLUDE" | "EXCLUDE", "NULLS") | ("INCLUDE" | "EXCLUDE", "NULLS", _) => true,
        ("WITH" | "LOCAL", "TIME", "ZONE") | ("WITH", "LOCAL", "TIME") => true,
        ("DENSE_RANK", "FIRST" | "LAST", _) | (_, "NULLS", "FIRST" | "LAST") | ("NULLS", "FIRST" | "LAST", _) => true,
        (_, "DENSE_RANK", "FIRST" | "LAST") => true,
        ("LOG", "ERRORS", _) | (_, "LOG", "ERRORS") => true,
        _ => false,
    };
    word.then_some(Role::Keyword)
}

/// `x (a, b) AS (`: whether the bracket at `open` holds a CTE's columns.
fn cte_columns(upper: &[String], open: usize) -> bool {
    let mut depth = 0;
    for (i, t) in upper.iter().enumerate().skip(open) {
        match t.as_str() {
            "(" => depth += 1,
            ")" => {
                depth -= 1;
                if depth == 0 {
                    return upper.get(i + 1).is_some_and(|n| n == "AS")
                        && upper.get(i + 2).is_some_and(|n| matches!(n.as_str(), "(" | "NOT" | "MATERIALIZED"));
                }
            }
            _ => {}
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sql::token::tokenize;

    fn names(sql: &str) -> Vec<&str> {
        let code: Vec<Token> = tokenize(sql, DbKind::Sqlite).into_iter().filter(Token::is_code).collect();
        let roles = roles(sql, &code, DbKind::Sqlite);
        code.iter().zip(roles).filter(|(_, r)| *r == Role::Name).map(|(t, _)| t.text(sql)).collect()
    }

    #[test]
    fn names_in_queries() {
        assert_eq!(
            names("SELECT key, count(*) AS n, t.first FROM t ORDER BY key NULLS LAST LIMIT 1 OFFSET 2"),
            vec!["key", "n", "t", "first", "t", "key"]
        );
        assert_eq!(names("SELECT CAST(a AS INTEGER), replace(b, 'x', '') COLLATE NOCASE FROM c"), vec!["a", "b", "c"]);
        assert_eq!(
            names(
                "SELECT row_number() OVER (PARTITION BY a ORDER BY b ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) FROM c"
            ),
            vec!["a", "b", "c"]
        );
        assert_eq!(
            names("INSERT INTO t (a) VALUES (1) ON CONFLICT (a) DO UPDATE SET a = excluded.a"),
            vec!["t", "a", "a", "a", "excluded", "a"]
        );
        assert_eq!(
            names("WITH RECURSIVE x (n) AS (SELECT 1), y (m) AS (SELECT n FROM x) SELECT m FROM y"),
            vec!["x", "n", "y", "m", "n", "x", "m", "y"]
        );
    }

    #[test]
    fn names_in_definitions() {
        assert_eq!(
            names(
                "CREATE TABLE IF NOT EXISTS t (id INTEGER PRIMARY KEY, key VARCHAR(20) NOT NULL, n UNSIGNED BIG INT CHECK (n > 0), s TEXT GENERATED ALWAYS AS (upper(key)) STORED, FOREIGN KEY (n) REFERENCES o (id) ON DELETE CASCADE) WITHOUT ROWID"
            ),
            vec!["t", "id", "key", "n", "n", "s", "key", "n", "o", "id"]
        );
        assert_eq!(names("ALTER TABLE t ADD COLUMN c TEXT DEFAULT 'x'"), vec!["t", "c"]);
        assert_eq!(names("CREATE UNIQUE INDEX i ON t (a, b)"), vec!["i", "t", "a", "b"]);
        assert_eq!(names("PRAGMA journal_mode = wal"), Vec::<&str>::new());
        assert_eq!(
            names("CREATE TRIGGER g AFTER UPDATE OF a ON t FOR EACH ROW BEGIN UPDATE u SET b = new.a; END"),
            vec!["g", "a", "t", "u", "b", "new", "a"]
        );
    }
}
