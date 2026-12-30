//! Streaming scanner for newline-delimited JSON, for a list of objects and for
//! objects that go over several lines.

use std::collections::VecDeque;
use std::path::Path;

use crate::error::{Error, Result};
use crate::files::NextFile;
use crate::json::{JsonFields, JsonHeader};
use crate::limits::InputLimits;
use crate::memory::copy;
use crate::mistake::Mistake;
use crate::reader::{is_blank, Blank, ChunkReader, Record, Shape, DEFAULT_CHUNK_SIZE};
use crate::row::Row;
use crate::syntax::is_object;

#[derive(Clone, Debug)]
pub struct NdjsonOptions {
    pub limits: InputLimits,
    pub chunk_size: usize,
    /// Rows end after this column.
    pub stop_after_column: Option<usize>,
    /// Columns to look for in every record although the first one lacks them.
    /// Reading to the end without finding one is an `UnknownColumn` error.
    pub extra_columns: Vec<Vec<u8>>,
    /// The list inside the object of the input whose elements are the records,
    /// such as `data.items`. By default the input itself.
    pub at: Option<Vec<u8>>,
}

impl Default for NdjsonOptions {
    fn default() -> Self {
        NdjsonOptions { limits: InputLimits::UNLIMITED, chunk_size: DEFAULT_CHUNK_SIZE, stop_after_column: None, extra_columns: Vec::new(), at: None }
    }
}

/// Reads one object at a time. Lines with nothing but white space are skipped.
/// The keys of the first object are the header, and that object is also the first
/// row.
pub struct NdjsonScanner {
    reader: ChunkReader,
    limits: InputLimits,
    shape: Shape,
    /// Where the records start.
    start: u64,
    header: JsonHeader,
    want: usize,
    /// The first record, kept until it has been returned as a row.
    first: Vec<u8>,
    first_used: bool,
    /// `None` while the current row is `first`.
    record: Option<Record>,
    fields: JsonFields,
    failed: Option<Error>,
    /// Files whose records follow.
    rest: VecDeque<NextFile>,
    chunk_size: usize,
    at: Option<Vec<u8>>,
}

impl NdjsonScanner {
    pub fn open(path: impl AsRef<Path>, options: NdjsonOptions) -> Result<NdjsonScanner> {
        Self::start(ChunkReader::open(path.as_ref(), options.chunk_size)?, options, &mut None)
    }

    pub fn from_bytes(bytes: impl Into<Vec<u8>>, options: NdjsonOptions) -> Result<NdjsonScanner> {
        Self::start(ChunkReader::from_bytes(bytes.into(), options.chunk_size)?, options, &mut None)
    }

    /// `mistake` is set if the input is wrong and its lines are counted.
    pub(crate) fn start(mut reader: ChunkReader, options: NdjsonOptions, mistake: &mut Option<Mistake>) -> Result<NdjsonScanner> {
        let mut record = None;
        let started = Self::try_start(&mut reader, options, &mut record);
        if let Err(Error::InvalidJson) = started {
            *mistake = reader.mistake(record);
        }
        started.map(|start| start(reader))
    }

    fn try_start(
        reader: &mut ChunkReader,
        options: NdjsonOptions,
        record: &mut Option<Record>,
    ) -> Result<impl FnOnce(ChunkReader) -> NdjsonScanner> {
        let limits = options.limits;
        let (shape, start, found) = reader.find_records(options.at.as_deref(), &limits)?;
        *record = if found.is_some() { found } else { next_record(reader, shape, &limits)? };
        let (first, mut header) = match *record {
            Some(first) => {
                let first = reader.get(first);
                limits.check_json_fields(first)?;
                (copy(first)?, JsonHeader::from_object(first)?)
            }
            // `[]` is a table without rows.
            None if shape == Shape::List => (Vec::new(), JsonHeader::without_records()?),
            None => return Err(Error::EmptyFile),
        };
        header.add_columns(&options.extra_columns);
        let columns = header.names.len();
        Ok(move |reader| NdjsonScanner {
            first,
            first_used: header.no_records,
            reader,
            limits,
            shape,
            start,
            header,
            want: options.stop_after_column.map_or(columns, |s| s.saturating_add(1).min(columns)),
            record: None,
            fields: JsonFields::default(),
            failed: None,
            rest: VecDeque::new(),
            chunk_size: options.chunk_size,
            at: options.at,
        })
    }

    pub(crate) fn set_rest(&mut self, rest: Vec<NextFile>) {
        self.rest = rest.into();
    }

