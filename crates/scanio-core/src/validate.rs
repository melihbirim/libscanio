//! Checking every row against a schema.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::error::{Error, Result};
use crate::import::write_csv_row;
use crate::json::trim;
use crate::json_value::{write_integer, write_json_string, write_json_strings, Json};
use crate::memory::{copy, push, reserve, reserve_csv, reserve_json};
use crate::mistake::Mistake;
use crate::number::parse_numeric;
use crate::parallel;
use crate::query::{Format, Query, QueryOptions};
use crate::row::{OwnedRow, Row};
use crate::where_clause::ColumnNames;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ColumnType {
    #[default]
    Any,
    Integer,
    Float,
    Boolean,
    Datetime,
    String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorKind {
    TooFewFields,
    TooManyFields,
    MissingRequired,
    BadType,
    BelowMin,
    AboveMax,
    TooShort,
    TooLong,
    NotInSet,
    TextAfterQuote,
}

impl ErrorKind {
    /// In the order of [`Report::counts`].
    pub const ALL: [ErrorKind; 10] = [
        ErrorKind::TooFewFields,
        ErrorKind::TooManyFields,
        ErrorKind::MissingRequired,
        ErrorKind::BadType,
        ErrorKind::BelowMin,
        ErrorKind::AboveMax,
        ErrorKind::TooShort,
        ErrorKind::TooLong,
        ErrorKind::NotInSet,
        ErrorKind::TextAfterQuote,
    ];

    pub fn name(self) -> &'static str {
        match self {
            ErrorKind::TooFewFields => "too_few_fields",
            ErrorKind::TooManyFields => "too_many_fields",
            ErrorKind::MissingRequired => "missing_required",
            ErrorKind::BadType => "bad_type",
            ErrorKind::BelowMin => "below_min",
            ErrorKind::AboveMax => "above_max",
            ErrorKind::TooShort => "too_short",
            ErrorKind::TooLong => "too_long",
            ErrorKind::NotInSet => "not_in_set",
            ErrorKind::TextAfterQuote => "text_after_quote",
        }
    }
}

/// One broken rule. `column` is `None` when the row has the wrong number of
/// fields.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RowError {
    pub column: Option<usize>,
    pub kind: ErrorKind,
}

impl RowError {
    pub fn column_name<'a>(&self, header: &'a [Vec<u8>]) -> &'a [u8] {
        self.column.and_then(|c| header.get(c)).map_or(&[], Vec::as_slice)
    }

    pub fn value<'a>(&self, row: Row<'a>) -> &'a [u8] {
        self.column.and_then(|c| row.get(c)).unwrap_or_default()
    }
}

#[derive(Debug, Default)]
enum Allowed {
    #[default]
    Anything,
    List(Vec<Vec<u8>>),
    Set(HashSet<Vec<u8>>),
}

#[derive(Debug, Default)]
struct Rule {
    column: usize,
    column_type: ColumnType,
    required: bool,
    min: Option<f64>,
    max: Option<f64>,
    min_len: Option<usize>,
    max_len: Option<usize>,
    one_of: Allowed,
}

/// `{"column": {"type": "integer", "required": true, "min": 0, ...}, ...}`
fn parse_schema(names: &mut ColumnNames, text: &[u8]) -> Result<Vec<Rule>> {
    let Ok(Json::Object(columns)) = Json::parse(text) else { return Err(Error::BadSchema) };
    columns
        .into_iter()
        .map(|(name, spec)| {
            let column = names.resolve(name.as_bytes())?;
            let Json::Object(spec) = spec else { return Err(Error::BadSchema) };
            let mut rule = Rule { column, ..Default::default() };
            for (key, value) in spec {
                rule.set(&key, value)?;
            }
            Ok(rule)
        })
        .collect()
}

