//! Streaming CSV scanner.

use std::path::Path;

use crate::csv::Fields;
use crate::error::{Error, Result};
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

/// Reads one row at a time. The first line is the header.
pub struct Scanner {
    reader: ChunkReader,
    options: ScannerOptions,
    header: Vec<Vec<u8>>,
    fields: Fields,
    record: Record,
    /// Exceeding a limit ends the scan: every later call reports it again.
    failed: Option<Error>,
}

impl Scanner {
    pub fn open(path: impl AsRef<Path>, options: ScannerOptions) -> Result<Scanner> {
        Self::start(ChunkReader::open(path.as_ref(), options.chunk_size)?, options)
    }

    pub fn from_bytes(bytes: impl Into<Vec<u8>>, options: ScannerOptions) -> Result<Scanner> {
        Self::start(ChunkReader::from_bytes(bytes.into(), options.chunk_size)?, options)
    }

    pub(crate) fn start(mut reader: ChunkReader, options: ScannerOptions) -> Result<Scanner> {
        let record = reader.next_line(&options.limits)?.ok_or(Error::EmptyFile)?;
        let mut fields = Fields::default();
        let line = reader.get(record);
        if has_lone_cr(line) {
            return Err(Error::UnsupportedLineEnding);
        }
        fields.split(line, options.delimiter, &options.limits, None)?;
        let header = fields.row(line).iter().map(copy).collect::<Result<_>>()?;
        Ok(Scanner { reader, options, header, fields, record, failed: None })
    }

    pub(crate) fn has_more(&self) -> bool {
        self.reader.has_more(true)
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
        let Some(record) = self.reader.next_line(&self.options.limits)? else { return Ok(false) };
        self.record = record;
        let line = self.reader.get(record);
        self.fields.split(line, self.options.delimiter, &self.options.limits, self.options.stop_after_column)?;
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
            return self.reader.count_lines(crate::reader::Blank::Count);
        }
        let mut n = 0;
        while self.advance()? {
            n += 1;
        }
        Ok(n)
    }
}
