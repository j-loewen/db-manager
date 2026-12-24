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

/// What `pg_get_keywords()` calls reserved, also where a function or type may
/// have the name.
const POSTGRES_RESERVED: &[&str] = &[
    "ALL",
    "ANALYSE",
    "ANALYZE",
    "AND",
    "ANY",
    "ARRAY",
    "AS",
    "ASC",
    "ASYMMETRIC",
    "AUTHORIZATION",
    "BINARY",
    "BOTH",
    "CASE",
    "CAST",
    "CHECK",
    "COLLATE",
    "COLLATION",
    "COLUMN",
    "CONCURRENTLY",
    "CONSTRAINT",
    "CREATE",
    "CROSS",
    "CURRENT_CATALOG",
    "CURRENT_DATE",
    "CURRENT_ROLE",
    "CURRENT_SCHEMA",
    "CURRENT_TIME",
    "CURRENT_TIMESTAMP",
    "CURRENT_USER",
    "DEFAULT",
    "DEFERRABLE",
    "DESC",
    "DISTINCT",
    "DO",
    "ELSE",
    "END",
    "EXCEPT",
    "FALSE",
    "FETCH",
    "FOR",
    "FOREIGN",
    "FREEZE",
    "FROM",
    "FULL",
    "GRANT",
    "GROUP",
    "HAVING",
    "ILIKE",
    "IN",
    "INITIALLY",
    "INNER",
    "INTERSECT",
    "INTO",
    "IS",
    "ISNULL",
    "JOIN",
    "LATERAL",
    "LEADING",
    "LEFT",
    "LIKE",
    "LIMIT",
    "LOCALTIME",
    "LOCALTIMESTAMP",
    "NATURAL",
    "NOT",
    "NOTNULL",
    "NULL",
    "OFFSET",
    "ON",
    "ONLY",
    "OR",
    "ORDER",
    "OUTER",
    "OVERLAPS",
    "PLACING",
    "PRIMARY",
    "REFERENCES",
    "RETURNING",
    "RIGHT",
    "SELECT",
    "SESSION_USER",
    "SIMILAR",
    "SOME",
    "SYMMETRIC",
    "SYSTEM_USER",
    "TABLE",
    "TABLESAMPLE",
    "THEN",
    "TO",
    "TRAILING",
    "TRUE",
    "UNION",
    "UNIQUE",
    "USER",
    "USING",
    "VARIADIC",
    "VERBOSE",
    "WHEN",
    "WHERE",
    "WINDOW",
    "WITH",
];