impl Rule {
    fn set(&mut self, key: &str, value: Json) -> Result<()> {
        let number = |v: Json| match v {
            Json::Integer(i) => Ok(i as f64),
            Json::Float(f) => Ok(f),
            Json::BigNumber(s) => s.parse().map_err(|_| Error::BadSchema),
            _ => Err(Error::BadSchema),
        };
        let length = |v: Json| match v {
            Json::Integer(i) => usize::try_from(i).map_err(|_| Error::BadSchema),
            _ => Err(Error::BadSchema),
        };
        match (key, value) {
            ("type", Json::String(s)) => {
                self.column_type = match s.as_str() {
                    "any" => ColumnType::Any,
                    "integer" => ColumnType::Integer,
                    "float" => ColumnType::Float,
                    "boolean" => ColumnType::Boolean,
                    "datetime" => ColumnType::Datetime,
                    "string" => ColumnType::String,
                    _ => return Err(Error::BadSchema),
                }
            }
            ("required", Json::Bool(b)) => self.required = b,
            ("min", v) => self.min = Some(number(v)?),
            ("max", v) => self.max = Some(number(v)?),
            ("min_len", v) => self.min_len = Some(length(v)?),
            ("max_len", v) => self.max_len = Some(length(v)?),
            ("one_of", Json::Array(items)) => {
                let items: Vec<Vec<u8>> = items
                    .into_iter()
                    .map(|v| match v {
                        Json::String(s) => Ok(s.into_bytes()),
                        Json::Integer(i) => Ok(i.to_string().into_bytes()),
                        Json::Float(f) => Ok(f.to_string().into_bytes()),
                        _ => Err(Error::BadSchema),
                    })
                    .collect::<Result<_>>()?;
                self.one_of = match items.len() {
                    0 => Allowed::Anything,
                    1..32 => Allowed::List(items),
                    _ => Allowed::Set(items.into_iter().collect()),
                };
            }
            _ => return Err(Error::BadSchema),
        }
        Ok(())
    }

    /// Reports each rule `value` breaks.
    #[inline]
    fn check(&self, value: &[u8], mut report: impl FnMut(ErrorKind)) {
        if trim(value, b" \t\r\n").is_empty() {
            if self.required {
                report(ErrorKind::MissingRequired);
            }
            return;
        }
        let ranged = self.min.is_some() || self.max.is_some();
        let number = if ranged || self.column_type == ColumnType::Float {
            parse_numeric(trim(value, b" \t"))
        } else {
            None
        };
        let type_ok = match self.column_type {
            ColumnType::Any | ColumnType::String => true,
            ColumnType::Integer => is_integer(value),
            ColumnType::Float => number.is_some(),
            ColumnType::Boolean => is_boolean(value),
            ColumnType::Datetime => is_datetime(value),
        };
        // A value of the wrong type is one mistake, not several.
        if !type_ok {
            return report(ErrorKind::BadType);
        }
        if ranged {
            match number {
                Some(n) => {
                    if self.min.is_some_and(|m| n < m) {
                        report(ErrorKind::BelowMin);
                    }
                    if self.max.is_some_and(|m| n > m) {
                        report(ErrorKind::AboveMax);
                    }
                }
                None => report(ErrorKind::BadType),
            }
        }
        if self.min_len.is_some() || self.max_len.is_some() {
            let len = std::str::from_utf8(value).map_or(value.len(), |s| s.chars().count());
            if self.min_len.is_some_and(|m| len < m) {
                report(ErrorKind::TooShort);
            }
            if self.max_len.is_some_and(|m| len > m) {
                report(ErrorKind::TooLong);
            }
        }
        let allowed = match &self.one_of {
            Allowed::Anything => true,
            Allowed::List(items) => items.iter().any(|v| v == value),
            Allowed::Set(items) => items.contains(value),
        };
        if !allowed {
            report(ErrorKind::NotInSet);
        }
    }
}

pub(crate) fn is_integer(value: &[u8]) -> bool {
    let t = trim(value, b" \t");
    let digits = match t {
        [b'-' | b'+', rest @ ..] => rest,
        _ => t,
    };
    !digits.is_empty() && digits.iter().all(u8::is_ascii_digit)
}

pub(crate) fn is_boolean(value: &[u8]) -> bool {
    let t = trim(value, b" \t");
    t.eq_ignore_ascii_case(b"true") || t.eq_ignore_ascii_case(b"false")
}

/// Two decimal digits.
fn two(a: u8, b: u8) -> Option<u32> {
    (a.is_ascii_digit() && b.is_ascii_digit()).then(|| (a - b'0') as u32 * 10 + (b - b'0') as u32)
}

/// ISO 8601: a date that exists, optionally with a time, fractional seconds and
/// a zone.
pub(crate) fn is_datetime(value: &[u8]) -> bool {
    datetime(trim(value, b" \t")).is_some()
}

