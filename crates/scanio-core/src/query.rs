//! Filter, projection and limit over a CSV or JSON source.

use std::cmp::Ordering;
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::error::{Error, Result};
use crate::files::Files;
use crate::limits::InputLimits;
use crate::json::JsonHeader;
use crate::memory::reserve;
use crate::mistake::Mistake;
use crate::ndjson::{NdjsonOptions, NdjsonScanner};
use crate::number::parse_numeric;
use crate::reader::{ChunkReader, Shape, DEFAULT_CHUNK_SIZE};
use crate::row::{Row, Span};
use crate::scanner::{Scanner, ScannerOptions};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    Eq,
    Neq,
    Gt,
    Gte,
    Lt,
    Lte,
    In,
}

/// A value to compare fields with, and its number if it has one.
#[derive(Clone, Debug)]
struct Operand {
    text: Vec<u8>,
    number: Option<f64>,
}

impl Operand {
    fn new(text: impl Into<Vec<u8>>) -> Operand {
        let text = text.into();
        Operand { number: parse_numeric(&text), text }
    }

    /// Numeric if both sides are numbers, otherwise byte order.
    #[inline]
    fn compare(&self, field: &[u8]) -> Ordering {
        if let Some(n) = self.number {
            if let Some(f) = parse_numeric(field) {
                return f.partial_cmp(&n).unwrap_or(Ordering::Equal);
            }
        }
        field.cmp(&self.text)
    }

    /// `compare(field).is_eq()`, but most different texts already differ in
    /// length.
    #[inline]
    fn equals(&self, field: &[u8]) -> bool {
        if self.number.is_some() { self.compare(field).is_eq() } else { field == self.text }
    }
}

/// One condition on one column. A row without the column does not match.
#[derive(Clone, Debug)]
pub struct Predicate {
    pub(crate) column: usize,
    op: Op,
    /// One operand, or any number of them for [`Op::In`].
    operands: Vec<Operand>,
}

impl Predicate {
    pub fn new(column: usize, op: Op, value: impl Into<Vec<u8>>) -> Predicate {
        Predicate { column, op, operands: vec![Operand::new(value)] }
    }

    pub fn is_in<V: Into<Vec<u8>>>(column: usize, values: impl IntoIterator<Item = V>) -> Predicate {
        Predicate { column, op: Op::In, operands: values.into_iter().map(Operand::new).collect() }
    }

    pub fn column(&self) -> usize {
        self.column
    }

    #[inline]
    fn accepts(&self, field: &[u8]) -> bool {
        let Some(operand) = self.operands.first() else { return false };
        match self.op {
            Op::Eq => operand.equals(field),
            Op::Neq => !operand.equals(field),
            Op::In => self.operands.iter().any(|o| o.equals(field)),
            Op::Gt => operand.compare(field).is_gt(),
            Op::Gte => operand.compare(field).is_ge(),
            Op::Lt => operand.compare(field).is_lt(),
            Op::Lte => operand.compare(field).is_le(),
        }
    }
}

/// Whether `row` meets all of `predicates`. `negate` inverts the whole answer.
#[inline]
pub fn matches(row: Row<'_>, predicates: &[Predicate], negate: bool) -> bool {
    predicates.iter().all(|p| row.get(p.column).is_some_and(|f| p.accepts(f))) != negate
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Csv,
    /// Newline-delimited JSON, or a JSON array of objects.
    Ndjson,
}

