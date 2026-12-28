//! What the grid shows: which rows and columns are visible, the selection,
//! and for tables the pages read so far and the changes not saved yet.

use crate::{GridCell, GridCol, GridRow};
use dbm_core::Value;
use dbm_core::edits::{Edits, NewRow, Origin, Row, RowKey};
use dbm_core::query::TableQuery;
use dbm_core::value::Affinity;
use slint::{Model, ModelRc, VecModel};
use std::collections::HashMap;
use std::ops::RangeInclusive;
use std::rc::Rc;

pub const ROW_HEIGHT: f32 = 25.0;
pub const PAGE: u64 = 500;
/// Pages kept in memory.
const KEEP: usize = 60;

pub struct Column {
    pub name: String,
    pub detail: String,
    pub width: f32,
    pub key: bool,
    pub affinity: Affinity,
    pub generated: bool,
    /// What a new row gets when nothing is entered.
    pub default: String,
}

pub struct TableRows {
    pub query: TableQuery,
    pages: HashMap<u64, Vec<Row>>,
    /// Counted in the background; until then the rows known so far.
    pub total: Option<u64>,
    known: u64,
    /// Answers for an older query are ignored.
    pub generation: u64,
    pub fetching: bool,
    pub edits: Edits,
    pub conflict: Option<Origin>,
    pub read_only: Option<String>,
}

pub enum Source {
    Table(Box<TableRows>),
    Rows(Vec<Vec<Value>>),
}

pub struct Grid {
    pub columns: Vec<Column>,
    pub source: Source,
    pub first: usize,
    pub scroll_x: f32,
    pub width: f32,
    pub height: f32,
    /// Row and column.
    pub cursor: (usize, usize),
    pub anchor: (usize, usize),
    /// Selected by the row numbers: whole rows.
    pub whole_rows: bool,
    pub editing: bool,
    measured: bool,
}

/// A row by where it lives.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum At {
    /// Position in the query's result.
    Stored(u64),
    New(usize),
}

impl TableRows {
    pub fn new(query: TableQuery, read_only: Option<String>) -> Self {
        TableRows {
            query,
            pages: HashMap::new(),
            total: None,
            known: 0,
            generation: 0,
            fetching: false,
            edits: Edits::default(),
            conflict: None,
            read_only,
        }
    }

    pub fn stored(&self) -> u64 {
        self.total.unwrap_or(0).max(self.known)
    }

    fn row(&self, n: u64) -> Option<&Row> {
        self.pages.get(&(n / PAGE))?.get((n % PAGE) as usize)
    }

    pub fn add_page(&mut self, page: u64, rows: Vec<Row>, near: u64) {
        let end = page * PAGE + rows.len() as u64;
        if rows.len() < PAGE as usize && (page == 0 || !rows.is_empty()) {
            // The last page tells the total.
            self.total = Some(end);
            self.known = end;
        } else {
            self.known = self.known.max(end);
        }
        if self.pages.len() >= KEEP
            && let Some(&far) = self.pages.keys().max_by_key(|p| p.abs_diff(near))
        {
            self.pages.remove(&far);
        }
        self.pages.insert(page, rows);
    }

    /// Forgets what was read, for a new query or the same one again.
    pub fn restart(&mut self) {
        self.pages.clear();
        self.total = None;
        self.known = 0;
        self.generation += 1;
        self.fetching = false;
        self.conflict = None;
    }
}

fn plain_width(text: &str) -> f32 {
    text.chars().count() as f32 * 7.0
}

impl Grid {
    pub fn new(columns: Vec<Column>, source: Source) -> Self {
        let mut g = Grid {
            columns,
            source,
            first: 0,
            scroll_x: 0.0,
            width: 800.0,
            height: 400.0,
            cursor: (0, 0),
            anchor: (0, 0),
            whole_rows: false,
            editing: false,
            measured: false,
        };
        g.measure();
        g
    }