fn datetime(t: &[u8]) -> Option<()> {
    let [y1, y2, y3, y4, b'-', m1, m2, b'-', d1, d2, rest @ ..] = t else { return None };
    let year = two(*y1, *y2)? * 100 + two(*y3, *y4)?;
    let (month, day) = (two(*m1, *m2)?, two(*d1, *d2)?);
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => 28 + leap as u32,
        _ => return None,
    };
    if year == 0 || day < 1 || day > days {
        return None;
    }
    let [b'T' | b' ', h1, h2, b':', m1, m2, rest @ ..] = rest else {
        return rest.is_empty().then_some(());
    };
    if two(*h1, *h2)? > 23 || two(*m1, *m2)? > 59 {
        return None;
    }
    let mut rest = rest;
    if let [b':', s1, s2, after @ ..] = rest {
        // 60 is a leap second.
        if two(*s1, *s2)? > 60 {
            return None;
        }
        rest = after;
        if let [b'.', fraction @ ..] = rest {
            let n = fraction.iter().take_while(|c| c.is_ascii_digit()).count();
            if n == 0 {
                return None;
            }
            rest = &fraction[n..];
        }
    }
    match rest {
        [] | [b'Z' | b'z'] => Some(()),
        [b'+' | b'-', h1, h2, b':', m1, m2] => (two(*h1, *h2)? <= 23 && two(*m1, *m2)? <= 59).then_some(()),
        _ => None,
    }
}

/// The rules, and the columns they are about.
pub(crate) struct Checker {
    n_columns: usize,
    rules: Vec<Rule>,
    /// Columns that have rules, but are not in the first JSON record.
    extra: Vec<Vec<u8>>,
}

impl Checker {
    pub(crate) fn extra_columns(&self) -> &[Vec<u8>] {
        &self.extra
    }

    /// Replaces `errors` by what is wrong with `row`.
    #[inline]
    fn check(&self, row: Row<'_>, errors: &mut Vec<RowError>) -> Result<()> {
        errors.clear();
        reserve(errors, 1)?;
        if row.len() < self.n_columns {
            errors.push(RowError { column: None, kind: ErrorKind::TooFewFields });
        } else if row.len() > self.n_columns {
            errors.push(RowError { column: None, kind: ErrorKind::TooManyFields });
        }
        for column in row.with_text_after_quote() {
            push(errors, RowError { column: Some(column), kind: ErrorKind::TextAfterQuote })?;
        }
        for rule in &self.rules {
            reserve(errors, ErrorKind::ALL.len())?;
            if let Some(value) = row.get(rule.column) {
                rule.check(value, |kind| errors.push(RowError { column: Some(rule.column), kind }));
            }
        }
        Ok(())
    }

    /// Checks `row` and adds it to `out`. `errors` is a buffer.
    #[inline]
    pub(crate) fn add(&self, out: &mut Checked, errors: &mut Vec<RowError>, row: Row<'_>, options: CheckOptions) -> Result<()> {
        self.check(row, errors)?;
        if options.utf8 && !row.parts().0.is_ascii() && row.iter().any(|f| std::str::from_utf8(f).is_err()) {
            return Err(Error::InvalidUtf8);
        }
        out.rows += 1;
        if errors.is_empty() {
            if options.valid_as_csv {
                reserve_csv(&mut out.valid, row.iter())?;
                write_csv_row(&mut out.valid, row.iter());
            }
            return Ok(());
        }
        out.rows_invalid += 1;
        out.errors_total += errors.len() as u64;
        for e in errors.iter() {
            out.counts[e.kind as usize] += 1;
        }
        if out.errors_kept < options.keep_errors {
            out.errors_kept += errors.len();
            let row = row.to_owned_row()?;
            out.kept_bytes += row.bytes();
            push(&mut out.invalid, InvalidRow { number: out.rows, row, errors: copy(errors)? })?;
        }
        Ok(())
    }
}

/// What to find out about the rows.
#[derive(Clone, Copy, Debug, Default)]
pub struct CheckOptions {
    /// Keep invalid rows until they have this many errors.
    pub keep_errors: usize,
    /// Write the valid rows to [`Checked::valid`].
    pub valid_as_csv: bool,
    /// A value that is not UTF-8 is an error.
    pub utf8: bool,
    /// Nothing after the first invalid row is of interest, nor is that row.
    pub stop_at_invalid: bool,
}

/// An invalid row and what is wrong with it.
#[derive(Clone, Debug)]
pub struct InvalidRow {
    /// Counts from one after the header.
    pub number: u64,
    pub row: OwnedRow,
    pub errors: Vec<RowError>,
}

impl InvalidRow {
    pub fn value(&self, e: &RowError) -> &[u8] {
        e.column.and_then(|c| self.row.get(c)).unwrap_or_default()
    }