/// `information_schema.keywords` of MySQL 8.4 with `reserved = 1`.
const MYSQL_RESERVED: &[&str] = &[
    "ACCESSIBLE",
    "ADD",
    "ALL",
    "ALTER",
    "ANALYZE",
    "AND",
    "AS",
    "ASC",
    "ASENSITIVE",
    "BEFORE",
    "BETWEEN",
    "BIGINT",
    "BINARY",
    "BLOB",
    "BOTH",
    "BY",
    "CALL",
    "CASCADE",
    "CASE",
    "CHANGE",
    "CHAR",
    "CHARACTER",
    "CHECK",
    "COLLATE",
    "COLUMN",
    "CONDITION",
    "CONSTRAINT",
    "CONTINUE",
    "CONVERT",
    "CREATE",
    "CROSS",
    "CUBE",
    "CUME_DIST",
    "CURRENT_DATE",
    "CURRENT_TIME",
    "CURRENT_TIMESTAMP",
    "CURRENT_USER",
    "CURSOR",
    "DATABASE",
    "DATABASES",
    "DAY_HOUR",
    "DAY_MICROSECOND",
    "DAY_MINUTE",
    "DAY_SECOND",
    "DEC",
    "DECIMAL",
    "DECLARE",
    "DEFAULT",
    "DELAYED",
    "DELETE",
    "DENSE_RANK",
    "DESC",
    "DESCRIBE",
    "DETERMINISTIC",
    "DISTINCT",
    "DISTINCTROW",
    "DIV",
    "DOUBLE",
    "DROP",
    "DUAL",
    "EACH",
    "ELSE",
    "ELSEIF",
    "EMPTY",
    "ENCLOSED",
    "ESCAPED",
    "EXCEPT",
    "EXISTS",
    "EXIT",
    "EXPLAIN",
    "FALSE",
    "FETCH",
    "FIRST_VALUE",
    "FLOAT",
    "FLOAT4",
    "FLOAT8",
    "FOR",
    "FORCE",
    "FOREIGN",
    "FROM",
    "FULLTEXT",
    "FUNCTION",
    "GENERATED",
    "GET",
    "GRANT",
    "GROUP",
    "GROUPING",
    "GROUPS",
    "HAVING",
    "HIGH_PRIORITY",
    "HOUR_MICROSECOND",
    "HOUR_MINUTE",
    "HOUR_SECOND",
    "IF",
    "IGNORE",
    "IN",
    "INDEX",
    "INFILE",
    "INNER",
    "INOUT",
    "INSENSITIVE",
    "INSERT",
    "INT",
    "INT1",
    "INT2",
    "INT3",
    "INT4",
    "INT8",
    "INTEGER",
    "INTERSECT",
    "INTERVAL",
    "INTO",
    "IO_AFTER_GTIDS",
    "IO_BEFORE_GTIDS",
    "IS",
    "ITERATE",
    "JOIN",
    "JSON_TABLE",
    "KEY",
    "KEYS",
    "KILL",
    "LAG",
    "LAST_VALUE",
    "LATERAL",
    "LEAD",
    "LEADING",
    "LEAVE",
    "LEFT",
    "LIKE",
    "LIMIT",
    "LINEAR",
    "LINES",
    "LOAD",
    "LOCALTIME",
    "LOCALTIMESTAMP",
    "LOCK",
    "LONG",
    "LONGBLOB",
    "LONGTEXT",
    "LOOP",
    "LOW_PRIORITY",
    "MATCH",
    "MAXVALUE",
    "MEDIUMBLOB",
    "MEDIUMINT",
    "MEDIUMTEXT",
    "MIDDLEINT",
    "MINUTE_MICROSECOND",
    "MINUTE_SECOND",
    "MOD",
    "MODIFIES",
    "NATURAL",
    "NO_WRITE_TO_BINLOG",
    "NOT",
    "NTH_VALUE",
    "NTILE",
    "NULL",
    "NUMERIC",
    "OF",
    "ON",
    "OPTIMIZE",
    "OPTIMIZER_COSTS",
    "OPTION",
    "OPTIONALLY",
    "OR",
    "ORDER",
    "OUT",
    "OUTER",
    "OUTFILE",
    "OVER",
    "PARTITION",
    "PERCENT_RANK",
    "PRECISION",
    "PRIMARY",
    "PROCEDURE",
    "PURGE",
    "QUALIFY",
    "RANGE",
    "RANK",
    "READ",
    "READ_WRITE",
    "READS",
    "REAL",
    "RECURSIVE",
    "REFERENCES",
    "REGEXP",
    "RELEASE",
    "RENAME",
    "REPEAT",
    "REPLACE",
    "REQUIRE",
    "RESIGNAL",
    "RESTRICT",
    "RETURN",
    "REVOKE",
    "RIGHT",
    "RLIKE",
    "ROW",
    "ROW_NUMBER",
    "ROWS",
    "SCHEMA",
    "SCHEMAS",
    "SECOND_MICROSECOND",
    "SELECT",
    "SENSITIVE",
    "SEPARATOR",
    "SET",
    "SHOW",
    "SIGNAL",
    "SMALLINT",
    "SPATIAL",
    "SPECIFIC",
    "SQL",
    "SQL_BIG_RESULT",
    "SQL_CALC_FOUND_ROWS",
    "SQL_SMALL_RESULT",
    "SQLEXCEPTION",
    "SQLSTATE",
    "SQLWARNING",
    "SSL",
    "STARTING",
    "STORED",
    "STRAIGHT_JOIN",
    "SYSTEM",
    "TABLE",
    "TABLESAMPLE",
    "TERMINATED",
    "THEN",
    "TINYBLOB",
    "TINYINT",
    "TINYTEXT",
    "TO",
    "TRAILING",
    "TRIGGER",
    "TRUE",
    "UNDO",
    "UNION",
    "UNIQUE",
    "UNLOCK",
    "UNSIGNED",
    "UPDATE",
    "USAGE",
    "USE",
    "USING",
    "UTC_DATE",
    "UTC_TIME",
    "UTC_TIMESTAMP",
    "VALUES",
    "VARBINARY",
    "VARCHAR",
    "VARCHARACTER",
    "VARYING",
    "VIRTUAL",
    "WHEN",
    "WHERE",
    "WHILE",
    "WINDOW",
    "WITH",
    "WRITE",
    "XOR",
    "YEAR_MONTH",
    "ZEROFILL",
];