    /// Goes on with the next file, and with its first record if that has been
    /// read. `false` if there is none.
    #[cold]
    fn next_file(&mut self) -> Result<bool> {
        let Some(next) = self.rest.pop_front() else { return Ok(false) };
        self.reader = ChunkReader::open(&next.path, self.chunk_size)?;
        (self.shape, self.start, self.record) = self.reader.find_records(self.at.as_deref(), &self.limits)?;
        Ok(true)
    }

    /// Adds columns like [`NdjsonOptions::extra_columns`]. Only before the first
    /// row.
    pub(crate) fn add_columns(&mut self, names: &[Vec<u8>]) {
        self.header.add_columns(names);
        self.want = self.header.names.len();
    }

    pub(crate) fn has_more(&self) -> bool {
        !self.first_used || self.reader.has_more()
    }

    /// Whether the extra column `i` was in any record so far.
    pub(crate) fn has_seen(&self, i: usize) -> bool {
        self.fields.seen().get(i).is_some_and(|&seen| seen)
    }

    pub(crate) fn json_header(&self) -> &JsonHeader {
        &self.header
    }

    pub(crate) fn is_usual(&self) -> bool {
        self.fields.is_usual()
    }

    /// How the records follow each other and where they start.
    pub(crate) fn into_parts(self) -> (JsonHeader, Shape, u64) {
        (self.header, self.shape, self.start)
    }

    pub fn header(&self) -> &[Vec<u8>] {
        &self.header.names
    }

    /// Moves to the next row. `false` at the end of the input.
    #[inline]
    pub fn advance(&mut self) -> Result<bool> {
        if let Some(e) = self.failed {
            return Err(e);
        }
        let r = self.try_advance();
        if let Err(e @ (Error::RecordTooLarge | Error::TooManyFields)) = r {
            self.failed = Some(e);
        }
        r
    }

    fn try_advance(&mut self) -> Result<bool> {
        if self.first_used {
            self.record = next_record(&mut self.reader, self.shape, &self.limits)?;
            while self.record.is_none() && self.next_file()? {
                if self.record.is_none() {
                    self.record = next_record(&mut self.reader, self.shape, &self.limits)?;
                }
            }
            if self.record.is_none() {
                // Without records nothing says which columns exist.
                if self.want > self.header.first && !self.header.no_records && !self.fields.seen_all(&self.header) {
                    return Err(Error::UnknownColumn);
                }
                return Ok(false);
            }
        }
        self.first_used = true;
        let line = match self.record {
            Some(r) => self.reader.get(r),
            None => &self.first,
        };
        self.limits.check_json_fields(line)?;
        self.fields.read(line, &self.header, self.want)?;
        Ok(true)
    }

    /// The row [`NdjsonScanner::advance`] moved to.
    #[inline]
    pub fn row(&self) -> Row<'_> {
        self.fields.row(self.line())
    }

    /// Where and why reading failed. `None` if that is not known, because the
    /// lines were not counted.
    pub(crate) fn mistake(&self) -> Option<Mistake> {
        self.reader.mistake(self.record)
    }

    /// Reads on until a record cannot be read.
    pub(crate) fn find_mistake(&mut self) -> Option<Mistake> {
        loop {
            match next_record(&mut self.reader, self.shape, &self.limits) {
                Ok(None) => return None,
                Ok(record) => self.record = record,
                Err(_) => return self.reader.mistake(None),
            }
            if !is_object(self.line()) {
                return self.mistake();
            }
        }
    }

    /// The current record as it is in the file.
    pub fn line(&self) -> &[u8] {
        match self.record {
            Some(r) => self.reader.get(r),
            None => &self.first,
        }
    }

    /// Consumes and counts the remaining records without parsing them.
    pub fn count_remaining(&mut self) -> Result<usize> {
        if let Some(e) = self.failed {
            return Err(e);
        }
        let mut n = 0;
        if self.limits.enabled() {
            while self.advance()? {
                n += 1;
            }
            return Ok(n);
        }
        if !self.first_used {
            self.first_used = true;
            n += 1;
        }
        loop {
            if self.shape == Shape::Lines {
                n += self.reader.count_lines(Blank::Skip)?;
            } else {
                while self.reader.next_object(&self.limits)?.is_some() {
                    n += 1;
                }
            }
            if !self.next_file()? {
                return Ok(n);
            }
            n += usize::from(self.record.is_some());
        }
    }
}

fn next_record(reader: &mut ChunkReader, shape: Shape, limits: &InputLimits) -> Result<Option<Record>> {
    if shape != Shape::Lines {
        return reader.next_object(limits);
    }
    loop {
        match reader.next_line(limits)? {
            Some(line) if is_blank(reader.get(line)) => {}
            line => return Ok(line),
        }
    }
}
