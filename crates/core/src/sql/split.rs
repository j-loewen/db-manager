//! Finding the statements in SQL text.

use super::batch::{batches, is_slash};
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
    /// PL/SQL to run: BEGIN or DECLARE up to its last END.
    Block,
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
    let plsql = db == DbKind::Oracle;
    let postgres = db == DbKind::Postgres;
    let mysql = db == DbKind::MySql;
    // In PL/SQL: open blocks, and whether the last one was just closed.
    let (mut open, mut ended) = (0usize, false);
    let slash = |i: usize| plsql && code.get(i).is_some_and(|t| is_slash(sql, t));
    // Inside a trigger: open BEGIN and CASE blocks; None before BEGIN.
    let mut blocks: Option<usize> = None;
    for (i, token) in code.iter().enumerate() {
        if slash(i) {
            if i > start {
                out.push(Piece { range: start..i, verb });
            }
            start = i + 1;
            continue;
        }
        match token.kind {
            TokenKind::Open => depth += 1,
            TokenKind::Close => depth = depth.saturating_sub(1),
            _ => {}
        }
        if i == start {
            depth = usize::from(token.kind == TokenKind::Open);
            blocks = None;
            verb = match db {
                DbKind::Oracle => first_verb_oracle(&word, i),
                DbKind::MySql => first_verb_mysql(&word, i),
                _ => first_verb(&word, i),
            };
            let w = word(i);
            waiting = w == "WITH" || w == "EXPLAIN";
            needs_rows = w == "INSERT" || w == "REPLACE";
            (open, ended) = (usize::from((plsql && w == "BEGIN") || (mysql && verb == Verb::Block)), false);
        } else if plsql && is_unit(verb) {
            match word(i).as_str() {
                "BEGIN" => open += 1,
                "IF" | "LOOP" | "CASE" if word(i - 1) != "END" => open += 1,
                "END" => (open, ended) = (open.saturating_sub(1), true),
                _ => {}
            }
            if token.kind == TokenKind::Semicolon {
                // Declared procedures end like the whole; what follows tells.
                let over = ended && open == 0 && (word(start) == "BEGIN" || begins_oracle(&word(i + 1)));
                if over && i + 1 < code.len() {
                    out.push(Piece { range: start..i + 1, verb });
                    start = i + 1;
                }
                ended = false;
            }
            continue;
        } else if mysql && is_unit(verb) {
            // IF and REPEAT are functions too; these words come before the statements.
            let first = match code[i - 1].kind {
                TokenKind::Semicolon => true,
                TokenKind::Operator => code[i - 1].text(sql) == ":",
                TokenKind::Close => open == 0,
                _ => matches!(
                    word(i - 1).as_str(),
                    "BEGIN"
                        | "THEN"
                        | "ELSE"
                        | "DO"
                        | "LOOP"
                        | "REPEAT"
                        | "ROW"
                        | "DETERMINISTIC"
                        | "SQL"
                        | "DATA"
                        | "ATOMIC"
                ),
            };
            match word(i).as_str() {
                "BEGIN" | "CASE" | "LOOP" | "WHILE" if word(i - 1) != "END" => open += 1,
                // MariaDB: FOR i IN 1..3 DO … END FOR
                "IF" | "REPEAT" | "FOR" if first && word(i - 1) != "END" => open += 1,
                "END" => open = open.saturating_sub(1),
                _ => {}
            }
        } else if verb == Verb::Routine && !postgres {
            continue;
        } else if verb == Verb::Routine {
            // BEGIN ATOMIC … END; any other body is a text.
            match word(i).as_str() {
                "BEGIN" if word(i + 1) == "ATOMIC" => blocks = Some(1),
                "CASE" => blocks = blocks.map(|b| b + 1),
                "END" => blocks = blocks.map(|b| b.saturating_sub(1)),
                _ => {}
            }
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
                verb = if mysql { first_verb_mysql(&word, i) } else { first_verb(&word, i) };
                open = 0;
                waiting = w == "WITH" || w == "EXPLAIN";
                needs_rows = w == "INSERT" || w == "REPLACE";
            }
        }
        let inside =
            matches!(verb, Verb::CreateTrigger | Verb::Routine) && blocks.is_some_and(|b| b > 0) || (mysql && open > 0);
        // CREATE RULE … DO (a; b)
        if token.kind == TokenKind::Semicolon && !inside && !(postgres && depth > 0) {
            out.push(Piece { range: start..i + 1, verb });
            start = i + 1;
        }
    }
    if start < code.len() {
        out.push(Piece { range: start..code.len(), verb });
    }
    out
}

