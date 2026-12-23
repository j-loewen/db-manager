//! The text behind the SQL editor: cursor, selection, undo. The window only
//! draws it. Positions are byte offsets; columns are cells of a fixed-width
//! font, where a tab goes to the next tab stop and wide characters take two.

use std::ops::Range;
use unicode_width::UnicodeWidthChar;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Motion {
    Left,
    Right,
    WordLeft,
    WordRight,
    Up(usize),
    Down(usize),
    LineStart,
    LineEnd,
    Start,
    End,
}

#[derive(Clone, Debug)]
struct Change {
    at: usize,
    removed: String,
    inserted: String,
    /// Anchor and cursor before the change.
    before: (usize, usize),
    typed: bool,
}

#[derive(Clone, Debug)]
pub struct Editor {
    text: String,
    /// Offset of each line's first byte.
    lines: Vec<usize>,
    cursor: usize,
    anchor: usize,
    /// Column to return to when moving through shorter lines.
    goal: Option<usize>,
    undo: Vec<Change>,
    redo: Vec<Change>,
    pub tab: usize,
    /// Counts changes of the text.
    pub version: u64,
}

fn char_width(c: char, column: usize, tab: usize) -> usize {
    if c == '\t' { tab - column % tab } else { c.width().unwrap_or(1).max(usize::from(c.is_control())) }
}

fn class(c: char) -> u8 {
    if c.is_whitespace() {
        0
    } else if c.is_alphanumeric() || c == '_' {
        1
    } else {
        2
    }
}

/// Part of a line with its first column, as it is drawn.
#[derive(Clone, Debug, PartialEq)]
pub struct Run {
    pub column: usize,
    pub text: String,
}

