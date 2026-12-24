//! Reads the rows of a CSV, JSON or SQL file, as the export writes them and
//! as other programs do.

use crate::export::Format;
use crate::value::unhex;
use serde_json::value::RawValue;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

/// A value as the file holds it. What it becomes depends on the column.
#[derive(Clone, Debug, PartialEq)]
pub enum Cell {
    Null,
    /// Without saying whether it is text or a number.
    Plain(String),
    /// Marked as text.
    Text(String),
    Blob(Vec<u8>),
}

impl Cell {
    fn is_blank(&self) -> bool {
        matches!(self, Cell::Plain(s) | Cell::Text(s) if s.trim().is_empty())
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct FileColumn {
    pub name: String,
    /// Rows without a value.
    pub nulls: u64,
    /// Rows with an empty text.
    pub blanks: u64,
}

struct Source {
    text: String,
    format: Format,
    /// Where the rows begin.
    start: usize,
    separator: u8,
    /// `\` in a text of this SQL is an escape (MySQL).
    backslash: bool,
    names: Vec<String>,
    /// The place of each name, for JSON.
    places: HashMap<String, usize>,
}

/// A file that was read once and has no mistakes in its form.
#[derive(Clone)]
pub struct ImportFile {
    source: Arc<Source>,
    pub columns: Vec<FileColumn>,
    pub count: u64,
    /// How many of them cannot be read, and the first of those.
    pub bad: u64,
    pub first_bad: Option<RowError>,
    /// The first rows, to show them.
    pub first: Vec<Vec<Cell>>,
    /// Numbers have a decimal comma.
    pub comma: bool,
}

impl ImportFile {
    pub fn open(path: &Path) -> Result<ImportFile, String> {
        let bytes = std::fs::read(path).map_err(|e| format!("Reading {} failed: {e}", path.display()))?;
        let extension = path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
        ImportFile::read(decode(bytes), &extension)
    }

    pub fn read(text: String, extension: &str) -> Result<ImportFile, String> {
        let begins = text.trim_start().get(..1).unwrap_or_default();
        let format = match extension {
            "json" | "jsonl" | "ndjson" => Format::Json,
            "sql" => Format::Sql,
            "csv" | "tsv" => Format::Csv,
            _ if matches!(begins, "[" | "{") => Format::Json,
            _ => Format::Csv,
        };
        let mut s = Source {
            text,
            format,
            start: 0,
            separator: b',',
            backslash: false,
            names: Vec::new(),
            places: HashMap::new(),
        };
        match format {
            Format::Csv => s.csv_header()?,
            Format::Json => s.json_names()?,
            Format::Sql => s.sql_names()?,
        }
        if s.names.is_empty() {
            return Err(match format {
                Format::Sql => "The file has no INSERT statement.",
                _ => "The file has no rows.",
            }
            .into());
        }
        let columns = s.names.iter().map(|n| FileColumn { name: n.clone(), ..Default::default() }).collect();
        let comma = format == Format::Csv && s.separator == b';';
        let mut file =
            ImportFile { source: Arc::new(s), columns, count: 0, bad: 0, first_bad: None, first: Vec::new(), comma };
        for row in file.rows() {
            file.count += 1;
            let row = match row {
                Ok(row) => row,
                Err(e) if e.last => return Err(e.to_string()),
                Err(e) => {
                    file.bad += 1;
                    file.first_bad.get_or_insert(e);
                    continue;
                }
            };
            for (c, v) in file.columns.iter_mut().zip(&row) {
                c.nulls += u64::from(*v == Cell::Null);
                c.blanks += u64::from(v.is_blank());
            }
            if file.first.len() < 50 {
                file.first.push(row);
            }
        }
        Ok(file)
    }

    pub fn rows(&self) -> FileRows {
        FileRows { source: self.source.clone(), at: self.source.start, number: 0, more: false }
    }
}

/// A row that cannot be read.
#[derive(Clone, Debug, PartialEq)]
pub struct RowError {
    /// From 1.
    pub number: u64,
    pub message: String,
    /// What comes after it cannot be read either.
    pub last: bool,
}

impl std::fmt::Display for RowError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Row {} of the file: {}", self.number, self.message)
    }
}

