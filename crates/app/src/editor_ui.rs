//! The SQL editor of the active tab: a query, or the SQL of a view.

use crate::state::*;
use crate::*;
use dbm_core::editor::{Editor, Motion};
use dbm_core::sql::token::{Token, tokenize};
use dbm_core::sql::{format::format, minimize::minimize};
use slint::{ModelRc, VecModel};
use std::ops::Range;
use std::time::Instant;

#[derive(Default)]
struct Colours {
    version: Option<u64>,
    spans: Vec<(Range<usize>, i32)>,
    columns: usize,
}

/// The text of an editor and what is seen of it.
pub struct Pane {
    pub editor: Editor,
    first_line: usize,
    first_column: usize,
    colours: Colours,
    /// Byte of the last error, while the text is as it was.
    pub error_at: Option<(usize, u64)>,
    /// Can only be read.
    pub locked: bool,
}

/// Cell size and visible part of the editor, the same for every tab.
#[derive(Clone, Copy)]
struct View {
    lines: usize,
    columns: usize,
}

thread_local! {
    static VIEW: std::cell::Cell<View> = const { std::cell::Cell::new(View { lines: 10, columns: 80 }) };
    /// Time, place and number of quick clicks at the same place.
    static CLICKS: std::cell::Cell<Option<(Instant, usize, u32)>> = const { std::cell::Cell::new(None) };
}

impl Pane {
    pub fn new(sql: &str) -> Pane {
        Pane {
            editor: Editor::new(sql),
            first_line: 0,
            first_column: 0,
            colours: Colours::default(),
            error_at: None,
            locked: false,
        }
    }

    /// Another kind of database may colour the text differently.
    pub fn recolour(&mut self) {
        self.colours.version = None;
    }

    fn clamp(&mut self) {
        let v = VIEW.get();
        self.first_line = self.first_line.min(self.editor.line_count().saturating_sub(v.lines.max(1)));
        self.first_column = self.first_column.min((self.colours.columns + 4).saturating_sub(v.columns));
    }

    pub fn show_cursor(&mut self) {
        let v = VIEW.get();
        let (line, col) = self.editor.place(self.editor.cursor());
        self.first_line = self.first_line.min(line).max((line + 1).saturating_sub(v.lines));
        if col < self.first_column {
            self.first_column = col.saturating_sub(4);
        } else if col >= self.first_column + v.columns {
            self.first_column = col + 4 - v.columns.min(col);
        }
    }

    /// What Run, Format and Minimize work on.
    pub fn part(&self) -> Range<usize> {
        let s = self.editor.selection();
        if self.editor.text()[s.clone()].trim().is_empty() { 0..self.editor.text().len() } else { s }
    }
}

/// Draws the editor of the active tab.
pub fn draw(a: &mut App) {
    let Some(tab) = a.current() else { return };
    let on_query = matches!(tab.page, Page::Query(_));
    let conn = tab.conn.clone();
    let kind = a.kind(&conn);
    let ui = a.ui();
    let state = ui.global::<EditorState>();
    let Some(p) = pane(a) else { return };
    if p.colours.version != Some(p.editor.version) {
        p.colours = Colours {
            version: Some(p.editor.version),
            spans: code::colours(p.editor.text(), kind),
            columns: p.editor.columns(0..p.editor.line_count()),
        };
    }
    p.clamp();
    let v = VIEW.get();
    let count = p.editor.line_count();
    let visible = p.first_line..(p.first_line + v.lines + 1).min(count);
    let lines = code::lines(&p.editor, &p.colours.spans, visible.clone(), true);
    state.set_lines(ModelRc::new(VecModel::from(lines)));
    state.set_marks(ModelRc::new(VecModel::from(code::marks(&p.editor, visible.clone()))));
    let (line, column) = p.editor.place(p.editor.cursor());
    state.set_cursor_line(if visible.contains(&line) { (line - p.first_line) as i32 } else { -1 });
    state.set_cursor_column(column as i32);
    state.set_first_line(p.first_line as i32);
    state.set_line_count(count as i32);
    state.set_page_lines(v.lines as i32);
    state.set_first_column(p.first_column as i32);
    state.set_column_count(p.colours.columns as i32 + 4);
    state.set_page_columns(v.columns as i32);
    state.set_gutter(count.max(10).ilog10() as i32 + 5);
    state.set_has_selection(!p.editor.selection().is_empty());
    state.set_can_undo(p.editor.can_undo() && !p.locked);
    state.set_locked(p.locked);
    state.set_can_run(on_query);
    let error = p.error_at.filter(|e| e.1 == p.editor.version).map(|e| p.editor.line_at(e.0));
    state.set_error_line(error.filter(|l| visible.contains(l)).map_or(-1, |l| (l - p.first_line) as i32));
    if !on_query {
        structure_ui::touched(a);
    }
}

