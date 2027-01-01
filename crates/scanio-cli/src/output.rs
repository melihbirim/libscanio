//! Rows as CSV, NDJSON or a table, to standard output.

use std::io::{self, Write};

use scanio_core::csv::write_field;
use scanio_core::memory::{reserve_csv, reserve_json};
use scanio_core::{parse_numeric, write_json_string, Error, Result};

use crate::args::OutputFormat;
use crate::{fail, Failure};

/// How many rows a table has if no limit is given.
const TABLE_ROWS: usize = 20;
/// The columns of a table are as wide as the widest value in this many rows.
const MEASURED_ROWS: usize = 100;
/// Longer values are cut off in a table.
const MAX_WIDTH: usize = 40;
const GAP: usize = 2;

/// Buffered standard output.
pub struct Output {
    pending: Vec<u8>,
    lines: Lines,
    header: bool,
    names: Vec<Vec<u8>>,
    max_rows: usize,
    rows: usize,
    started: bool,
    /// Whether there are rows that `max_rows` left out.
    pub more: bool,
    table: Table,
}

/// Rows as CSV or NDJSON.
pub struct Lines {
    format: OutputFormat,
    /// Each column's name in JSON, with the colon.
    keys: Vec<Vec<u8>>,
    /// Which columns are JSON numbers and not strings.
    numbers: Vec<bool>,
}

impl Lines {
    /// Then a row is what [`scanio_core::parallel::write_csv`] writes.
    pub fn is_csv(&self) -> bool {
        self.format == OutputFormat::Csv
    }

    pub fn write<'a>(&self, out: &mut Vec<u8>, fields: impl ExactSizeIterator<Item = &'a [u8]> + Clone) -> Result<()> {
        if self.format == OutputFormat::Csv {
            reserve_csv(out, fields.clone())?;
            write_csv(out, fields);
            return Ok(());
        }
        reserve_json(out, fields.clone(), 0)?;
        out.push(b'{');
        for (i, field) in fields.enumerate() {
            if i > 0 {
                out.push(b',');
            }
            match self.keys.get(i) {
                Some(key) => out.extend(key),
                None => out.extend(format!("\"col{i}\":").bytes()),
            }
            match self.numbers.get(i) {
                Some(true) if field.is_empty() => out.extend(b"null"),
                Some(true) => out.extend(field),
                _ => write_json_string(out, field),
            }
        }
        out.extend(b"}\n");
        Ok(())
    }
}

fn write_csv<'a>(out: &mut Vec<u8>, fields: impl Iterator<Item = &'a [u8]>) {
    for (i, field) in fields.enumerate() {
        if i > 0 {
            out.push(b',');
        }
        write_field(out, field, b',');
    }
    out.push(b'\n');
}

#[derive(Default)]
struct Table {
    /// The space there is, if it is a terminal.
    screen: Option<usize>,
    waiting: Vec<Vec<String>>,
    columns: Vec<TableColumn>,
}

#[derive(Default)]
struct TableColumn {
    width: usize,
    right: bool,
}

impl Output {
    const BUFFER: usize = 64 * 1024;

    pub fn new(format: OutputFormat, header: bool) -> Output {
        Output {
            pending: Vec::with_capacity(Self::BUFFER),
            lines: Lines { format, keys: Vec::new(), numbers: Vec::new() },
            header,
            names: Vec::new(),
            max_rows: if format == OutputFormat::Table { TABLE_ROWS } else { usize::MAX },
            rows: 0,
            started: false,
            more: false,
            table: Table { screen: screen_width(), ..Default::default() },
        }
    }

    /// For text that is not rows.
    pub fn raw(&mut self) -> &mut Vec<u8> {
        &mut self.pending
    }

    /// Also a table has all rows.
    pub fn without_limit(&mut self) {
        self.max_rows = usize::MAX;
    }

    /// The columns of the rows that follow.
    pub fn start(&mut self, names: Vec<Vec<u8>>, numbers: Vec<bool>) {
        if self.header && self.lines.format == OutputFormat::Csv {
            write_csv(&mut self.pending, names.iter().map(Vec::as_slice));
        }
        self.started = true;
        let key = |name: &Vec<u8>| {
            let mut key = Vec::new();
            write_json_string(&mut key, name);
            key.push(b':');
            key
        };
        self.lines.keys = names.iter().map(key).collect();
        self.names = names;
        self.lines.numbers = numbers;
    }

