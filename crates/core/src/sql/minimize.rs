use super::Unchanged;
use super::token::{Token, TokenKind, tokenize};
use crate::dialect::DbKind;

/// Optimizer hints are written as comments but change the query.
pub(super) fn is_hint(comment: &str) -> bool {
    comment.starts_with("/*+") || comment.starts_with("/*!") || comment.starts_with("--+")
}

/// The text on as few characters as possible, without comments.
pub fn minimize(sql: &str, kind: DbKind) -> Result<String, Unchanged> {
    let tokens = tokenize(sql, kind);
    let keep: Vec<&Token> = tokens.iter().filter(|t| t.is_code() || (t.is_comment() && is_hint(t.text(sql)))).collect();
    let mut out = String::with_capacity(sql.len());
    let mut before: Option<&Token> = None;
    for t in &keep {
        if let Some(b) = before {
            if b.kind == TokenKind::LineComment {
                out.push('\n');
            } else if !can_touch(b.text(sql), t.text(sql), kind) {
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
        assert_eq!(
            m("SELECT\n\t[a] , 'x  y' -- note\nFROM t\nWHERE a = - -1 AND b >= 2 ;\n"),
            "SELECT[a],'x  y'FROM t WHERE a=- -1 AND b>=2;"
        );
        assert_eq!(m("SELECT /*+ INDEX(t) */ a /* c */ FROM t"), "SELECT/*+ INDEX(t) */a FROM t");
        assert_eq!(m("SELECT 1 . 5, a - (- 1), 5 / * 2"), "SELECT 1 . 5,a-(-1),5/ *2");
        assert_eq!(m("SELECT 'a' 'b'"), "SELECT'a' 'b'");
        assert_eq!(m("x 'ab'"), "x 'ab'");
    }
}