fn pane(a: &mut App) -> Option<&mut Pane> {
    match &mut a.current()?.page {
        Page::Query(p) => Some(&mut p.pane),
        Page::Structure(s) => Some(&mut s.pane),
        Page::Table(_) => None,
    }
}

// --- Editor input ------------------------------------------------------------------

pub fn resized(a: &mut App, cell: f32, line: f32, width: f32, height: f32) {
    if cell > 0.0 && line > 0.0 {
        VIEW.set(View { lines: ((height / line) as usize).max(1), columns: ((width / cell) as usize).max(1) });
        draw(a);
    }
}

pub fn scroll(a: &mut App, to: impl FnOnce(usize, usize) -> (usize, usize)) {
    if let Some(p) = pane(a) {
        (p.first_line, p.first_column) = to(p.first_line, p.first_column);
        draw(a);
    }
}

pub fn pointer(a: &mut App, what: &str, column: f32, line: i32, shift: bool) {
    let Some(p) = pane(a) else { return };
    let line = (p.first_line as i64 + i64::from(line)).clamp(0, p.editor.line_count() as i64 - 1) as usize;
    let at = p.editor.offset(line, column);
    match what {
        "move" => {
            p.editor.move_to(at, true);
            p.show_cursor();
        }
        "right" => {
            if !p.editor.selection().contains(&at) {
                p.editor.move_to(at, false);
            }
        }
        _ => {
            let now = Instant::now();
            let quick = CLICKS.get().filter(|c| now.duration_since(c.0).as_millis() < 400 && c.1 == at);
            let n = quick.map_or(1, |c| c.2 % 3 + 1);
            CLICKS.set(Some((now, at, n)));
            match n {
                1 => p.editor.move_to(at, shift),
                2 => p.editor.select(p.editor.word_at(at)),
                _ => {
                    let l = p.editor.line(line);
                    p.editor.select(l.start..(l.end + 1).min(p.editor.text().len()));
                }
            }
        }
    }
    draw(a);
}

pub fn key(a: &mut App, text: &str, control: bool, shift: bool, alt: bool) -> bool {
    use slint::platform::Key;
    let Some(c) = text.chars().next() else { return false };
    let is = |k: Key| c == char::from(k);
    if control && !alt {
        let action = match c.to_ascii_lowercase() {
            'c' => "copy",
            'x' => "cut",
            'v' => "paste",
            'a' => "all",
            'z' if shift => "redo",
            'z' => "undo",
            'y' => "redo",
            '/' | '#' => "comment",
            '\n' => "run",
            _ => "",
        };
        if !action.is_empty() {
            self::action(a, action);
            return true;
        }
    }
    let page = VIEW.get().lines.saturating_sub(1).max(1);
    let Some(p) = pane(a) else { return false };
    let e = &mut p.editor;
    let motion = if is(Key::LeftArrow) {
        Some(if control { Motion::WordLeft } else { Motion::Left })
    } else if is(Key::RightArrow) {
        Some(if control { Motion::WordRight } else { Motion::Right })
    } else if is(Key::UpArrow) && control {
        p.first_line = p.first_line.saturating_sub(1);
        draw(a);
        return true;
    } else if is(Key::DownArrow) && control {
        p.first_line += 1;
        draw(a);
        return true;
    } else if is(Key::UpArrow) {
        Some(Motion::Up(1))
    } else if is(Key::DownArrow) {
        Some(Motion::Down(1))
    } else if is(Key::PageUp) && !control {
        Some(Motion::Up(page))
    } else if is(Key::PageDown) && !control {
        Some(Motion::Down(page))
    } else if is(Key::Home) {
        Some(if control { Motion::Start } else { Motion::LineStart })
    } else if is(Key::End) {
        Some(if control { Motion::End } else { Motion::LineEnd })
    } else {
        None
    };
    if let Some(m) = motion {
        e.go(m, shift);
    } else if p.locked {
        return false;
    } else if is(Key::Backspace) {
        e.delete(if control { Motion::WordLeft } else { Motion::Left });
    } else if is(Key::Delete) {
        e.delete(if control { Motion::WordRight } else { Motion::Right });
    } else if is(Key::Backtab) || (is(Key::Tab) && shift) {
        e.outdent();
    } else if is(Key::Tab) && !control {
        e.indent();
    } else if c == '\n' && !alt {
        e.new_line();
    } else if control || alt || c.is_control() || ('\u{e000}'..='\u{f8ff}').contains(&c) {
        return false;
    } else {
        e.insert(text);
    }
    p.show_cursor();
    draw(a);
    true
}