impl Editor {
    pub fn new(text: &str) -> Self {
        let mut e = Editor {
            text: normal(text),
            lines: Vec::new(),
            cursor: 0,
            anchor: 0,
            goal: None,
            undo: Vec::new(),
            redo: Vec::new(),
            tab: 4,
            version: 0,
        };
        e.index(0);
        e
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    pub fn selection(&self) -> Range<usize> {
        self.cursor.min(self.anchor)..self.cursor.max(self.anchor)
    }

    pub fn selected(&self) -> &str {
        &self.text[self.selection()]
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub fn line_count(&self) -> usize {
        self.lines.len()
    }

    /// Offsets of a line, without its line break.
    pub fn line(&self, n: usize) -> Range<usize> {
        let start = self.lines[n.min(self.lines.len() - 1)];
        let end = self.lines.get(n + 1).map_or(self.text.len(), |next| next - 1);
        start..end
    }

    pub fn line_at(&self, at: usize) -> usize {
        self.lines.partition_point(|&s| s <= at) - 1
    }

    /// Line and column of an offset.
    pub fn place(&self, at: usize) -> (usize, usize) {
        let line = self.line_at(at);
        (line, self.width(self.lines[line]..at))
    }

    fn width(&self, range: Range<usize>) -> usize {
        self.text[range].chars().fold(0, |col, c| col + char_width(c, col, self.tab))
    }

    /// Longest line among these, in columns.
    pub fn columns(&self, lines: Range<usize>) -> usize {
        lines.map(|l| self.width(self.line(l))).max().unwrap_or(0)
    }

    /// The offset nearest to a line and a column (in fractions of a cell).
    pub fn offset(&self, line: usize, column: f32) -> usize {
        let range = self.line(line);
        let mut col = 0;
        for (i, c) in self.text[range.clone()].char_indices() {
            let w = char_width(c, col, self.tab);
            if column < col as f32 + w as f32 / 2.0 {
                return range.start + i;
            }
            col += w;
        }
        range.end
    }

    /// Splits part of a line so that each run can be drawn at its column by
    /// one font: tabs are left out, wide characters stand alone.
    pub fn runs(&self, line: usize, part: Range<usize>) -> Vec<Run> {
        let start = self.line(line).start;
        let mut col = self.width(start..part.start);
        let mut out: Vec<Run> = Vec::new();
        let mut open = false;
        for c in self.text[part].chars() {
            let w = char_width(c, col, self.tab);
            if c == '\t' {
                open = false;
            } else if open && w == 1 && c.is_ascii() {
                if let Some(r) = out.last_mut() {
                    r.text.push(c);
                }
            } else {
                // Other fonts may draw these at another width.
                out.push(Run { column: col, text: c.to_string() });
                open = c.is_ascii();
            }
            col += w;
        }
        out
    }

    // --- Changing ------------------------------------------------------------

    fn index(&mut self, from_line: usize) {
        self.lines.truncate(from_line + 1);
        if self.lines.is_empty() {
            self.lines.push(0);
        }
        let start = self.lines[self.lines.len() - 1];
        self.lines.extend(self.text[start..].match_indices('\n').map(|(i, _)| start + i + 1));
    }

    fn apply(&mut self, at: usize, remove: usize, insert: &str) -> String {
        let line = self.line_at(at);
        let removed = self.text[at..at + remove].to_string();
        self.text.replace_range(at..at + remove, insert);
        self.index(line);
        self.version += 1;
        self.goal = None;
        removed
    }

    fn change(&mut self, range: Range<usize>, insert: &str, typed: bool) {
        if range.is_empty() && insert.is_empty() {
            return;
        }
        let before = (self.anchor, self.cursor);
        let removed = self.apply(range.start, range.len(), insert);
        self.cursor = range.start + insert.len();
        self.anchor = self.cursor;
        self.redo.clear();
        // Letters typed one after another are undone word by word.
        if typed
            && removed.is_empty()
            && let Some(last) = self.undo.last_mut()
            && last.typed
            && last.at + last.inserted.len() == range.start
            && !(insert.starts_with(char::is_whitespace) && !last.inserted.ends_with(char::is_whitespace))
        {
            last.inserted.push_str(insert);
            return;
        }
        self.undo.push(Change { at: range.start, removed, inserted: insert.to_string(), before, typed });
    }

    /// Typed or pasted text, in place of the selection.
    pub fn insert(&mut self, text: &str) {
        let text = normal(text);
        let typed = text.chars().count() == 1 && text != "\n";
        self.change(self.selection(), &text, typed);
    }

    /// Enter: a new line indented like this one.
    pub fn new_line(&mut self) {
        let at = self.selection().start;
        let line = self.line(self.line_at(at));
        let indent: String = self.text[line.start..at].chars().take_while(|c| matches!(c, ' ' | '\t')).collect();
        let deeper = self.text[line.start..at].trim_end().ends_with('(');
        self.insert(&format!("\n{indent}{}", if deeper { "\t" } else { "" }));
    }

    /// Replaces part of the text as one step for undo.
    pub fn replace(&mut self, range: Range<usize>, text: &str) {
        self.change(range, &normal(text), false);
    }

    pub fn delete(&mut self, motion: Motion) {
        if self.selection().is_empty() {
            self.cursor = self.target(motion);
        }
        self.change(self.selection(), "", false);
    }

    pub fn undo(&mut self) {
        if let Some(c) = self.undo.pop() {
            self.apply(c.at, c.inserted.len(), &c.removed);
            (self.anchor, self.cursor) = c.before;
            self.redo.push(c);
        }
    }

    pub fn redo(&mut self) {
        if let Some(c) = self.redo.pop() {
            self.apply(c.at, c.removed.len(), &c.inserted);
            self.cursor = c.at + c.inserted.len();
            self.anchor = self.cursor;
            self.undo.push(c);
        }
    }

    /// The lines the selection touches; not one it only ends at the start of.
    fn touched(&self) -> Range<usize> {
        let s = self.selection();
        let first = self.line_at(s.start);
        let mut last = self.line_at(s.end);
        if last > first && self.lines[last] == s.end {
            last -= 1;
        }
        first..last + 1
    }

    /// Changes whole lines as one step and keeps them selected.
    fn edit_lines(&mut self, f: impl Fn(&str) -> String) {
        let lines = self.touched();
        let range = self.lines[lines.start]..self.line(lines.end - 1).end;
        let single = self.selection().is_empty();
        let old_cursor = self.cursor;
        let new: Vec<String> = lines.map(|l| f(&self.text[self.line(l)])).collect();
        let new = new.join("\n");
        if new == self.text[range.clone()] {
            return;
        }
        let grown = new.len() as isize - range.len() as isize;
        self.change(range.clone(), &new, false);
        if single {
            self.cursor = old_cursor.saturating_add_signed(grown).clamp(range.start, range.start + new.len());
            while !self.text.is_char_boundary(self.cursor) {
                self.cursor -= 1;
            }
            self.anchor = self.cursor;
        } else {
            self.anchor = range.start;
        }
    }

    /// Tab: indents the selected lines, or inserts a tab.
    pub fn indent(&mut self) {
        if self.selected().contains('\n') {
            self.edit_lines(|l| if l.is_empty() { String::new() } else { format!("\t{l}") });
        } else {
            self.insert("\t");
        }
    }

    pub fn outdent(&mut self) {
        let tab = self.tab;
        self.edit_lines(|l| {
            let spaces = l.chars().take(tab).take_while(|c| *c == ' ').count();
            l.strip_prefix('\t').unwrap_or(&l[spaces..]).to_string()
        });
    }

    /// Puts `--` before the lines, or takes it away if all have it.
    pub fn toggle_comment(&mut self) {
        let mut code =
            self.touched().map(|l| self.text[self.line(l)].trim_start()).filter(|l| !l.is_empty()).peekable();
        let remove = code.peek().is_some() && code.all(|l| l.starts_with("--"));
        self.edit_lines(|l| {
            let at = l.len() - l.trim_start().len();
            let (indent, rest) = l.split_at(at);
            if rest.is_empty() {
                l.to_string()
            } else if remove {
                let rest = rest.strip_prefix("--").unwrap_or(rest);
                format!("{indent}{}", rest.strip_prefix(' ').unwrap_or(rest))
            } else {
                format!("{indent}-- {rest}")
            }
        });
    }

    // --- Moving --------------------------------------------------------------

    fn target(&self, motion: Motion) -> usize {
        let at = self.cursor;
        let before = || self.text[..at].chars().next_back();
        let line = self.line_at(at);
        let vertical = |line: usize| {
            let col = self.goal.unwrap_or_else(|| self.place(at).1);
            self.offset(line, col as f32)
        };
        match motion {
            Motion::Left => at - before().map_or(0, char::len_utf8),
            Motion::Right => at + self.text[at..].chars().next().map_or(0, char::len_utf8),
            Motion::WordLeft => {
                let head = self.text[..at].trim_end_matches(|c: char| c.is_whitespace() && c != '\n');
                match head.chars().next_back() {
                    None => 0,
                    // First to the end of the line above.
                    Some('\n') if head.len() < at => head.len(),
                    Some('\n') => head.len() - 1,
                    Some(c) => head.trim_end_matches(|x| class(x) == class(c)).len(),
                }
            }
            Motion::WordRight => {
                let tail = &self.text[at..];
                let Some(c) = tail.chars().next() else { return at };
                let rest =
                    if c == '\n' { &tail[1..] } else { tail.trim_start_matches(|x| class(x) == class(c) && x != '\n') };
                self.text.len() - rest.trim_start_matches([' ', '\t']).len()
            }
            Motion::Up(n) if line == 0 && n > 0 => 0,
            Motion::Up(n) => vertical(line.saturating_sub(n)),
            Motion::Down(n) if line + 1 == self.lines.len() && n > 0 => self.text.len(),
            Motion::Down(n) => vertical((line + n).min(self.lines.len() - 1)),
            Motion::LineStart => {
                let range = self.line(line);
                let text = &self.text[range.clone()];
                let code = range.start + text.len() - text.trim_start().len();
                if at == code { range.start } else { code }
            }
            Motion::LineEnd => self.line(line).end,
            Motion::Start => 0,
            Motion::End => self.text.len(),
        }
    }

    pub fn go(&mut self, motion: Motion, select: bool) {
        let s = self.selection();
        let vertical = matches!(motion, Motion::Up(_) | Motion::Down(_));
        let goal = vertical.then(|| self.goal.unwrap_or_else(|| self.place(self.cursor).1));
        self.cursor = match motion {
            // Without Shift, the arrows leave a selection at its side.
            Motion::Left if !select && !s.is_empty() => s.start,
            Motion::Right if !select && !s.is_empty() => s.end,
            _ => self.target(motion),
        };
        self.goal = goal;
        if !select {
            self.anchor = self.cursor;
        }
        self.stop_typing();
    }

    /// Text typed from here on is undone on its own.
    fn stop_typing(&mut self) {
        if let Some(last) = self.undo.last_mut() {
            last.typed = false;
        }
    }

    pub fn move_to(&mut self, at: usize, select: bool) {
        self.cursor = at.min(self.text.len());
        while !self.text.is_char_boundary(self.cursor) {
            self.cursor -= 1;
        }
        if !select {
            self.anchor = self.cursor;
        }
        self.goal = None;
        self.stop_typing();
    }

    pub fn select(&mut self, range: Range<usize>) {
        self.move_to(range.start, false);
        self.move_to(range.end, true);
    }

    pub fn select_all(&mut self) {
        self.select(0..self.text.len());
    }

    /// The word at an offset (double click).
    pub fn word_at(&self, at: usize) -> Range<usize> {
        let line = self.line(self.line_at(at));
        let c = self.text[at..line.end].chars().next().or_else(|| self.text[line.start..at].chars().next_back());
        let Some(c) = c else { return at..at };
        let start = line.start + self.text[line.start..at].trim_end_matches(|x| class(x) == class(c)).len();
        let end = line.end - self.text[at..line.end].trim_start_matches(|x| class(x) == class(c)).len();
        start..end
    }
}

fn normal(text: &str) -> String {
    if text.contains('\r') { text.replace("\r\n", "\n").replace('\r', "\n") } else { text.to_string() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typing_and_undo() {
        let mut e = Editor::new("");
        for c in "ab cd".chars() {
            e.insert(&c.to_string());
        }
        e.undo();
        assert_eq!(e.text(), "ab");
        e.redo();
        assert_eq!(e.text(), "ab cd");
        e.select_all();
        e.replace(0..5, "x\r\ny");
        assert_eq!((e.text(), e.cursor(), e.line_count()), ("x\ny", 3, 2));
        e.undo();
        assert_eq!((e.text(), e.selected(), e.line_count()), ("ab cd", "ab cd", 1));
        e.undo();
        e.undo();
        e.undo();
        assert_eq!(e.text(), "");
        assert!(!e.can_undo());
    }

    #[test]
    fn moving() {
        let mut e = Editor::new("SELECT größe\n\ta.b\n\nend");
        e.go(Motion::WordRight, false);
        assert_eq!(e.cursor(), 7);
        e.go(Motion::LineEnd, true);
        assert_eq!(e.selected(), "größe");
        e.go(Motion::Down(1), false);
        assert_eq!(e.place(e.cursor()), (1, 7));
        e.go(Motion::Down(1), false);
        assert_eq!(e.place(e.cursor()), (2, 0));
        e.go(Motion::Up(2), false);
        assert_eq!(e.place(e.cursor()), (0, 12), "the column is remembered");
        e.move_to(e.line(1).end, false);
        e.go(Motion::WordLeft, false);
        assert_eq!(e.place(e.cursor()), (1, 6));
        e.go(Motion::LineStart, false);
        assert_eq!(e.place(e.cursor()), (1, 4));
        e.go(Motion::LineStart, false);
        assert_eq!(e.place(e.cursor()), (1, 0));
        e.go(Motion::Left, false);
        assert_eq!(e.place(e.cursor()), (0, 12));
        e.delete(Motion::WordLeft);
        assert_eq!(e.text(), "SELECT \n\ta.b\n\nend");
        assert_eq!(&e.text()[e.word_at(2)], "SELECT");
        e.go(Motion::End, false);
        e.go(Motion::Down(1), false);
        e.go(Motion::Start, false);
        e.go(Motion::Up(1), false);
        assert_eq!(e.cursor(), 0);
    }

    #[test]
    fn columns() {
        let e = Editor::new("\ta\t日x");
        assert_eq!(
            e.runs(0, e.line(0)),
            vec![
                Run { column: 4, text: "a".into() },
                Run { column: 8, text: "日".into() },
                Run { column: 10, text: "x".into() }
            ]
        );
        assert_eq!(e.offset(0, 1.0), 0);
        assert_eq!(e.offset(0, 3.0), 1);
        assert_eq!(e.offset(0, 99.0), e.text().len());
        assert_eq!(e.columns(0..1), 11);
    }

    #[test]
    fn whole_lines() {
        let mut e = Editor::new("a\n\nb\nc");
        e.select(0..5);
        assert_eq!(e.selected(), "a\n\nb\n");
        e.indent();
        assert_eq!(e.text(), "\ta\n\n\tb\nc");
        e.toggle_comment();
        assert_eq!(e.text(), "\t-- a\n\n\t-- b\nc");
        e.toggle_comment();
        e.outdent();
        assert_eq!(e.text(), "a\n\nb\nc");
        e.move_to(0, false);
        e.indent();
        e.insert("f(");
        e.new_line();
        assert_eq!(e.text(), "\tf(\n\t\ta\n\nb\nc");
        while e.can_undo() {
            e.undo();
        }
        assert_eq!(e.text(), "a\n\nb\nc");
    }
}