/// The rows of a file in order.
pub struct FileRows {
    source: Arc<Source>,
    at: usize,
    number: u64,
    /// SQL: inside the VALUES of a statement.
    more: bool,
}

impl Iterator for FileRows {
    type Item = Result<Vec<Cell>, RowError>;

    fn next(&mut self) -> Option<Self::Item> {
        self.number += 1;
        let s = &self.source;
        let before = self.at;
        let row = match s.format {
            Format::Csv => s.csv_row(&mut self.at),
            Format::Json => s.json_row(&mut self.at),
            Format::Sql => s.sql_row(&mut self.at, &mut self.more),
        };
        // A line of a CSV file with too many or too few values ends as others.
        let last = row.is_err() && !(s.format == Format::Csv && s.csv_record(&mut before.clone()).is_ok());
        if last || matches!(row, Ok(None)) {
            self.at = usize::MAX;
        }
        let number = self.number;
        row.transpose().map(|r| r.map_err(|message| RowError { number, message, last }))
    }
}

/// Text in the usual encodings. What is no UTF-8 is taken as Windows-1252,
/// which Excel writes.
fn decode(bytes: Vec<u8>) -> String {
    let wide = |b: &[u8], unit: fn([u8; 2]) -> u16| {
        String::from_utf16_lossy(&b.as_chunks().0.iter().map(|p| unit(*p)).collect::<Vec<_>>())
    };
    match bytes.as_slice() {
        [0xFF, 0xFE, rest @ ..] => return wide(rest, u16::from_le_bytes),
        [0xFE, 0xFF, rest @ ..] => return wide(rest, u16::from_be_bytes),
        [0xEF, 0xBB, 0xBF, rest @ ..] => return String::from_utf8_lossy(rest).into_owned(),
        _ => {}
    }
    const HIGH: &str = "€\u{81}‚ƒ„…†‡ˆ‰Š‹Œ\u{8d}Ž\u{8f}\u{90}‘’“”•–—˜™š›œ\u{9d}žŸ";
    String::from_utf8(bytes).unwrap_or_else(|e| {
        let high: Vec<char> = HIGH.chars().collect();
        let one = |b: &u8| if (0x80..0xA0).contains(b) { high[usize::from(b - 0x80)] } else { char::from(*b) };
        e.as_bytes().iter().map(one).collect()
    })
}

// --- CSV -----------------------------------------------------------------------

impl Source {
    fn csv_header(&mut self) -> Result<(), String> {
        // Excel's own way to name the separator.
        let line = self.text.lines().next().unwrap_or_default();
        if let Some([separator]) = line.strip_prefix("sep=").map(str::as_bytes) {
            self.separator = *separator;
            let rest = &self.text[line.len()..];
            self.start = self.text.len() - rest.strip_prefix('\r').unwrap_or(rest).len();
            self.start += usize::from(self.text[self.start..].starts_with('\n'));
        } else {
            let mut counts = [(b';', 0), (b',', 0), (b'\t', 0), (b'|', 0)];
            let mut quoted = false;
            for b in line.bytes() {
                quoted ^= b == b'"';
                if let Some(c) = counts.iter_mut().find(|c| c.0 == b && !quoted) {
                    c.1 += 1;
                }
            }
            // The first of those that are there most often.
            let most = counts.iter().map(|c| c.1).max().unwrap_or_default();
            self.separator = counts.iter().find(|c| most > 0 && c.1 == most).map_or(b',', |c| c.0);
        }
        let mut at = self.start;
        let names = self.csv_record(&mut at)?.unwrap_or_default();
        self.names = names
            .into_iter()
            .enumerate()
            .map(|(i, c)| match c {
                Cell::Plain(s) | Cell::Text(s) if !s.trim().is_empty() => s.trim().to_string(),
                _ => format!("Column {}", i + 1),
            })
            .collect();
        self.start = at;
        Ok(())
    }