    pub fn of_result(names: &[String], rows: Vec<Vec<Value>>) -> Self {
        let columns = names
            .iter()
            .map(|n| Column {
                name: n.clone(),
                detail: String::new(),
                width: 0.0,
                key: false,
                affinity: Affinity::None,
                generated: false,
                default: String::new(),
            })
            .collect();
        Grid::new(columns, Source::Rows(rows))
    }

    pub fn table(&self) -> Option<&TableRows> {
        match &self.source {
            Source::Table(t) => Some(t),
            Source::Rows(_) => None,
        }
    }

    pub fn table_mut(&mut self) -> Option<&mut TableRows> {
        match &mut self.source {
            Source::Table(t) => Some(t),
            Source::Rows(_) => None,
        }
    }

    pub fn editable(&self) -> bool {
        self.table().is_some_and(|t| t.read_only.is_none())
    }

    /// Fits the columns to the first rows, once there are some.
    pub fn measure(&mut self) {
        if self.measured {
            return;
        }
        let rows = self.total().min(100);
        self.measured = rows > 0;
        for c in 0..self.columns.len() {
            self.columns[c].width = self.fitting(c, 0..rows, 320.0);
        }
    }

    fn fitting(&self, col: usize, rows: std::ops::Range<usize>, max: f32) -> f32 {
        let c = &self.columns[col];
        let head = plain_width(&c.name) * 1.08 + plain_width(&c.detail) * 0.85 + if c.key { 48.0 } else { 32.0 };
        let cells = rows.filter_map(|r| Some(plain_width(&self.value(r, col)?.to_cell()) + 18.0));
        cells.fold(head, f32::max).clamp(56.0, max.max(56.0))
    }

    pub fn fit(&mut self, col: usize) {
        let visible = self.first..(self.first + self.page_rows() + 1).min(self.total());
        self.columns[col].width = self.fitting(col, visible, 900.0);
    }

    pub fn total(&self) -> usize {
        match &self.source {
            Source::Table(t) => t.stored() as usize + t.edits.new_rows.len(),
            Source::Rows(r) => r.len(),
        }
    }

    pub fn at(&self, row: usize) -> At {
        match &self.source {
            Source::Table(t) if row as u64 >= t.stored() => At::New(row - t.stored() as usize),
            _ => At::Stored(row as u64),
        }
    }

    /// Row `row` as it is stored, with its key.
    pub fn stored_row(&self, row: usize) -> Option<(RowKey, &Row)> {
        let t = self.table()?;
        let At::Stored(n) = self.at(row) else { return None };
        let r = t.row(n)?;
        Some((RowKey::of(&t.query.table, r)?, r))
    }

    /// The value shown in a cell; `None` while it is loading, and for
    /// columns of new rows that get their default.
    pub fn value(&self, row: usize, col: usize) -> Option<&Value> {
        match &self.source {
            Source::Rows(r) => r.get(row)?.get(col),
            Source::Table(t) => match self.at(row) {
                At::New(i) => t.edits.new_rows.get(i)?.get(&col),
                At::Stored(n) => {
                    let r = t.row(n)?;
                    if !t.edits.rows.is_empty()
                        && let Some(e) = RowKey::of(&t.query.table, r).and_then(|k| t.edits.rows.get(&k))
                        && let Some(v) = e.set.get(&col)
                    {
                        return Some(v);
                    }
                    r.values.get(col)
                }
            },
        }
    }

    /// Whole rows that fit into the view.
    pub fn page_rows(&self) -> usize {
        ((self.height / ROW_HEIGHT) as usize).max(1)
    }

    pub fn content_width(&self) -> f32 {
        self.columns.iter().map(|c| c.width).sum()
    }

    fn column_x(&self, col: usize) -> f32 {
        self.columns[..col].iter().map(|c| c.width).sum()
    }

