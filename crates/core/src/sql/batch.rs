//! `GO`, which is no SQL: SQL Server's tools cut a script into batches at
//! lines with only this word, and send them one after the other. Oracle's do
//! the same at lines with only a `/`.

use super::split::{Verb, statements};
use super::token::{Token, TokenKind, tokenize};
use crate::dialect::DbKind;
use std::ops::Range;

#[derive(Clone, Debug, PartialEq)]
pub struct Batch {
    /// By byte, without the GO.
    pub range: Range<usize>,
    /// `GO 5` runs the batch five times.
    pub times: u32,
}

/// The batches that hold code.
pub fn batches(sql: &str, kind: DbKind) -> Vec<Batch> {
    let all = tokenize(sql, kind);
    let mut out = Vec::new();
    let mut start = 0;
    let mut code = false;
    let mut i = 0;
    while i < all.len() {
        let end = match kind {
            DbKind::SqlServer => go(sql, &all, i),
            DbKind::Oracle if is_slash(sql, &all[i]) => Some((i + 1, 1)),
            _ => None,
        };
        if let Some((next, times)) = end {
            if code {
                out.push(Batch { range: start..all[i].start, times });
            }
            i = next;
            start = all.get(i).map_or(sql.len(), |t| t.start);
            code = false;
            continue;
        }
        code |= all[i].is_code() && all[i].kind != TokenKind::Semicolon;
        i += 1;
    }
    if code {
        out.push(Batch { range: start..sql.len(), times: 1 });
    }
    out
}

/// A `/` alone in its line.
pub(super) fn is_slash(sql: &str, t: &Token) -> bool {
    let blank = |s: &str| s.trim().is_empty();
    t.kind == TokenKind::Operator
        && t.text(sql) == "/"
        && blank(sql[..t.start].rsplit('\n').next().unwrap_or_default())
        && blank(sql[t.end..].split('\n').next().unwrap_or_default())
}

/// Whether a GO line starts at this token: the token after it, and its count.
fn go(sql: &str, all: &[Token], i: usize) -> Option<(usize, u32)> {
    let breaks = |t: &Token| t.kind == TokenKind::Space && t.text(sql).contains(['\n', '\r']);
    let t = &all[i];
    if t.kind != TokenKind::Word || !t.text(sql).eq_ignore_ascii_case("GO") {
        return None;
    }
    // Only spaces before it in its line.
    if i > 0 && !breaks(&all[i - 1]) && !(i == 1 && all[0].kind == TokenKind::Space) {
        return None;
    }
    let mut times = 1;
    let mut next = i + 1;
    while let Some(t) = all.get(next) {
        match t.kind {
            _ if breaks(t) => break,
            TokenKind::Space | TokenKind::LineComment => {}
            TokenKind::Number if times == 1 => times = t.text(sql).parse().ok()?,
            _ => return None,
        }
        next += 1;
    }
    Some((next, times))
}

/// Blocks and routines, which the formatter does not know.
pub(super) fn has_blocks(sql: &str, code: &[Token], kind: DbKind) -> bool {
    let word = |i: usize| code.get(i).filter(|t| t.kind == TokenKind::Word).map(|t| t.text(sql).to_uppercase());
    if matches!(kind, DbKind::Oracle | DbKind::Postgres | DbKind::MySql) {
        return statements(sql, code, true, kind)
            .iter()
            .any(|p| matches!(p.verb, Verb::Routine | Verb::CreateTrigger | Verb::Block));
    }
    let block = |i: usize| match word(i).as_deref() {
        Some("WHILE" | "TRY" | "CATCH" | "GOTO") => true,
        Some("IF") => !matches!(word(i + 1).as_deref(), Some("EXISTS")) || i == 0,
        Some("BEGIN") => !matches!(word(i + 1).as_deref(), Some("TRAN" | "TRANSACTION")),
        _ => false,
    };
    (0..code.len()).any(block)
        || statements(sql, code, true, kind).iter().any(|p| matches!(p.verb, Verb::Routine | Verb::CreateTrigger))
}

