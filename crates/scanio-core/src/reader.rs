//! Chunked reading, one record at a time, in constant memory.

use std::fs::File;
use std::io::{self, Cursor, Read, Seek};
use std::path::Path;

use memchr::memchr;

use crate::error::{Error, Result};
use crate::json::decode_string;
use crate::limits::InputLimits;
use crate::memory::{append, push, zeroed};
use crate::mistake::{find_mistake, Mistake};
use crate::quoting::{Quoting, RecordCount, MAX_MULTILINE};

pub const DEFAULT_CHUNK_SIZE: usize = 256 * 1024;

/// Some programs, such as Excel, put this in front of UTF-8 text. It is not part
/// of the first column's name.
pub(crate) const BOM: &[u8] = b"\xef\xbb\xbf";

enum Input {
    File(File),
    Bytes(Cursor<Vec<u8>>),
    /// A pipe: it can only be read once.
    Stream(Box<dyn Read + Send>),
}

/// Opens a file that can be read more than once, and returns its size.
pub(crate) fn open_file(path: &Path) -> Result<(File, u64)> {
    // Before opening, because that waits if nothing writes to a pipe yet.
    let kind = std::fs::metadata(path)?;
    if !kind.is_file() && !kind.is_dir() {
        return Err(Error::NotAFile);
    }
    let file = File::open(path)?;
    match file.metadata()?.len() {
        0 => Err(Error::EmptyFile),
        size => Ok((file, size)),
    }
}

/// Whether only white space and commas are in `data`, the text between two
/// objects.
#[inline]
fn separates(data: &[u8]) -> bool {
    data.iter().all(|c| matches!(c, b',' | b' ' | b'\t' | b'\n' | b'\r'))
}

/// What stands between the records, over any number of chunks.
#[derive(Clone, Copy)]
pub(crate) struct Gap {
    shape: Shape,
    last: Last,
}

#[derive(Clone, Copy, PartialEq)]
enum Last {
    Nothing,
    Object,
    Comma,
}

impl Gap {
    pub(crate) fn new(shape: Shape, after_object: bool) -> Gap {
        Gap { shape, last: if after_object { Last::Object } else { Last::Nothing } }
    }

    /// Where the next object of `data` or the end of the list is, if only white
    /// space comes before it, and in a list one comma between two objects. Else the
    /// position of what is wrong.
    #[inline]
    pub(crate) fn next(&mut self, data: &[u8]) -> std::result::Result<Option<usize>, usize> {
        let is_list = self.shape == Shape::List;
        for (i, c) in data.iter().enumerate() {
            match c {
                b' ' | b'\t' | b'\n' | b'\r' => {}
                b',' if is_list && self.last == Last::Object => self.last = Last::Comma,
                b'{' if !is_list || self.last != Last::Object => {
                    self.last = Last::Object;
                    return Ok(Some(i));
                }
                b']' if is_list && self.last != Last::Comma => return Ok(Some(i)),
                _ => return Err(i),
            }
        }
        Ok(None)
    }

    fn expected(&self) -> &'static str {
        match self.last {
            _ if self.shape != Shape::List => "expected an object",
            Last::Nothing => "expected an object or ]",
            Last::Object => "expected a comma or ] after an object",
            Last::Comma => "expected an object after a comma",
        }
    }
}

/// Whether an object that has got as far as `start`, the first line, can go on
/// with `next`.
fn may_follow(start: &[u8], next: u8) -> bool {
    let is_value = !matches!(next, b',' | b':' | b'}' | b']');
    match start.iter().rev().find(|c| !matches!(c, b' ' | b'\t' | b'\r' | b'\n')) {
        Some(b'{') => matches!(next, b'"' | b'}'),
        Some(b'[') => is_value || next == b']',
        Some(b':') => is_value,
        Some(b',') if innermost(start) == Some(b'[') => is_value,
        Some(b',') => next == b'"',
        _ => !is_value,
    }
}