    pub fn clamp(&mut self) {
        // One empty line at the end shows that it is the end.
        let last = (self.total() + 1).saturating_sub(self.page_rows());
        self.first = self.first.min(last);
        self.scroll_x = self.scroll_x.min(self.content_width() - self.width + 14.0).max(0.0);
        let end = (self.total().saturating_sub(1), self.columns.len().saturating_sub(1));
        for p in [&mut self.cursor, &mut self.anchor] {
            *p = (p.0.min(end.0), p.1.min(end.1));
        }
    }

    /// Scrolls so that the cursor is visible.
    pub fn show_cursor(&mut self) {
        let (row, col) = self.cursor;
        let rows = self.page_rows();
        if row < self.first {
            self.first = row;
        } else if row >= self.first + rows {
            self.first = row + 1 - rows;
        }
        if col < self.columns.len() {
            let (x, w) = (self.column_x(col), self.columns[col].width);
            if x < self.scroll_x || w > self.width {
                self.scroll_x = x;
            } else if x + w > self.scroll_x + self.width {
                self.scroll_x = x + w - self.width;
            }
        }
        self.clamp();
    }

    pub fn go(&mut self, row: usize, col: usize, extend: bool) {
        self.cursor = (row, col);
        if !extend {
            self.anchor = self.cursor;
            self.whole_rows = false;
        }
        self.clamp();
    }

    /// The cell at a position of the cell area.
    pub fn hit(&self, x: f32, y: f32) -> (usize, usize) {
        let row = self.first as f32 + (y / ROW_HEIGHT).floor();
        let mut rest = x + self.scroll_x;
        let mut col = 0;
        for (i, c) in self.columns.iter().enumerate() {
            col = i;
            rest -= c.width;
            if rest < 0.0 {
                break;
            }
        }
        (row.max(0.0) as usize, col)
    }

    pub fn selected_rows(&self) -> RangeInclusive<usize> {
        self.cursor.0.min(self.anchor.0)..=self.cursor.0.max(self.anchor.0)
    }

    pub fn selected_columns(&self) -> RangeInclusive<usize> {
        if self.whole_rows {
            0..=self.columns.len().saturating_sub(1)
        } else {
            self.cursor.1.min(self.anchor.1)..=self.cursor.1.max(self.anchor.1)
        }
    }

    /// The first page that is visible but not read yet.
    pub fn missing_page(&self) -> Option<u64> {
        let t = self.table()?;
        let stored = t.stored();
        if stored == 0 && t.total.is_none() {
            return Some(0);
        }
        let first = self.first as u64;
        let last = (first + self.page_rows() as u64 + 20).min(stored);
        if t.total.is_none() && first + self.page_rows() as u64 + 20 >= stored {
            // Not counted yet: look further.
            let next = stored / PAGE;
            if !t.pages.contains_key(&next) {
                return Some(next);
            }
        }
        if first >= stored {
            return None;
        }
        (first / PAGE..=last.saturating_sub(1) / PAGE).find(|p| !t.pages.contains_key(p))
    }

    // --- Changing ------------------------------------------------------------

    /// Why this cell cannot be changed.
    pub fn locked(&self, row: usize, col: usize) -> Option<String> {
        let t = self.table()?;
        if let Some(why) = &t.read_only {
            return Some(why.clone());
        }
        if self.columns.get(col).is_none_or(|c| c.generated) {
            return Some("This column is computed by the database.".into());
        }
        if row >= self.total() {
            return Some("There is no row here.".into());
        }
        if matches!(self.at(row), At::Stored(_)) && self.stored_row(row).is_none() {
            return Some("This row is still loading, or its key is too long to edit it here.".into());
        }
        None
    }

    pub fn set(&mut self, row: usize, col: usize, value: Value) {
        if self.table().is_none() || self.locked(row, col).is_some() {
            return;
        }
        match self.at(row) {
            At::New(i) => {
                if let Some(t) = self.table_mut() {
                    t.edits.new_rows[i].insert(col, value);
                }
            }
            At::Stored(_) => {
                let Some((key, original)) = self.stored_row(row).map(|(k, r)| (k, r.clone())) else { return };
                if let Some(t) = self.table_mut() {
                    t.edits.set(key, &original, col, value);
                }
            }
        }
    }

