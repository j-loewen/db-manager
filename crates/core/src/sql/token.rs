use crate::dialect::DbKind;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenKind {
    Space,
    LineComment,
    BlockComment,
    /// `'text'`, `N'text'`, `X'00'`
    String,
    /// `"x"`, `[x]`, `` `x` ``
    Quoted,
    Word,
    Number,
    /// `?`, `?1`, `:name`, `@name`, `$1`
    Param,
    Operator,
    Comma,
    Dot,
    Open,
    Close,
    Semicolon,
}

/// A piece of the text, by byte offsets. All pieces together are the text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Token {
    pub kind: TokenKind,
    pub start: usize,
    pub end: usize,
}

impl Token {
    pub fn text<'a>(&self, sql: &'a str) -> &'a str {
        &sql[self.start..self.end]
    }

    pub fn is_comment(&self) -> bool {
        matches!(self.kind, TokenKind::LineComment | TokenKind::BlockComment)
    }

    /// Neither space nor comment.
    pub fn is_code(&self) -> bool {
        self.kind != TokenKind::Space && !self.is_comment()
    }
}

fn word_start(c: char) -> bool {
    c.is_alphabetic() || c == '_' || c == '#'
}

fn word_part(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '#' | '$' | '@')
}

/// PostgreSQL has operators with `#`, `@` and `?`, so words are plainer.
fn next_postgres(s: &str) -> Option<(TokenKind, usize)> {
    use TokenKind::*;
    let part = |c: char| c.is_alphanumeric() || matches!(c, '_' | '$');
    let c = s.chars().next()?;
    let has = |start: &str| s.get(..start.len()).is_some_and(|t| t.eq_ignore_ascii_case(start));
    Some(match c {
        _ if has("e'") => (String, escaped(s, 2)),
        _ if has("u&'") => (String, quoted(s, 3, '\'', true)),
        _ if has("u&\"") => (Quoted, quoted(s, 3, '"', true)),
        '$' if s[1..].starts_with(|c: char| c.is_ascii_digit()) => (Param, run(s, 1, |c| c.is_ascii_digit())),
        // $$text$$ or $tag$text$tag$
        '$' => {
            let tag = run(s, 1, |c| c.is_alphanumeric() || c == '_');
            if !s[tag..].starts_with('$') {
                return Some((Operator, 1));
            }
            let tag = &s[..=tag];
            (String, s[tag.len()..].find(tag).map_or(s.len(), |i| 2 * tag.len() + i))
        }
        '[' => (Open, 1),
        ']' => (Close, 1),
        ':' if s.starts_with("::") || s.starts_with(":=") => (Operator, 2),
        ':' => (Operator, 1),
        _ if s.starts_with("--") || s.starts_with("/*") => return None,
        _ if OPERATOR.contains(c) => (Operator, operator(s)),
        _ if c.is_alphabetic() || c == '_' => {
            // N'x', B'x', X'x'
            if s[c.len_utf8()..].starts_with('\'') {
                return None;
            }
            (Word, run(s, 0, part))
        }
        _ => return None,
    })
}

const OPERATOR: &str = "+-*/<>=~!@#%^&|`?";

