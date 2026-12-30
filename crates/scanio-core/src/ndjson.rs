//! Streaming scanner for newline-delimited JSON and for one JSON array of
//! objects.

use std::path::Path;

use crate::error::{Error, Result};
use crate::json::{JsonFields, JsonHeader};
use crate::limits::InputLimits;
use crate::memory::copy;
use crate::reader::{is_blank, Blank, ChunkReader, Record, DEFAULT_CHUNK_SIZE};
use crate::row::Row;

#[derive(Clone, Debug)]
pub struct NdjsonOptions {
    pub limits: InputLimits,
    pub chunk_size: usize,
    /// Rows end after this column.
    pub stop_after_column: Option<usize>,
    /// Columns to look for in every record although the first one lacks them.
    /// Reading to the end without finding one is an `UnknownColumn` error.
    pub extra_columns: Vec<Vec<u8>>,
}

impl Default for NdjsonOptions {
    fn default() -> Self {
        NdjsonOptions { limits: InputLimits::UNLIMITED, chunk_size: DEFAULT_CHUNK_SIZE, stop_after_column: None, extra_columns: Vec::new() }
    }
}

/// Reads one object at a time. Lines with nothing but white space are skipped. The keys of the first object are the header, and
/// that object is also the first row.
pub struct NdjsonScanner {
    reader: ChunkReader,
    limits: InputLimits,
    is_array: bool,
    header: JsonHeader,
    want: usize,
    /// The first record, kept until it has been returned as a row.
    first: Vec<u8>,
    first_used: bool,
    /// `None` while the current row is `first`.
    record: Option<Record>,
    fields: JsonFields,
    failed: Option<Error>,
}

impl NdjsonScanner {
    pub fn open(path: impl AsRef<Path>, options: NdjsonOptions) -> Result<NdjsonScanner> {
        Self::start(ChunkReader::open(path.as_ref(), options.chunk_size)?, options)
    }

    pub fn from_bytes(bytes: impl Into<Vec<u8>>, options: NdjsonOptions) -> Result<NdjsonScanner> {
        Self::start(ChunkReader::from_bytes(bytes.into(), options.chunk_size)?, options)
    }

    pub(crate) fn start(mut reader: ChunkReader, options: NdjsonOptions) -> Result<NdjsonScanner> {
        let limits = options.limits;
        let is_array = reader.starts_an_array()?;
        let (first, mut header) = match next_record(&mut reader, is_array, &limits)? {
            Some(first) => {
                let first = reader.get(first);
                limits.check_json_fields(first)?;
                (copy(first)?, JsonHeader::from_object(first)?)
            }
            // `[]` is a table without rows.
            None if is_array => (Vec::new(), JsonHeader::without_records()?),
            None => return Err(Error::EmptyFile),
        };
        header.add_columns(&options.extra_columns);
        let columns = header.names.len();
        Ok(NdjsonScanner {
            first,
            first_used: header.no_records,
            reader,
            limits,
            is_array,
            header,
            want: options.stop_after_column.map_or(columns, |s| s.saturating_add(1).min(columns)),
            record: None,
            fields: JsonFields::default(),
            failed: None,
        })
    }

    /// Adds columns like [`NdjsonOptions::extra_columns`]. Only before the first
    /// row.
    pub(crate) fn add_columns(&mut self, names: &[Vec<u8>]) {
        self.header.add_columns(names);
        self.want = self.header.names.len();
    }

    pub(crate) fn has_more(&self) -> bool {
        !self.first_used || self.reader.has_more(!self.is_array)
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

    pub(crate) fn into_header(self) -> JsonHeader {
        self.header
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
            self.record = next_record(&mut self.reader, self.is_array, &self.limits)?;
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
        if !self.is_array {
            return Ok(n + self.reader.count_lines(Blank::Skip)?);
        }
        while self.reader.next_object(&self.limits)?.is_some() {
            n += 1;
        }
        Ok(n)
    }
}

fn next_record(reader: &mut ChunkReader, is_array: bool, limits: &InputLimits) -> Result<Option<Record>> {
    if is_array {
        return reader.next_object(limits);
    }
    loop {
        match reader.next_line(limits)? {
            Some(line) if is_blank(reader.get(line)) => {}
            line => return Ok(line),
        }
    }
}