    /// Text typed into a cell, with the type of its column.
    pub fn parse(&self, row: usize, col: usize, text: &str) -> Value {
        let old = self.stored_row(row).and_then(|(_, r)| r.values.get(col));
        Value::parse(text, self.columns[col].affinity, old)
    }

    pub fn add_row(&mut self, values: NewRow) {
        let Some(t) = self.table_mut() else { return };
        t.edits.new_rows.push(values);
        let row = self.total() - 1;
        // Past a key that the database assigns.
        let col = self.columns.iter().position(|c| !c.generated && !(c.key && c.default != "NULL")).unwrap_or(0);
        self.go(row, col, false);
        self.show_cursor();
    }

    /// A copy of a row, without the key the database assigns.
    pub fn duplicate(&mut self, row: usize) {
        let auto = |c: &Column| c.key && c.affinity == Affinity::Integer;
        let values: NewRow = (0..self.columns.len())
            .filter(|&c| !self.columns[c].generated && !auto(&self.columns[c]))
            .filter_map(|c| Some((c, self.value(row, c)?.clone())))
            .filter(|(_, v)| !matches!(v, Value::Big { .. }))
            .collect();
        self.add_row(values);
    }

    /// Marks the selected rows as deleted, or takes that back when all are.
    pub fn delete_selected(&mut self) {
        let rows: Vec<usize> = self.selected_rows().filter(|&r| r < self.total()).collect();
        let stored: Vec<(RowKey, Row)> =
            rows.iter().filter_map(|&r| self.stored_row(r).map(|(k, r)| (k, r.clone()))).collect();
        let new: Vec<usize> =
            rows.iter().filter_map(|&r| if let At::New(i) = self.at(r) { Some(i) } else { None }).collect();
        let Some(t) = self.table_mut() else { return };
        let all = !stored.is_empty() && stored.iter().all(|(k, _)| t.edits.rows.get(k).is_some_and(|e| e.deleted));
        for (key, row) in stored {
            t.edits.set_deleted(key, &row, !all);
        }
        for i in new.into_iter().rev() {
            t.edits.new_rows.remove(i);
        }
        self.clamp();
    }

    /// Takes back the changes of the selected rows.
    pub fn revert_selected(&mut self) {
        let rows: Vec<usize> = self.selected_rows().filter(|&r| r < self.total()).collect();
        let keys: Vec<RowKey> = rows.iter().filter_map(|&r| Some(self.stored_row(r)?.0)).collect();
        let new: Vec<usize> =
            rows.iter().filter_map(|&r| if let At::New(i) = self.at(r) { Some(i) } else { None }).collect();
        if let Some(t) = self.table_mut() {
            keys.iter().for_each(|k| t.edits.revert(k));
            for i in new.into_iter().rev() {
                t.edits.new_rows.remove(i);
            }
            t.conflict = None;
        }
        self.clamp();
    }

    /// 0 as stored, 1 changed, 2 deleted, 3 new, 4 conflict
    pub fn state(&self, row: usize) -> i32 {
        let Some(t) = self.table() else { return 0 };
        match self.at(row) {
            At::New(i) if t.conflict == Some(Origin::New(i)) => 4,
            At::New(_) => 3,
            At::Stored(_) if t.edits.rows.is_empty() => 0,
            At::Stored(_) => {
                let Some((key, _)) = self.stored_row(row) else { return 0 };
                match t.edits.rows.get(&key) {
                    None => 0,
                    Some(_) if t.conflict == Some(Origin::Row(key)) => 4,
                    Some(e) if e.deleted => 2,
                    Some(_) => 1,
                }
            }
        }
    }

    fn changed(&self, row: usize, col: usize) -> bool {
        let (Some(t), Some((key, _))) = (self.table(), self.stored_row(row)) else { return false };
        t.edits.rows.get(&key).is_some_and(|e| e.set.contains_key(&col))
    }

    // --- Drawing -------------------------------------------------------------