/// MySQL: `\` in texts, `"…"` is a text too, `--` needs a space after it.
fn next_mysql(s: &str) -> Option<(TokenKind, usize)> {
    use TokenKind::*;
    let part = |c: char| c.is_alphanumeric() || matches!(c, '_' | '$');
    let c = s.chars().next()?;
    let after = s[c.len_utf8()..].chars().next();
    Some(match c {
        // Code in a comment, which runs from this version of the server on.
        '/' if s.starts_with("/*!") || s.starts_with("/*M!") => (String, block_comment(s, false)),
        '#' => (LineComment, run(s, 1, |c| !matches!(c, '\n' | '\r'))),
        '-' if after == Some('-') && s[2..].starts_with(|c: char| !c.is_whitespace() && !c.is_control()) => {
            (Operator, 1)
        }
        '\'' | '"' => (String, escaped(s, 1)),
        'N' | 'n' | 'X' | 'x' | 'B' | 'b' if after == Some('\'') => (String, escaped(s, 2)),
        // @'x', @`x`, @x, @@global.x
        '@' if after == Some('`') => (Param, quoted(s, 2, '`', true)),
        '@' if matches!(after, Some('\'' | '"')) => (Param, escaped(s, 2)),
        '@' => {
            let at = run(s, 0, |c| c == '@').min(2);
            match run(s, at, |c| part(c) || c == '.') {
                len if len == at => (Operator, 1),
                len => (Param, len),
            }
        }
        '?' => (Param, 1),
        ':' if after == Some('=') => (Operator, 2),
        ':' | '$' | '[' | ']' if c != '$' || !after.is_some_and(part) => (Operator, 1),
        '&' if after == Some('&') => (Operator, 2),
        _ if c.is_alphabetic() || matches!(c, '_' | '$') => {
            let len = run(s, 0, part);
            // _utf8mb4'text'
            match s[len..].chars().next() {
                Some('\'' | '"') if c == '_' => (String, len + escaped(&s[len..], 1)),
                _ => (Word, len),
            }
        }
        _ => return None,
    })
}

/// The longest operator, by PostgreSQL's rules: it ends before a comment,
/// and with + or - only if it holds one of the rarer signs.
fn operator(s: &str) -> usize {
    let mut len = run(s, 0, |c| OPERATOR.contains(c));
    for comment in ["--", "/*"] {
        len = s[..len].find(comment).unwrap_or(len);
    }
    while len > 1
        && s[..len].ends_with(['+', '-'])
        && !s[..len].contains(['~', '!', '@', '#', '%', '^', '&', '|', '`', '?'])
    {
        len -= 1;
    }
    len.max(1)
}

/// `E'it\'s'`, with the text from `open` on.
fn escaped(s: &str, open: usize) -> usize {
    let close = s[..open].chars().next_back().unwrap_or('\'');
    let mut chars = s.char_indices().skip(open).peekable();
    while let Some((i, c)) = chars.next() {
        match c {
            '\\' => {
                chars.next();
            }
            c if c == close && chars.next_if(|n| n.1 == close).is_none() => return i + 1,
            _ => {}
        }
    }
    s.len()
}

/// Never fails: an unfinished string or comment goes to the end.
pub fn tokenize(sql: &str, kind: DbKind) -> Vec<Token> {
    let mut out = Vec::new();
    let mut pos = 0;
    while pos < sql.len() {
        let (k, len) = next(&sql[pos..], kind);
        out.push(Token { kind: k, start: pos, end: pos + len });
        pos += len;
    }
    out
}

/// Length up to and including the closing quote; a doubled one is content.
fn quoted(s: &str, open: usize, close: char, doubled: bool) -> usize {
    let mut chars = s[open..].char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if c == close {
            if doubled && chars.peek().is_some_and(|n| n.1 == close) {
                chars.next();
            } else {
                return open + i + c.len_utf8();
            }
        }
    }
    s.len()
}

/// Oracle's `q'[it's]'`: ends at the closing sign before the quote.
fn own_quotes(s: &str, open: usize) -> usize {
    let Some(sign) = s[open..].chars().next() else { return s.len() };
    let close = match sign {
        '[' => ']',
        '(' => ')',
        '{' => '}',
        '<' => '>',
        c => c,
    };
    let from = open + sign.len_utf8();
    let end = format!("{close}'");
    s[from..].find(&end).map_or(s.len(), |i| from + i + end.len())
}

fn run(s: &str, from: usize, f: impl Fn(char) -> bool) -> usize {
    s[from..].find(|c| !f(c)).map_or(s.len(), |i| from + i)
}

