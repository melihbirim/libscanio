//! Checking every row against a schema.

use std::collections::HashSet;
use std::path::Path;

use crate::error::{Error, Result};
use crate::json::trim;
use crate::json_value::{write_integer, write_json_string, write_json_strings, Json};
use crate::number::parse_numeric;
use crate::query::{Format, Query, QueryOptions};
use crate::row::Row;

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
}

impl ErrorKind {
    /// In the order of [`Report::counts`].
    pub const ALL: [ErrorKind; 9] = [
        ErrorKind::TooFewFields,
        ErrorKind::TooManyFields,
        ErrorKind::MissingRequired,
        ErrorKind::BadType,
        ErrorKind::BelowMin,
        ErrorKind::AboveMax,
        ErrorKind::TooShort,
        ErrorKind::TooLong,
        ErrorKind::NotInSet,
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
fn parse_schema(header: &[Vec<u8>], text: &[u8]) -> Result<Vec<Rule>> {
    let Ok(Json::Object(columns)) = Json::parse(text) else { return Err(Error::BadSchema) };
    columns
        .into_iter()
        .map(|(name, spec)| {
            let column = header.iter().position(|h| h == name.as_bytes()).ok_or(Error::UnknownColumn)?;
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

fn is_integer(value: &[u8]) -> bool {
    let t = trim(value, b" \t");
    let digits = match t {
        [b'-' | b'+', rest @ ..] => rest,
        _ => t,
    };
    !digits.is_empty() && digits.iter().all(u8::is_ascii_digit)
}

fn is_boolean(value: &[u8]) -> bool {
    let t = trim(value, b" \t");
    t.eq_ignore_ascii_case(b"true") || t.eq_ignore_ascii_case(b"false")
}

/// Two decimal digits.
fn two(a: u8, b: u8) -> Option<u32> {
    (a.is_ascii_digit() && b.is_ascii_digit()).then(|| (a - b'0') as u32 * 10 + (b - b'0') as u32)
}

/// ISO 8601: a date that exists, optionally with a time, fractional seconds and
/// a zone.
fn is_datetime(value: &[u8]) -> bool {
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

/// Reads rows and checks each one.
pub struct Validator {
    query: Query,
    rules: Vec<Rule>,
    errors: Vec<RowError>,
    rows_valid: u64,
    rows_invalid: u64,
}

impl Validator {
    pub fn open(path: impl AsRef<Path>, schema: &[u8]) -> Result<Validator> {
        Self::new(Query::open(path, QueryOptions::default())?, schema)
    }

    pub fn from_bytes(bytes: impl Into<Vec<u8>>, format: Format, schema: &[u8]) -> Result<Validator> {
        Self::new(Query::from_bytes(bytes, format, QueryOptions::default())?, schema)
    }

    fn new(query: Query, schema: &[u8]) -> Result<Validator> {
        let rules = parse_schema(query.header(), schema)?;
        Ok(Validator { query, rules, errors: Vec::new(), rows_valid: 0, rows_invalid: 0 })
    }

    pub fn header(&self) -> &[Vec<u8>] {
        self.query.header()
    }

    /// Moves to the next row and checks it. `false` at the end.
    pub fn advance(&mut self) -> Result<bool> {
        if !self.query.advance()? {
            return Ok(false);
        }
        self.errors.clear();
        let row = self.query.row();
        let errors = &mut self.errors;
        let columns = self.query.header().len();
        if row.len() < columns {
            errors.push(RowError { column: None, kind: ErrorKind::TooFewFields });
        } else if row.len() > columns {
            errors.push(RowError { column: None, kind: ErrorKind::TooManyFields });
        }
        for rule in &self.rules {
            if let Some(value) = row.get(rule.column) {
                rule.check(value, |kind| errors.push(RowError { column: Some(rule.column), kind }));
            }
        }
        if errors.is_empty() {
            self.rows_valid += 1;
        } else {
            self.rows_invalid += 1;
        }
        Ok(true)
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
        if self.row_number() != 0 {
            return Err(Error::ValidatorAlreadyStarted);
        }
        let mut report = Report { header: self.header().to_vec(), ..Default::default() };
        while self.advance()? {
            for e in &self.errors {
                report.errors_total += 1;
                report.counts[e.kind as usize] += 1;
                if report.errors.len() < max_errors {
                    let value = e.value(self.row()).to_vec();
                    report.errors.push(ReportedError { row: self.row_number(), error: *e, value });
                }
            }
        }
        report.rows_valid = self.rows_valid;
        report.rows_invalid = self.rows_invalid;
        Ok(report)
    }

    /// Checks the rest of the input and appends JSON: with `full` an array of
    /// the invalid rows, otherwise `true` or `false`, stopping at the first
    /// invalid row.
    pub fn write_outcome(&mut self, out: &mut Vec<u8>, full: bool) -> Result<()> {
        self.check_header_utf8()?;
        if !full {
            while self.advance_utf8()? {
                if self.rows_invalid > 0 {
                    out.extend(b"false");
                    return Ok(());
                }
            }
            out.extend(b"true");
            return Ok(());
        }
        out.push(b'[');
        let mut first = true;
        while self.advance_utf8()? {
            if self.errors.is_empty() {
                continue;
            }
            if !std::mem::take(&mut first) {
                out.push(b',');
            }
            out.extend(b"{\"values\":");
            write_json_strings(out, self.row().iter());
            out.extend(b",\"errors\":");
            write_list(out, &self.errors, |out, e| {
                out.push(b'{');
                write_error_fields(out, e, self.header(), e.value(self.row()));
            });
            out.push(b'}');
        }
        out.push(b']');
        Ok(())
    }

    /// Appends the errors of the current row as JSON.
    pub fn write_errors(&self, out: &mut Vec<u8>) {
        write_list(out, &self.errors, |out, e| {
            write_error(out, self.row_number(), e, self.header(), e.value(self.row()));
        });
    }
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

    pub fn write_json(&self, out: &mut Vec<u8>) {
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
        write_list(out, &self.errors, |out, e| write_error(out, e.row, &e.error, &self.header, &e.value));
        out.push(b'}');
    }
}

fn write_list<T>(out: &mut Vec<u8>, items: &[T], mut write: impl FnMut(&mut Vec<u8>, &T)) {
    out.push(b'[');
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        write(out, item);
    }
    out.push(b']');
}

fn write_error(out: &mut Vec<u8>, row: u64, e: &RowError, header: &[Vec<u8>], value: &[u8]) {
    out.extend(b"{\"row\":");
    write_integer(out, row);
    out.push(b',');
    write_error_fields(out, e, header, value);
}

/// Everything after the row number, and the closing brace.
fn write_error_fields(out: &mut Vec<u8>, e: &RowError, header: &[Vec<u8>], value: &[u8]) {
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
    out.push(b'}');
}