    fn visible_columns(&self) -> Vec<(usize, f32)> {
        let mut x = -self.scroll_x;
        let mut out = Vec::new();
        for (i, c) in self.columns.iter().enumerate() {
            if x < self.width && x + c.width > 0.0 {
                out.push((i, x));
            }
            x += c.width;
        }
        out
    }

    pub fn number_width(&self) -> f32 {
        (self.total().max(100).ilog10() + 1) as f32 * 7.0 + 22.0
    }

    pub fn cursor_place(&self) -> Option<(f32, f32, f32)> {
        let (row, col) = self.cursor;
        if self.total() == 0 || col >= self.columns.len() || row < self.first || row > self.first + self.page_rows() {
            return None;
        }
        Some((self.column_x(col) - self.scroll_x, (row - self.first) as f32 * ROW_HEIGHT, self.columns[col].width))
    }

    pub fn draw(&self, filters: &[String], shown: &Shown) {
        let columns = self.visible_columns();
        let sort = self.table().and_then(|t| t.query.sort);
        let cols = columns
            .iter()
            .map(|&(i, x)| GridCol {
                index: i as i32,
                title: self.columns[i].name.as_str().into(),
                detail: self.columns[i].detail.as_str().into(),
                x,
                width: self.columns[i].width,
                sort: sort.filter(|s| s.0 == i).map_or(0, |s| 1 + i32::from(s.1)),
                key: self.columns[i].key,
                filter: filters.get(i).map(|f| f.as_str().into()).unwrap_or_default(),
            })
            .collect();
        sync(&shown.cols, cols);
        let last = (self.first + self.page_rows() + 1).min(self.total());
        let (sel_rows, sel_cols) = (self.selected_rows(), self.selected_columns());
        let several = self.whole_rows || self.cursor != self.anchor;
        let mut rows = Vec::with_capacity(last.saturating_sub(self.first));
        for (line, row) in (self.first..last).enumerate() {
            let state = self.state(row);
            let new = matches!(self.at(row), At::New(_));
            let cells = columns
                .iter()
                .map(|&(c, x)| {
                    let column = &self.columns[c];
                    let (text, kind) = match self.value(row, c) {
                        Some(v) if v.is_null() => ("NULL".to_string(), 2),
                        Some(v) if v.is_blob() => (v.to_cell(), 3),
                        Some(v) => (v.to_cell(), i32::from(v.is_number())),
                        None if new => (column.default.clone(), 4),
                        None => ("…".to_string(), 4),
                    };
                    GridCell {
                        x,
                        width: column.width - 1.0,
                        text: text.into(),
                        kind,
                        changed: state == 1 && self.changed(row, c),
                        selected: several && sel_rows.contains(&row) && sel_cols.contains(&c),
                    }
                })
                .collect();
            rows.push(GridRow {
                number: if new { "*".into() } else { (row + 1).to_string().into() },
                state,
                selected: sel_rows.contains(&row),
                cells: shown.cells(line, cells),
            });
        }
        sync(&shown.rows, rows);
    }
}

/// The models the window is bound to. They are changed in place, so that
/// scrolling only touches what is different.
#[derive(Default)]
pub struct Shown {
    pub cols: Rc<VecModel<GridCol>>,
    pub rows: Rc<VecModel<GridRow>>,
    cells: std::cell::RefCell<Vec<Rc<VecModel<GridCell>>>>,
}

impl Shown {
    fn cells(&self, line: usize, cells: Vec<GridCell>) -> ModelRc<GridCell> {
        let mut pool = self.cells.borrow_mut();
        while pool.len() <= line {
            pool.push(Rc::default());
        }
        sync(&pool[line], cells);
        ModelRc::from(pool[line].clone())
    }
}