fn next(s: &str, kind: DbKind) -> (TokenKind, usize) {
    use TokenKind::*;
    if kind == DbKind::Postgres
        && let Some(found) = next_postgres(s)
    {
        return found;
    }
    if kind == DbKind::MySql
        && let Some(found) = next_mysql(s)
    {
        return found;
    }
    let mut chars = s.chars();
    let c = chars.next().unwrap_or(' ');
    let n = chars.next().unwrap_or('\0');
    match c {
        _ if c.is_whitespace() || c == '\u{feff}' => (Space, run(s, 0, |c| c.is_whitespace() || c == '\u{feff}')),
        '-' if n == '-' => (LineComment, s.find(['\n', '\r']).unwrap_or(s.len())),
        '/' if n == '*' => (BlockComment, block_comment(s, kind.nested_comments())),
        '\'' => (String, quoted(s, 1, '\'', true)),
        'N' | 'n' | 'X' | 'x' | 'B' | 'b' | 'E' | 'e' if n == '\'' => (String, quoted(s, 2, '\'', true)),
        'Q' | 'q' if n == '\'' && kind == DbKind::Oracle => (String, own_quotes(s, 2)),
        'N' | 'n' if kind == DbKind::Oracle && s[1..].starts_with(['q', 'Q']) && s[2..].starts_with('\'') => {
            (String, own_quotes(s, 3))
        }
        '"' => (Quoted, quoted(s, 1, '"', true)),
        '`' if kind.backticks() => (Quoted, quoted(s, 1, '`', true)),
        '[' if kind.brackets() => (Quoted, quoted(s, 1, ']', kind == DbKind::SqlServer)),
        ',' => (Comma, 1),
        ';' => (Semicolon, 1),
        '(' => (Open, 1),
        ')' => (Close, 1),
        '.' if n.is_ascii_digit() => (Number, number(s)),
        '.' => (Dot, 1),
        '0'..='9' => (Number, number(s)),
        '?' => (Param, run(s, 1, |c| c.is_ascii_digit())),
        ':' if word_start(n) || n.is_ascii_digit() => (Param, run(s, 1, word_part)),
        '@' if word_start(n) || n == '@' => (Param, run(s, 1, word_part)),
        // Money: $1.50
        '$' if kind == DbKind::SqlServer && n.is_ascii_digit() => (Number, 1 + number(&s[1..])),
        '$' if word_start(n) || n.is_ascii_digit() => (Param, run(s, 1, word_part)),
        _ if word_start(c) => (Word, run(s, 0, word_part)),
        _ => {
            for op in
                ["->>", "<=>", "||", "<=", ">=", "<>", "!=", "==", "<<", ">>", "->", "::", ":=", "+=", "-=", "*=", "/="]
            {
                if s.starts_with(op) {
                    return (Operator, op.len());
                }
            }
            (Operator, c.len_utf8())
        }
    }
}

fn block_comment(s: &str, nested: bool) -> usize {
    let b = s.as_bytes();
    let (mut i, mut depth) = (2, 1);
    while i + 1 < b.len() {
        if &b[i..i + 2] == b"*/" {
            depth -= 1;
            i += 2;
            if depth == 0 {
                return i;
            }
        } else if nested && &b[i..i + 2] == b"/*" {
            depth += 1;
            i += 2;
        } else {
            i += 1;
        }
    }
    s.len()
}

fn number(s: &str) -> usize {
    if s.len() > 2 && (s.starts_with("0x") || s.starts_with("0X")) {
        return run(s, 2, |c| c.is_ascii_alphanumeric());
    }
    let digits = |c: char| c.is_ascii_digit() || c == '_';
    let mut i = run(s, 0, digits);
    if s[i..].starts_with('.') {
        i = run(s, i + 1, digits);
    }
    let rest = &s.as_bytes()[i..];
    if matches!(rest.first(), Some(b'e' | b'E')) {
        let sign = usize::from(matches!(rest.get(1), Some(b'+' | b'-')));
        if rest.get(1 + sign).is_some_and(u8::is_ascii_digit) {
            i = run(s, i + 1 + sign, digits);
        }
    }
    // "1abc" is one (invalid) piece, never a number and a name.
    run(s, i, word_part)
}