pub fn action(a: &mut App, what: &str) {
    let locked = pane(a).is_none_or(|p| p.locked);
    let what = match what {
        "cut" if locked => "copy",
        "paste" | "undo" | "redo" | "comment" if locked => return,
        _ => what,
    };
    match what {
        "run" => return query_ui::run(a),
        "format" => return rewrite(a, true),
        "minimize" => return rewrite(a, false),
        "paste" => {
            if let Some(t) = a.paste()
                && let Some(p) = pane(a)
            {
                p.editor.insert(&t);
            }
        }
        "copy" | "cut" => {
            let Some(p) = pane(a) else { return };
            if p.editor.selection().is_empty() {
                // Without a selection: the whole line.
                let l = p.editor.line(p.editor.line_at(p.editor.cursor()));
                p.editor.select(l.start..(l.end + 1).min(p.editor.text().len()));
            }
            let text = p.editor.selected().to_string();
            if what == "cut" {
                p.editor.insert("");
            }
            if !text.is_empty() {
                a.copy(text.replace('\n', if cfg!(windows) { "\r\n" } else { "\n" }));
            }
        }
        _ => {
            let Some(p) = pane(a) else { return };
            match what {
                "all" => p.editor.select_all(),
                "undo" => p.editor.undo(),
                "redo" => p.editor.redo(),
                "comment" => p.editor.toggle_comment(),
                _ => {}
            }
        }
    }
    if let Some(p) = pane(a)
        && what != "all"
    {
        p.show_cursor();
    }
    draw(a);
}

/// Formats or minimizes the selection or everything.
pub fn rewrite(a: &mut App, pretty: bool) {
    let Some(conn) = a.current().map(|t| t.conn.clone()) else { return };
    let kind = a.kind(&conn);
    let options = a.settings.format.clone();
    let Some(p) = pane(a).filter(|p| !p.locked) else { return };
    let part = p.part();
    let whole = part.len() == p.editor.text().len();
    let old = p.editor.text()[part.clone()].to_string();
    let new = match if pretty { format(&old, kind, &options) } else { minimize(&old, kind) } {
        Ok(new) => new,
        Err(why) => return a.notice(why.to_string(), true),
    };
    if new == old {
        return;
    }
    // The cursor stays after the same word.
    let ends = |sql: &str| -> Vec<usize> {
        tokenize(sql, kind).iter().filter(|t: &&Token| t.is_code()).map(|t| t.end).collect()
    };
    let cursor = p.editor.cursor().saturating_sub(part.start);
    let before = ends(&old).iter().filter(|e| **e <= cursor).count();
    let place = before.checked_sub(1).and_then(|n| ends(&new).get(n).copied()).unwrap_or(0);
    p.editor.replace(part.clone(), &new);
    if whole {
        p.editor.move_to(part.start + place, false);
    } else {
        p.editor.select(part.start..part.start + new.len());
    }
    p.show_cursor();
    draw(a);
    tabs::focus(a);
}