    /// The fields up to the end of the line; None at the end of the file.
    fn csv_record(&self, at: &mut usize) -> Result<Option<Vec<Cell>>, String> {
        let bytes = self.text.as_bytes();
        if *at >= bytes.len() {
            return Ok(None);
        }
        let mut fields = Vec::with_capacity(self.names.len());
        loop {
            let mut text = String::new();
            let quoted = bytes.get(*at) == Some(&b'"');
            if quoted {
                *at += 1;
                loop {
                    let Some(n) = self.text[*at..].find('"') else {
                        return Err("a quote is opened and never closed.".into());
                    };
                    text.push_str(&self.text[*at..*at + n]);
                    *at += n + 1;
                    if bytes.get(*at) != Some(&b'"') {
                        break;
                    }
                    text.push('"');
                    *at += 1;
                }
            }
            let end = bytes[*at..].iter().position(|b| *b == self.separator || matches!(b, b'\r' | b'\n'));
            let end = end.map_or(bytes.len(), |n| *at + n);
            text.push_str(&self.text[*at..end]);
            *at = end;
            // "" is empty text, nothing at all is NULL.
            fields.push(if text.is_empty() && !quoted { Cell::Null } else { Cell::Plain(text) });
            match bytes.get(*at) {
                Some(b) if *b == self.separator => *at += 1,
                Some(b'\r') if bytes.get(*at + 1) == Some(&b'\n') => *at += 2,
                Some(_) => *at += 1,
                None => {}
            }
            if end >= bytes.len() || bytes[end] != self.separator {
                return Ok(Some(fields));
            }
        }
    }

    fn csv_row(&self, at: &mut usize) -> Result<Option<Vec<Cell>>, String> {
        let wanted = self.names.len();
        loop {
            let Some(mut row) = self.csv_record(at)? else { return Ok(None) };
            // For a single column an empty line is a row with NULL.
            if wanted > 1 && row == [Cell::Null] {
                continue;
            }
            while row.len() > wanted && row.last() == Some(&Cell::Null) {
                row.pop();
            }
            if row.len() != wanted {
                return Err(format!("it has {} values, but the first line names {wanted} columns.", row.len()));
            }
            return Ok(Some(row));
        }
    }
}

// --- JSON ----------------------------------------------------------------------

/// An object with its names in order and its values as they are written.
struct Object<'a>(Vec<(String, &'a RawValue)>);

impl<'de: 'a, 'a> serde::Deserialize<'de> for Object<'a> {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = Vec<(String, &'de RawValue)>;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("an object with the values of a row")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut all = Vec::new();
                while let Some(entry) = map.next_entry()? {
                    all.push(entry);
                }
                Ok(all)
            }
        }
        d.deserialize_map(Visitor).map(Object)
    }
}

impl Source {
    fn json_names(&mut self) -> Result<(), String> {
        let mut at = 0;
        let mut number = 1;
        let (mut names, mut places) = (Vec::new(), HashMap::new());
        while let Some(o) = self.json_object(&mut at).map_err(|e| format!("Row {number} of the file: {e}"))? {
            for (name, _) in o.0 {
                if !places.contains_key(&name) {
                    places.insert(name.clone(), names.len());
                    names.push(name);
                }
            }
            number += 1;
        }
        (self.names, self.places) = (names, places);
        Ok(())
    }

    /// The next object of an array, or of a file with one per line.
    fn json_object(&self, at: &mut usize) -> Result<Option<Object<'_>>, String> {
        let Some(rest) = self.text.get(*at..) else { return Ok(None) };
        let begin = rest.trim_start_matches(|c: char| c.is_whitespace() || c == ',');
        let begin = if *at == 0 { begin.strip_prefix('[').unwrap_or(begin).trim_start() } else { begin };
        *at = self.text.len() - begin.len();
        if begin.is_empty() || begin.starts_with(']') {
            return Ok(None);
        }
        let mut stream = serde_json::Deserializer::from_str(begin).into_iter::<Object>();
        let object = stream.next().transpose().map_err(|e| {
            let what = e.to_string();
            // Its line counts from the row, not from the start of the file.
            format!("it cannot be read: {}.", what.split(" at line").next().unwrap_or(&what))
        })?;
        *at += stream.byte_offset();
        Ok(object)
    }

    fn json_row(&self, at: &mut usize) -> Result<Option<Vec<Cell>>, String> {
        let Some(o) = self.json_object(at)? else { return Ok(None) };
        let mut row = vec![Cell::Null; self.names.len()];
        for (i, (name, raw)) in o.0.into_iter().enumerate() {
            // Mostly all rows have the same order.
            let place = if self.names.get(i) == Some(&name) { Some(i) } else { self.places.get(&name).copied() };
            let Some(place) = place else { continue };
            let raw = raw.get();
            row[place] = match raw.as_bytes().first() {
                Some(b'n') => Cell::Null,
                Some(b'"') => Cell::Text(serde_json::from_str(raw).map_err(|e| e.to_string())?),
                Some(b'{' | b'[') => Cell::Text(raw.into()),
                _ => Cell::Plain(raw.into()),
            };
        }
        Ok(Some(row))
    }
}

