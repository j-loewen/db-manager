//! SQL text as coloured lines for the window.

use crate::{CodeLine, CodeMark, CodeSpan};
use dbm_core::DbKind;
use dbm_core::editor::Editor;
use dbm_core::sql::token::{Token, TokenKind, tokenize};
use dbm_core::sql::words::{Role, roles};
use slint::{ModelRc, VecModel};
use std::ops::Range;

/// Every piece of the text except spaces, with its colour.
pub fn colours(sql: &str, kind: DbKind) -> Vec<(Range<usize>, i32)> {
    let all = tokenize(sql, kind);
    let code: Vec<Token> = all.iter().copied().filter(Token::is_code).collect();
    let mut roles = roles(sql, &code, kind).into_iter();
    all.iter()
        .filter(|t| t.kind != TokenKind::Space)
        .map(|t| {
            let role = if t.is_code() { roles.next().unwrap_or(Role::Other) } else { Role::Other };
            let colour = match (t.kind, role) {
                (TokenKind::LineComment | TokenKind::BlockComment, _) => 6,
                (TokenKind::String, _) => 4,
                (TokenKind::Number, _) => 5,
                (TokenKind::Param, _) => 8,
                (_, Role::Keyword) => 1,
                (_, Role::Function) => 2,
                (_, Role::Type) => 3,
                (_, Role::Name) => 7,
                _ => 0,
            };
            (t.start..t.end, colour)
        })
        .collect()
}

/// Some lines of the text. `colours` is sorted, so the search starts there.
pub fn lines(e: &Editor, colours: &[(Range<usize>, i32)], which: Range<usize>, numbers: bool) -> Vec<CodeLine> {
    which
        .map(|n| {
            let line = e.line(n);
            let first = colours.partition_point(|c| c.0.end <= line.start);
            let mut spans = Vec::new();
            for (range, kind) in colours[first..].iter().take_while(|c| c.0.start < line.end) {
                let part = range.start.max(line.start)..range.end.min(line.end);
                spans.extend(e.runs(n, part).into_iter().map(|r| CodeSpan {
                    x: r.column as i32,
                    text: r.text.into(),
                    kind: *kind,
                }));
            }
            CodeLine {
                number: if numbers { (n + 1).to_string().into() } else { Default::default() },
                spans: ModelRc::new(VecModel::from(spans)),
            }
        })
        .collect()
}

/// All of a text that is only shown, and its width in columns.
pub fn view(sql: &str, kind: DbKind) -> (ModelRc<CodeLine>, i32) {
    let e = Editor::new(sql);
    if sql.is_empty() {
        return (ModelRc::default(), 0);
    }
    let n = e.line_count().min(5000);
    (ModelRc::new(VecModel::from(lines(&e, &colours(e.text(), kind), 0..n, false))), e.columns(0..n) as i32)
}

/// The selection on the visible lines.
pub fn marks(e: &Editor, visible: Range<usize>) -> Vec<CodeMark> {
    let s = e.selection();
    if s.is_empty() {
        return Vec::new();
    }
    let (from, to) = (e.place(s.start), e.place(s.end));
    (visible.start.max(from.0)..visible.end.min(to.0 + 1))
        .map(|n| {
            let x = if n == from.0 { from.1 } else { 0 };
            // A selected line break shows as one more cell.
            let end = if n == to.0 { to.1 } else { e.place(e.line(n).end).1 + 1 };
            CodeMark { line: (n - visible.start) as i32, x: x as i32, width: (end - x) as i32 }
        })
        .collect()
}