    /// Appends the errors as JSON.
    pub fn write_errors(&self, out: &mut Vec<u8>, header: &[Vec<u8>]) -> Result<()> {
        write_list(out, &self.errors, |out, e| write_error(out, self.number, e, header, self.value(e)))
    }
}

/// A run of rows that have been checked.
#[derive(Clone, Debug, Default)]
pub struct Checked {
    pub rows: u64,
    pub rows_invalid: u64,
    pub errors_total: u64,
    /// By kind, in the order of [`ErrorKind::ALL`].
    pub counts: [u64; ErrorKind::ALL.len()],
    pub invalid: Vec<InvalidRow>,
    pub valid: Vec<u8>,
    pub(crate) errors_kept: usize,
    pub(crate) kept_bytes: usize,
}

/// Reads rows and checks each one.
pub struct Validator {
    query: Query,
    checker: Checker,
    errors: Vec<RowError>,
    rows_valid: u64,
    rows_invalid: u64,
    /// Where the rows come from, if other threads can read them too.
    path: Option<PathBuf>,
    at: Option<Vec<u8>>,
    threads: usize,
    finished: bool,
}

impl Validator {
    pub fn open(path: impl AsRef<Path>, schema: &[u8]) -> Result<Validator> {
        Self::open_as(path, QueryOptions::default(), schema)
    }

    /// Of `source` only `format` and `at` are used.
    pub fn open_as(path: impl AsRef<Path>, source: QueryOptions, schema: &[u8]) -> Result<Validator> {
        let path = path.as_ref();
        let (format, at) = (source.format, source.at);
        let v = Self::new(Query::open(path, QueryOptions { format, at: at.clone(), ..Default::default() })?, schema)?;
        Ok(Validator { path: Some(path.to_owned()), at, ..v })
    }

    /// Checks the rows of a query that has not been read from.
    pub fn from_query(query: Query, schema: &[u8]) -> Result<Validator> {
        Self::new(query, schema)
    }

    pub fn from_bytes(bytes: impl Into<Vec<u8>>, format: Format, schema: &[u8]) -> Result<Validator> {
        Self::new(Query::from_bytes(bytes, format, QueryOptions::default())?, schema)
    }

    fn new(mut query: Query, schema: &[u8]) -> Result<Validator> {
        let mut names = ColumnNames::new(query.header().to_vec(), query.format());
        let rules = parse_schema(&mut names, schema)?;
        let extra = names.extra();
        query.add_columns(&extra)?;
        let checker = Checker { n_columns: query.header().len(), rules, extra };
        Ok(Validator {
            query,
            checker,
            errors: Vec::new(),
            rows_valid: 0,
            rows_invalid: 0,
            path: None,
            at: None,
            threads: 0,
            finished: false,
        })
    }

    /// See [`Query::mistake`].
    pub fn mistake(&self) -> Option<Mistake> {
        self.query.mistake()
    }

    /// How many threads [`Validator::check_all`] uses. Zero means one per CPU.
    pub fn with_threads(self, threads: usize) -> Validator {
        Validator { threads, ..self }
    }

    /// The names of the fields of each row. Columns that have rules but are not
    /// in the first JSON record come last.
    pub fn header(&self) -> &[Vec<u8>] {
        self.query.header()
    }

    /// Those last columns. If no record has one of them, checking ends with an
    /// `UnknownColumn` error, unless it stops before the end.
    pub fn extra_columns(&self) -> &[Vec<u8>] {
        self.checker.extra_columns()
    }

    /// Moves to the next row and checks it. `false` at the end.
    pub fn advance(&mut self) -> Result<bool> {
        if self.finished || !self.query.advance()? {
            return Ok(false);
        }
        self.checker.check(self.query.row(), &mut self.errors)?;
        if self.errors.is_empty() {
            self.rows_valid += 1;
        } else {
            self.rows_invalid += 1;
        }
        Ok(true)
    }