/// Changes something, or may. For SQL Server and Oracle, which have no
/// read-only connections; it protects from mistakes, not from intent.
pub fn may_write(sql: &str, kind: DbKind) -> bool {
    const WRITES: &[&str] = &[
        "INSERT",
        "UPDATE",
        "DELETE",
        "MERGE",
        "TRUNCATE",
        "CREATE",
        "ALTER",
        "DROP",
        "INTO",
        "EXEC",
        "EXECUTE",
        "GRANT",
        "REVOKE",
        "DENY",
        "BACKUP",
        "RESTORE",
        "DBCC",
        "KILL",
        "BULK",
        "SHUTDOWN",
        "RECONFIGURE",
        "WRITETEXT",
        "UPDATETEXT",
        "ENABLE",
        "DISABLE",
        "OPENROWSET",
        "OPENQUERY",
        "NEXT",
    ];
    if kind == DbKind::MySql {
        let code: Vec<Token> = tokenize(sql, kind).into_iter().filter(Token::is_code).collect();
        return statements(sql, &code, false, kind).iter().any(|p| {
            let words = code[p.range.clone()].iter().filter(|t| t.kind == TokenKind::Word);
            let words: Vec<String> = words.map(|t| t.text(sql).to_uppercase()).collect();
            match words.first().map(String::as_str) {
                None => code[p.range.clone()].iter().any(|t| t.kind != TokenKind::Semicolon),
                Some("SHOW" | "DESCRIBE" | "DESC" | "HELP" | "USE") => false,
                Some("SELECT" | "WITH" | "EXPLAIN" | "TABLE" | "VALUES" | "SET" | "BEGIN" | "START") => {
                    words.iter().any(|w| WRITES.contains(&w.as_str()))
                }
                _ => true,
            }
        });
    }
    const READS: &[&str] = &["SELECT", "WITH", "DECLARE", "SET", "PRINT", "USE", "IF", "BEGIN", "WAITFOR"];
    if kind == DbKind::Oracle {
        // A block can call anything without a word that tells so.
        let code: Vec<Token> = tokenize(sql, kind).into_iter().filter(Token::is_code).collect();
        return statements(sql, &code, false, kind).iter().any(|p| {
            let words: Vec<String> = code[p.range.clone()]
                .iter()
                .filter(|t| t.kind == TokenKind::Word)
                .map(|t| t.text(sql).to_uppercase())
                .collect();
            let first = words.first().map(String::as_str);
            let session = first == Some("ALTER") && words.get(1).is_some_and(|w| w == "SESSION");
            let reads = matches!(first, None | Some("SELECT" | "WITH")) || session;
            !reads || (!session && words.iter().any(|w| WRITES.contains(&w.as_str())))
        });
    }
    batches(sql, kind).iter().any(|b| {
        let text = &sql[b.range.clone()];
        let code: Vec<Token> = tokenize(text, kind).into_iter().filter(Token::is_code).collect();
        let is = |t: &Token, list: &[&str]| {
            t.kind == TokenKind::Word && list.iter().any(|w| t.text(text).eq_ignore_ascii_case(w))
        };
        let first = code.iter().find(|t| !matches!(t.kind, TokenKind::Semicolon | TokenKind::Open));
        !first.is_some_and(|t| is(t, READS)) || code.iter().any(|t| is(t, WRITES))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cut(sql: &str) -> Vec<(&str, u32)> {
        batches(sql, DbKind::SqlServer).into_iter().map(|b| (sql[b.range].trim(), b.times)).collect()
    }

    #[test]
    fn mysql_writes() {
        let w = |sql| may_write(sql, DbKind::MySql);
        for sql in
            ["SHOW CREATE TABLE t", "select replace(a, 'b', 'c') from t; desc t", "explain select 1", "(SELECT 1)"]
        {
            assert!(!w(sql), "{sql}");
        }
        for sql in [
            "SELECT 1; CALL p()",
            "with x as (select 1) delete from t",
            "replace into t values (1)",
            "SELECT 1 INTO @a",
        ] {
            assert!(w(sql), "{sql}");
        }
    }

    #[test]
    fn go_lines() {
        assert_eq!(cut("SELECT 1\nGO\nSELECT 2"), vec![("SELECT 1", 1), ("SELECT 2", 1)]);
        assert_eq!(cut("GO\nSELECT 1\r\n  go 5 -- five\r\n\r\nGO\n"), vec![("SELECT 1", 5)]);
        assert_eq!(cut("SELECT 1 GO"), vec![("SELECT 1 GO", 1)], "a column named GO");
        assert_eq!(cut("SELECT '\nGO\n' /*\nGO\n*/"), vec![("SELECT '\nGO\n' /*\nGO\n*/", 1)]);
        assert_eq!(batches("SELECT 1\nGO\nSELECT 2", DbKind::Sqlite).len(), 1);
    }

    #[test]
    fn writing() {
        let w = |s| may_write(s, DbKind::SqlServer);
        assert!(!w("SELECT * FROM [update] -- delete\nGO\nWITH a AS (SELECT 1 x) SELECT x FROM a"));
        assert!(w("SELECT * INTO b FROM a"));
        assert!(w("sp_who"), "a procedure without EXEC");
        assert!(w("WITH a AS (SELECT 1 x) DELETE FROM a"));
    }
}