/// The last bracket in `text` that is not closed.
fn innermost(text: &[u8]) -> Option<u8> {
    let mut open = Vec::new();
    let mut pos = 0;
    while let Some(&c) = text.get(pos) {
        match c {
            b'"' => {
                pos += 1;
                while text.get(pos).is_some_and(|&c| c != b'"') {
                    pos += 1 + (text[pos] == b'\\') as usize;
                }
            }
            b'{' | b'[' => open.push(c),
            b'}' | b']' => {
                open.pop();
            }
            _ => {}
        }
        pos += 1;
    }
    open.pop()
}

fn count_newlines(data: &[u8]) -> usize {
    memchr::memchr_iter(b'\n', data).count()
}

/// Where the current record is. Records that fit in one chunk stay in the
/// chunk; the others are assembled in `joined`.
#[derive(Clone, Copy)]
pub(crate) enum Record {
    Chunk { start: usize, end: usize },
    Joined { end: usize },
}

/// How the records of a JSON input follow each other.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Shape {
    /// One object on each line.
    Lines,
    /// `[{...}, {...}]`
    List,
    /// Objects over several lines, one or more.
    Objects,
}

pub(crate) struct ChunkReader {
    input: Input,
    chunk: Vec<u8>,
    len: usize,
    pos: usize,
    eof: bool,
    shape: Shape,
    gap: Gap,
    /// The closing `]` of the list has been read.
    list_ended: bool,
    /// How many objects are open around the list.
    outer: usize,
    joined: Vec<u8>,
    /// Where `chunk` starts in the input.
    base: u64,
    /// The lines before `chunk`, if they are counted.
    lines: Option<usize>,
    mistake: Option<Mistake>,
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
        let (mut file, _) = open_file(path)?;
        let mut start = Vec::with_capacity(BOM.len());
        Read::by_ref(&mut file).take(BOM.len() as u64).read_to_end(&mut start)?;
        if start != BOM {
            file.rewind()?;
            return Self::new(Input::File(file), chunk_size);
        }
        Ok(ChunkReader { base: BOM.len() as u64, ..Self::new(Input::File(file), chunk_size)? })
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

    pub(crate) fn from_stream(mut stream: Box<dyn Read + Send>, chunk_size: usize) -> Result<ChunkReader> {
        if chunk_size == 0 {
            return Err(Error::InvalidChunkSize);
        }
        let mut start = Vec::with_capacity(BOM.len());
        Read::by_ref(&mut stream).take(BOM.len() as u64).read_to_end(&mut start)?;
        if start.is_empty() {
            return Err(Error::EmptyFile);
        }
        if start != BOM {
            stream = Box::new(Cursor::new(start).chain(stream));
        }
        // It cannot be read again to find a mistake.
        Ok(ChunkReader { lines: Some(0), ..Self::new(Input::Stream(stream), chunk_size)? })
    }

    fn new(input: Input, chunk_size: usize) -> Result<ChunkReader> {
        Ok(ChunkReader {
            input,
            chunk: zeroed(chunk_size)?,
            len: 0,
            pos: 0,
            eof: false,
            shape: Shape::Lines,
            gap: Gap::new(Shape::Lines, false),
            list_ended: false,
            outer: 0,
            joined: Vec::new(),
            base: 0,
            lines: None,
            mistake: None,
        })
    }

    pub(crate) fn fill(&mut self) -> Result<()> {
        if let Some(lines) = &mut self.lines {
            *lines += count_newlines(&self.chunk[..self.len]);
        }
        self.base += self.len as u64;
        self.len = 0;
        self.pos = 0;
        self.read_more()
    }