    /// Checks all rows, on every core if the input is a large file. `visit` gets
    /// them in runs, in file order, and returns whether to go on. If a row cannot
    /// be read, it has seen some of the rows before it.
    pub fn check_all(&mut self, options: CheckOptions, mut visit: impl FnMut(Checked) -> Result<bool>) -> Result<()> {
        if self.row_number() != 0 || self.finished {
            return Err(Error::ValidatorAlreadyStarted);
        }
        // An invalid row near the start is found without any threads.
        let mut go_on = !options.stop_at_invalid || self.next_run(options, &mut visit)?;
        if let Some(path) = self.path.take().filter(|_| go_on && !self.finished) {
            let before = (self.rows_valid, self.rows_invalid);
            (self.rows_valid, self.rows_invalid) = (0, 0);
            let (valid, invalid) = (&mut self.rows_valid, &mut self.rows_invalid);
            if parallel::check(&path, self.query.format(), self.at.take(), &self.checker, options, self.threads, |run| count(valid, invalid, run, &mut visit))? {
                self.finished = true;
                return Ok(());
            }
            (self.rows_valid, self.rows_invalid) = before;
        }
        while go_on && !self.finished {
            go_on = self.next_run(options, &mut visit)?;
        }
        self.finished = true;
        Ok(())
    }

    /// Checks some rows on this thread.
    fn next_run(&mut self, options: CheckOptions, visit: &mut impl FnMut(Checked) -> Result<bool>) -> Result<bool> {
        const ROWS: u64 = 1024;
        const BYTES: usize = 1024 * 1024;
        let mut run = Checked::default();
        while run.rows < ROWS && run.valid.len() + run.kept_bytes < BYTES {
            if !self.query.advance()? {
                self.finished = true;
                break;
            }
            self.checker.add(&mut run, &mut self.errors, self.query.row(), options)?;
            if options.stop_at_invalid && run.rows_invalid > 0 {
                break;
            }
        }
        count(&mut self.rows_valid, &mut self.rows_invalid, run, visit)
    }

    /// Like [`Validator::advance`], for callers that hand out text: a value
    /// that is not UTF-8 is an error.
    pub fn advance_utf8(&mut self) -> Result<bool> {
        let more = self.advance()?;
        if more && !self.query.is_ascii() && self.row().iter().any(|f| std::str::from_utf8(f).is_err()) {
            return Err(Error::InvalidUtf8);
        }
        Ok(more)
    }

    pub fn check_header_utf8(&self) -> Result<()> {
        if self.header().iter().any(|h| std::str::from_utf8(h).is_err()) {
            return Err(Error::InvalidUtf8);
        }
        Ok(())
    }

    /// The row [`Validator::advance`] moved to.
    pub fn row(&self) -> Row<'_> {
        self.query.row()
    }

    /// What is wrong with that row. Empty if it is valid.
    pub fn errors(&self) -> &[RowError] {
        &self.errors
    }

    /// The number of that row, counting from one after the header.
    pub fn row_number(&self) -> u64 {
        self.rows_valid + self.rows_invalid
    }

    pub fn rows_valid(&self) -> u64 {
        self.rows_valid
    }

    pub fn rows_invalid(&self) -> u64 {
        self.rows_invalid
    }

    /// Checks the whole input. Counts everything, keeps details of the first
    /// `max_errors` errors.
    pub fn report(&mut self, max_errors: usize) -> Result<Report> {
        let mut report = Report { header: self.header().to_vec(), ..Default::default() };
        let options = CheckOptions { keep_errors: max_errors, ..Default::default() };
        self.check_all(options, |run| {
            report.errors_total += run.errors_total;
            for (all, n) in report.counts.iter_mut().zip(run.counts) {
                *all += n;
            }
            for row in &run.invalid {
                for e in row.errors.iter().take(max_errors - report.errors.len()) {
                    push(&mut report.errors, ReportedError { row: row.number, error: *e, value: copy(row.value(e))? })?;
                }
            }
            Ok(true)
        })?;
        report.rows_valid = self.rows_valid;
        report.rows_invalid = self.rows_invalid;
        Ok(report)
    }

    /// Checks the input and appends JSON: with `full` an array of the invalid
    /// rows, otherwise `true` or `false`, stopping at the first invalid row.
    pub fn write_outcome(&mut self, out: &mut Vec<u8>, full: bool) -> Result<()> {
        self.check_header_utf8()?;
        if !full {
            let options = CheckOptions { utf8: true, stop_at_invalid: true, ..Default::default() };
            self.check_all(options, |run| Ok(run.rows_invalid == 0))?;
            out.extend(if self.rows_invalid == 0 { &b"true"[..] } else { b"false" });
            return Ok(());
        }
        let header = self.header().to_vec();
        out.push(b'[');
        let mut first = true;
        self.check_all(CheckOptions { utf8: true, keep_errors: usize::MAX, ..Default::default() }, |run| {
            for row in &run.invalid {
                reserve_json(out, row.row.iter(), 64)?;
                if !std::mem::take(&mut first) {
                    out.push(b',');
                }
                out.extend(b"{\"values\":");
                write_json_strings(out, row.row.iter());
                out.extend(b",\"errors\":");
                write_list(out, &row.errors, |out, e| {
                    push(out, b'{')?;
                    write_error_fields(out, e, &header, row.value(e))
                })?;
                push(out, b'}')?;
            }
            Ok(true)
        })?;
        push(out, b']')
    }

    /// Appends the errors of the current row as JSON.
    pub fn write_errors(&self, out: &mut Vec<u8>) -> Result<()> {
        write_list(out, &self.errors, |out, e| {
            write_error(out, self.row_number(), e, self.header(), e.value(self.row()))
        })
    }
}