// --- SQL -----------------------------------------------------------------------

impl Source {
    fn sql_names(&mut self) -> Result<(), String> {
        let mut at = 0;
        let Some(head) = self.next_insert(&mut at)? else { return Ok(()) };
        self.backslash = head.backtick;
        self.names = match head.columns {
            Some(c) => c,
            None => {
                let first = self.tuple(&mut at).map_err(|e| format!("Row 1 of the file: {e}"))?;
                (1..=first.len()).map(|n| format!("Column {n}")).collect()
            }
        };
        self.places.insert(head.table, 0);
        Ok(())
    }

    fn sql_row(&self, at: &mut usize, more: &mut bool) -> Result<Option<Vec<Cell>>, String> {
        if !*more {
            let Some(head) = self.next_insert(at)? else { return Ok(None) };
            if let Some(first) = self.places.keys().next().filter(|t| **t != head.table) {
                return Err(format!(
                    "it belongs to the table {}, the rows before to {first}. The file may have the rows of one table only.",
                    head.table
                ));
            }
            if head.columns.is_some_and(|c| c != self.names) {
                return Err("its INSERT statement has other columns than the first one.".into());
            }
        }
        let row = self.tuple(at)?;
        if row.len() != self.names.len() {
            return Err(format!("it has {} values for {} columns.", row.len(), self.names.len()));
        }
        self.space(at);
        *more = self.take(at, ",");
        Ok(Some(row))
    }

    fn rest(&self, at: usize) -> &str {
        self.text.get(at..).unwrap_or_default()
    }

    /// Goes past spaces and comments.
    fn space(&self, at: &mut usize) {
        loop {
            let rest = self.rest(*at);
            let next = rest.trim_start_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
            *at += rest.len() - next.len();
            let skip = if next.starts_with("--") {
                next.find('\n').unwrap_or(next.len())
            } else if next.starts_with("/*") {
                next.find("*/").map_or(next.len(), |n| n + 2)
            } else {
                return;
            };
            *at += skip;
        }
    }

    fn take(&self, at: &mut usize, what: &str) -> bool {
        let found = self.rest(*at).starts_with(what);
        *at += if found { what.len() } else { 0 };
        found
    }

    /// The letters, digits and `_` that come next.
    fn word(&self, at: usize) -> &str {
        let rest = self.rest(at);
        &rest[..rest.find(|c: char| !c.is_alphanumeric() && !matches!(c, '_' | '$' | '#')).unwrap_or(rest.len())]
    }

    fn take_word(&self, at: &mut usize, what: &str) -> bool {
        let found = self.word(*at).eq_ignore_ascii_case(what);
        *at += if found { what.len() } else { 0 };
        found
    }

    /// Goes to the first value of the next INSERT.
    fn next_insert(&self, at: &mut usize) -> Result<Option<Head>, String> {
        loop {
            self.space(at);
            if self.rest(*at).is_empty() {
                return Ok(None);
            }
            if self.take(at, ";") {
                continue;
            }
            if self.take_word(at, "INSERT") {
                return self.head(at).map(Some);
            }
            self.skip_statement(at);
        }
    }