/// PL/SQL, which has semicolons inside and needs its last one.
pub fn is_unit(verb: Verb) -> bool {
    matches!(verb, Verb::Routine | Verb::CreateTrigger | Verb::Block)
}

/// Between CREATE and what it makes, MySQL can say a lot:
/// `ALGORITHM = MERGE DEFINER = a@b SQL SECURITY INVOKER`.
fn first_verb_mysql(word: &dyn Fn(usize) -> String, i: usize) -> Verb {
    // MariaDB's block outside of a routine.
    if word(i) == "BEGIN" && word(i + 1) == "NOT" && word(i + 2) == "ATOMIC" {
        return Verb::Block;
    }
    if word(i) != "CREATE" {
        // ALTER PROCEDURE changes only its settings.
        return if word(i) == "ALTER" { Verb::Alter } else { first_verb(word, i) };
    }
    (i + 1..i + 16)
        .find_map(|n| {
            Some(match word(n).as_str() {
                "PROCEDURE" | "FUNCTION" | "EVENT" => Verb::Routine,
                "TRIGGER" => Verb::CreateTrigger,
                "TABLE" => Verb::CreateTable,
                "VIEW" => Verb::CreateView,
                "INDEX" => Verb::CreateIndex,
                "DATABASE" | "SCHEMA" | "USER" | "ROLE" | "SERVER" | "TABLESPACE" => Verb::Other,
                _ => return None,
            })
        })
        .unwrap_or(Verb::Other)
}

/// The lines `DELIMITER //` of MySQL's tools: each with what is the delimiter
/// after it. They are no SQL.
pub(super) fn delimiters<'a>(sql: &'a str, all: &[Token]) -> Vec<(Range<usize>, &'a str)> {
    let mut out = Vec::new();
    for t in all.iter().filter(|t| t.kind == TokenKind::Word && t.text(sql).eq_ignore_ascii_case("DELIMITER")) {
        let start = sql[..t.start].rfind('\n').map_or(0, |n| n + 1);
        let end = sql[t.end..].find('\n').map_or(sql.len(), |n| t.end + n);
        let sign = sql[t.end..end].trim();
        if sql[start..t.start].trim().is_empty() && !sign.is_empty() && !sign.contains(char::is_whitespace) {
            out.push((start..end, sign));
        }
    }
    out
}

/// A script with DELIMITER lines, in pieces.
fn delimited(sql: &str) -> Option<Vec<Range<usize>>> {
    let kind = DbKind::MySql;
    let all = tokenize(sql, kind);
    let marks = delimiters(sql, &all);
    if marks.is_empty() {
        return None;
    }
    let mut out = Vec::new();
    let mut from = 0;
    let mut sign = ";";
    for (line, next) in marks.into_iter().chain([(sql.len()..sql.len(), ";")]) {
        // A text or comment before may have swallowed it.
        if line.start < from {
            continue;
        }
        let code: Vec<Token> =
            all.iter().filter(|t| t.is_code() && t.start >= from && t.start < line.start).copied().collect();
        if sign == ";" {
            for p in statements(sql, &code, false, kind) {
                out.push(code[p.range.start].start..code[p.range.end - 1].end);
            }
        } else {
            let mut start = from;
            let mut next_start = from;
            for t in code.iter().filter(|t| !matches!(t.kind, TokenKind::String | TokenKind::Quoted)) {
                for at in t.start..t.end {
                    if at >= next_start && sql.is_char_boundary(at) && sql[at..line.start].starts_with(sign) {
                        out.push(start..at);
                        (start, next_start) = (at + sign.len(), at + sign.len());
                    }
                }
            }
            out.push(start..line.start);
        }
        (from, sign) = (line.end, next);
    }
    Some(out)
}