    pub fn set_numbers(&mut self, numbers: Vec<bool>) {
        self.lines.numbers = numbers;
    }

    pub fn is_table(&self) -> bool {
        self.lines.format == OutputFormat::Table
    }

    /// Returns whether to go on.
    pub fn row<'a>(&mut self, fields: impl ExactSizeIterator<Item = &'a [u8]> + Clone) -> std::result::Result<bool, Failure> {
        if self.rows >= self.max_rows {
            self.more = true;
            return Ok(false);
        }
        self.rows += 1;
        self.write_row(fields).map_err(|e: Error| fail(1, format!("scan failed: {e}")))?;
        if self.pending.len() >= Self::BUFFER {
            self.flush()?;
        }
        Ok(true)
    }

    fn write_row<'a>(&mut self, fields: impl ExactSizeIterator<Item = &'a [u8]> + Clone) -> Result<()> {
        match self.lines.format {
            OutputFormat::Csv | OutputFormat::Ndjson => self.lines.write(&mut self.pending, fields)?,
            OutputFormat::Table => {
                self.table.waiting.push(fields.map(cell).collect());
                if !self.table.columns.is_empty() || self.table.waiting.len() == MEASURED_ROWS {
                    self.write_table();
                }
            }
        }
        Ok(())
    }

    fn write_table(&mut self) {
        let rows = std::mem::take(&mut self.table.waiting);
        if self.table.columns.is_empty() {
            let n = rows.iter().map(Vec::len).max().unwrap_or(0).max(self.names.len());
            let names: Vec<String> = (0..n).map(|i| self.names.get(i).map_or_else(|| format!("col{i}"), |n| cell(n))).collect();
            let mut left = self.table.screen.unwrap_or(usize::MAX);
            for (i, name) in names.iter().enumerate() {
                let values = || rows.iter().filter_map(|r| r.get(i)).filter(|v| !v.is_empty());
                let name_width = if self.header { width(name) } else { 0 };
                let column = TableColumn {
                    width: values().map(|v| width(v)).max().unwrap_or(0).max(name_width),
                    right: values().next().is_some() && values().all(|v| parse_numeric(v.as_bytes()).is_some()),
                };
                // At least one column, even if it does not fit.
                if i > 0 && column.width > left {
                    break;
                }
                left = left.saturating_sub(column.width + GAP);
                self.table.columns.push(column);
            }
            if self.header {
                self.table_line(&names);
                let lines: Vec<String> = self.table.columns.iter().map(|c| "-".repeat(c.width)).collect();
                self.table_line(&lines);
            }
        }
        for row in &rows {
            self.table_line(row);
        }
    }

    fn table_line(&mut self, cells: &[String]) {
        let start = self.pending.len();
        for (i, column) in self.table.columns.iter().enumerate() {
            let text = cells.get(i).map_or("", String::as_str);
            let blank = column.width.saturating_sub(width(text));
            let (before, after) = if column.right { (blank, 0) } else { (0, blank) };
            self.pending.extend(std::iter::repeat_n(b' ', before));
            self.pending.extend(text.bytes());
            self.pending.extend(std::iter::repeat_n(b' ', after + GAP));
        }
        let end = self.pending[start..].iter().rposition(|&c| c != b' ').map_or(start, |i| start + i + 1);
        self.pending.truncate(end);
        self.pending.push(b'\n');
    }

    /// Shows the rows so far. The columns of a table keep the width they have now.
    pub fn pause(&mut self) -> std::result::Result<(), Failure> {
        if !self.table.waiting.is_empty() {
            self.write_table();
        }
        self.flush()
    }

    /// After an error, which is what there is to say if this fails too.
    pub fn show_rows(&mut self) {
        if self.started {
            let _ = self.pause();
        }
    }

    pub fn flush(&mut self) -> std::result::Result<(), Failure> {
        let written = write_out(&self.pending);
        // Not written twice if only some of it was.
        self.pending.clear();
        written
    }

    /// For rows that are not in a table and are written with [`write_out`].
    pub fn lines(&self) -> &Lines {
        &self.lines
    }

    /// Writes what is left. Returns what the table leaves out, for a person.
    pub fn finish(&mut self) -> std::result::Result<Option<String>, Failure> {
        if !self.is_table() || !self.started {
            self.flush()?;
            return Ok(None);
        }
        if self.table.columns.is_empty() || !self.table.waiting.is_empty() {
            self.write_table();
        }
        self.flush()?;
        let mut left_out = Vec::new();
        if self.more {
            left_out.push(format!("only the first {} rows", self.rows));
        }
        let hidden = self.names.len().saturating_sub(self.table.columns.len());
        if hidden > 0 {
            left_out.push(format!("{hidden} more columns do not fit"));
        }
        Ok((!left_out.is_empty()).then(|| left_out.join(", ")))
    }
}

