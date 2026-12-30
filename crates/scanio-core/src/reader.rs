//! Chunked reading, one record at a time, in constant memory.

use std::fs::File;
use std::io::{self, Cursor, Read, Seek};
use std::path::Path;

use memchr::memchr;

use crate::error::{Error, Result};
use crate::limits::InputLimits;
use crate::memory::{append, zeroed};

pub const DEFAULT_CHUNK_SIZE: usize = 256 * 1024;

/// Some programs, such as Excel, put this in front of UTF-8 text. It is not part
/// of the first column's name.
pub(crate) const BOM: &[u8] = b"\xef\xbb\xbf";

enum Input {
    File(File),
    Bytes(Cursor<Vec<u8>>),
}

/// Where the current record is. Records that fit in one chunk stay in the
/// chunk; the others are assembled in `joined`.
#[derive(Clone, Copy)]
pub(crate) enum Record {
    Chunk { start: usize, end: usize },
    Joined { end: usize },
}

pub(crate) struct ChunkReader {
    input: Input,
    chunk: Vec<u8>,
    len: usize,
    pos: usize,
    eof: bool,
    joined: Vec<u8>,
}

/// Follows one JSON object from its `{` to the matching `}`.
#[derive(Default)]
pub(crate) struct ObjectScan {
    depth: usize,
    in_string: bool,
    escape: bool,
}

impl ObjectScan {
    pub(crate) fn started(&self) -> bool {
        self.depth > 0
    }

    /// Consumes bytes of an object that has started. Returns the position after
    /// the closing brace, or `None` if `data` ends first.
    pub(crate) fn find_end(&mut self, data: &[u8]) -> Option<usize> {
        let mut i = 0;
        while i < data.len() {
            if self.escape {
                self.escape = false;
                i += 1;
                continue;
            }
            if self.in_string {
                i += memchr::memchr2(b'"', b'\\', &data[i..])?;
                if data[i] == b'"' {
                    self.in_string = false;
                } else {
                    self.escape = true;
                }
            } else {
                i += memchr::memchr3(b'"', b'{', b'}', &data[i..])?;
                match data[i] {
                    b'"' => self.in_string = true,
                    b'{' => self.depth += 1,
                    _ => {
                        self.depth -= 1;
                        if self.depth == 0 {
                            return Some(i + 1);
                        }
                    }
                }
            }
            i += 1;
        }
        None
    }

    pub(crate) fn start(&mut self) {
        *self = ObjectScan { depth: 1, ..Default::default() };
    }
}

impl ChunkReader {
    pub(crate) fn open(path: &Path, chunk_size: usize) -> Result<ChunkReader> {
        if chunk_size == 0 {
            return Err(Error::InvalidChunkSize);
        }
        let mut file = File::open(path)?;
        if file.metadata()?.len() == 0 {
            return Err(Error::EmptyFile);
        }
        let mut start = Vec::with_capacity(BOM.len());
        Read::by_ref(&mut file).take(BOM.len() as u64).read_to_end(&mut start)?;
        if start != BOM {
            file.rewind()?;
        }
        Self::new(Input::File(file), chunk_size)
    }

    pub(crate) fn from_bytes(bytes: Vec<u8>, chunk_size: usize) -> Result<ChunkReader> {
        if chunk_size == 0 {
            return Err(Error::InvalidChunkSize);
        }
        if bytes.is_empty() {
            return Err(Error::EmptyFile);
        }
        let start = if bytes.starts_with(BOM) { BOM.len() } else { 0 };
        let mut bytes = Cursor::new(bytes);
        bytes.set_position(start as u64);
        Self::new(Input::Bytes(bytes), chunk_size)
    }

    fn new(input: Input, chunk_size: usize) -> Result<ChunkReader> {
        Ok(ChunkReader { input, chunk: zeroed(chunk_size)?, len: 0, pos: 0, eof: false, joined: Vec::new() })
    }