fn first_verb_oracle(word: &dyn Fn(usize) -> String, i: usize) -> Verb {
    match word(i).as_str() {
        "BEGIN" | "DECLARE" => return Verb::Block,
        // ALTER PROCEDURE p COMPILE
        "ALTER" => return Verb::Alter,
        "CREATE" => {}
        _ => return first_verb(word, i),
    }
    let mut n = i + 1;
    while matches!(word(n).as_str(), "OR" | "REPLACE" | "EDITIONABLE" | "NONEDITIONABLE") {
        n += 1;
    }
    match word(n).as_str() {
        "PROCEDURE" | "FUNCTION" | "PACKAGE" => Verb::Routine,
        "TRIGGER" => Verb::CreateTrigger,
        "TYPE" if word(n + 1) == "BODY" => Verb::Routine,
        "TYPE" => Verb::Other,
        _ => first_verb(word, i),
    }
}

/// A word that starts a statement and cannot follow inside a declaration.
fn begins_oracle(w: &str) -> bool {
    matches!(
        w,
        "SELECT"
            | "INSERT"
            | "UPDATE"
            | "DELETE"
            | "MERGE"
            | "WITH"
            | "CREATE"
            | "ALTER"
            | "DROP"
            | "TRUNCATE"
            | "GRANT"
            | "REVOKE"
            | "COMMIT"
            | "ROLLBACK"
            | "DECLARE"
            | "COMMENT"
            | "CALL"
            | "EXPLAIN"
    )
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
                || (matches!(after, Some(TokenKind::Word | TokenKind::Quoted))
                    && !matches!(
                        next,
                        "TIES"
                            | "CHECK"
                            | "READ"
                            | "TIME"
                            | "LOCAL"
                            | "CASCADED"
                            | "ROWID"
                            | "ROLLUP"
                            | "GRANT"
                            | "CONSISTENT"
                    )
                    && prev != "START")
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
    let cut = if kind == DbKind::MySql { delimited(sql) } else { None };
    let pieces: Vec<(Vec<Token>, Verb)> = match cut {
        Some(ranges) => ranges
            .into_iter()
            .map(|r| {
                // The delimiter may have been cut off a word: END$$
                let shift = |t: Token| Token { start: t.start + r.start, end: t.end + r.start, ..t };
                (tokenize(&sql[r.clone()], kind).into_iter().filter(Token::is_code).map(shift).collect(), Verb::Other)
            })
            .collect(),
        None => statements(sql, &code, false, kind).into_iter().map(|p| (code[p.range].to_vec(), p.verb)).collect(),
    };
    for (tokens, verb) in &pieces {
        let mut tokens = &tokens[..];
        let unit = kind == DbKind::Oracle && is_unit(*verb);
        while !unit
            && let [rest @ .., last] = tokens
            && last.kind == TokenKind::Semicolon
        {
            tokens = rest;
        }
        let (Some(first), Some(last)) = (tokens.first(), tokens.last()) else { continue };
        if tokens.iter().all(|t| t.kind == TokenKind::Semicolon) {
            continue;
        }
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
            "SELECT a FROM t START WITH b IS NULL CONNECT BY PRIOR a = b",
            "CREATE TABLE t (a TIMESTAMP WITH TIME ZONE, b TIMESTAMP WITH LOCAL TIME ZONE)",
            "CREATE VIEW v AS SELECT 1 FROM t WITH READ ONLY",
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
    fn blocks_of_oracle() {
        let split = |sql: &'static str| -> Vec<&'static str> {
            script(sql, DbKind::Oracle).into_iter().map(|s| &sql[s.range]).collect()
        };
        let anonymous = "BEGIN IF a THEN FOR i IN 1..2 LOOP NULL; END LOOP; END IF; x := CASE WHEN a THEN 1 END; END;";
        assert_eq!(split(&*format!("{anonymous} SELECT 1 FROM dual;").leak()), vec![anonymous, "SELECT 1 FROM dual"]);
        let declared = "DECLARE PROCEDURE p IS BEGIN NULL; END; n NUMBER; BEGIN p; END;";
        assert_eq!(split(&*format!("{declared}\nDROP TABLE t").leak()), vec![declared, "DROP TABLE t"]);
        let package = "CREATE OR REPLACE PACKAGE BODY k AS\nPROCEDURE a IS BEGIN NULL; END a;\nBEGIN\nNULL;\nEND k;";
        assert_eq!(
            split(&*format!("{package}\n/\nSELECT 4 / 2 FROM dual\n/\n/\n").leak()),
            vec![package, "SELECT 4 / 2 FROM dual"]
        );
        let trigger = "CREATE TRIGGER t FOR INSERT ON x COMPOUND TRIGGER\nBEFORE STATEMENT IS BEGIN NULL; END BEFORE \
                       STATEMENT;\nAFTER STATEMENT IS BEGIN NULL; END AFTER STATEMENT;\nEND t;";
        assert_eq!(split(&*format!("{trigger}\n CREATE TABLE a (b NUMBER);").leak())[0], trigger);
        assert_eq!(split("ALTER PROCEDURE p COMPILE; SELECT q'[a;'b]' FROM dual").len(), 2);
        assert_eq!(split("CREATE TYPE t AS OBJECT (a NUMBER, MEMBER FUNCTION f RETURN NUMBER);\nSELECT 1").len(), 2);
        assert_eq!(script("BEGIN DELETE FROM t; END;", DbKind::Oracle)[0].warning, None);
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

    #[test]
    fn mysql() {
        let s = |sql: &'static str| -> Vec<&str> {
            script(sql, DbKind::MySql).into_iter().map(|s| &sql[s.range]).collect()
        };
        let p = "create definer=`a`@`%` procedure p(x int) begin if x > 1 then select if(x, 1, 2); elseif x then set x = 1; end if; while x do set x = x - 1; end while; l: loop leave l; end loop; repeat set x = repeat('a', 2); until x end repeat; case x when 1 then select 1; else begin end; end case; end";
        let all: &'static str = Box::leak(format!("select 1; {p}; select 2;").into_boxed_str());
        assert_eq!(s(all), ["select 1", p, "select 2"]);
        assert_eq!(
            s("create trigger t before insert on a for each row if new.x then set new.y = 1; end if; select 2").len(),
            2
        );
        assert_eq!(
            s("create trigger t before insert on a for each row set new.x = if(new.x, 1, 2); select 2").len(),
            2
        );
        assert_eq!(s("create function if not exists f() returns int deterministic return 1; select 2").len(), 2);
        assert_eq!(
            s(
                "select 1;\nDELIMITER $$\ncreate procedure p() begin select 1; end$$\nselect '$$' $$\ndelimiter ;\nselect 3; select 4"
            ),
            ["select 1", "create procedure p() begin select 1; end", "select '$$'", "select 3", "select 4"]
        );
        let two =
            s("begin not atomic for i in 1..3 do set @a = i; end for; if @a > 1 then select 1; end if; end; select 2");
        assert_eq!((two.len(), two[1]), (2, "select 2"));
        assert_eq!(s("begin; select 1; commit"), ["begin", "select 1", "commit"]);
        assert_eq!(s("/*!40101 SET NAMES utf8 */;\nselect 1"), ["/*!40101 SET NAMES utf8 */", "select 1"]);
        assert_eq!(s("begin; select 1; end").len(), 3);
        assert!(crate::sql::format::format("DELIMITER //\nselect 1//", DbKind::MySql, &Default::default()).is_err());
        assert!(crate::sql::minimize::minimize("DELIMITER //\nselect 1//", DbKind::MySql).is_err());
    }

    #[test]
    fn postgres() {
        let s = |sql: &'static str| -> Vec<&str> {
            script(sql, DbKind::Postgres).into_iter().map(|s| &sql[s.range]).collect()
        };
        assert_eq!(s("create function f() returns int as $$ begin; end $$ language plpgsql; select ';';").len(), 2);
        let atomic = "create function f() returns int begin atomic select case when true then 1 end; select 2; end";
        assert_eq!(
            s("create function f() returns int begin atomic select case when true then 1 end; select 2; end; select 3"),
            [atomic, "select 3"]
        );
        assert_eq!(s("create rule r as on insert to t do also (select 1; select 2); do $$ begin end $$").len(), 2);
    }
}