    /// Goes past a statement that has no rows, such as SET.
    fn skip_statement(&self, at: &mut usize) {
        loop {
            self.space(at);
            let rest = self.rest(*at);
            let Some(c) = rest.chars().next() else { return };
            let word = self.word(*at);
            let line_start = self.text[..*at].trim_end_matches([' ', '\t']).ends_with(['\n', '\r']);
            match c {
                ';' => return,
                '\'' => *at = self.string(*at, self.backslash).map_or(self.text.len(), |s| s.1),
                _ if line_start && word.eq_ignore_ascii_case("INSERT") => return,
                _ if word.is_empty() => *at += c.len_utf8(),
                _ => {
                    *at += word.len();
                    if word.eq_ignore_ascii_case("GO") {
                        return;
                    }
                }
            }
        }
    }

    fn head(&self, at: &mut usize) -> Result<Head, String> {
        let wrong = |what: &str| format!("an INSERT statement cannot be read: {what}.");
        self.space(at);
        self.take_word(at, "INTO");
        let mut backtick = false;
        let mut table = Vec::new();
        loop {
            let (name, tick) = self.name(at).ok_or_else(|| wrong("the table's name is missing"))?;
            table.push(name);
            backtick |= tick;
            self.space(at);
            if !self.take(at, ".") {
                break;
            }
        }
        let mut columns = None;
        if self.take(at, "(") {
            let mut names = Vec::new();
            loop {
                let (name, tick) = self.name(at).ok_or_else(|| wrong("a column's name is missing"))?;
                names.push(name);
                backtick |= tick;
                self.space(at);
                if self.take(at, ")") {
                    break;
                }
                if !self.take(at, ",") {
                    return Err(wrong("the list of columns is not closed"));
                }
            }
            columns = Some(names);
        }
        self.space(at);
        if self.take_word(at, "OVERRIDING") {
            for w in ["SYSTEM", "USER", "VALUE"] {
                self.space(at);
                self.take_word(at, w);
            }
            self.space(at);
        }
        if !self.take_word(at, "VALUES") {
            return Err(wrong("only INSERT … VALUES can be imported"));
        }
        Ok(Head { table: table.join("."), columns, backtick })
    }

    /// A name, and whether it stands in backticks.
    fn name(&self, at: &mut usize) -> Option<(String, bool)> {
        self.space(at);
        let close = match self.rest(*at).chars().next()? {
            '[' => ']',
            '"' => '"',
            '`' => '`',
            _ => {
                let word = self.word(*at);
                *at += word.len();
                return Some((word.to_string(), false)).filter(|w| !w.0.is_empty());
            }
        };
        *at += 1;
        let mut name = String::new();
        loop {
            let n = self.rest(*at).find(close)?;
            name.push_str(&self.rest(*at)[..n]);
            *at += n + 1;
            if !self.rest(*at).starts_with(close) {
                return Some((name, close == '`'));
            }
            name.push(close);
            *at += 1;
        }
    }

    /// `(1, 'a', NULL)`
    fn tuple(&self, at: &mut usize) -> Result<Vec<Cell>, String> {
        self.space(at);
        if !self.take(at, "(") {
            return Err("its values do not begin with a bracket.".into());
        }
        let mut row = Vec::with_capacity(self.names.len());
        loop {
            row.push(self.expression(at)?);
            self.space(at);
            if self.take(at, ")") {
                return Ok(row);
            }
            if !self.take(at, ",") {
                return Err(self.no_value(*at));
            }
        }
    }

    fn no_value(&self, at: usize) -> String {
        let part: String = self.rest(at).chars().take(30).collect();
        format!("only plain values can be imported, not \"{}\".", part.lines().next().unwrap_or_default().trim())
    }

    /// A value with what may surround it: `CAST(… AS …)`, `…::type`, `… || …`.
    fn expression(&self, at: &mut usize) -> Result<Cell, String> {
        let mut value = self.value(at)?;
        loop {
            self.space(at);
            if self.take(at, "::") {
                self.name(at);
                if self.take(at, "(") {
                    *at += self.rest(*at).find(')').map_or(0, |n| n + 1);
                }
                self.take(at, "[]");
            } else if self.take(at, "||") {
                value = match (value, self.value(at)?) {
                    (Cell::Text(a), Cell::Text(b)) => Cell::Text(a + &b),
                    _ => return Err(self.no_value(*at)),
                };
            } else {
                return Ok(value);
            }
        }
    }