/// Makes the model equal to `new`, touching only rows that differ.
pub fn sync<T: Clone + PartialEq + 'static>(model: &VecModel<T>, new: Vec<T>) {
    while model.row_count() > new.len() {
        model.remove(model.row_count() - 1);
    }
    for (i, v) in new.into_iter().enumerate() {
        match model.row_data(i) {
            None => model.push(v),
            Some(old) if old != v => model.set_row_data(i, v),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dbm_core::schema::{ColumnInfo, Identity, ObjectKind, TableInfo};
    use std::sync::Arc;

    fn grid(rows: u64) -> Grid {
        let info = TableInfo {
            kind: ObjectKind::Table,
            schema: None,
            name: "t".into(),
            columns: ["id", "a"].map(|n| ColumnInfo { name: n.into(), ..Default::default() }).into(),
            identity: Identity::Key(vec![0]),
            indexes: vec![],
            foreign_keys: vec![],
            checks: vec![],
            triggers: vec![],
            sql: String::new(),
        };
        let mut t = TableRows::new(TableQuery::all(Arc::new(info)), None);
        t.add_page(0, page(0, rows), 0);
        let col = |name: &str, key| Column {
            name: name.into(),
            detail: String::new(),
            width: 0.0,
            key,
            affinity: Affinity::Integer,
            generated: false,
            default: if key { "automatic" } else { "NULL" }.into(),
        };
        let mut g = Grid::new(vec![col("id", true), col("a", false)], Source::Table(Box::new(t)));
        g.height = 250.0;
        g
    }

    fn page(from: u64, to: u64) -> Vec<Row> {
        (from..to.min(from + PAGE))
            .map(|i| Row { row_id: None, values: vec![Value::Int(i as i64), Value::Null] })
            .collect()
    }

    #[test]
    fn pages_are_read_when_visible() {
        let mut g = grid(100_000);
        assert_eq!((g.total(), g.missing_page()), (500, None));
        g.first = 480;
        assert_eq!(g.missing_page(), Some(1), "not counted yet: reads on");
        g.table_mut().unwrap().total = Some(100_000);
        g.first = 99_995;
        g.clamp();
        assert_eq!(g.first, 99_991);
        assert_eq!(g.missing_page(), Some(199));
        g.table_mut().unwrap().add_page(199, page(99_500, 100_000), 199);
        assert_eq!(g.missing_page(), None);
        assert_eq!(g.value(99_999, 0), Some(&Value::Int(99_999)));
        assert_eq!(g.value(5000, 0), None);
    }

    #[test]
    fn empty_table() {
        let mut g = grid(0);
        assert_eq!((g.total(), g.missing_page()), (0, None));
        g.show_cursor();
        g.delete_selected();
        g.add_row(NewRow::new());
        assert_eq!((g.total(), g.cursor, g.state(0)), (1, (0, 1), 3));
        // A key that has to be typed comes first.
        g.columns[0].default = "NULL".into();
        g.add_row(NewRow::new());
        assert_eq!(g.cursor, (1, 0));
    }

    #[test]
    fn editing_rows() {
        let mut g = grid(3);
        g.set(1, 1, Value::Int(5));
        assert_eq!((g.state(1), g.value(1, 1)), (1, Some(&Value::Int(5))));
        g.set(1, 1, Value::Null);
        assert_eq!(g.state(1), 0, "the old value again");
        g.duplicate(2);
        assert_eq!((g.total(), g.at(3), g.value(3, 0)), (4, At::New(0), None));
        g.go(1, 0, false);
        g.go(3, 1, true);
        g.delete_selected();
        assert_eq!((g.total(), g.state(1), g.state(2)), (3, 2, 2), "the new row is gone");
        g.go(1, 0, false);
        g.go(2, 0, true);
        g.delete_selected();
        assert_eq!((g.state(1), g.state(2)), (0, 0), "taken back");
    }

    #[test]
    fn hits() {
        let mut g = grid(100);
        g.columns[0].width = 60.0;
        g.first = 10;
        assert_eq!(g.hit(59.0, 26.0), (11, 0));
        assert_eq!(g.hit(61.0, 0.0), (10, 1));
        assert_eq!(g.hit(9999.0, -3.0), (9, 1));
    }
}