    pub(crate) fn fill(&mut self) -> Result<()> {
        let n = loop {
            let read = match &mut self.input {
                Input::File(f) => f.read(&mut self.chunk),
                Input::Bytes(b) => b.read(&mut self.chunk),
            };
            match read {
                Ok(n) => break n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e.into()),
            }
        };
        self.len = n;
        self.pos = 0;
        self.eof |= n == 0;
        Ok(())
    }

    /// Skips white space. Whether a `[` comes next.
    pub(crate) fn starts_an_array(&mut self) -> Result<bool> {
        while !self.eof {
            if let Some(i) = first_text(self.pending()) {
                self.pos += i;
                return Ok(self.chunk[self.pos] == b'[');
            }
            self.fill()?;
        }
        Ok(false)
    }

    /// What has been read but not consumed.
    fn pending(&self) -> &[u8] {
        &self.chunk[self.pos..self.len]
    }

    #[inline]
    pub(crate) fn get(&self, record: Record) -> &[u8] {
        match record {
            Record::Chunk { start, end } => &self.chunk[start..end],
            Record::Joined { end } => &self.joined[..end],
        }
    }

    /// The next line without its line ending.
    #[inline]
    pub(crate) fn next_line(&mut self, limits: &InputLimits) -> Result<Option<Record>> {
        self.joined.clear();
        loop {
            if self.pos < self.len {
                let (start, rest) = (self.pos, &self.chunk[self.pos..self.len]);
                let newline = memchr(b'\n', rest);
                let part = &rest[..newline.unwrap_or(rest.len())];
                limits.check_record(self.joined.len(), part.len())?;
                if newline.is_some() {
                    self.pos = start + part.len() + 1;
                    if self.joined.is_empty() {
                        return Ok(Some(Record::Chunk { start, end: start + without_cr(part) }));
                    }
                    append(&mut self.joined, part)?;
                    return Ok(Some(Record::Joined { end: without_cr(&self.joined) }));
                }
                append(&mut self.joined, part)?;
                self.pos = self.len;
            }
            if self.eof {
                if self.joined.is_empty() {
                    return Ok(None);
                }
                return Ok(Some(Record::Joined { end: without_cr(&self.joined) }));
            }
            self.fill()?;
        }
    }

    /// The next `{...}` of a JSON array. `None` at the closing `]`.
    pub(crate) fn next_object(&mut self, limits: &InputLimits) -> Result<Option<Record>> {
        self.joined.clear();
        let mut scan = ObjectScan::default();
        loop {
            let mut start = self.pos;
            if !scan.started() {
                match memchr::memchr2(b'{', b']', self.pending()) {
                    None => self.pos = self.len,
                    Some(i) if self.chunk[start + i] == b']' => {
                        // What follows is not read, now or by a later call.
                        self.pos = self.len;
                        self.eof = true;
                        return Ok(None);
                    }
                    Some(i) => {
                        start += i;
                        self.pos = start + 1;
                        scan.start();
                    }
                }
            }
            if scan.started() {
                let end = scan.find_end(&self.chunk[self.pos..self.len]);
                self.pos = end.map_or(self.len, |e| self.pos + e);
                let part = &self.chunk[start..self.pos];
                limits.check_record(self.joined.len(), part.len())?;
                if end.is_some() && self.joined.is_empty() {
                    return Ok(Some(Record::Chunk { start, end: self.pos }));
                }
                append(&mut self.joined, part)?;
                if end.is_some() {
                    return Ok(Some(Record::Joined { end: self.joined.len() }));
                }
            }
            if self.eof {
                return if scan.started() { Err(Error::InvalidJson) } else { Ok(None) };
            }
            self.fill()?;
        }
    }

    /// Consumes the rest of the input and counts its lines.
    pub(crate) fn count_lines(&mut self, blank: Blank) -> Result<usize> {
        let mut lines = LineCount::new(blank);
        loop {
            if self.pos >= self.len {
                if self.eof {
                    break;
                }
                self.fill()?;
                if self.len == 0 {
                    break;
                }
            }
            lines.add(self.pending());
            self.pos = self.len;
        }
        Ok(lines.total())
    }
}

/// Where the first byte that is not white space is.
pub(crate) fn first_text(data: &[u8]) -> Option<usize> {
    data.iter().position(|c| !matches!(c, b' ' | b'\t' | b'\n' | b'\r'))
}

/// Whether lines with nothing but white space count.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Blank {
    Count,
    Skip,
}

/// Counts lines over a run of chunks. A last line without a newline counts.
pub(crate) struct LineCount {
    blank: Blank,
    lines: usize,
    /// The current line has started, or, without blank lines, has text.
    unfinished: bool,
}

impl LineCount {
    pub(crate) fn new(blank: Blank) -> LineCount {
        LineCount { blank, lines: 0, unfinished: false }
    }

    pub(crate) fn add(&mut self, mut data: &[u8]) {
        let Some(&last) = data.last() else { return };
        if self.blank == Blank::Count {
            self.lines += memchr::memchr_iter(b'\n', data).count();
            self.unfinished = last != b'\n';
            return;
        }
        while let Some(n) = memchr(b'\n', data) {
            self.lines += (self.unfinished || !is_blank(&data[..n])) as usize;
            self.unfinished = false;
            data = &data[n + 1..];
        }
        self.unfinished |= !is_blank(data);
    }

    pub(crate) fn total(&self) -> usize {
        self.lines + self.unfinished as usize
    }
}

/// Whether there is nothing but white space in `line`.
#[inline]
pub(crate) fn is_blank(line: &[u8]) -> bool {
    line.iter().all(|c| matches!(c, b' ' | b'\t' | b'\r'))
}

/// The length of `line` without one trailing carriage return.
#[inline]
pub(crate) fn without_cr(line: &[u8]) -> usize {
    line.len() - (line.last() == Some(&b'\r')) as usize
}