    fn value(&self, at: &mut usize) -> Result<Cell, String> {
        self.space(at);
        let start = *at;
        let wrong = || self.no_value(start);
        let rest = self.rest(start);
        let text = |at: &mut usize, from: usize, backslash: bool| -> Result<String, String> {
            let (s, end) = self.string(from, backslash).ok_or_else(wrong)?;
            *at = end;
            Ok(s)
        };
        if rest.starts_with('\'') {
            return text(at, start, self.backslash).map(Cell::Text);
        }
        if rest.starts_with(|c: char| c.is_ascii_digit() || matches!(c, '-' | '+' | '.')) {
            if let Some(hex) = rest.strip_prefix("0x").or_else(|| rest.strip_prefix("0X")) {
                let hex = &hex[..hex.find(|c: char| !c.is_ascii_hexdigit()).unwrap_or(hex.len())];
                *at += 2 + hex.len();
                return unhex(hex).map(Cell::Blob).ok_or_else(wrong);
            }
            let sign = rest.len() - rest.trim_start_matches(['-', '+']).len();
            if self.word(start + sign).eq_ignore_ascii_case("BINARY_DOUBLE_INFINITY") {
                *at += sign + "BINARY_DOUBLE_INFINITY".len();
                return Ok(Cell::Plain(format!("{}Infinity", &rest[..sign])));
            }
            let mut last = b' ';
            let end = rest.bytes().position(|b| {
                let part = b.is_ascii_digit() || b == b'.' || matches!(b, b'e' | b'E');
                let part = part || (matches!(b, b'-' | b'+') && matches!(last, b' ' | b'e' | b'E'));
                last = b;
                !part
            });
            let number = &rest[..end.unwrap_or(rest.len())];
            *at += number.len();
            // Oracle's mark for a double.
            if matches!(self.word(*at), "d" | "D" | "f" | "F") {
                *at += 1;
            }
            return if number.parse::<f64>().is_ok() { Ok(Cell::Plain(number.into())) } else { Err(wrong()) };
        }
        let word = self.word(start).to_ascii_uppercase();
        let after = start + word.len();
        // Letters right before a text say what it is.
        if self.rest(after).starts_with('\'') {
            return match word.as_str() {
                "N" => text(at, after, self.backslash).map(Cell::Text),
                "E" => text(at, after, true).map(Cell::Text),
                "X" => unhex(&text(at, after, false)?).map(Cell::Blob).ok_or_else(wrong),
                _ => Err(wrong()),
            };
        }
        *at = after;
        let inside = |at: &mut usize| -> Result<Cell, String> {
            self.space(at);
            if !self.take(at, "(") {
                return Err(wrong());
            }
            let v = self.expression(at)?;
            self.space(at);
            Ok(v)
        };
        let done = |at: &mut usize, v: Cell| if self.take(at, ")") { Ok(v) } else { Err(wrong()) };
        match word.as_str() {
            "NULL" => Ok(Cell::Null),
            "TRUE" | "FALSE" => Ok(Cell::Plain(word.to_lowercase())),
            "BINARY_DOUBLE_NAN" => Ok(Cell::Plain("NaN".into())),
            "BINARY_DOUBLE_INFINITY" => Ok(Cell::Plain("Infinity".into())),
            // An introducer of MySQL: _binary 'abc'
            "_BINARY" => {
                self.space(at);
                let from = *at;
                text(at, from, self.backslash).map(|s| Cell::Blob(s.into_bytes()))
            }
            "HEXTORAW" => match inside(at)? {
                Cell::Text(s) => done(at, Cell::Blob(unhex(&s).ok_or_else(wrong)?)),
                _ => Err(wrong()),
            },
            "TO_CLOB" | "TO_NCLOB" => inside(at).and_then(|v| done(at, v)),
            "CAST" => {
                let v = inside(at)?;
                if !self.take_word(at, "AS") {
                    return Err(wrong());
                }
                self.space(at);
                let kind = self.word(*at).to_ascii_uppercase();
                *at += kind.len();
                self.space(at);
                if self.take(at, "(") {
                    *at += self.rest(*at).find(')').map_or(0, |n| n + 1);
                    self.space(at);
                }
                done(
                    at,
                    match v {
                        // Text with a character that SQL text cannot hold.
                        Cell::Blob(b) if kind == "TEXT" => Cell::Text(String::from_utf8_lossy(&b).into_owned()),
                        v => v,
                    },
                )
            }
            _ => Err(wrong()),
        }
    }

