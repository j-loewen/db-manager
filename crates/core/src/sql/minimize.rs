use super::Unchanged;
use super::format::{by_batch, one_line_spaces};
use super::token::{Token, TokenKind, tokenize};
use crate::dialect::DbKind;

/// Optimizer hints are written as comments but change the query.
pub(super) fn is_hint(comment: &str) -> bool {
    comment.starts_with("/*+") || comment.starts_with("/*!") || comment.starts_with("--+")
}

/// The text on one line with normal spaces, without comments.
pub fn minimize(sql: &str, kind: DbKind) -> Result<String, Unchanged> {
    match kind {
        DbKind::SqlServer | DbKind::Oracle => by_batch(sql, kind, |text| one_line(text, kind)),
        _ => one_line(sql, kind),
    }
}

/// DELIMITER needs a line of its own.
pub(super) fn no_delimiter(sql: &str, tokens: &[Token], kind: DbKind) -> Result<(), Unchanged> {
    if kind == DbKind::MySql && !super::split::delimiters(sql, tokens).is_empty() {
        let why = "SQL with DELIMITER is left as it is. The lines are not needed here: BEGIN … END is understood.";
        return Err(Unchanged(why.into()));
    }
    Ok(())
}

fn one_line(sql: &str, kind: DbKind) -> Result<String, Unchanged> {
    let tokens = tokenize(sql, kind);
    no_delimiter(sql, &tokens, kind)?;
    let keep: Vec<&Token> = tokens.iter().filter(|t| t.is_code() || (t.is_comment() && is_hint(t.text(sql)))).collect();
    let mut spaces = one_line_spaces(sql, kind).into_iter();
    let mut out = String::with_capacity(sql.len());
    let mut before: Option<&Token> = None;
    for t in &keep {
        // Hints stand apart from the code around them.
        let space = if t.is_code() { spaces.next().unwrap_or(true) } else { true };
        if let Some(b) = before {
            if b.kind == TokenKind::LineComment {
                out.push('\n');
            } else if space || b.is_comment() || !can_touch(b.text(sql), t.text(sql), kind) {
                out.push(' ');
            }
        }
        out.push_str(t.text(sql));
        before = Some(t);
    }
    // The same pieces must come out again.
    let again: Vec<Token> = tokenize(&out, kind).into_iter().filter(|t| t.kind != TokenKind::Space).collect();
    let same = again.len() == keep.len()
        && again.iter().zip(&keep).all(|(a, b)| a.kind == b.kind && a.text(&out) == b.text(sql));
    if same {
        Ok(out)
    } else {
        Err(Unchanged("This SQL could not be minimized safely, so it was left as it is.".into()))
    }
}

/// Whether two pieces written without a space stay two pieces.
pub(super) fn can_touch(a: &str, b: &str, kind: DbKind) -> bool {
    let joined = format!("{a}{b}");
    let t = tokenize(&joined, kind);
    t.len() == 2 && t[0].end == a.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact() {
        let m = |s| minimize(s, DbKind::Sqlite).unwrap();
        assert_eq!(m("SELECT\n\t*\nFROM\n\t[das ist ja cool];"), "SELECT * FROM [das ist ja cool];");
        assert_eq!(
            m("SELECT\n\t[a] , 'x  y' -- note\nFROM t\nWHERE a = - -1 AND b>=2 ;\n"),
            "SELECT [a], 'x  y' FROM t WHERE a = - -1 AND b >= 2;"
        );
        assert_eq!(m("SELECT /*+ INDEX(t) */ a /* c */ FROM t"), "SELECT /*+ INDEX(t) */ a FROM t");
        assert_eq!(m("SELECT COUNT( * ),a-(- 1),t . b"), "SELECT COUNT(*), a - (-1), t.b");
        assert_eq!(
            m("INSERT INTO t(\n\ta,\n\tb\n) VALUES (\n\t1,\n\t2\n), (\n\t3,\n\t4\n)"),
            "INSERT INTO t (a, b) VALUES (1, 2), (3, 4)"
        );
        assert_eq!(m("SELECT a FROM t WHERE id in(\n1,2)"), "SELECT a FROM t WHERE id in (1, 2)");
        assert_eq!(m("SELECT 1 . 5"), "SELECT 1 . 5");
        assert_eq!(m("SELECT 'a' 'b'"), "SELECT 'a' 'b'");
    }
}