impl Format {
    /// By file name: `.ndjson`, `.jsonl` and `.json` are JSON, in upper case too.
    /// The rest is CSV.
    pub fn of(path: &Path) -> Format {
        let name = path.as_os_str().as_encoded_bytes();
        let ends_with = |s: &&[u8]| name.len() >= s.len() && name[name.len() - s.len()..].eq_ignore_ascii_case(s);
        if [&b".ndjson"[..], b".jsonl", b".json"].iter().any(ends_with) {
            Format::Ndjson
        } else {
            Format::Csv
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct QueryOptions {
    pub limits: InputLimits,
    /// Which columns to return, in this order. All of them by default.
    pub columns: Option<Vec<usize>>,
    pub predicates: Vec<Predicate>,
    pub negate: bool,
    pub limit: Option<usize>,
    /// Taken from the file name by default.
    pub format: Option<Format>,
    pub delimiter: Option<u8>,
    pub chunk_size: Option<usize>,
    pub stop_after_column: Option<usize>,
    /// Names of columns that the first JSON record does not have, from
    /// [`crate::ColumnNames`]. They come after the known columns, and are only
    /// part of the rows if `columns` asks for them. If no record has one of them,
    /// reading ends with an `UnknownColumn` error.
    pub extra_columns: Vec<Vec<u8>>,
    /// For JSON: the list whose elements are the records, such as `data.items`, if
    /// it is inside an object. Then the input must be that one object.
    pub at: Option<Vec<u8>>,
    /// Files whose rows follow those of the first one, as if all were one file.
    /// The first file with a record says which columns there are. CSV files must
    /// have the same columns, in any order, or it is a `ColumnsDiffer` error. JSON
    /// files may lack columns, like any record. Empty files are left out.
    pub more_files: Vec<PathBuf>,
}

enum Source {
    Csv(Box<Scanner>),
    Ndjson(Box<NdjsonScanner>),
}

impl Source {
    #[inline]
    fn advance(&mut self) -> Result<bool> {
        match self {
            Source::Csv(s) => s.advance(),
            Source::Ndjson(s) => s.advance(),
        }
    }

    #[inline]
    fn row(&self) -> Row<'_> {
        match self {
            Source::Csv(s) => s.row(),
            Source::Ndjson(s) => s.row(),
        }
    }
}

pub struct Query {
    source: Source,
    columns: Option<Vec<usize>>,
    predicates: Vec<Predicate>,
    negate: bool,
    limit: usize,
    returned: usize,
    projected: Vec<Span>,
    /// How many columns the first record has, if there are extra ones.
    first: Option<usize>,
}

impl Query {
    pub fn open(path: impl AsRef<Path>, options: QueryOptions) -> Result<Query> {
        let path = path.as_ref();
        if options.more_files.is_empty() {
            return Self::open_one(path, options.format.unwrap_or_else(|| Format::of(path)), options);
        }
        let Files { mut first, rest, .. } = Files::open(path, &options)?;
        match &mut first.source {
            Source::Csv(s) => s.set_rest(rest),
            Source::Ndjson(s) => s.set_rest(rest),
        }
        Ok(first)
    }

    /// Without [`QueryOptions::more_files`].
    pub(crate) fn open_one(path: &Path, format: Format, options: QueryOptions) -> Result<Query> {
        let source = match format {
            Format::Csv if options.at.is_some() => return Err(Error::UnknownList),
            Format::Csv if !options.extra_columns.is_empty() => return Err(Error::UnknownColumn),
            Format::Csv => Source::Csv(Box::new(Scanner::open(path, options.csv())?)),
            Format::Ndjson => Source::Ndjson(Box::new(NdjsonScanner::open(path, options.ndjson())?)),
        };
        Ok(Self::new(source, options))
    }

    pub fn from_bytes(bytes: impl Into<Vec<u8>>, format: Format, options: QueryOptions) -> Result<Query> {
        let source = match format {
            Format::Csv if options.at.is_some() => return Err(Error::UnknownList),
            Format::Csv if !options.extra_columns.is_empty() => return Err(Error::UnknownColumn),
            Format::Csv => Source::Csv(Box::new(Scanner::from_bytes(bytes, options.csv())?)),
            Format::Ndjson => Source::Ndjson(Box::new(NdjsonScanner::from_bytes(bytes, options.ndjson())?)),
        };
        Ok(Self::new(source, options))
    }

    /// Reads a pipe, which can only be read once. By default it is JSON if it
    /// starts with `{` or `[`, and else CSV. The names are known only now, so the
    /// options that need them follow in [`Query::configure`]. Of `options` only
    /// `format` and `at` are used. `mistake` is set if the error is about it.
    pub fn from_stream(stream: Box<dyn Read + Send>, options: QueryOptions, mistake: &mut Option<Mistake>) -> Result<Query> {
        let options = QueryOptions { format: options.format, at: options.at, ..Default::default() };
        let mut reader = ChunkReader::from_stream(stream, DEFAULT_CHUNK_SIZE)?;
        let format = match options.format {
            Some(format) => format,
            None if matches!(reader.first_byte()?, Some(b'{' | b'[')) => Format::Ndjson,
            None => Format::Csv,
        };
        let source = match format {
            Format::Csv if options.at.is_some() => return Err(Error::UnknownList),
            Format::Csv => Source::Csv(Box::new(Scanner::start(reader, options.csv())?)),
            Format::Ndjson => Source::Ndjson(Box::new(NdjsonScanner::start(reader, options.ndjson(), mistake)?)),
        };
        Ok(Self::new(source, options))
    }

    /// Sets the columns, the predicates, the limit and the extra columns of a query
    /// that has not been read from. The other options are not used.
    pub fn configure(mut self, options: QueryOptions) -> Result<Query> {
        self.add_columns(&options.extra_columns)?;
        Ok(Self::new(self.source, options))
    }

    /// Where and why reading failed with `InvalidJson`. Only known for pipes: use
    /// [`find_json_mistake`] for files.
    pub fn mistake(&self) -> Option<Mistake> {
        match &self.source {
            Source::Csv(_) => None,
            Source::Ndjson(s) => s.mistake(),
        }
    }

    /// Whether the next row can be read without waiting for a pipe.
    pub fn has_more(&self) -> bool {
        match &self.source {
            Source::Csv(s) => s.has_more(),
            Source::Ndjson(s) => s.has_more(),
        }
    }

    /// Extra columns that were in no record so far. At the end of the input that is
    /// an error, but a limit can end the scan before that.
    pub fn missing_columns(&self) -> Vec<&[u8]> {
        let Source::Ndjson(s) = &self.source else { return Vec::new() };
        self.extra_columns().iter().enumerate().filter(|&(i, _)| !s.has_seen(i)).map(|(_, name)| &name[..]).collect()
    }

    fn new(source: Source, options: QueryOptions) -> Query {
        let extra = options.extra_columns.len();
        let columns = match &source {
            Source::Csv(s) => s.header().len(),
            Source::Ndjson(s) => s.header().len(),
        };
        Query {
            first: (extra > 0).then(|| columns - extra),
            source,
            columns: options.columns,
            predicates: options.predicates,
            negate: options.negate,
            limit: options.limit.unwrap_or(usize::MAX),
            returned: 0,
            projected: Vec::new(),
        }
    }

    pub fn header(&self) -> &[Vec<u8>] {
        match &self.source {
            Source::Csv(s) => s.header(),
            Source::Ndjson(s) => s.header(),
        }
    }

    /// Makes columns that the first JSON record lacks part of every row. Only
    /// before the first row. If no record has one of them, reading ends with an
    /// `UnknownColumn` error.
    pub(crate) fn add_columns(&mut self, names: &[Vec<u8>]) -> Result<()> {
        match &mut self.source {
            Source::Csv(_) if !names.is_empty() => return Err(Error::UnknownColumn),
            Source::Csv(_) => {}
            Source::Ndjson(s) => s.add_columns(names),
        }
        Ok(())
    }

    pub fn format(&self) -> Format {
        match &self.source {
            Source::Csv(_) => Format::Csv,
            Source::Ndjson(_) => Format::Ndjson,
        }
    }

    /// The first column called `name`.
    pub fn column_index(&self, name: &[u8]) -> Option<usize> {
        self.header().iter().position(|h| h == name)
    }

    /// Which columns [`Query::row`] returns, if not all of them.
    pub fn columns(&self) -> Option<&[usize]> {
        self.columns.as_deref()
    }

    /// The setters exist because column names are only known once the source is
    /// open. They apply from the next row on.
    pub fn set_columns(&mut self, columns: Option<Vec<usize>>) {
        self.columns = columns;
    }

    pub fn set_predicates(&mut self, predicates: Vec<Predicate>, negate: bool) {
        self.predicates = predicates;
        self.negate = negate;
    }

    pub fn set_limit(&mut self, limit: Option<usize>) {
        self.limit = limit.unwrap_or(usize::MAX);
    }

    /// Moves to the next matching row. `false` when there are no more.
    #[inline]
    pub fn advance(&mut self) -> Result<bool> {
        if self.returned >= self.limit {
            return Ok(false);
        }
        while self.source.advance()? {
            let row = self.source.row();
            if !matches(row, &self.predicates, self.negate) {
                continue;
            }
            self.returned += 1;
            if let Some(columns) = &self.columns {
                let (_, _, spans) = row.parts();
                self.projected.clear();
                reserve(&mut self.projected, columns.len())?;
                self.projected.extend(columns.iter().map(|&c| spans.get(c).copied().unwrap_or(Span::EMPTY)));
            }
            return Ok(true);
        }
        Ok(false)
    }

    /// The row [`Query::advance`] moved to.
    #[inline]
    pub fn row(&self) -> Row<'_> {
        let row = self.source.row();
        let (line, alt, _) = row.parts();
        match (&self.columns, self.first) {
            (Some(_), _) => Row::new(line, alt, &self.projected),
            (None, Some(first)) => row.head(first),
            (None, None) => row,
        }
    }

    /// A field of the current row by its number in [`Query::row`], or without a
    /// projection also one of the extra columns.
    #[inline]
    pub(crate) fn field(&self, column: usize) -> Option<&[u8]> {
        if self.columns.is_some() { self.row().get(column) } else { self.source.row().get(column) }
    }

    /// The current row with all columns, whatever [`Query::columns`] says.
    #[inline]
    pub(crate) fn whole_row(&self) -> Row<'_> {
        self.source.row()
    }