pub fn is_reserved_in(word: &str, kind: DbKind) -> bool {
    let more = match kind {
        DbKind::SqlServer => TSQL_RESERVED,
        DbKind::Oracle => ORACLE_RESERVED,
        DbKind::Postgres => POSTGRES_RESERVED,
        DbKind::MySql => MYSQL_RESERVED,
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
    // PostgreSQL: the bracket depth of AS x (a integer, b text).
    let mut typed: Option<usize> = None;
    for i in 0..code.len() {
        let prev = if i == 0 { ";" } else { at(i - 1) };
        let next = at(i + 1);
        match code[i].kind {
            TokenKind::Open => {
                casts.push(prev == "CAST" || prev == "TRY_CAST");
                if tsql && hints.is_none() && matches!(prev, "WITH" | "OPTION") {
                    hints = Some(casts.len());
                }
                if kind == DbKind::Postgres && verb == Verb::Rows && i > 1 {
                    let query = matches!(next, "SELECT" | "WITH" | "VALUES" | "INSERT" | "UPDATE" | "DELETE" | "(");
                    let alias = match (at(i - 2), prev) {
                        ("AS", p) => p != "MATERIALIZED",
                        (")", "AS") => true,
                        (")", _) => out[i - 1] == Role::Function,
                        _ => false,
                    };
                    let word = matches!(code[i - 1].kind, TokenKind::Word | TokenKind::Quoted);
                    if alias && word && !query {
                        typed = Some(casts.len());
                        if out[i - 1] == Role::Function {
                            out[i - 1] = Role::Name;
                        }
                    }
                }
            }
            TokenKind::Close => {
                if typed == Some(casts.len()) {
                    typed = None;
                }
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
            TokenKind::Open | TokenKind::Comma => casts.len() == 1 || typed == Some(casts.len()),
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
        if typed == Some(depth) && prev != "COLLATE" {
            out[i] = if was_item { Role::Name } else { Role::Type };
            continue;
        }
        if kind == DbKind::Postgres
            && let Some(role) = postgres_role(prev, w, next)
        {
            out[i] = role;
            continue;
        }
        if kind == DbKind::MySql
            && let Some(role) = mysql_role(prev, w, next, verb)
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
        // PARTITION BY RANGE (year(d)): no column has a bracket after its name.
        if verb == Verb::CreateTable && was_item && next == "(" {
            out[i] = Role::Function;
        }
        if kind == DbKind::Oracle && out[i] == Role::Name && ORACLE_RESERVED.contains(&w) {
            out[i] = Role::Keyword;
        }
    }
    if kind == DbKind::MySql {
        mysql_columns(code, &upper, verb, out);
    }
}

/// Words that PostgreSQL has beside the usual ones. A word that stays without
/// quotes is never wrong, so in doubt it does.
fn postgres_role(prev: &str, w: &str, next: &str) -> Option<Role> {
    if prev == "." || next == "." {
        return None;
    }
    let value = matches!(
        w,
        "USER"
            | "CURRENT_USER"
            | "SESSION_USER"
            | "SYSTEM_USER"
            | "CURRENT_ROLE"
            | "CURRENT_CATALOG"
            | "CURRENT_SCHEMA"
            | "LOCALTIME"
            | "LOCALTIMESTAMP"
    );
    if value && prev != "OVERRIDING" {
        return Some(Role::Function);
    }
    if matches!(w, "LEFT" | "RIGHT") && next == "(" {
        return Some(Role::Function);
    }
    if POSTGRES_RESERVED.contains(&w) {
        return Some(Role::Keyword);
    }
    let of_type = match (prev, w, next) {
        (_, "TIMESTAMP" | "TIME", "WITH" | "WITHOUT") | ("WITH" | "WITHOUT", "TIME", "ZONE") => true,
        (_, "DOUBLE", "PRECISION") | ("DOUBLE", "PRECISION", _) => true,
        (_, "CHARACTER" | "CHAR" | "BIT", "VARYING") | ("CHARACTER" | "CHAR" | "BIT", "VARYING", _) => true,
        // date '2024-01-31', jsonb '{}'
        (_, _, "'") => !is_reserved(w),
        _ => false,
    };
    if of_type {
        return Some(Role::Type);
    }
    let unit = |w: &str| matches!(w, "YEAR" | "MONTH" | "DAY" | "HOUR" | "MINUTE" | "SECOND");
    // EXTRACT(epoch FROM …)
    if prev == "(" && next == "FROM" {
        return Some(Role::Plain);
    }
    let word = match (prev, w, next) {
        ("'", w, _) | ("TO", w, _) if unit(w) => true,
        (_, "AT", "TIME" | "LOCAL") | ("AT", "TIME" | "LOCAL", _) => true,
        ("TIME", "ZONE", _) | (_, "WITHOUT", "TIME") => true,
        ("WITH", "ORDINALITY" | "TIES", _) | ("EXCLUDE", "TIES" | "NO", _) | ("NO", "OTHERS", _) => true,
        (_, "WITHIN", "GROUP") | (_, "ROWS", "FROM") => true,
        (_, "GROUPING", "SETS") | ("GROUPING", "SETS", _) => true,
        ("WHEN" | "NOT", "MATCHED", _) | ("BY", "SOURCE" | "TARGET", "THEN" | "AND") => true,
        ("FOR" | "KEY", "SHARE", _) | ("FOR", "NO" | "KEY", _) | ("NO", "KEY", _) => true,
        (_, "NOWAIT", ";" | ")") | (_, "SKIP", "LOCKED") | ("SKIP", "LOCKED", _) => true,
        ("UPDATE" | "SHARE", "OF", _) | (_, "CURRENT", "OF") => true,
        ("#" | "?" | "FIRST" | "NEXT", "ROW" | "ROWS", _) => true,
        ("IS" | "NOT", "UNKNOWN" | "DOCUMENT" | "JSON" | "NORMALIZED", _) => true,
        (_, "OVERRIDING", "SYSTEM" | "USER") | ("OVERRIDING", "SYSTEM" | "USER", _) => true,
        ("SYSTEM" | "USER", "VALUE", _) => true,
        // The first word of a statement.
        (
            ";",
            "CALL" | "COPY" | "VACUUM" | "REVOKE" | "COMMENT" | "TRUNCATE" | "SHOW" | "RESET" | "REFRESH" | "LOCK"
            | "REINDEX" | "CLUSTER" | "CHECKPOINT" | "DISCARD" | "LISTEN" | "NOTIFY" | "PREPARE" | "EXECUTE"
            | "DEALLOCATE" | "DECLARE" | "CLOSE" | "MOVE",
            _,
        ) => true,
        (")", "INCLUDE", "(") | (_, "LANGUAGE", "SQL" | "PLPGSQL") => true,
        ("CREATE" | "REPLACE" | "DROP" | "ALTER" | "ON", "FUNCTION" | "PROCEDURE", _) => true,
        (")", "RETURNS", _) | ("RETURNS", "SETOF", _) => true,
        (_, "EXECUTE", "FUNCTION" | "PROCEDURE") | ("EXECUTE", "FUNCTION" | "PROCEDURE", _) => true,
        ("CHECK", "OPTION", _) | (_, "CASCADED" | "LOCAL", "CHECK") => true,
        (_, "IF", "NOT" | "EXISTS") | (")", "REPEATABLE", "(") => true,
        (_, "CASCADE" | "RESTRICT", ";" | ",") => true,
        (_, "OPERATOR", "(") => true,
        _ => false,
    };
    word.then_some(Role::Keyword)
}

/// The columns of MySQL's indexes, which look like functions in `name(10)`,
/// and the type in `CONVERT(x, SIGNED)`.
fn mysql_columns(code: &[Token], upper: &[String], verb: Verb, out: &mut [Role]) {
    let at = |i: usize| upper.get(i).map_or(";", String::as_str);
    let is = |i: usize, k: TokenKind| code.get(i).is_some_and(|t| t.kind == k);
    let is_name = |i: usize| is(i, TokenKind::Quoted) || (is(i, TokenKind::Word) && !MYSQL_RESERVED.contains(&at(i)));
    for i in 0..code.len() {
        let prev = if i == 0 { ";" } else { at(i - 1) };
        if at(i) == "CONVERT" && is(i + 1, TokenKind::Open) {
            let (mut depth, mut second) = (0, false);
            for j in i + 1..code.len() {
                match code[j].kind {
                    TokenKind::Open => depth += 1,
                    TokenKind::Close => depth -= 1,
                    TokenKind::Comma if depth == 1 => second = true,
                    TokenKind::Word if second && depth == 1 && out[j] != Role::Keyword => out[j] = Role::Type,
                    _ => {}
                }
                if depth == 0 {
                    break;
                }
            }
            continue;
        }
        let index = matches!(at(i), "KEY" | "INDEX") && prev != "." && is(i, TokenKind::Word);
        if !index && !(verb == Verb::CreateIndex && at(i) == "ON") {
            continue;
        }
        let mut j = i + 1;
        if at(j) == "IF" {
            j += if at(j + 1) == "NOT" { 3 } else { 2 };
        }
        let named = is(j + 1, TokenKind::Open) || matches!(at(j + 1), "USING" | "ON" | ".");
        if is_name(j) && (named || matches!(prev, "DROP" | "RENAME" | "ALTER")) {
            out[j] = Role::Name;
            j += 1;
            while is(j, TokenKind::Dot) {
                j += 2;
            }
        }
        if at(j) == "USING" {
            j += 2;
        }
        if !is(j, TokenKind::Open) {
            continue;
        }
        let mut depth = 0;
        for n in j..code.len() {
            depth += i32::from(is(n, TokenKind::Open)) - i32::from(is(n, TokenKind::Close));
            let starts = is(n, TokenKind::Open) || is(n, TokenKind::Comma);
            let length = !is(n + 2, TokenKind::Open) || at(n + 3) == "#";
            if depth == 1 && starts && length && is_name(n + 1) {
                out[n + 1] = Role::Name;
            }
            if depth == 0 {
                break;
            }
        }
    }
}

/// Words that MySQL has beside the usual ones.
fn mysql_role(prev: &str, w: &str, next: &str, verb: Verb) -> Option<Role> {
    if prev == "." || next == "." {
        return None;
    }
    match w {
        "CUME_DIST" | "DENSE_RANK" | "FIRST_VALUE" | "GROUPING" | "JSON_TABLE" | "LAG" | "LAST_VALUE" | "LEAD"
        | "NTH_VALUE" | "NTILE" | "PERCENT_RANK" | "RANK" | "ROW_NUMBER" => return Some(Role::Function),
        // Without brackets after them these are no functions.
        "LEFT" | "RIGHT" | "IF" | "MOD" | "CHAR" | "CONVERT" | "DATABASE" | "SCHEMA" | "INSERT" | "REPLACE"
        | "REPEAT" | "VALUES" | "TRUNCATE" | "BINARY"
            if next == "(" && !matches!(prev, "INTO" | "TABLE" | ")" | ";") && !(w == "VALUES" && prev == "#") =>
        {
            let of_type = matches!(w, "CHAR" | "BINARY") && matches!(prev, "AS" | "," | "RETURNING");
            let rows = w == "VALUES" && !matches!(prev, "=" | "," | "(" | "+" | "-" | "*" | "/");
            return Some(if of_type || rows { Role::Keyword } else { Role::Function });
        }
        "CHARACTER" if next == "SET" => return Some(Role::Keyword),
        "CURRENT_DATE" | "CURRENT_TIME" | "CURRENT_TIMESTAMP" | "CURRENT_USER" | "LOCALTIME" | "LOCALTIMESTAMP"
        | "UTC_DATE" | "UTC_TIME" | "UTC_TIMESTAMP" => return Some(Role::Function),
        "BIGINT" | "BINARY" | "BLOB" | "CHAR" | "CHARACTER" | "DEC" | "DECIMAL" | "DOUBLE" | "FLOAT" | "FLOAT4"
        | "FLOAT8" | "INT" | "INT1" | "INT2" | "INT3" | "INT4" | "INT8" | "INTEGER" | "LONG" | "LONGBLOB"
        | "LONGTEXT" | "MEDIUMBLOB" | "MEDIUMINT" | "MEDIUMTEXT" | "MIDDLEINT" | "NUMERIC" | "PRECISION" | "REAL"
        | "SMALLINT" | "TINYBLOB" | "TINYINT" | "TINYTEXT" | "UNSIGNED" | "VARBINARY" | "VARCHAR" | "VARCHARACTER"
        | "VARYING" | "ZEROFILL" => return Some(Role::Type),
        _ => {}
    }
    if MYSQL_RESERVED.contains(&w) {
        return Some(Role::Keyword);
    }
    // _utf8mb4 'text'
    if w.starts_with('_') && next == "'" {
        return Some(Role::Plain);
    }
    let of_type = match (prev, w, next) {
        ("AS", "SIGNED" | "JSON" | "DATE" | "DATETIME" | "TIME" | "YEAR", ")" | "(" | "ARRAY") => true,
        (_, "SIGNED" | "UNSIGNED", "INTEGER") => true,
        // DATE '2024-01-31'
        (_, "DATE" | "TIME" | "TIMESTAMP", "'") => true,
        _ => false,
    };
    if of_type {
        return Some(Role::Type);
    }
    // (…) AS x (a, b)
    if prev == "AS" && next == "(" && verb == Verb::Rows && w != "NCHAR" {
        return Some(Role::Name);
    }
    let unit =
        matches!(w, "MICROSECOND" | "SECOND" | "MINUTE" | "HOUR" | "DAY" | "WEEK" | "MONTH" | "QUARTER" | "YEAR");
    // INTERVAL 1 DAY, EXTRACT(DAY FROM x), TIMESTAMPDIFF(DAY, a, b)
    if unit && next != "(" && (matches!(prev, "#" | "'" | "?" | ")") || matches!((prev, next), ("(", "FROM" | ","))) {
        return Some(Role::Keyword);
    }
    let word = match (prev, w, next) {
        (_, "SOUNDS", "LIKE") | (_, "MEMBER", "OF") | (_, "OJ", _) => true,
        (_, "SHARE", _) if matches!(prev, "FOR" | "IN") => true,
        ("LOCK", "IN", _) | ("SHARE", "MODE", _) => true,
        (_, "NOWAIT", ";" | ")") | (_, "SKIP", "LOCKED") | ("SKIP", "LOCKED", _) => true,
        ("IN", "BOOLEAN", "MODE") | ("BOOLEAN", "MODE", _) | (_, "LANGUAGE", "MODE") | ("LANGUAGE", "MODE", _) => true,
        ("WITH", "ROLLUP", _) | (_, "EXPANSION", ")") | ("WITH", "QUERY", "EXPANSION") => true,
        (_, "DUPLICATE", "KEY") | (_, "QUICK", "FROM") => true,
        (_, "SQL_NO_CACHE" | "SQL_CACHE" | "SQL_BUFFER_RESULT", _) if prev != "AS" && prev != "," => true,
        ("USING", "BTREE" | "HASH", _) | (_, "CHARSET", "=" | "'") | ("DEFAULT", "CHARSET", _) => true,
        ("EXPLAIN" | "ANALYZE" | "DESCRIBE" | "DESC", "FORMAT", "=") => true,
        ("=", "TREE" | "JSON" | "TRADITIONAL", "SELECT" | "WITH" | "INSERT" | "UPDATE" | "DELETE" | "TABLE") => true,
        ("VALUES", "LESS", "THAN") | ("LESS", "THAN", _) | (_, "ROW_FORMAT", "=") => true,
        (
            "SHOW" | "FULL" | "LOCK" | "UNLOCK" | "FLUSH",
            "TABLES" | "COLUMNS" | "STATUS" | "VARIABLES" | "GRANTS",
            _,
        ) => true,
        ("SHOW", "FULL" | "SESSION" | "GLOBAL" | "ENGINE" | "PROCESSLIST" | "WARNINGS" | "ERRORS", _) => true,
        (_, "MODIFY" | "FIRST" | "AFTER" | "ALGORITHM" | "INPLACE" | "INSTANT" | "COPY", _) if verb == Verb::Alter => {
            true
        }
        ("(", "PATH" | "NESTED", _) | (_, "PATH", "'") | (_, "ORDINALITY", _) | (_, "NESTED", "PATH") => true,
        ("'", "COLUMNS", "(") | (_, "ERROR", "ON") | ("ON", "ERROR", _) | ("ON", "EMPTY", _) => true,
        (_, "ESCAPE", "'") | (_, "UNKNOWN", _) if prev == "IS" || prev == "NOT" || w == "ESCAPE" => true,
        ("CHECK", "OPTION", _) | (_, "CASCADED" | "LOCAL", "CHECK") | (_, "SECURITY", "DEFINER" | "INVOKER") => true,
        ("SECURITY", "DEFINER" | "INVOKER", _) | (_, "DEFINER" | "ALGORITHM", "=") => true,
        ("=", "UNDEFINED" | "MERGE" | "TEMPTABLE", "SQL" | "DEFINER" | "VIEW" | ";") => true,
        (_, "TEMPORARY", "TABLE") | (_, "INVISIBLE" | "VISIBLE", ";" | "," | ")") => true,
        (_, "AUTO_INCREMENT" | "ENGINE" | "COMMENT", "=" | "'" | "," | "PRIMARY" | "KEY" | "UNIQUE" | "NOT") => true,
        ("NOT" | "ONLY" | "READ" | "ISOLATION", "ENFORCED" | "WRITE" | "LEVEL", _) => true,
        ("ON", "DUPLICATE", _) | (_, "UNBOUNDED", _) | (_, "PRECEDING" | "FOLLOWING", _) => true,
        (_, "TRUNCATE", "PARTITION") => true,
        // The first word of a statement.
        (
            ";",
            "SHOW" | "TRUNCATE" | "HANDLER" | "DO" | "START" | "COMMIT" | "ROLLBACK" | "SAVEPOINT" | "FLUSH" | "RESET"
            | "PREPARE" | "EXECUTE" | "DEALLOCATE" | "REPAIR" | "CHECKSUM" | "XA" | "INSTALL" | "UNINSTALL" | "BEGIN",
            _,
        ) => true,
        _ => false,
    };
    (word || mariadb_word(prev, w, next)).then_some(Role::Keyword)
}

/// What only MariaDB knows. In MySQL these words are usual names, so only
/// together with their neighbours they mean something.
fn mariadb_word(prev: &str, w: &str, next: &str) -> bool {
    match (prev, w, next) {
        // Tables with a history, and periods.
        ("SYSTEM", "VERSIONING", _) | (_, "WITHOUT", "SYSTEM" | "OVERLAPS") | ("WITHOUT", "OVERLAPS", _) => true,
        ("FOR" | "BEFORE", "SYSTEM_TIME", _) | ("OF" | "SYSTEM_TIME", "TIMESTAMP", _) => true,
        (_, "PERIOD", "FOR") | (_, "PORTION", "OF") | ("DELETE", "HISTORY", "FROM") => true,
        // Sequences
        (_, "NEXT" | "PREVIOUS", "VALUE") | ("NEXT" | "PREVIOUS", "VALUE", "FOR") => true,
        ("DROP", "SEQUENCE" | "ROLE" | "PACKAGE", _) => true,
        (_, "VECTOR", "INDEX" | "KEY") | (_, "WITHIN", "GROUP") | (")", "CYCLE", _) => true,
        (_, "OFFSET", "#" | "?") | ("ROWS", "EXAMINED", _) => true,
        _ => false,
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