pub fn write_out(bytes: &[u8]) -> std::result::Result<(), Failure> {
    let mut stdout = io::stdout().lock();
    stdout.write_all(bytes).and_then(|()| stdout.flush()).map_err(|e| match e.kind() {
        // The reader, such as `head`, has what it wants.
        io::ErrorKind::BrokenPipe => Failure { message: Vec::new(), code: 0 },
        _ => Failure { message: b"error: WriteFailed\n".to_vec(), code: 1 },
    })
}

/// `None` if the output is not a terminal.
#[cfg(not(target_os = "wasi"))]
fn screen_width() -> Option<usize> {
    use std::io::IsTerminal;
    let stdout = io::stdout();
    stdout.is_terminal().then(|| terminal_size::terminal_size_of(stdout).map_or(80, |(w, _)| w.0.into()))
}

/// The browser playground has no terminal.
#[cfg(target_os = "wasi")]
fn screen_width() -> Option<usize> {
    None
}

/// A value on one line, without anything that a terminal would act on.
fn cell(value: &[u8]) -> String {
    // Enough for the longest cell, whatever the length of the value.
    let cut = value.len().min(4 * (MAX_WIDTH + 1));
    let text = String::from_utf8_lossy(&value[..cut]);
    let mut chars = text.chars().map(|c| if c.is_control() || is_direction(c) { ' ' } else { c });
    let mut out: String = chars.by_ref().take(MAX_WIDTH).collect();
    if chars.next().is_some() {
        out.pop();
        out.push('…');
    }
    out
}

/// Characters that change the direction of the text around them.
fn is_direction(c: char) -> bool {
    matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

fn width(text: &str) -> usize {
    text.chars().count()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(screen: Option<usize>, header: bool, names: &[&str], rows: &[&[&str]]) -> (String, Option<String>) {
        let mut out = Output::new(OutputFormat::Table, header);
        out.table.screen = screen;
        out.start(names.iter().map(|n| n.as_bytes().to_vec()).collect(), Vec::new());
        for row in rows {
            if !matches!(out.row(row.iter().map(|f| f.as_bytes())), Ok(true)) {
                break;
            }
        }
        out.write_table();
        let hidden = names.len().saturating_sub(out.table.columns.len());
        (String::from_utf8(out.pending).unwrap(), (hidden > 0).then(|| hidden.to_string()))
    }

    #[test]
    fn tables() {
        let rows: &[&[&str]] = &[&["a", "10"], &["bcd", ""], &["é", "9.5", "x"]];
        let want = "name    n  col2\n----  ---  ----\na      10\nbcd\né     9.5  x\n";
        assert_eq!(table(None, true, &["name", "n"], rows), (want.into(), None));
        assert_eq!(table(None, false, &["name", "n"], &rows[..2]).0, "a    10\nbcd\n");
        assert_eq!(table(None, true, &["a"], &[]).0, "a\n-\n");
    }

    #[test]
    fn a_table_fits_on_the_screen() {
        assert_eq!(table(Some(7), true, &["aaa", "bb", "c"], &[]), ("aaa  bb\n---  --\n".into(), Some("1".into())));
        assert_eq!(table(Some(1), true, &["aaa", "b"], &[]).1, Some("1".into()));
    }

    #[test]
    fn cells_are_safe_to_print() {
        assert_eq!(cell(b"a\x1b[31m\nb\tc"), "a [31m b c");
        assert_eq!(cell("a\u{202e}b".as_bytes()), "a b");
        assert_eq!(cell(&[b'x'; 40]), "x".repeat(40));
        assert_eq!(cell(&[b'x'; 5000]), "x".repeat(39) + "…");
        assert_eq!(width(&cell("é".repeat(5000).as_bytes())), 40);
        assert_eq!(cell(b"\xff"), "\u{fffd}");
    }
}
