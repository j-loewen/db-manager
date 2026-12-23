//! Lays out SQL the way the user likes it. The defaults are the house style:
//! clause words alone on their line, their content indented below.

use super::Unchanged;
use super::batch::{Batch, batches, has_blocks};
use super::minimize::{can_touch, no_delimiter};
use super::split::{Verb, statements};
use super::token::{Token, TokenKind, tokenize, unquote};
use super::words::{Role, is_plain_name, is_reserved_in, roles};
use crate::dialect::{DbKind, Fold};
use serde::{Deserialize, Serialize};

macro_rules! choice {
    ($(#[$m:meta])* $name:ident { $($(#[$v:meta])* $variant:ident),+ $(,)? }) => {
        $(#[$m])*
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
        pub enum $name { $($(#[$v])* $variant),+ }

        impl $name {
            pub const ALL: &'static [$name] = &[$($name::$variant),+];

            pub fn index(self) -> i32 {
                Self::ALL.iter().position(|v| *v == self).unwrap_or(0) as i32
            }

            pub fn from_index(i: i32) -> Self {
                usize::try_from(i).ok().and_then(|i| Self::ALL.get(i)).copied().unwrap_or_default()
            }
        }
    };
}

choice!(Indent {
    #[default]
    Tab,
    Two,
    Four
});
choice!(Case {
    #[default]
    Original,
    Lower,
    Upper
});
choice!(Quotes {
    #[default]
    Yes,
    No,
    Keep
});
choice!(
    /// Where the content of SELECT, FROM, WHERE … goes.
    Clause {
        #[default]
        Below,
        SameLine
    }
);
choice!(
    /// Columns, assignments, or the values in brackets.
    List {
        #[default]
        EachOnLine,
        Filled
    }
);
choice!(Rows {
    #[default]
    EachValue,
    EachRow
});
choice!(Commas {
    #[default]
    After,
    Before
});
choice!(Joins {
    #[default]
    Indented,
    LevelWithFrom
});
choice!(On {
    #[default]
    OwnLine,
    SameLine
});
choice!(Logic {
    #[default]
    LineStart,
    LineEnd,
    NoBreak
});

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FormatOptions {
    pub indent: Indent,
    pub clauses: Clause,
    /// `SET` on its own line instead of `UPDATE x SET`.
    pub set_own_line: bool,
    pub columns: List,
    pub insert_rows: Rows,
    pub commas: Commas,
    pub joins: Joins,
    pub on: On,
    /// Put brackets around an ON condition that has none.
    pub on_brackets: bool,
    pub logic: Logic,
    /// `IN (…)` and function arguments; Filled: on one line while they fit.
    pub arguments: List,
    pub max_width: usize,
    pub quotes: Quotes,
    pub names: Case,
    pub keywords: Case,
    pub functions: Case,
    pub space_operators: bool,
    pub space_commas: bool,
    pub space_brackets: bool,
    /// Blank lines between statements.
    pub blank_lines: usize,
    pub add_semicolons: bool,
}

impl Default for FormatOptions {
    fn default() -> Self {
        FormatOptions {
            indent: Indent::Tab,
            clauses: Clause::Below,
            set_own_line: false,
            columns: List::EachOnLine,
            insert_rows: Rows::EachValue,
            commas: Commas::After,
            joins: Joins::Indented,
            on: On::OwnLine,
            on_brackets: true,
            logic: Logic::LineStart,
            arguments: List::Filled,
            max_width: 100,
            quotes: Quotes::Yes,
            names: Case::Original,
            keywords: Case::Upper,
            functions: Case::Upper,
            space_operators: true,
            space_commas: true,
            space_brackets: false,
            blank_lines: 1,
            add_semicolons: false,
        }
    }
}

/// Formats the text, or says why it was left alone.
pub fn format(sql: &str, kind: DbKind, options: &FormatOptions) -> Result<String, Unchanged> {
    if !matches!(kind, DbKind::SqlServer | DbKind::Oracle | DbKind::Postgres | DbKind::MySql) {
        return format_text(sql, kind, options);
    }
    no_delimiter(sql, &tokenize(sql, kind), kind)?;
    by_batch(sql, kind, |text| {
        let code: Vec<Token> = tokenize(text, kind).into_iter().filter(Token::is_code).collect();
        if has_blocks(text, &code, kind) {
            let why = "Procedures, triggers and blocks with BEGIN cannot be formatted yet, so it was left as it is.";
            return Err(Unchanged(why.into()));
        }
        format_text(text, kind, options)
    })
}

/// Rewrites each batch; the lines with GO or `/` between them stay. A batch that cannot
/// be rewritten stays as it is, unless it is the only one.
pub(super) fn by_batch(
    sql: &str,
    kind: DbKind,
    rewrite: impl Fn(&str) -> Result<String, Unchanged>,
) -> Result<String, Unchanged> {
    let all = match kind {
        DbKind::Postgres | DbKind::MySql => units(sql, kind),
        _ => batches(sql, kind),
    };
    if all.is_empty() {
        return Ok(sql.to_string());
    }
    let mut out = String::with_capacity(sql.len());
    let mut done = 0;
    let mut add = |text: &str| {
        if !text.trim().is_empty() {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(text.trim());
        }
    };
    let (mut changed, mut why) = (false, None);
    for b in &all {
        add(&sql[done..b.range.start]);
        let text = &sql[b.range.clone()];
        match rewrite(text) {
            Ok(new) => {
                changed = true;
                add(&new);
            }
            Err(e) => {
                why = Some(e);
                add(text);
            }
        }
        done = b.range.end;
    }
    add(&sql[done..]);
    match why {
        Some(e) if !changed => Err(e),
        _ => Ok(out),
    }
}

/// PostgreSQL and MySQL have no batches; their functions and triggers stand apart from the
/// statements between them.
fn units(sql: &str, kind: DbKind) -> Vec<Batch> {
    let code: Vec<Token> = tokenize(sql, kind).into_iter().filter(Token::is_code).collect();
    let mut out: Vec<(Batch, bool)> = Vec::new();
    for p in statements(sql, &code, true, kind) {
        let unit = matches!(p.verb, Verb::Routine | Verb::CreateTrigger);
        let range = code[p.range.start].start..code[p.range.end - 1].end;
        match out.last_mut() {
            Some((last, false)) if !unit => last.range.end = range.end,
            _ => out.push((Batch { range, times: 1 }, unit)),
        }
    }
    // Comments belong to what follows them.
    let mut end = 0;
    for (b, unit) in &mut out {
        if !*unit {
            b.range.start = end;
        }
        end = b.range.end;
    }
    if let Some((b, false)) = out.last_mut() {
        b.range.end = sql.len();
    }
    out.into_iter().map(|b| b.0).collect()
}

fn format_text(sql: &str, kind: DbKind, options: &FormatOptions) -> Result<String, Unchanged> {
    let toks = prepare(sql, kind, options);
    if toks.iter().all(|t| t.kind == TokenKind::Space) {
        return Ok(sql.to_string());
    }
    let mut depth = 0i32;
    for t in &toks {
        depth += i32::from(t.kind == TokenKind::Open) - i32::from(t.kind == TokenKind::Close);
        if depth < 0 {
            break;
        }
    }
    if depth != 0 {
        return Err(Unchanged("The brackets do not match, so the SQL was left as it is.".into()));
    }
    let mut p = Printer::new(&toks, options, kind);
    p.script();
    let out = p.finish();
    if meaning(sql, kind) == meaning(&out, kind) {
        Ok(out)
    } else {
        Err(Unchanged("This SQL could not be formatted safely, so it was left as it is.".into()))
    }
}

struct Comment {
    text: String,
    line: bool,
    /// It stood at the start of a line.
    own_line: bool,
}

struct Tok {
    kind: TokenKind,
    /// As it will be written.
    text: String,
    /// For recognising keywords; empty for names.
    word: String,
    role: Role,
    comments: Vec<Comment>,
    /// `*` as "all columns", not as "times".
    star: bool,
    /// A sign, not an operator between two values.
    sign: bool,
    /// The host of a MySQL login: root@localhost
    host: bool,
}

fn cased(text: &str, case: Case) -> String {
    match case {
        Case::Original => text.to_string(),
        Case::Lower => text.to_lowercase(),
        Case::Upper => text.to_uppercase(),
    }
}

/// The code tokens with case and quotes as wanted, comments attached to the
/// token after them. The last token is an empty one for trailing comments.
fn prepare(sql: &str, kind: DbKind, o: &FormatOptions) -> Vec<Tok> {
    let all = tokenize(sql, kind);
    let code: Vec<Token> = all.iter().copied().filter(Token::is_code).collect();
    let roles = roles(sql, &code, kind);
    let mut out: Vec<Tok> = Vec::with_capacity(code.len() + 1);
    let mut comments = Vec::new();
    let mut line_start = true;
    let mut n = 0;
    for t in &all {
        let text = t.text(sql);
        if t.kind == TokenKind::Space {
            line_start |= text.contains(['\n', '\r']);
            continue;
        }
        if t.is_comment() {
            let line = t.kind == TokenKind::LineComment;
            comments.push(Comment { text: text.trim_end().to_string(), line, own_line: line_start });
            line_start = false;
            continue;
        }
        line_start = false;
        let role = roles[n];
        n += 1;
        let before = out.last();
        let operand_before = before.is_some_and(|b| match b.kind {
            TokenKind::Operator => b.star,
            TokenKind::Close => true,
            TokenKind::Open | TokenKind::Comma | TokenKind::Dot | TokenKind::Semicolon => false,
            TokenKind::Word => b.role != Role::Keyword || matches!(b.word.as_str(), "END" | "NULL" | "TRUE" | "FALSE"),
            _ => true,
        });
        let word = if t.kind == TokenKind::Word && role != Role::Name { text.to_uppercase() } else { String::new() };
        let written = match (t.kind, role) {
            (TokenKind::Word, Role::Keyword) => cased(text, o.keywords),
            (TokenKind::Word, Role::Function) => cased(text, o.functions),
            (TokenKind::Word | TokenKind::Quoted, Role::Name) => name(text, t.kind, kind, o),
            _ => text.to_string(),
        };
        out.push(Tok {
            kind: t.kind,
            star: text == "*" && !operand_before,
            sign: matches!(text, "-" | "+" | "~") && !operand_before,
            host: kind == DbKind::MySql
                && text.starts_with('@')
                && n > 1
                && code[n - 2].end == t.start
                && matches!(code[n - 2].kind, TokenKind::Word | TokenKind::Quoted | TokenKind::String),
            text: written,
            word,
            role,
            comments: std::mem::take(&mut comments),
        });
    }
    out.push(Tok {
        kind: TokenKind::Space,
        text: String::new(),
        word: String::new(),
        role: Role::Other,
        comments,
        star: false,
        sign: false,
        host: false,
    });
    out
}

/// Whether there is usually a space between two neighbours.
fn wants_space(a: &Tok, b: &Tok, brackets: bool, commas: bool, operators: bool) -> bool {
    use TokenKind::*;
    match (a.kind, b.kind) {
        (_, Comma | Semicolon | Dot) | (Dot, _) => false,
        (Open, Close) => false,
        // Arrays of PostgreSQL.
        (_, Open) if b.text == "[" => false,
        (Open, _) | (_, Close) => brackets,
        (Comma, _) => commas,
        _ if b.host => false,
        _ if a.sign || a.text == "::" || b.text == "::" => false,
        (_, Open) if matches!(a.role, Role::Function | Role::Type) => false,
        (Operator, _) if !a.star => operators,
        (_, Operator) if !b.star && !b.sign && a.role != Role::Keyword => operators,
        _ => true,
    }
}

/// For each code token, whether a space belongs before it on one line.
pub(super) fn one_line_spaces(sql: &str, kind: DbKind) -> Vec<bool> {
    let t = prepare(sql, kind, &FormatOptions::default());
    (0..t.len() - 1).map(|i| i > 0 && wants_space(&t[i - 1], &t[i], false, true, true)).collect()
}

/// A name with the wanted quotes and case, where that keeps its meaning.
fn name(text: &str, token: TokenKind, kind: DbKind, o: &FormatOptions) -> String {
    let fold = kind.fold();
    let folded = |s: &str| match fold {
        Fold::No => s.to_string(),
        Fold::Lower => s.to_lowercase(),
        Fold::Upper => s.to_uppercase(),
    };
    let case = |s: &str| cased(s, o.names);
    if token == TokenKind::Word {
        return match o.quotes {
            // In quotes the case counts, so it must be the folded one.
            Quotes::Yes if fold != Fold::No => kind.quote(&folded(text)),
            // #temp tables read better, and @x and similar are no names.
            Quotes::Yes if !text.starts_with('#') => kind.quote(&case(text)),
            _ => case(text),
        };
    }
    let inner = unquote(text);
    // SQLite takes "x" as text when there is no such column; [x] would not.
    let keep_style = kind == DbKind::Sqlite && text.starts_with('"');
    let cased_inner = if fold == Fold::No { case(&inner) } else { inner.clone() };
    match o.quotes {
        Quotes::No
            if !keep_style && is_plain_name(&inner) && !is_reserved_in(&inner, kind) && folded(&inner) == inner =>
        {
            cased_inner
        }
        Quotes::Yes if !keep_style => kind.quote(&cased_inner),
        _ => {
            let (open, close) = (&text[..1], &text[text.len() - 1..]);
            // Case changes no length rules; the inner text keeps its doubled quotes.
            if text.len() < 2 {
                text.to_string()
            } else {
                let body = &text[1..text.len() - 1];
                format!("{open}{}{close}", if fold == Fold::No { case(body) } else { body.to_string() })
            }
        }
    }
}

/// The pieces that decide what SQL does; formatting must not change them.
fn meaning(sql: &str, kind: DbKind) -> Vec<String> {
    let all = tokenize(sql, kind);
    let mut out: Vec<String> = Vec::new();
    // Brackets directly after ON: their position in `out`, and depth.
    let mut depth = 0;
    let mut on: Vec<(usize, i32)> = Vec::new();
    let mut closed: Option<(usize, usize)> = None;
    let ends_on = |w: &str| {
        matches!(
            w,
            "" | "join"
                | "inner"
                | "left"
                | "right"
                | "full"
                | "cross"
                | "natural"
                | "where"
                | "group"
                | "order"
                | "having"
                | "limit"
                | "union"
                | "intersect"
                | "except"
                | "returning"
                | "on"
                | "set"
                | "select"
                | "insert"
                | "update"
                | "delete"
                | "with"
                | "create"
                | "drop"
                | "alter"
                | "window"
                | "offset"
                | "fetch"
                | "outer"
                | ")"
                | ","
                | ";"
                | "pragma"
                | "explain"
                | "replace"
                | "for"
                | "option"
        )
    };
    let settle = |out: &mut Vec<String>, closed: &mut Option<(usize, usize)>, next: &str| {
        // The brackets held the whole condition: they change nothing.
        if let Some((open, close)) = closed.take()
            && ends_on(next)
        {
            out[open].clear();
            out[close].clear();
        }
    };
    for t in all.iter().filter(|t| t.kind != TokenKind::Space) {
        let text = t.text(sql);
        if t.is_comment() {
            out.push(text.trim_end().to_string());
            continue;
        }
        let norm = match t.kind {
            TokenKind::Word => text.to_lowercase(),
            TokenKind::Quoted => unquote(text).to_lowercase(),
            _ => text.to_string(),
        };
        settle(&mut out, &mut closed, if t.kind == TokenKind::Quoted { "x" } else { &norm });
        match t.kind {
            TokenKind::Open => {
                depth += 1;
                let last = out.iter().rev().find(|s| !s.is_empty() && !s.starts_with("--") && !s.starts_with("/*"));
                if last.is_some_and(|l| l == "on") {
                    on.push((out.len(), depth));
                }
            }
            TokenKind::Close => {
                if on.last().is_some_and(|o| o.1 == depth) {
                    closed = on.pop().map(|o| (o.0, out.len()));
                }
                depth -= 1;
            }
            // Only separates statements, which is checked by the words.
            TokenKind::Semicolon => continue,
            _ => {}
        }
        out.push(norm);
    }
    settle(&mut out, &mut closed, "");
    out.retain(|s| !s.is_empty());
    out
}

#[derive(Clone, Copy, PartialEq)]
enum Gap {
    None,
    Space,
    /// Line breaks and the level of the next line.
    Lines(usize, usize),
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Head {
    With,
    Select,
    From,
    Where,
    List,
    Set,
    Values,
    Insert,
    Update,
    Delete,
    Union,
    /// Stays on one line: LIMIT, FETCH, FOR, WINDOW …
    Line,
    OnConflict,
}

struct Printer<'a> {
    t: &'a [Tok],
    o: &'a FormatOptions,
    kind: DbKind,
    /// Matching bracket of each bracket, and END of each CASE.
    pair: Vec<usize>,
    out: String,
    gap: Gap,
    level: usize,
    column: usize,
    /// The last thing written, to keep pieces apart.
    last: String,
}

impl<'a> Printer<'a> {
    fn new(t: &'a [Tok], o: &'a FormatOptions, kind: DbKind) -> Self {
        let mut pair = vec![usize::MAX; t.len()];
        let mut open = Vec::new();
        let mut cases = Vec::new();
        for (i, tok) in t.iter().enumerate() {
            match tok.kind {
                TokenKind::Open => open.push(i),
                TokenKind::Close => {
                    if let Some(o) = open.pop() {
                        pair[o] = i;
                    }
                }
                TokenKind::Word if tok.word == "CASE" => cases.push(i),
                TokenKind::Word if tok.word == "END" => {
                    if let Some(c) = cases.pop() {
                        pair[c] = i;
                    }
                }
                _ => {}
            }
        }
        Printer { t, o, kind, pair, out: String::new(), gap: Gap::None, level: 0, column: 0, last: String::new() }
    }

    fn finish(mut self) -> String {
        // Comments after the last statement.
        self.level = 0;
        self.comments(self.t.len() - 1);
        while self.out.ends_with([' ', '\n', '\t']) {
            self.out.pop();
        }
        self.out
    }

    // --- Writing -----------------------------------------------------------

    fn line(&mut self, level: usize) {
        self.gap = Gap::Lines(1, level);
        self.level = level;
    }

    fn space(&mut self) {
        if self.gap == Gap::None {
            self.gap = Gap::Space;
        }
    }

    fn put(&mut self, text: &str) {
        match std::mem::replace(&mut self.gap, Gap::None) {
            _ if self.out.is_empty() => {}
            Gap::None => {
                if !self.last.is_empty() && !can_touch(&self.last, text, self.kind) {
                    self.out.push(' ');
                    self.column += 1;
                }
            }
            Gap::Space => {
                self.out.push(' ');
                self.column += 1;
            }
            Gap::Lines(n, level) => {
                let unit = match self.o.indent {
                    Indent::Tab => "\t",
                    Indent::Two => "  ",
                    Indent::Four => "    ",
                };
                self.out.extend(std::iter::repeat_n('\n', n));
                self.out.push_str(&unit.repeat(level));
                self.column = level * if self.o.indent == Indent::Two { 2 } else { 4 };
            }
        }
        self.out.push_str(text);
        self.column += text.chars().count();
        self.last = text.to_string();
    }

    fn comments(&mut self, i: usize) {
        for c in &self.t[i].comments {
            let after = self.gap;
            if c.own_line {
                if !matches!(self.gap, Gap::Lines(..)) {
                    self.gap = Gap::Lines(1, self.level);
                }
                self.put(&c.text);
                self.gap = match after {
                    Gap::Lines(_, l) => Gap::Lines(1, l),
                    _ => Gap::Lines(1, self.level),
                };
            } else {
                self.gap = if self.out.is_empty() { Gap::None } else { Gap::Space };
                self.put(&c.text);
                self.gap = match after {
                    Gap::Lines(..) => after,
                    _ if c.line => Gap::Lines(1, self.level),
                    Gap::Space => Gap::Space,
                    _ => Gap::None,
                };
            }
        }
    }

    /// Writes token `i` with the usual space before it.
    fn tok(&mut self, i: usize) {
        if i > 0 && self.gap == Gap::None && self.wants_space(i) {
            self.gap = Gap::Space;
        }
        self.comments(i);
        self.put(&self.t[i].text);
    }

    fn toks(&mut self, from: usize, to: usize) {
        for i in from..to {
            self.tok(i);
        }
    }

    fn wants_space(&self, i: usize) -> bool {
        let o = self.o;
        wants_space(&self.t[i - 1], &self.t[i], o.space_brackets, o.space_commas, o.space_operators)
    }

    // --- Looking ahead -----------------------------------------------------

    /// The token after `i`, stepping over brackets and CASE … END.
    fn step(&self, i: usize) -> usize {
        match self.pair[i] {
            usize::MAX => i + 1,
            j => j + 1,
        }
    }

    fn word(&self, i: usize) -> &str {
        self.t.get(i).map_or("", |t| t.word.as_str())
    }

    fn is(&self, i: usize, kind: TokenKind) -> bool {
        self.t.get(i).is_some_and(|t| t.kind == kind)
    }

    /// Whether a clause starts at `i`, and how many words name it.
    fn head(&self, i: usize, start: usize) -> Option<(Head, usize)> {
        let (w, next) = (self.word(i), self.word(i + 1));
        let prev = if i > start { self.word(i - 1) } else { "" };
        // WITH CHECK OPTION, WITH GRANT OPTION
        if w == "OPTION" && matches!(prev, "CHECK" | "GRANT") {
            return None;
        }
        if w.is_empty() || self.t[i].role != Role::Keyword {
            // Words that are keywords only here.
            return match w {
                "FETCH" | "WINDOW" | "OPTION" | "QUALIFY" if i > start => Some((Head::Line, 1)),
                _ => None,
            };
        }
        Some(match w {
            "WITH" if i == start => (Head::With, if next == "RECURSIVE" { 2 } else { 1 }),
            "SELECT" => {
                let mut n = 1;
                if matches!(next, "DISTINCT" | "ALL") {
                    n += 1;
                }
                if self.word(i + n) == "TOP" {
                    n = self.step(i + n + 1) - i;
                    if self.word(i + n) == "PERCENT" {
                        n += 1;
                    }
                    if self.word(i + n) == "WITH" && self.word(i + n + 1) == "TIES" {
                        n += 2;
                    }
                }
                (Head::Select, n)
            }
            "FROM" if !matches!(prev, "DISTINCT" | "DELETE") => (Head::From, 1),
            "WHERE" | "HAVING" => (Head::Where, 1),
            "GROUP" | "ORDER" if next == "BY" => (Head::List, 2),
            "RETURNING" => (Head::List, 1),
            "SET" => (Head::Set, 1),
            "VALUES" => (Head::Values, 1),
            "INSERT" => (Head::Insert, 1),
            "REPLACE" if next == "INTO" => (Head::Insert, 1),
            "UPDATE" if prev != "DO" && prev != "FOR" => (Head::Update, 1),
            "DELETE" => (Head::Delete, 1),
            "UNION" => (Head::Union, if next == "ALL" { 2 } else { 1 }),
            "INTERSECT" | "EXCEPT" | "MINUS" => (Head::Union, if next == "ALL" { 2 } else { 1 }),
            "LIMIT" | "FETCH" | "WINDOW" | "OPTION" => (Head::Line, 1),
            "FOR" if i > start => (Head::Line, 1),
            "OFFSET" if !matches!(self.t[..i].last(), Some(t) if t.kind == TokenKind::Number || t.kind == TokenKind::Param) => {
                (Head::Line, 1)
            }
            "ON" if matches!(next, "CONFLICT" | "DUPLICATE") => (Head::OnConflict, 2),
            _ => return None,
        })
    }

    fn next_head(&self, mut i: usize, end: usize, start: usize) -> usize {
        while i < end && self.head(i, start).is_none() {
            i = self.step(i);
        }
        i.min(end)
    }

    /// Parts between commas.
    fn split(&self, from: usize, to: usize) -> Vec<(usize, usize)> {
        let mut out = Vec::new();
        let (mut a, mut i) = (from, from);
        while i < to {
            if self.is(i, TokenKind::Comma) {
                out.push((a, i));
                a = i + 1;
            }
            i = self.step(i);
        }
        out.push((a, to));
        out
    }

    fn width(&self, from: usize, to: usize) -> usize {
        self.t[from..to].iter().map(|t| t.text.chars().count() + 1).sum()
    }

    /// Must be written on several lines: subquery, CASE, line comment.
    fn tall(&self, from: usize, to: usize) -> bool {
        (from..to).any(|i| {
            matches!(self.word(i), "SELECT" | "CASE")
                || (i > from && self.t[i].comments.iter().any(|c| c.line || c.own_line))
        })
    }

    fn has_logic(&self, from: usize, to: usize) -> bool {
        let (mut i, mut between) = (from, false);
        while i < to {
            match self.word(i) {
                "BETWEEN" => between = true,
                "AND" if between => between = false,
                "AND" | "OR" => return true,
                _ => {}
            }
            i = self.step(i);
        }
        false
    }

    // --- Expressions -------------------------------------------------------

    /// An expression; `logic` breaks lines at AND and OR.
    fn expr(&mut self, from: usize, to: usize, level: usize, logic: bool) {
        let mut i = from;
        let mut between = false;
        while i < to {
            if self.is(i, TokenKind::Open) && self.pair[i] < to {
                self.brackets(i, level);
                i = self.pair[i] + 1;
                continue;
            }
            match self.word(i) {
                "CASE" if self.pair[i] < to => {
                    self.case(i, level);
                    i = self.pair[i] + 1;
                    continue;
                }
                "BETWEEN" => between = true,
                "AND" if between => between = false,
                "AND" | "OR" if logic && self.o.logic == Logic::LineStart => self.line(level),
                "AND" | "OR" if logic && self.o.logic == Logic::LineEnd => {
                    self.tok(i);
                    self.line(level);
                    i += 1;
                    continue;
                }
                _ => {}
            }
            self.tok(i);
            i += 1;
        }
    }

    fn case(&mut self, i: usize, level: usize) {
        let end = self.pair[i];
        self.tok(i);
        let mut j = i + 1;
        while j < end {
            let mut n = j;
            loop {
                n = self.step(n);
                if n >= end || matches!(self.word(n), "WHEN" | "ELSE") {
                    break;
                }
            }
            if matches!(self.word(j), "WHEN" | "ELSE") {
                self.line(level + 1);
            }
            self.expr(j, n.min(end), level + 1, false);
            j = n;
        }
        self.line(level);
        self.tok(end);
    }

    fn brackets(&mut self, open: usize, level: usize) {
        let (from, close) = (open + 1, self.pair[open]);
        if matches!(self.word(from), "SELECT" | "WITH" | "VALUES") {
            self.tok(open);
            self.line(level + 1);
            self.query(from, close, level + 1);
            self.line(level);
            self.tok(close);
            return;
        }
        let function = open > 0 && matches!(self.t[open - 1].role, Role::Function | Role::Type);
        if !function && self.o.logic != Logic::NoBreak && self.has_logic(from, close) {
            self.tok(open);
            self.line(level + 1);
            self.expr(from, close, level + 1, true);
            self.line(level);
            self.tok(close);
            return;
        }
        let parts = self.split(from, close);
        let fits = self.o.arguments == List::Filled
            && self.column + self.width(open, close) <= self.o.max_width
            && !(from..close).any(|i| i > from && self.t[i].comments.iter().any(|c| c.line || c.own_line));
        let over = open > 0 && self.word(open - 1) == "OVER";
        if parts.len() > 1 && !over && (!fits || self.tall(from, close)) {
            self.bracket_list(open, level);
            return;
        }
        self.tok(open);
        self.expr(from, close, level, false);
        self.tok(close);
    }

    /// `(`, one part per line, `)`.
    fn bracket_list(&mut self, open: usize, level: usize) {
        let close = self.pair[open];
        self.tok(open);
        if close > open + 1 {
            self.line(level + 1);
            self.list(open + 1, close, level + 1, List::EachOnLine);
            self.line(level);
        }
        self.tok(close);
    }

    fn list(&mut self, from: usize, to: usize, level: usize, style: List) {
        let parts = self.split(from, to);
        for (n, &(a, b)) in parts.iter().enumerate() {
            if n > 0 {
                let comma = a - 1;
                let wrap = style == List::EachOnLine || self.column + self.width(a, b) > self.o.max_width;
                if wrap && self.o.commas == Commas::Before {
                    self.line(level);
                    self.tok(comma);
                } else {
                    self.tok(comma);
                    if wrap {
                        self.line(level);
                    }
                }
            }
            self.expr(a, b, level, false);
        }
    }

    // --- Statements --------------------------------------------------------

    /// The words of a clause, then where its content starts.
    fn clause(&mut self, i: usize, n: usize, level: usize) {
        self.toks(i, i + n);
        if self.o.clauses == Clause::Below { self.line(level + 1) } else { self.space() }
    }

    fn query(&mut self, start: usize, end: usize, level: usize) {
        let mut i = start;
        let mut verb = Head::Line;
        while i < end {
            let Some((head, n)) = self.head(i, start) else {
                let to = self.next_head(i + 1, end, start);
                self.expr(i, to, level + 1, false);
                i = to;
                continue;
            };
            let n = n.min(end - i);
            let body = i + n;
            let to = self.next_head(body, end, start);
            let same_line = i == start
                || (head == Head::Set && !self.o.set_own_line)
                || (head == Head::Values && verb == Head::Insert)
                || self.word(i - 1) == "PLAN"
                || self.word(i - 1) == "EXPLAIN";
            if !same_line {
                self.line(level);
            }
            match head {
                Head::With => i = self.with(i, n, end, level),
                Head::Union => {
                    self.toks(i, body);
                    self.line(level);
                    i = body;
                }
                Head::Select | Head::List | Head::Set => {
                    self.clause(i, n, level);
                    self.list(body, to, level + 1, self.o.columns);
                    i = to;
                }
                Head::Where => {
                    self.clause(i, n, level);
                    self.expr(body, to, level + 1, true);
                    i = to;
                }
                Head::From => {
                    self.clause(i, n, level);
                    self.from(body, to, level + 1);
                    i = to;
                }
                Head::Values => {
                    self.toks(i, body);
                    self.rows(body, to, level);
                    i = to;
                }
                Head::Insert => {
                    verb = head;
                    self.insert(i, to, level);
                    i = to;
                }
                Head::Update | Head::Delete | Head::Line | Head::OnConflict => {
                    self.expr(i, to, level + 1, false);
                    i = to;
                }
            }
        }
    }

    fn with(&mut self, i: usize, n: usize, end: usize, level: usize) -> usize {
        self.toks(i, i + n);
        let mut j = i + n;
        loop {
            // name [(columns)] AS [NOT MATERIALIZED] (query)
            while j < end && self.word(j) != "AS" {
                if self.is(j, TokenKind::Open) {
                    self.brackets(j, level);
                    j = self.pair[j] + 1;
                } else {
                    self.tok(j);
                    j += 1;
                }
            }
            while j < end && !self.is(j, TokenKind::Open) {
                self.tok(j);
                j += 1;
            }
            if j < end {
                self.brackets(j, level);
                j = self.pair[j] + 1;
            }
            if j < end && self.is(j, TokenKind::Comma) {
                self.tok(j);
                j += 1;
            } else {
                break;
            }
        }
        self.line(level);
        j
    }

    fn insert(&mut self, from: usize, to: usize, level: usize) {
        let mut i = from;
        while i < to {
            if self.is(i, TokenKind::Open) {
                if self.o.insert_rows == Rows::EachValue {
                    self.bracket_list(i, level)
                } else {
                    self.brackets(i, level)
                }
                i = self.pair[i] + 1;
            } else {
                self.tok(i);
                i += 1;
            }
        }
    }

    /// The rows after VALUES.
    fn rows(&mut self, from: usize, to: usize, level: usize) {
        let each_row = self.o.insert_rows == Rows::EachRow;
        for (n, (a, b)) in self.split(from, to).into_iter().enumerate() {
            if n > 0 {
                self.tok(a - 1);
            }
            if each_row {
                self.line(level + 1);
            }
            if self.is(a, TokenKind::Open) && self.pair[a] + 1 == b && !each_row {
                self.bracket_list(a, level);
            } else {
                self.expr(a, b, level + 1, false);
            }
        }
    }

    /// Words from `i` that start a join, up to and including JOIN.
    fn join(&self, i: usize) -> Option<usize> {
        let mut j = i;
        while matches!(self.word(j), "NATURAL" | "LEFT" | "RIGHT" | "FULL" | "INNER" | "CROSS" | "OUTER") {
            j += 1;
        }
        matches!(self.word(j), "JOIN" | "APPLY").then_some(j + 1 - i)
    }

    fn from(&mut self, from: usize, to: usize, level: usize) {
        let joins = if self.o.joins == Joins::Indented { level } else { level - 1 };
        let mut i = from;
        let mut current = level;
        while i < to {
            if self.is(i, TokenKind::Comma) {
                if self.o.commas == Commas::Before {
                    self.line(level);
                    self.tok(i);
                } else {
                    self.tok(i);
                    self.line(level);
                }
                i += 1;
            } else if let Some(n) = self.join(i) {
                self.line(joins);
                current = joins;
                self.toks(i, i + n);
                i += n;
            } else if self.word(i) == "ON" {
                self.tok(i);
                let mut end = i + 1;
                while end < to && !self.is(end, TokenKind::Comma) && self.join(end).is_none() && self.word(end) != "ON"
                {
                    end = self.step(end);
                }
                self.on(i + 1, end.min(to), current);
                i = end.min(to);
            } else if self.is(i, TokenKind::Open) {
                self.brackets(i, current);
                i = self.pair[i] + 1;
            } else {
                self.tok(i);
                i += 1;
            }
        }
    }

    fn on(&mut self, from: usize, to: usize, level: usize) {
        if from >= to {
            return;
        }
        let wrapped = self.is(from, TokenKind::Open) && self.pair[from] + 1 == to;
        let (a, b) = if wrapped { (from + 1, to - 1) } else { (from, to) };
        if self.o.on == On::SameLine || (!wrapped && !self.o.on_brackets) {
            let add = self.o.on_brackets && !wrapped;
            if add {
                self.space();
                self.put("(");
                if self.o.space_brackets {
                    self.space();
                }
                self.gap = if self.o.space_brackets { Gap::Space } else { Gap::None };
                self.first(a, a + 1);
                self.expr(a + 1, b, level + 1, true);
                if self.o.space_brackets {
                    self.space();
                }
                self.put(")");
            } else if wrapped {
                self.tok(from);
                self.expr(a, b, level + 1, true);
                self.tok(b);
            } else {
                self.expr(a, b, level + 1, true);
            }
            return;
        }
        if wrapped {
            self.tok(from);
        } else {
            self.space();
            self.put("(");
        }
        self.line(level + 1);
        self.expr(a, b, level + 1, true);
        self.line(level);
        if wrapped { self.tok(b) } else { self.put(")") }
    }

    /// Writes tokens without the space that would stand before the first.
    fn first(&mut self, i: usize, to: usize) {
        self.comments(i);
        self.put(&self.t[i].text);
        self.toks(i + 1, to);
    }

    fn script(&mut self) {
        // The pieces are found again on the prepared tokens, which are the
        // same ones in the same order.
        let mut text = String::new();
        let code: Vec<Token> = self.t[..self.t.len() - 1]
            .iter()
            .map(|t| {
                let start = text.len();
                text.push_str(if t.word.is_empty() { &t.text } else { &t.word });
                let token = Token { kind: t.kind, start, end: text.len() };
                text.push(' ');
                token
            })
            .collect();
        for (n, piece) in statements(&text, &code, true, self.kind).into_iter().enumerate() {
            if n > 0 {
                self.gap = Gap::Lines(self.o.blank_lines + 1, 0);
                self.level = 0;
            }
            let (from, mut to) = (piece.range.start, piece.range.end);
            let semicolon = self.is(to - 1, TokenKind::Semicolon);
            if semicolon {
                to -= 1;
            }
            self.statement(from, to, piece.verb, 0);
            if semicolon {
                self.gap = Gap::None;
                self.tok(to);
            } else if self.o.add_semicolons {
                self.gap = Gap::None;
                self.put(";");
            }
        }
    }

    fn statement(&mut self, from: usize, to: usize, verb: Verb, level: usize) {
        match verb {
            Verb::Rows => self.query(from, to, level),
            Verb::CreateTable => {
                let mut i = from;
                let mut columns = false;
                while i < to {
                    if self.is(i, TokenKind::Open) && !columns {
                        self.bracket_list(i, level);
                        columns = true;
                        i = self.pair[i] + 1;
                    } else if matches!(self.word(i), "SELECT" | "WITH") && self.word(i - 1) == "AS" {
                        self.line(level);
                        self.query(i, to, level);
                        return;
                    } else {
                        self.tok(i);
                        i += 1;
                    }
                }
            }
            Verb::CreateView => {
                let body = (from..to).find(|&i| matches!(self.word(i), "SELECT" | "WITH" | "VALUES")).unwrap_or(to);
                self.expr(from, body, level, false);
                self.line(level);
                self.query(body, to, level);
            }
            Verb::CreateTrigger => self.trigger(from, to, level),
            _ => self.expr(from, to, level, false),
        }
    }

    fn trigger(&mut self, from: usize, to: usize, level: usize) {
        let begin = (from..to).find(|&i| self.word(i) == "BEGIN");
        let (Some(begin), true) = (begin, self.word(to - 1) == "END") else {
            return self.expr(from, to, level, false);
        };
        self.expr(from, begin, level, false);
        self.line(level);
        self.tok(begin);
        let mut a = begin + 1;
        let mut i = a;
        while i < to - 1 {
            if self.is(i, TokenKind::Semicolon) {
                if i > a {
                    self.line(level + 1);
                    self.query(a, i, level + 1);
                }
                self.gap = Gap::None;
                self.tok(i);
                a = i + 1;
            }
            i = self.step(i);
        }
        if a < to - 1 {
            self.line(level + 1);
            self.query(a, to - 1, level + 1);
        }
        self.line(level);
        self.tok(to - 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sql::minimize::minimize;

    /// The house style, word for word.
    const STYLE: &str = "UPDATE [table] SET
	[column1] = 'value-1',
	[column2] = 'value-2'
WHERE
	[id] = 5

INSERT INTO [table] (
	[column1],
	[column2]
) VALUES (
	'value-1',
	'value-2'
), (
	'value-3',
	'value-4'
)

SELECT
	[table1].[id],
	[table1].[column1],
	[table1].[column2],
	[table2].[column1]
FROM
	[table1]
	INNER JOIN [table2] ON (
		[table2].[id] = [table1].[fkid]
	)
WHERE
	[table1].[id] IN (2, 4, 6)
	AND [table2].[column2] = 'value'";

    fn f(sql: &str) -> String {
        with(sql, &FormatOptions::default())
    }

    fn with(sql: &str, o: &FormatOptions) -> String {
        let out = format(sql, DbKind::Sqlite, o).unwrap_or_else(|e| panic!("{e}\n{sql}"));
        assert_eq!(format(&out, DbKind::Sqlite, o).unwrap(), out, "formatting twice");
        out
    }

    #[test]
    fn house_style() {
        assert_eq!(f(STYLE), STYLE);
        assert_eq!(f(&minimize(STYLE, DbKind::Sqlite).unwrap()), STYLE);
        assert_eq!(f(&STYLE.replace(['\n', '\t'], " ")), STYLE);
        assert_eq!(f(&STYLE.replace('\n', "\r\n").replace('\t', "        ")), STYLE);
        let sloppy = "select table1.id,table1.column1 , table1.column2,table2.column1 from table1 inner join table2 on table2.id=table1.fkid where table1.id in(2,4,6) and table2.column2='value'";
        assert_eq!(f(sloppy), &STYLE[STYLE.find("SELECT").unwrap()..]);
        // The invalid comma of a half-written statement stays where it is.
        assert_eq!(f("update t set a=1, where b=2"), "UPDATE [t] SET\n\t[a] = 1,\nWHERE\n\t[b] = 2");
    }

    #[test]
    fn sql_server() {
        let o = FormatOptions::default();
        let f = |s: &str| format(s, DbKind::SqlServer, &o).unwrap();
        assert_eq!(f(STYLE), STYLE);
        assert_eq!(
            f(
                "select top 10 a from dbo.t with (nolock) where b=@x option (recompile)\ngo\n\nset nocount on declare @x int=1 select @x\nGO 2 -- twice\n"
            ),
            "SELECT TOP 10\n\t[a]\nFROM\n\t[dbo].[t] WITH (nolock)\nWHERE\n\t[b] = @x\nOPTION (recompile)\ngo\n\
             SET nocount ON\n\nDECLARE @x int = 1\n\nSELECT\n\t@x\nGO 2 -- twice"
        );
        let block = "if @a = 1 begin select 1 end";
        assert!(format(block, DbKind::SqlServer, &o).is_err());
        assert_eq!(f(&format!("{block}\nGO\nselect 1")), format!("{block}\nGO\nSELECT\n\t1"));
        assert_eq!(minimize("SELECT\n\t1\nGO\nSELECT 2", DbKind::SqlServer).unwrap(), "SELECT 1\nGO\nSELECT 2");
    }

    #[test]
    fn what_the_example_does_not_cover() {
        assert_eq!(
            f(
                "with a as (select 1 as x), b(y) as (select x from a) select case when x=1 then 'a' else 'b' end as z, count(*) from b left outer join a on (b.y=a.x and a.x<>-1) where (x=1 or x=2) and y between 1 and 2 and exists(select 1 from a) group by z having count(*)>1 order by z desc limit 10 offset 5"
            ),
            "WITH [a] AS (
	SELECT
		1 AS [x]
), [b] ([y]) AS (
	SELECT
		[x]
	FROM
		[a]
)
SELECT
	CASE
		WHEN [x] = 1 THEN 'a'
		ELSE 'b'
	END AS [z],
	COUNT(*)
FROM
	[b]
	LEFT OUTER JOIN [a] ON (
		[b].[y] = [a].[x]
		AND [a].[x] <> -1
	)
WHERE
	(
		[x] = 1
		OR [x] = 2
	)
	AND [y] BETWEEN 1 AND 2
	AND EXISTS (
		SELECT
			1
		FROM
			[a]
	)
GROUP BY
	[z]
HAVING
	COUNT(*) > 1
ORDER BY
	[z] DESC
LIMIT 10 OFFSET 5"
        );
        assert_eq!(
            f("select 1 union all select 2; delete from t where a=1;"),
            "SELECT\n\t1\nUNION ALL\nSELECT\n\t2;\n\nDELETE FROM [t]\nWHERE\n\t[a] = 1;"
        );
        assert_eq!(
            f("insert into t select * from u on conflict (a) do update set a=excluded.a, b=2"),
            "INSERT INTO [t]\nSELECT\n\t*\nFROM\n\t[u]\nON CONFLICT ([a]) DO UPDATE SET\n\t[a] = [excluded].[a],\n\t[b] = 2"
        );
    }

    #[test]
    fn definitions() {
        assert_eq!(
            f(
                "create table if not exists t(id integer primary key, name varchar(20) not null default 'x', check(id>0)) strict"
            ),
            "CREATE TABLE IF NOT EXISTS [t] (\n\t[id] integer PRIMARY KEY,\n\t[name] varchar(20) NOT NULL DEFAULT 'x',\n\tCHECK ([id] > 0)\n) STRICT"
        );
        assert_eq!(
            f("create trigger g after insert on t begin update t set a=1; delete from u where b=new.b; end; select 1"),
            "CREATE TRIGGER [g] AFTER INSERT ON [t]\nBEGIN\n\tUPDATE [t] SET\n\t\t[a] = 1;\n\tDELETE FROM [u]\n\tWHERE\n\t\t[b] = [new].[b];\nEND;\n\nSELECT\n\t1"
        );
        assert_eq!(f("create view v as select 1"), "CREATE VIEW [v] AS\nSELECT\n\t1");
        assert_eq!(f("pragma table_info(t)"), "pragma TABLE_INFO(t)".replace("pragma", "PRAGMA"));
    }

    #[test]
    fn comments_stay() {
        let sql = "-- head\nselect a, -- first\n  /* second */ b\n  -- before from\nfrom t -- tail\n-- end";
        assert_eq!(
            f(sql),
            "-- head\nSELECT\n\t[a], -- first\n\t/* second */\n\t[b]\n-- before from\nFROM\n\t[t] -- tail\n-- end"
        );
    }

    #[test]
    fn options() {
        let d = FormatOptions::default;
        let sql = "select a, b from t join u on t.x=u.x and 1=1 where a=1 and b=2";
        let o = FormatOptions {
            commas: Commas::Before,
            joins: Joins::LevelWithFrom,
            logic: Logic::LineEnd,
            quotes: Quotes::No,
            ..d()
        };
        assert_eq!(
            with(sql, &o),
            "SELECT\n\ta\n\t, b\nFROM\n\tt\nJOIN u ON (\n\tt.x = u.x AND\n\t1 = 1\n)\nWHERE\n\ta = 1 AND\n\tb = 2"
        );
        let o = FormatOptions {
            clauses: Clause::SameLine,
            columns: List::Filled,
            on: On::SameLine,
            on_brackets: false,
            logic: Logic::NoBreak,
            indent: Indent::Two,
            keywords: Case::Lower,
            names: Case::Upper,
            quotes: Quotes::Keep,
            space_operators: false,
            space_commas: false,
            add_semicolons: true,
            ..d()
        };
        assert_eq!(with(sql, &o), "select A,B\nfrom T\n  join U on T.X=U.X and 1=1\nwhere A=1 and B=2;");
        let o = FormatOptions { insert_rows: Rows::EachRow, set_own_line: true, blank_lines: 0, ..d() };
        assert_eq!(
            with("insert into t(a,b) values(1,2),(3,4) update t set a=1", &o),
            "INSERT INTO [t] ([a], [b]) VALUES\n\t(1, 2),\n\t(3, 4)\nUPDATE [t]\nSET\n\t[a] = 1"
        );
        let o = FormatOptions { functions: Case::Lower, arguments: List::EachOnLine, space_brackets: true, ..d() };
        assert_eq!(with("select COALESCE(a,1), F(x)", &o), "SELECT\n\tcoalesce(\n\t\t[a],\n\t\t1\n\t),\n\tf( [x] )");
        assert_eq!(
            with("select a from t join u on a=b", &FormatOptions { on: On::SameLine, ..d() }),
            "SELECT\n\t[a]\nFROM\n\t[t]\n\tINNER".replace("INNER", "JOIN [u] ON ([a] = [b])")
        );
    }

    #[test]
    fn every_choice_is_safe() {
        let sql = format!(
            "{STYLE};\nselect -a, - -b, x'00', \"q\", `w` from t, u natural join v where a not in (select 1) and not (b or c); create table x(a, b text); vacuum"
        );
        let d = FormatOptions::default;
        let mut all = vec![d()];
        all.extend(Indent::ALL.iter().map(|&indent| FormatOptions { indent, ..d() }));
        all.extend(Clause::ALL.iter().map(|&clauses| FormatOptions { clauses, ..d() }));
        all.extend(
            List::ALL
                .iter()
                .flat_map(|&l| [FormatOptions { columns: l, ..d() }, FormatOptions { arguments: l, ..d() }]),
        );
        all.extend(
            Logic::ALL.iter().flat_map(|&logic| {
                On::ALL.iter().map(move |&on| FormatOptions { logic, on, on_brackets: false, ..d() })
            }),
        );
        all.extend(Case::ALL.iter().flat_map(|&c| {
            Quotes::ALL.iter().map(move |&quotes| FormatOptions { names: c, keywords: c, functions: c, quotes, ..d() })
        }));
        all.push(FormatOptions { space_operators: false, space_commas: false, max_width: 10, ..d() });
        for o in all {
            with(&sql, &o);
        }
    }

    #[test]
    fn quotes_keep_the_meaning() {
        let o = |quotes| FormatOptions { quotes, clauses: Clause::SameLine, ..Default::default() };
        let go = |sql, kind, q| format(sql, kind, &o(q)).unwrap();
        assert_eq!(
            go("select [order], [a b], [x], \"y\"", DbKind::Sqlite, Quotes::No),
            "SELECT [order],\n\t[a b],\n\tx,\n\t\"y\""
        );
        assert_eq!(
            go("select Foo, \"Bar\", \"baz\"", DbKind::Postgres, Quotes::Yes),
            "SELECT \"foo\",\n\t\"Bar\",\n\t\"baz\""
        );
        assert_eq!(go("select \"Bar\", \"baz\"", DbKind::Postgres, Quotes::No), "SELECT \"Bar\",\n\tbaz");
        assert_eq!(go("select getdate(), @x", DbKind::SqlServer, Quotes::Yes), "SELECT GETDATE(),\n\t@x");
    }

    #[test]
    fn broken_text_is_left_alone() {
        assert!(format("select (1", DbKind::Sqlite, &FormatOptions::default()).is_err());
        assert!(format("select 1)", DbKind::Sqlite, &FormatOptions::default()).is_err());
        assert_eq!(f("  "), "  ");
        for odd in [
            "select",
            "from",
            "case when",
            "insert into",
            "with",
            "select case",
            "end",
            "on",
            "select a from b join c on",
            ", ,",
            "values",
            "create trigger begin",
            "select 'abc",
        ] {
            let _ = format(odd, DbKind::Sqlite, &FormatOptions::default());
        }
    }

    #[test]
    fn oracle() {
        let o = FormatOptions::default();
        let f = |s: &str| format(s, DbKind::Oracle, &o).unwrap();
        for word in ["sysdate", "systimestamp", "rownum", "rowid", "level", "user", "s.nextval"] {
            let sql = f(&format!("select {word}, a.name from t a where a.id = :1"));
            assert!(!sql.contains(&format!("\"{}\"", word.trim_start_matches("s.").to_uppercase())), "{sql}");
        }
        let out = f("select e.name from emp e where e.boss = 5 and hired > sysdate - 1\n/\nselect 1 from dual");
        assert!(out.contains("\n/\n"), "{out}");
        assert_eq!(f(&out), out);
        assert!(format("begin null; end;", DbKind::Oracle, &o).is_err());
        assert_eq!(
            minimize("BEGIN\n\tx; -- y\nEND;\n/\nSELECT /*+ FULL(t) */ 1\nFROM t", DbKind::Oracle).unwrap(),
            "BEGIN x; END;\n/\nSELECT /*+ FULL(t) */ 1 FROM t"
        );
    }
}
