//! Finding the statements in SQL text.

use super::batch::batches;
use super::token::{Token, TokenKind, tokenize};
use crate::dialect::DbKind;
use std::ops::Range;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verb {
    /// Queries and changes to rows.
    Rows,
    CreateTable,
    CreateIndex,
    CreateView,
    CreateTrigger,
    Alter,
    Drop,
    /// A procedure or function: everything after it belongs to it.
    Routine,
    /// Anything else.
    Other,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Piece {
    /// Of code tokens, with the semicolon.
    pub range: Range<usize>,
    pub verb: Verb,
}

/// Splits code tokens at semicolons; `loose` also where a new statement
/// clearly begins without one.
pub fn statements(sql: &str, code: &[Token], loose: bool, db: DbKind) -> Vec<Piece> {
    let tsql = db == DbKind::SqlServer;
    let word = |i: usize| -> String {
        code.get(i).filter(|t| t.kind == TokenKind::Word).map(|t| t.text(sql).to_uppercase()).unwrap_or_default()
    };
    let kind = |i: usize| code.get(i).map(|t| t.kind);
    let mut out = Vec::new();
    let mut start = 0;
    let mut verb = Verb::Other;
    let mut depth = 0usize;
    // WITH or EXPLAIN came first; the main verb is still to come.
    let mut waiting = false;
    // INSERT without its VALUES or SELECT yet.
    let mut needs_rows = false;
    // Inside a trigger: open BEGIN and CASE blocks; None before BEGIN.
    let mut blocks: Option<usize> = None;
    for (i, token) in code.iter().enumerate() {
        match token.kind {
            TokenKind::Open => depth += 1,
            TokenKind::Close => depth = depth.saturating_sub(1),
            _ => {}
        }
        if i == start {
            depth = usize::from(token.kind == TokenKind::Open);
            blocks = None;
            verb = first_verb(&word, i);
            let w = word(i);
            waiting = w == "WITH" || w == "EXPLAIN";
            needs_rows = w == "INSERT" || w == "REPLACE";
        } else if verb == Verb::Routine {
            continue;
        } else if verb == Verb::CreateTrigger {
            match word(i).as_str() {
                "BEGIN" => blocks = Some(blocks.unwrap_or(0) + 1),
                "CASE" if blocks.is_some() => blocks = blocks.map(|b| b + 1),
                "END" => blocks = blocks.map(|b| b.saturating_sub(1)),
                _ => {}
            }
        } else if loose && depth == 0 && token.kind == TokenKind::Word && kind(i - 1) != Some(TokenKind::Dot) {
            let (w, prev, next) = (word(i), word(i - 1), word(i + 1));
            let main = matches!(w.as_str(), "SELECT" | "INSERT" | "UPDATE" | "DELETE" | "REPLACE" | "VALUES");
            if waiting && main && !matches!(kind(i - 1), Some(TokenKind::Comma)) {
                waiting = false;
                needs_rows = matches!(w.as_str(), "INSERT" | "REPLACE");
            } else if needs_rows && matches!(w.as_str(), "SELECT" | "VALUES" | "WITH" | "EXEC" | "EXECUTE") {
                needs_rows = false;
            } else if (verb != Verb::Other || tsql)
                && kind(i + 1) != Some(TokenKind::Dot)
                && (begins(&w, &prev, &next, kind(i - 1), kind(i + 1))
                    || (tsql && begins_tsql(&w, &prev, &next, kind(i - 1), kind(i + 1))))
            {
                out.push(Piece { range: start..i, verb });
                start = i;
                verb = first_verb(&word, i);
                waiting = w == "WITH" || w == "EXPLAIN";
                needs_rows = w == "INSERT" || w == "REPLACE";
            }
        }
        if token.kind == TokenKind::Semicolon && (verb != Verb::CreateTrigger || blocks.is_none_or(|b| b == 0)) {
            out.push(Piece { range: start..i + 1, verb });
            start = i + 1;
        }
    }
    if start < code.len() {
        out.push(Piece { range: start..code.len(), verb });
    }
    out
}

fn first_verb(word: &dyn Fn(usize) -> String, i: usize) -> Verb {
    match word(i).as_str() {
        "SELECT" | "INSERT" | "UPDATE" | "DELETE" | "REPLACE" | "WITH" | "EXPLAIN" | "VALUES" | "MERGE" => Verb::Rows,
        "CREATE" | "ALTER" if (i + 1..i + 4).any(|n| matches!(word(n).as_str(), "PROCEDURE" | "PROC" | "FUNCTION")) => {
            Verb::Routine
        }
        "ALTER" => Verb::Alter,
        "DROP" => Verb::Drop,
        "CREATE" => {
            for n in i + 1..i + 6 {
                match word(n).as_str() {
                    "VIRTUAL" => return Verb::Other,
                    "TABLE" => return Verb::CreateTable,
                    "VIEW" => return Verb::CreateView,
                    "INDEX" => return Verb::CreateIndex,
                    "TRIGGER" => return Verb::CreateTrigger,
                    _ => {}
                }
            }
            Verb::Other
        }
        _ => Verb::Other,
    }
}

/// Whether this word starts a statement although no semicolon came before.
fn begins(w: &str, prev: &str, next: &str, before: Option<TokenKind>, after: Option<TokenKind>) -> bool {
    if matches!(before, Some(TokenKind::Comma | TokenKind::Operator)) {
        return false;
    }
    let object =
        matches!(next, "TABLE" | "VIEW" | "INDEX" | "TRIGGER" | "UNIQUE" | "TEMP" | "TEMPORARY" | "OR" | "VIRTUAL");
    match w {
        "SELECT" => !matches!(prev, "UNION" | "ALL" | "INTERSECT" | "EXCEPT" | "MINUS" | "AS" | "FOR" | "ON" | "GRANT"),
        "INSERT" | "REPLACE" => matches!(next, "INTO" | "OR") && !matches!(prev, "OR" | "FOR" | "ON" | "THEN"),
        "UPDATE" => {
            !matches!(prev, "DO" | "ON" | "FOR" | "THEN" | "KEY")
                && matches!(after, Some(TokenKind::Word | TokenKind::Quoted))
                && next != "SET"
        }
        "DELETE" => next == "FROM" && !matches!(prev, "ON" | "THEN"),
        "CREATE" | "DROP" | "ALTER" => object,
        "WITH" => {
            next == "RECURSIVE"
                || (matches!(after, Some(TokenKind::Word | TokenKind::Quoted)) && !matches!(next, "TIES" | "CHECK"))
        }
        "PRAGMA" | "EXPLAIN" => !next.is_empty() && prev != "AS",
        _ => false,
    }
}

/// Statements only SQL Server has.
fn begins_tsql(w: &str, prev: &str, next: &str, before: Option<TokenKind>, after: Option<TokenKind>) -> bool {
    if matches!(before, Some(TokenKind::Comma | TokenKind::Operator)) || prev == "AS" {
        return false;
    }
    match w {
        "DECLARE" => after == Some(TokenKind::Param),
        "SET" => {
            // Not the SET of an UPDATE, which follows a table.
            matches!(
                next,
                "NOCOUNT"
                    | "XACT_ABORT"
                    | "ANSI_NULLS"
                    | "QUOTED_IDENTIFIER"
                    | "DATEFORMAT"
                    | "LANGUAGE"
                    | "TRANSACTION"
                    | "IDENTITY_INSERT"
                    | "ROWCOUNT"
                    | "STATISTICS"
                    | "DEADLOCK_PRIORITY"
                    | "LOCK_TIMEOUT"
                    | "ARITHABORT"
                    | "DATEFIRST"
            ) || (after == Some(TokenKind::Param) && !matches!(before, Some(TokenKind::Word | TokenKind::Quoted)))
        }
        "EXEC" | "EXECUTE" => {
            matches!(after, Some(TokenKind::Word | TokenKind::Quoted | TokenKind::Param | TokenKind::Open))
        }
        "PRINT" => matches!(after, Some(TokenKind::String | TokenKind::Param | TokenKind::Word)),
        "TRUNCATE" => next == "TABLE",
        "USE" => matches!(after, Some(TokenKind::Word | TokenKind::Quoted)),
        "BEGIN" | "COMMIT" | "ROLLBACK" => matches!(next, "TRAN" | "TRANSACTION"),
        _ => false,
    }
}

/// A statement to run, by byte offsets, without its semicolon.
#[derive(Clone, Debug, PartialEq)]
pub struct Statement {
    pub range: Range<usize>,
    /// Several statements without semicolons between them.
    pub joined: bool,
    pub warning: Option<Warning>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Warning {
    /// `UPDATE` or `DELETE`
    NoWhere(&'static str),
    Drop,
}

/// Splits a script the way the database will: at semicolons only, or for
/// SQL Server into its batches.
pub fn script(sql: &str, kind: DbKind) -> Vec<Statement> {
    let code: Vec<Token> = tokenize(sql, kind).into_iter().filter(Token::is_code).collect();
    let mut out = Vec::new();
    if kind == DbKind::SqlServer {
        for b in batches(sql, kind) {
            let inside = |t: &&Token| b.range.contains(&t.start);
            let tokens: Vec<Token> = code.iter().filter(inside).copied().collect();
            let (Some(first), Some(last)) = (tokens.first(), tokens.last()) else { continue };
            let pieces = statements(sql, &tokens, true, kind);
            let warning = pieces.iter().find_map(|p| warning(sql, &tokens[p.range.clone()], p.verb));
            out.push(Statement { range: first.start..last.end, joined: false, warning });
        }
        return out;
    }
    for p in statements(sql, &code, false, kind) {
        let mut tokens = &code[p.range];
        while let [rest @ .., last] = tokens
            && last.kind == TokenKind::Semicolon
        {
            tokens = rest;
        }
        let (Some(first), Some(last)) = (tokens.first(), tokens.last()) else { continue };
        let pieces = statements(sql, tokens, true, kind);
        let warning = pieces.iter().find_map(|p| warning(sql, &tokens[p.range.clone()], p.verb));
        out.push(Statement { range: first.start..last.end, joined: pieces.len() > 1, warning });
    }
    out
}

fn warning(sql: &str, tokens: &[Token], verb: Verb) -> Option<Warning> {
    if verb == Verb::Drop {
        return Some(Warning::Drop);
    }
    if verb != Verb::Rows {
        return None;
    }
    let mut depth = 0;
    let mut main = None;
    let mut has_where = false;
    for t in tokens {
        match t.kind {
            TokenKind::Open => depth += 1,
            TokenKind::Close => depth -= 1,
            TokenKind::Word if depth == 0 => match t.text(sql).to_uppercase().as_str() {
                "EXPLAIN" => return None,
                "UPDATE" if main.is_none() => main = Some("UPDATE"),
                "DELETE" if main.is_none() => main = Some("DELETE"),
                "SELECT" | "INSERT" | "REPLACE" | "VALUES" if main.is_none() => main = Some(""),
                "WHERE" => has_where = true,
                _ => {}
            },
            _ => {}
        }
    }
    main.filter(|m| !m.is_empty() && !has_where).map(Warning::NoWhere)
}

/// The script with a semicolon after every statement that has none.
pub fn add_semicolons(sql: &str, kind: DbKind) -> String {
    let code: Vec<Token> = tokenize(sql, kind).into_iter().filter(Token::is_code).collect();
    let mut out = String::with_capacity(sql.len() + 8);
    let mut done = 0;
    for p in statements(sql, &code, true, kind) {
        let last = &code[p.range.end - 1];
        out.push_str(&sql[done..last.end]);
        if last.kind != TokenKind::Semicolon {
            out.push(';');
        }
        done = last.end;
    }
    out.push_str(&sql[done..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn split(sql: &str) -> Vec<&str> {
        script(sql, DbKind::Sqlite).into_iter().map(|s| &sql[s.range]).collect()
    }

    fn loose(sql: &str) -> Vec<&str> {
        let code: Vec<Token> = tokenize(sql, DbKind::Sqlite).into_iter().filter(Token::is_code).collect();
        statements(sql, &code, true, DbKind::Sqlite)
            .iter()
            .map(|p| &sql[code[p.range.start].start..code[p.range.end - 1].end])
            .collect()
    }

    #[test]
    fn at_semicolons() {
        assert_eq!(split("SELECT ';' ; ; -- a;b\nSELECT 2;"), vec!["SELECT ';'", "SELECT 2"]);
        let t = "CREATE TRIGGER a AFTER INSERT ON t BEGIN UPDATE t SET a = CASE WHEN 1 THEN 2 END; DELETE FROM u; END";
        assert_eq!(split(&format!("{t};SELECT 1")), vec![t, "SELECT 1"]);
        assert_eq!(split("BEGIN; COMMIT"), vec!["BEGIN", "COMMIT"]);
        assert_eq!(split(" -- nothing\n"), Vec::<&str>::new());
    }

    #[test]
    fn without_semicolons() {
        assert_eq!(
            loose("UPDATE t SET a = 1 WHERE b = 2 INSERT INTO t (a) VALUES (1) SELECT * FROM t"),
            vec!["UPDATE t SET a = 1 WHERE b = 2", "INSERT INTO t (a) VALUES (1)", "SELECT * FROM t"]
        );
        for one in [
            "INSERT INTO t SELECT 1 UNION ALL SELECT 2",
            "WITH a AS (SELECT 1), b AS (SELECT 2) SELECT * FROM a",
            "INSERT INTO t (a) VALUES (1) ON CONFLICT (a) DO UPDATE SET a = 2",
            "CREATE TABLE t (a REFERENCES b ON DELETE CASCADE ON UPDATE SET NULL)",
            "CREATE VIEW v AS SELECT replace(a, 'b', 'c') FROM t",
            "EXPLAIN QUERY PLAN SELECT 1",
        ] {
            assert_eq!(loose(one), vec![one]);
        }
        assert!(script("SELECT 1 SELECT 2", DbKind::Sqlite)[0].joined);
    }

    #[test]
    fn batches_of_sql_server() {
        let sql =
            "DECLARE @a int = 1\nSELECT @a\nGO\nUPDATE t SET @x = 1 DELETE FROM t\nGO\nCREATE PROC p AS DROP TABLE t";
        let all = script(sql, DbKind::SqlServer);
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].warning, None);
        assert_eq!(all[1].warning, Some(Warning::NoWhere("UPDATE")));
        assert_eq!(all[2].warning, None, "only defined, not run");
        let w = |sql| script(sql, DbKind::SqlServer)[0].warning.clone();
        assert_eq!(w("USE shop DROP TABLE t"), Some(Warning::Drop));
        assert_eq!(w("INSERT INTO t EXEC p"), None);
    }

    #[test]
    fn semicolons_added() {
        let add = |s| add_semicolons(s, DbKind::Sqlite);
        assert_eq!(add("SELECT 1 -- a\nSELECT 2;\nDELETE FROM t\n"), "SELECT 1; -- a\nSELECT 2;\nDELETE FROM t;\n");
        assert_eq!(add(" "), " ");
    }

    #[test]
    fn warnings() {
        let w = |sql| script(sql, DbKind::Sqlite)[0].warning.clone();
        assert_eq!(w("DELETE FROM t"), Some(Warning::NoWhere("DELETE")));
        assert_eq!(w("UPDATE t SET a = (SELECT 1 WHERE 1)"), Some(Warning::NoWhere("UPDATE")));
        assert_eq!(w("UPDATE t SET a = 1 WHERE b"), None);
        assert_eq!(w("INSERT INTO t VALUES (1) ON CONFLICT DO UPDATE SET a = 1"), None);
        assert_eq!(w("drop table t"), Some(Warning::Drop));
    }
}