    /// See [`crate::json::JsonFields::is_usual`].
    pub(crate) fn is_usual(&self) -> bool {
        matches!(&self.source, Source::Ndjson(s) if s.is_usual())
    }

    pub(crate) fn json_header(&self) -> Option<&JsonHeader> {
        match &self.source {
            Source::Csv(_) => None,
            Source::Ndjson(s) => Some(s.json_header()),
        }
    }

    /// The header, how the records follow each other and where they start.
    pub(crate) fn into_json_parts(self) -> Option<(JsonHeader, Shape, u64)> {
        match self.source {
            Source::Csv(_) => None,
            Source::Ndjson(s) => Some(s.into_parts()),
        }
    }

    /// The columns that the first JSON record does not have.
    pub fn extra_columns(&self) -> &[Vec<u8>] {
        self.first.map_or(&[], |first| &self.header()[first..])
    }

    /// The names of the fields of [`Query::row`].
    pub fn names(&self) -> Vec<&[u8]> {
        let header = self.header();
        match &self.columns {
            Some(columns) => columns.iter().map(|&c| header.get(c).map_or(&[][..], Vec::as_slice)).collect(),
            None => header[..self.first.unwrap_or(header.len())].iter().map(Vec::as_slice).collect(),
        }
    }

    /// Whether the current record is all ASCII, which makes every field valid
    /// UTF-8.
    pub(crate) fn is_ascii(&self) -> bool {
        match &self.source {
            Source::Csv(s) => s.line().is_ascii(),
            Source::Ndjson(s) => s.line().is_ascii(),
        }
    }

