//! Streaming CSV scanner.

use std::collections::VecDeque;
use std::path::Path;

use crate::csv::Fields;
use crate::error::{Error, Result};
use crate::files::NextFile;
use crate::limits::InputLimits;
use crate::memory::copy;
use crate::reader::{ChunkReader, Record, DEFAULT_CHUNK_SIZE};
use crate::row::Row;

#[derive(Clone, Copy, Debug)]
pub struct ScannerOptions {
    pub limits: InputLimits,
    pub delimiter: u8,
    pub chunk_size: usize,
    /// Do not split fields after this column.
    pub stop_after_column: Option<usize>,
}

impl Default for ScannerOptions {
    fn default() -> Self {
        ScannerOptions {
            limits: InputLimits::UNLIMITED,
            delimiter: b',',
            chunk_size: DEFAULT_CHUNK_SIZE,
            stop_after_column: None,
        }
    }
}

/// Whether text follows a carriage return outside quotes. Then the lines of the
/// file end with that alone, and all of them would be one header.
fn has_lone_cr(header: &[u8]) -> bool {
    let end = header.iter().rposition(|&c| c != b'\r').map_or(0, |i| i + 1);
    memchr::memchr_iter(b'\r', &header[..end]).any(|i| memchr::memchr_iter(b'"', &header[..i]).count() % 2 == 0)
}

/// Splits the record that starts with `line`, the last one read. If a quoted field
/// goes on after it, reads the rest of the record too.
#[inline]
fn split(
    reader: &mut ChunkReader,
    fields: &mut Fields,
    line: Record,
    ScannerOptions { delimiter, limits, .. }: &ScannerOptions,
    stop: Option<usize>,
) -> Result<Record> {
    match fields.split(reader.get(line), *delimiter, limits, stop) {
        Ok(()) => Ok(line),
        Err(Error::UnterminatedQuote) => {
            let record = reader.finish_record(line, *delimiter, limits)?;
            fields.split(reader.get(record), *delimiter, limits, stop)?;
            Ok(record)
        }
        Err(e) => Err(e),
    }
}

/// Reads one row at a time. The first one that is not a blank line is the header.
pub struct Scanner {
    reader: ChunkReader,
    options: ScannerOptions,
    header: Vec<Vec<u8>>,
    fields: Fields,
    record: Record,
    /// Exceeding a limit ends the scan: every later call reports it again.
    failed: Option<Error>,
    /// Files whose rows follow.
    rest: VecDeque<NextFile>,
    /// See [`NextFile::order`]. Of the file that is being read.
    order: Option<Vec<usize>>,
}

impl Scanner {
    pub fn open(path: impl AsRef<Path>, options: ScannerOptions) -> Result<Scanner> {
        Self::start(ChunkReader::open(path.as_ref(), options.chunk_size)?, options)
    }

    pub fn from_bytes(bytes: impl Into<Vec<u8>>, options: ScannerOptions) -> Result<Scanner> {
        Self::start(ChunkReader::from_bytes(bytes.into(), options.chunk_size)?, options)
    }

    pub(crate) fn start(mut reader: ChunkReader, options: ScannerOptions) -> Result<Scanner> {
        let line = reader.first_csv_line(&options.limits)?.ok_or(Error::EmptyFile)?;
        if has_lone_cr(reader.get(line)) {
            return Err(Error::UnsupportedLineEnding);
        }
        let mut fields = Fields::default();
        let record = split(&mut reader, &mut fields, line, &options, None)?;
        let header = fields.row(reader.get(record)).iter().map(copy).collect::<Result<_>>()?;
        Ok(Scanner { reader, options, header, fields, record, failed: None, rest: VecDeque::new(), order: None })
    }

    pub(crate) fn set_rest(&mut self, rest: Vec<NextFile>) {
        self.rest = rest.into();
    }

    /// Goes on with the next file, behind its header. `false` if there is none.
    #[cold]
    fn next_file(&mut self) -> Result<bool> {
        let Some(next) = self.rest.pop_front() else { return Ok(false) };
        self.reader = ChunkReader::open(&next.path, self.options.chunk_size)?;
        if let Some(line) = self.reader.first_csv_line(&self.options.limits)? {
            split(&mut self.reader, &mut self.fields, line, &self.options, None)?;
        }
        self.order = next.order;
        Ok(true)
    }

    pub(crate) fn has_more(&self) -> bool {
        self.reader.has_more()
    }

    pub fn header(&self) -> &[Vec<u8>] {
        &self.header
    }

    /// Moves to the next row. `false` at the end of the file.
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

    #[inline]
    fn try_advance(&mut self) -> Result<bool> {
        let line = loop {
            match self.reader.next_line(&self.options.limits)? {
                Some(line) => break line,
                None if self.next_file()? => {}
                None => return Ok(false),
            }
        };
        let stop = if self.order.is_none() { self.options.stop_after_column } else { None };
        self.record = split(&mut self.reader, &mut self.fields, line, &self.options, stop)?;
        if let Some(order) = &self.order {
            self.fields.reorder(order)?;
        }
        Ok(true)
    }

    /// The row [`Scanner::advance`] moved to.
    #[inline]
    pub fn row(&self) -> Row<'_> {
        self.fields.row(self.reader.get(self.record))
    }

    /// The current record as it is in the file.
    pub fn line(&self) -> &[u8] {
        self.reader.get(self.record)
    }

    /// Consumes and counts the remaining rows without splitting them.
    pub fn count_remaining(&mut self) -> Result<usize> {
        if let Some(e) = self.failed {
            return Err(e);
        }
        if !self.options.limits.enabled() {
            let mut n = self.reader.count_records(self.options.delimiter)?;
            while self.next_file()? {
                n += self.reader.count_records(self.options.delimiter)?;
            }
            return Ok(n);
        }
        let mut n = 0;
        while self.advance()? {
            n += 1;
        }
        Ok(n)
    }
}