    /// The text in quotes at `at`, and where it ends.
    fn string(&self, at: usize, backslash: bool) -> Option<(String, usize)> {
        let rest = self.rest(at + 1);
        let mut out = String::new();
        let mut from = 0;
        loop {
            let n = from + rest[from..].find(|c| c == '\'' || (backslash && c == '\\'))?;
            out.push_str(&rest[from..n]);
            let next = rest[n + 1..].chars().next();
            from = n + 1 + next.map_or(0, char::len_utf8);
            match (rest.as_bytes()[n], next) {
                (b'\'', Some('\'')) => out.push('\''),
                (b'\'', _) => return Some((out, at + 1 + n + 1)),
                (_, None) => return None,
                (_, Some(c)) => out.push(match c {
                    'n' => '\n',
                    'r' => '\r',
                    't' => '\t',
                    'b' => '\u{8}',
                    '0' => '\0',
                    'Z' => '\u{1a}',
                    c => c,
                }),
            }
        }
    }
}

struct Head {
    table: String,
    columns: Option<Vec<String>>,
    backtick: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &str, extension: &str) -> (Vec<String>, Vec<Vec<Cell>>) {
        let f = ImportFile::read(text.into(), extension).unwrap();
        (f.columns.iter().map(|c| c.name.clone()).collect(), f.first)
    }

    fn fails(text: &str, extension: &str) -> String {
        ImportFile::read(text.into(), extension).err().expect("a mistake")
    }

    fn p(s: &str) -> Cell {
        Cell::Plain(s.into())
    }

    fn t(s: &str) -> Cell {
        Cell::Text(s.into())
    }

    #[test]
    fn csv() {
        let (names, rows) = read("a;\"b;c\";\r\n1;\"x \"\"y\"\"\r\nz\";\n;\"\";ü\n\n", "csv");
        assert_eq!(names, ["a", "b;c", "Column 3"]);
        assert_eq!(rows, [[p("1"), p("x \"y\"\r\nz"), Cell::Null], [Cell::Null, p(""), p("ü")]]);
        // Of one column, an empty line is a row.
        assert_eq!(read("a\r\n1\r\n\r\n2", "csv").1, [[p("1")], [Cell::Null], [p("2")]]);
        assert_eq!(read("sep=|\r\na,b|c\r\n1|2", "txt").1, [[p("1"), p("2")]]);
        assert_eq!(read("a\tb\n1\t2,5\t\n", "tsv").1, [[p("1"), p("2,5")]]);
        // A line that does not fit can be left out.
        let f = ImportFile::read("a,b\n1,2\n1,2,3\n3,4\n5\n".into(), "csv").unwrap();
        assert_eq!((f.count, f.bad, f.first.len(), f.rows().count()), (4, 2, 2, 4));
        assert_eq!(
            f.first_bad.unwrap().to_string(),
            "Row 2 of the file: it has 3 values, but the first line names 2 columns."
        );
        assert!(fails("a,b\n1,\"2\n", "csv").contains("never closed"));
        assert!(fails("", "csv").contains("no rows"));
        let f = ImportFile::read("a,b\n,1\n\"\",2\n3,3".into(), "csv").unwrap();
        assert_eq!((f.count, f.columns[0].nulls, f.columns[0].blanks), (3, 1, 1));
        assert_eq!(f.rows().count(), 3);
    }

    #[test]
    fn encodings() {
        assert_eq!(decode(b"\xEF\xBB\xBFa".to_vec()), "a");
        assert_eq!(decode(b"M\xFCller \x80 \x96".to_vec()), "Müller € –");
        assert_eq!(decode(b"\xFF\xFEa\0\xFC\0".to_vec()), "aü");
        assert_eq!(decode("Müller".into()), "Müller");
    }

    #[test]
    fn json() {
        let (names, rows) = read(
            r#"[ {"b": 12345678901234567890.10, "a": "x\"y\n"}, {"a": null, "c": {"d": [1, 2]}, "b": true} ]"#,
            "json",
        );
        assert_eq!(names, ["b", "a", "c"]);
        assert_eq!(rows[0], [p("12345678901234567890.10"), t("x\"y\n"), Cell::Null]);
        assert_eq!(rows[1], [p("true"), Cell::Null, t("{\"d\": [1, 2]}")]);
        // One object per line.
        assert_eq!(read("{\"a\":1}\n{\"a\":2}\n", "txt").1, [[p("1")], [p("2")]]);
        assert!(fails("[{\"a\": 1}, 5]", "json").starts_with("Row 2 of the file"));
        assert!(fails("[{\"a\": 1}, {\"a\": ]", "json").starts_with("Row 2 of the file"));
        assert!(fails("[]", "json").contains("no rows"));
    }

    #[test]
    fn sql() {
        let (names, rows) = read(
            "SET standard_conforming_strings = on;\nINSERT INTO \"s\".\"t\" (\"a\", \"b\"\"c\") VALUES (1, 'it''s \\');\n\
             INSERT INTO \"s\".\"t\" (\"a\", \"b\"\"c\") VALUES (-1.5e+3, NULL), ('\\xFF', '1'::float8);",
            "sql",
        );
        assert_eq!(names, ["a", "b\"c"]);
        assert_eq!(rows, [[p("1"), t("it's \\")], [p("-1.5e+3"), Cell::Null], [t("\\xFF"), t("1")]]);
        // As Management Studio writes it.
        let (names, rows) = read(
            "USE [x]\nGO\nSET IDENTITY_INSERT [dbo].[T] ON \nGO\nINSERT [dbo].[T] ([Id], [D], [B]) VALUES (1, \
             CAST(N'2020-01-02T00:00:00.000' AS DateTime), 0x01FF)\nINSERT [dbo].[T] ([Id], [D], [B]) VALUES (2, \
             CAST(1.50 AS Decimal(18, 2)), NULL)\nGO\nSET IDENTITY_INSERT [dbo].[T] OFF\nGO\n",
            "sql",
        );
        assert_eq!(names, ["Id", "D", "B"]);
        assert_eq!(rows[0], [p("1"), t("2020-01-02T00:00:00.000"), Cell::Blob(vec![1, 255])]);
        assert_eq!(rows[1], [p("2"), p("1.50"), Cell::Null]);
        // MySQL and Oracle.
        let mysql =
            "/*!40000 x */;\n-- a\nINSERT INTO `t` VALUES (1,'a\\'b\\\\\\n',X'FF',_binary 'z'),\n(2,'',9e999,true);";
        assert_eq!(read(mysql, "sql").0, ["Column 1", "Column 2", "Column 3", "Column 4"]);
        assert_eq!(read(mysql, "sql").1[0][1..], [t("a'b\\\n"), Cell::Blob(vec![255]), Cell::Blob(vec![b'z'])]);
        let oracle = "ALTER SESSION SET X = 'a;b';\nINSERT INTO T (A, B, C) VALUES (1.5d, HEXTORAW('00'), TO_CLOB('a') || TO_CLOB('b'));";
        assert_eq!(read(oracle, "sql").1, [[p("1.5"), Cell::Blob(vec![0]), t("ab")]]);
        assert!(fails("INSERT INTO a (x) VALUES (1); INSERT INTO b (x) VALUES (1);", "sql").contains("one table only"));
        assert!(fails("INSERT INTO a (x) VALUES (GETDATE())", "sql").contains("GETDATE()"));
        assert!(fails("INSERT INTO a SELECT 1", "sql").contains("VALUES"));
        assert!(fails("SELECT 1", "sql").contains("no INSERT"));
        assert!(fails("INSERT INTO a (x) VALUES ('", "sql").starts_with("Row 1"));
    }
}