    /// Consumes and counts the remaining matching rows. Rows are only parsed if
    /// something depends on their content.
    pub fn count(&mut self) -> Result<usize> {
        if self.predicates.is_empty() && !self.negate && self.limit == usize::MAX {
            return match &mut self.source {
                Source::Csv(s) => s.count_remaining(),
                Source::Ndjson(s) => s.count_remaining(),
            };
        }
        let mut n = 0;
        while self.returned < self.limit && self.source.advance()? {
            if matches(self.source.row(), &self.predicates, self.negate) {
                n += 1;
                self.returned += 1;
            }
        }
        Ok(n)
    }
}

/// Where and why reading a JSON file fails, by reading it again up to there. Of
/// `options` only `at` is used.
pub fn find_json_mistake(path: impl AsRef<Path>, options: &QueryOptions) -> Option<Mistake> {
    let mut reader = ChunkReader::open(path.as_ref(), DEFAULT_CHUNK_SIZE).ok()?;
    reader.count_lines_read();
    let mut mistake = None;
    let options = NdjsonOptions { at: options.at.clone(), ..Default::default() };
    match NdjsonScanner::start(reader, options, &mut mistake) {
        Ok(mut scanner) => scanner.find_mistake(),
        Err(_) => mistake,
    }
}

impl QueryOptions {
    pub(crate) fn delimiter(&self) -> u8 {
        self.delimiter.unwrap_or(b',')
    }

    fn csv(&self) -> ScannerOptions {
        ScannerOptions {
            limits: self.limits,
            delimiter: self.delimiter(),
            chunk_size: self.chunk_size.unwrap_or(DEFAULT_CHUNK_SIZE),
            stop_after_column: self.stop_after_column,
        }
    }

    fn ndjson(&self) -> NdjsonOptions {
        NdjsonOptions {
            limits: self.limits,
            chunk_size: self.chunk_size.unwrap_or(DEFAULT_CHUNK_SIZE),
            stop_after_column: self.stop_after_column,
            extra_columns: self.extra_columns.clone(),
            at: self.at.clone(),
        }
    }
}

#[cfg(test)]
impl Predicate {
    pub(crate) fn describe(&self) -> String {
        let values: Vec<_> = self.operands.iter().map(|o| String::from_utf8_lossy(&o.text)).collect();
        format!("{} {:?} [{}]", self.column, self.op, values.join("|"))
    }
}
