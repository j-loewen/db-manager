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
            verb = if plsql { first_verb_oracle(&word, i) } else { first_verb(&word, i) };
            let w = word(i);
            waiting = w == "WITH" || w == "EXPLAIN";
            needs_rows = w == "INSERT" || w == "REPLACE";
            (open, ended) = (usize::from(w == "BEGIN"), false);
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
                verb = first_verb(&word, i);
                waiting = w == "WITH" || w == "EXPLAIN";
                needs_rows = w == "INSERT" || w == "REPLACE";
            }
        }
        let inside = matches!(verb, Verb::CreateTrigger | Verb::Routine) && blocks.is_some_and(|b| b > 0);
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
                    && !matches!(next, "TIES" | "CHECK" | "READ" | "TIME" | "LOCAL" | "ROWID")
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
    for p in statements(sql, &code, false, kind) {
        let mut tokens = &code[p.range];
        let unit = kind == DbKind::Oracle && is_unit(p.verb);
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