    /// Reads into the free part of the chunk, which is not empty.
    fn read_more(&mut self) -> Result<()> {
        let free = &mut self.chunk[self.len..];
        let n = loop {
            let read = match &mut self.input {
                Input::File(f) => f.read(free),
                Input::Bytes(b) => b.read(free),
                Input::Stream(s) => s.read(free),
            };
            match read {
                Ok(n) => break n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e.into()),
            }
        };
        self.len += n;
        self.eof |= n == 0;
        Ok(())
    }

    /// The first byte that is not white space, without consuming anything.
    /// `None` if there is none in the first chunk.
    pub(crate) fn first_byte(&mut self) -> Result<Option<u8>> {
        loop {
            if let Some(i) = first_text(self.pending()) {
                return Ok(Some(self.chunk[self.pos + i]));
            }
            if self.eof || self.len == self.chunk.len() {
                return Ok(None);
            }
            self.read_more()?;
        }
    }

    /// Whether the next line, or any of the next object, has been read already.
    pub(crate) fn has_more(&self) -> bool {
        if self.shape == Shape::Lines { memchr(b'\n', self.pending()).is_some() } else { !separates(self.pending()) }
    }

    /// Finds out how the records follow each other, and moves to the first one.
    /// Returns it too if it had to be read for that. `at` is the name of a list
    /// inside an object, such as `data.items`, whose elements are the records.
    pub(crate) fn find_records(&mut self, at: Option<&[u8]>, limits: &InputLimits) -> Result<(Shape, u64, Option<Record>)> {
        let first = self.skip_space()?;
        if let Some(at) = at {
            if first != Some(b'{') || !self.enter(at)? {
                return Err(Error::UnknownList);
            }
            self.shape = Shape::List;
        } else if first == Some(b'[') {
            self.pos += 1;
            self.shape = Shape::List;
        }
        self.gap = Gap::new(self.shape, false);
        let start = self.base + self.pos as u64;
        let record = if self.shape == Shape::Lines && first == Some(b'{') { Some(self.first_object(limits)?) } else { None };
        Ok((self.shape, start, record))
    }

    /// The first line, or if its object goes on after it, the whole object.
    fn first_object(&mut self, limits: &InputLimits) -> Result<Record> {
        let Some(line) = self.next_line(limits)? else { return Err(Error::InvalidJson) };
        let mut scan = ObjectScan::default();
        scan.start();
        // Text before the brace was skipped.
        if scan.find_end(&self.get(line)[1..]).is_some() {
            return Ok(line);
        }
        if let Record::Chunk { start, end } = line {
            append(&mut self.joined, &self.chunk[start..end])?;
        }
        push(&mut self.joined, b'\n')?;
        self.shape = Shape::Objects;
        self.gap = Gap::new(self.shape, true);
        // A line that is cut off does not go on. Without this the next lines would
        // all be read in search of the end.
        while let Some(c) = self.peek()? {
            if !matches!(c, b' ' | b'\t' | b'\r' | b'\n') {
                let goes_on = !scan.in_string && may_follow(&self.joined, c);
                if !goes_on {
                    push(&mut self.joined, c)?;
                    self.pos += 1;
                    return Err(self.unfinished());
                }
                return match self.object(limits, scan)? {
                    Some(record) => Ok(record),
                    None => Err(Error::InvalidJson),
                };
            }
            push(&mut self.joined, c)?;
            self.pos += 1;
        }
        Err(self.unfinished())
    }

    /// The next byte, without consuming it.
    fn peek(&mut self) -> Result<Option<u8>> {
        while self.pos >= self.len {
            if self.eof {
                return Ok(None);
            }
            self.fill()?;
        }
        Ok(Some(self.chunk[self.pos]))
    }

    fn skip_space(&mut self) -> Result<Option<u8>> {
        loop {
            match self.peek()? {
                Some(_) => match first_text(self.pending()) {
                    Some(i) => {
                        self.pos += i;
                        return Ok(Some(self.chunk[self.pos]));
                    }
                    None => self.pos = self.len,
                },
                None => return Ok(None),
            }
        }
    }

    /// Moves behind the `[` of the list called `at` in the object that comes next.
    /// Everything before it is skipped without being kept.
    fn enter(&mut self, at: &[u8]) -> Result<bool> {
        self.pos += 1;
        self.outer += 1;
        let mut c = self.skip_space()?;
        while c != Some(b'}') {
            let key = self.key(c)?;
            let value = self.skip_space()?;
            match at.strip_prefix(&key[..]) {
                Some(b"") if value == Some(b'[') => {
                    self.pos += 1;
                    return Ok(true);
                }
                Some([b'.', inside @ ..]) if value == Some(b'{') => {
                    if self.enter(inside)? {
                        return Ok(true);
                    }
                }
                _ => self.skip_value(value)?,
            }
            c = self.after_value()?;
        }
        self.pos += 1;
        self.outer -= 1;
        Ok(false)
    }

    /// Reads a key that starts with `c`, and the colon.
    fn key(&mut self, c: Option<u8>) -> Result<Vec<u8>> {
        if c != Some(b'"') {
            return Err(self.fail("expected a key in double quotes"));
        }
        let mut raw = Vec::new();
        self.string(Some(&mut raw))?;
        let mut key = Vec::new();
        if decode_string(&raw, &mut key).is_err() {
            return Err(self.fail("a string with a wrong \\ escape"));
        }
        if self.skip_space()? != Some(b':') {
            return Err(self.fail("expected : after a key"));
        }
        self.pos += 1;
        Ok(key)
    }

    /// The next key's quote, or the brace that ends the object.
    fn after_value(&mut self) -> Result<Option<u8>> {
        match self.skip_space()? {
            Some(b',') => {
                self.pos += 1;
                match self.skip_space()? {
                    Some(b'}') => Err(self.fail("a comma before }")),
                    c => Ok(c),
                }
            }
            Some(b'}') => Ok(Some(b'}')),
            _ => Err(self.fail("expected a comma or } after a value")),
        }
    }

    /// Skips the string that comes next, and copies what is between its quotes.
    fn string(&mut self, mut copy: Option<&mut Vec<u8>>) -> Result<()> {
        self.pos += 1;
        loop {
            if self.peek()?.is_none() {
                return Err(self.fail("a string without its closing quote"));
            }
            let found = memchr::memchr2(b'"', b'\\', self.pending());
            let end = found.map_or(self.len, |i| self.pos + i);
            if let Some(copy) = copy.as_deref_mut() {
                append(copy, &self.chunk[self.pos..end])?;
            }
            self.pos = end;
            match found {
                None => {}
                Some(_) if self.chunk[end] == b'"' => {
                    self.pos += 1;
                    return Ok(());
                }
                Some(_) => {
                    self.pos += 1;
                    let escaped = self.peek()?;
                    if let (Some(copy), Some(c)) = (copy.as_deref_mut(), escaped) {
                        append(copy, &[b'\\', c])?;
                    }
                    self.pos += escaped.is_some() as usize;
                }
            }
        }
    }

    /// Skips the value that starts with `c`.
    fn skip_value(&mut self, c: Option<u8>) -> Result<()> {
        match c {
            Some(b'"') => return self.string(None),
            Some(b'{' | b'[') => {}
            Some(b',' | b'}' | b']' | b':') | None => return Err(self.fail("expected a value")),
            Some(_) => {
                while self.peek()?.is_some_and(|c| !b",}] \t\r\n".contains(&c)) {
                    self.pos += 1;
                }
                return Ok(());
            }
        }
        let mut depth = 0usize;
        loop {
            match self.peek()? {
                None => return Err(self.fail("an object or a list that does not end")),
                Some(b'"') => {
                    self.string(None)?;
                    continue;
                }
                Some(b'{' | b'[') => depth += 1,
                Some(b'}' | b']') => depth -= 1,
                Some(_) => {}
            }
            self.pos += 1;
            if depth == 0 {
                return Ok(());
            }
        }
    }

    /// After the list of [`ChunkReader::find_records`] has ended: the objects
    /// around it must end too, and nothing may follow. The records of a second
    /// object would be missing without anyone noticing.
    fn leave(&mut self) -> Result<()> {
        let is_inside = self.outer > 0;
        while self.outer > 0 {
            while let Some(b'"') = self.after_value()? {
                self.key(Some(b'"'))?;
                let value = self.skip_space()?;
                self.skip_value(value)?;
            }
            if self.peek()? != Some(b'}') {
                return Err(self.fail("expected a key in double quotes"));
            }
            self.pos += 1;
            self.outer -= 1;
        }
        match self.skip_space()? {
            None => Ok(()),
            Some(b'{') if is_inside => Err(Error::SeveralObjects),
            Some(_) if is_inside => Err(self.fail("text after the end of the object")),
            Some(_) => Err(self.fail("text after the end of the list")),
        }
    }

    /// [`ChunkReader::leave`] for a file whose list ends before `list_end`.
    pub(crate) fn check_after_list(path: &Path, list_end: u64, at: Option<&[u8]>) -> Result<()> {
        let mut reader = Self::open(path, DEFAULT_CHUNK_SIZE)?;
        reader.find_records(at, &InputLimits::UNLIMITED)?;
        let Input::File(file) = &mut reader.input else { return Ok(()) };
        file.seek(io::SeekFrom::Start(list_end))?;
        (reader.pos, reader.len, reader.eof) = (0, 0, false);
        reader.leave()
    }

    /// Counts lines from now on, for [`ChunkReader::mistake`].
    pub(crate) fn count_lines_read(&mut self) {
        self.lines = Some(0);
    }

    fn line_of(&self, pos: usize) -> Option<usize> {
        self.lines.map(|n| n + 1 + count_newlines(&self.chunk[..pos]))
    }

    /// The input is wrong at the current position.
    fn fail(&mut self, what: &'static str) -> Error {
        self.mistake = self.line_of(self.pos).map(|line| Mistake { line, what });
        Error::InvalidJson
    }

    /// `joined` is an object that does not end.
    fn unfinished(&mut self) -> Error {
        self.mistake = self.mistake_in(Record::Joined { end: self.joined.len() });
        Error::InvalidJson
    }

    /// What was wrong with the input, if reading failed, or else with `record`,
    /// the last one that was read.
    pub(crate) fn mistake(&self, record: Option<Record>) -> Option<Mistake> {
        self.mistake.or_else(|| self.mistake_in(record?))
    }

    fn mistake_in(&self, record: Record) -> Option<Mistake> {
        let text = self.get(record);
        let line = match record {
            Record::Chunk { start, .. } => self.line_of(start)?,
            Record::Joined { .. } => {
                // The end of a line is not part of it.
                let end = self.pos - (self.pos > 0 && self.chunk[self.pos - 1] == b'\n' && self.shape == Shape::Lines) as usize;
                self.line_of(end)?.saturating_sub(count_newlines(text)).max(1)
            }
        };
        let (at, what) = match first_text(text) {
            Some(i) if text[i] != b'{' => (i, "expected an object"),
            _ => find_mistake(text).unwrap_or((0, "an object that cannot be read")),
        };
        Some(Mistake { line: line + count_newlines(&text[..at]), what })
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

    /// The next line that is not blank, for the header of a CSV file.
    pub(crate) fn first_csv_line(&mut self, limits: &InputLimits) -> Result<Option<Record>> {
        loop {
            match self.next_line(limits)? {
                Some(line) if self.get(line).is_empty() => {}
                line => return Ok(line),
            }
        }
    }

    /// The line that [`ChunkReader::next_line`] returned last ends inside quotes:
    /// the whole CSV record that it starts.
    #[cold]
    pub(crate) fn finish_record(&mut self, line: Record, delimiter: u8, limits: &InputLimits) -> Result<Record> {
        if let Record::Chunk { start, .. } = line {
            append(&mut self.joined, &self.chunk[start..self.pos])?;
        } else if self.pos > 0 && self.chunk[self.pos - 1] == b'\n' {
            push(&mut self.joined, b'\n')?;
        } else {
            return Err(Error::UnterminatedQuote);
        }
        let mut quoting = Quoting::open(delimiter);
        loop {
            let rest = &self.chunk[self.pos..self.len];
            let end = quoting.find_end(rest);
            let part = &rest[..end.unwrap_or(rest.len())];
            limits.check_record(self.joined.len(), part.len())?;
            if self.joined.len() + part.len() > MAX_MULTILINE {
                return Err(Error::UnterminatedQuote);
            }
            append(&mut self.joined, part)?;
            self.pos = end.map_or(self.len, |end| self.pos + end + 1);
            if end.is_none() && !self.eof {
                self.fill()?;
                continue;
            }
            if quoting.is_open() {
                return Err(Error::UnterminatedQuote);
            }
            return Ok(Record::Joined { end: without_cr(&self.joined) });
        }
    }

    /// The next `{...}`. `None` at the closing `]` of a list, and an error if the
    /// input ends without one.
    pub(crate) fn next_object(&mut self, limits: &InputLimits) -> Result<Option<Record>> {
        self.joined.clear();
        if self.list_ended {
            return Ok(None);
        }
        self.object(limits, ObjectScan::default())
    }

    /// `scan` has seen the start of the object if that is in `joined`.
    fn object(&mut self, limits: &InputLimits, mut scan: ObjectScan) -> Result<Option<Record>> {
        loop {
            let mut start = self.pos;
            if !scan.started() {
                match self.gap.next(&self.chunk[self.pos..self.len]) {
                    Err(at) => {
                        self.pos += at;
                        return Err(self.fail(self.gap.expected()));
                    }
                    Ok(None) => self.pos = self.len,
                    Ok(Some(i)) if self.chunk[start + i] == b']' => {
                        self.pos = start + i + 1;
                        self.list_ended = true;
                        self.leave()?;
                        return Ok(None);
                    }
                    Ok(Some(i)) => {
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
                return match self.shape {
                    _ if scan.started() => Err(self.unfinished()),
                    Shape::List => Err(self.fail("a list without its closing ]")),
                    _ => Ok(None),
                };
            }
            self.fill()?;
        }
    }

    /// Consumes the rest of the input and counts its lines with text.
    pub(crate) fn count_lines(&mut self) -> Result<usize> {
        let mut lines = LineCount::default();
        self.for_each_chunk(|chunk| lines.add(chunk))?;
        Ok(lines.total())
    }

    /// Consumes the rest of the input, from the start of a CSV record on, and
    /// counts its records.
    pub(crate) fn count_records(&mut self, delimiter: u8) -> Result<usize> {
        let mut records = RecordCount::new(delimiter);
        self.for_each_chunk(|chunk| records.add(chunk))?;
        records.total()
    }

    /// Calls `f` with the rest of the input.
    fn for_each_chunk(&mut self, mut f: impl FnMut(&[u8])) -> Result<()> {
        loop {
            if self.pos >= self.len {
                if self.eof {
                    return Ok(());
                }
                self.fill()?;
            }
            f(self.pending());
            self.pos = self.len;
        }
    }
}

/// Where the first byte that is not white space is.
pub(crate) fn first_text(data: &[u8]) -> Option<usize> {
    data.iter().position(|c| !matches!(c, b' ' | b'\t' | b'\n' | b'\r'))
}

/// Counts lines with text over a run of chunks. A last line without a newline
/// counts.
#[derive(Default)]
pub(crate) struct LineCount {
    lines: usize,
    /// The current line has text.
    unfinished: bool,
}

impl LineCount {
    pub(crate) fn add(&mut self, mut data: &[u8]) {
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