/// Numbers the rows of `run` from the start of the input and hands it on.
fn count(
    rows_valid: &mut u64,
    rows_invalid: &mut u64,
    mut run: Checked,
    visit: &mut impl FnMut(Checked) -> Result<bool>,
) -> Result<bool> {
    let before = *rows_valid + *rows_invalid;
    run.invalid.iter_mut().for_each(|row| row.number += before);
    *rows_valid += run.rows - run.rows_invalid;
    *rows_invalid += run.rows_invalid;
    visit(run)
}

#[derive(Clone, Debug)]
pub struct ReportedError {
    pub row: u64,
    pub error: RowError,
    pub value: Vec<u8>,
}

#[derive(Clone, Debug, Default)]
pub struct Report {
    pub header: Vec<Vec<u8>>,
    pub rows_valid: u64,
    pub rows_invalid: u64,
    pub errors_total: u64,
    /// By kind, in the order of [`ErrorKind::ALL`].
    pub counts: [u64; ErrorKind::ALL.len()],
    /// The first errors, up to the requested number.
    pub errors: Vec<ReportedError>,
}

impl Report {
    pub fn rows_total(&self) -> u64 {
        self.rows_valid + self.rows_invalid
    }

    /// Whether there are more errors than [`Report::errors`] holds.
    pub fn truncated(&self) -> bool {
        self.errors_total > self.errors.len() as u64
    }

    pub fn write_json(&self, out: &mut Vec<u8>) -> Result<()> {
        out.push(b'{');
        for (name, n) in [
            ("rows_total", self.rows_total()),
            ("rows_valid", self.rows_valid),
            ("rows_invalid", self.rows_invalid),
            ("errors_total", self.errors_total),
        ] {
            write_json_string(out, name.as_bytes());
            out.push(b':');
            write_integer(out, n);
            out.push(b',');
        }
        out.extend(if self.truncated() { &b"\"truncated\":true"[..] } else { b"\"truncated\":false" });
        out.extend(b",\"counts\":{");
        let broken = ErrorKind::ALL.iter().zip(self.counts).filter(|(_, n)| *n > 0);
        for (i, (kind, n)) in broken.enumerate() {
            if i > 0 {
                out.push(b',');
            }
            write_json_string(out, kind.name().as_bytes());
            out.push(b':');
            write_integer(out, n);
        }
        out.extend(b"},\"errors\":");
        write_list(out, &self.errors, |out, e| write_error(out, e.row, &e.error, &self.header, &e.value))?;
        push(out, b'}')
    }
}

fn write_list<T>(out: &mut Vec<u8>, items: &[T], mut write: impl FnMut(&mut Vec<u8>, &T) -> Result<()>) -> Result<()> {
    push(out, b'[')?;
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            push(out, b',')?;
        }
        write(out, item)?;
    }
    push(out, b']')
}

fn write_error(out: &mut Vec<u8>, row: u64, e: &RowError, header: &[Vec<u8>], value: &[u8]) -> Result<()> {
    reserve(out, 32)?;
    out.extend(b"{\"row\":");
    write_integer(out, row);
    out.push(b',');
    write_error_fields(out, e, header, value)
}

/// Everything after the row number, and the closing brace.
fn write_error_fields(out: &mut Vec<u8>, e: &RowError, header: &[Vec<u8>], value: &[u8]) -> Result<()> {
    reserve_json(out, [e.column_name(header), value].into_iter(), 128)?;
    out.extend(b"\"column\":");
    match e.column {
        Some(c) => write_integer(out, c as u64),
        None => out.extend(b"null"),
    }
    out.extend(b",\"column_name\":");
    write_json_string(out, e.column_name(header));
    out.extend(b",\"rule\":");
    write_json_string(out, e.kind.name().as_bytes());
    out.extend(b",\"value\":");
    write_json_string(out, value);
    push(out, b'}')
}