/// The name inside the quotes.
pub fn unquote(text: &str) -> String {
    let Some(open) = text.chars().next() else { return String::new() };
    let close = if open == '[' { ']' } else { open };
    let inner = text[1..].strip_suffix(close).unwrap_or(&text[1..]);
    inner.replace(&format!("{close}{close}"), &close.to_string())
}

#[cfg(test)]
mod tests {
    #[test]
    fn mysql() {
        let t = |sql: &str| -> Vec<std::string::String> {
            let all = super::tokenize(sql, super::DbKind::MySql);
            all.iter().filter(|t| t.is_code()).map(|t| t.text(sql).to_string()).collect()
        };
        assert_eq!(
            t("a--1 -- c\n# d\n'it\\'s''t' \"x\\\"y\" _utf8'z'"),
            ["a", "-", "-", "1", "'it\\'s''t'", "\"x\\\"y\"", "_utf8'z'"]
        );
        assert_eq!(
            t("@@global.x @v:=1 l:LOOP `a``b`@`%` ?"),
            ["@@global.x", "@v", ":=", "1", "l", ":", "LOOP", "`a``b`", "@`%`", "?"]
        );
        assert_eq!(t("/*!40101 SET x */; /* no */ a$b&&c 0x1F"), ["/*!40101 SET x */", ";", "a$b", "&&", "c", "0x1F"]);
    }

    #[test]
    fn postgres() {
        let t = |sql: &str| -> Vec<std::string::String> {
            let all = super::tokenize(sql, super::DbKind::Postgres);
            all.iter().filter(|t| t.is_code()).map(|t| t.text(sql).to_string()).collect()
        };
        assert_eq!(t("a#>>'{x}' @> $1::jsonb ?| b"), ["a", "#>>", "'{x}'", "@>", "$1", "::", "jsonb", "?|", "b"]);
        assert_eq!(t("x[1:2] <-1 a<-- c"), ["x", "[", "1", ":", "2", "]", "<", "-", "1", "a", "<"]);
        assert_eq!(t("$$a;'b$$;$f$ $$ $f$ e'it\\'s' u&\"d\""), ["$$a;'b$$", ";", "$f$ $$ $f$", "e'it\\'s'", "u&\"d\""]);
        assert_eq!(t("a$1 E'\\\\' 'x' N'y' 1.5e3 @-1"), ["a$1", "E'\\\\'", "'x'", "N'y'", "1.5e3", "@-", "1"]);
    }

    use super::TokenKind::*;
    use super::*;

    fn kinds(sql: &str) -> Vec<(TokenKind, &str)> {
        tokenize(sql, DbKind::Sqlite).iter().filter(|t| t.kind != Space).map(|t| (t.kind, t.text(sql))).collect()
    }

    #[test]
    fn pieces() {
        assert_eq!(
            kinds("SELECT [a b].\"c\"\"d\", 'it''s' -- x;\n FROM t1/*;*/;"),
            vec![
                (Word, "SELECT"),
                (Quoted, "[a b]"),
                (Dot, "."),
                (Quoted, "\"c\"\"d\""),
                (Comma, ","),
                (String, "'it''s'"),
                (LineComment, "-- x;"),
                (Word, "FROM"),
                (Word, "t1"),
                (BlockComment, "/*;*/"),
                (Semicolon, ";"),
            ]
        );
        assert_eq!(kinds("1.5e-3>=?1"), vec![(Number, "1.5e-3"), (Operator, ">="), (Param, "?1")]);
        assert_eq!(
            kinds("x'0a' :größe t.*"),
            vec![(String, "x'0a'"), (Param, ":größe"), (Word, "t"), (Dot, "."), (Operator, "*")]
        );
        assert_eq!(unquote("\"c\"\"d\""), "c\"d");
    }

    #[test]
    fn unfinished_and_odd_text() {
        for sql in ["'abc", "/* x", "[a", "\"", "ß€'", "1.", "--", "-", "\u{feff}SELECT", "/*", "0x"] {
            let t = tokenize(sql, DbKind::Sqlite);
            assert_eq!(t.last().unwrap().end, sql.len(), "{sql}");
        }
    }
}
