//! Whole-file operations spread over threads.
//!
//! The file is cut into byte ranges that end at line breaks, or between objects
//! for a JSON array. Each worker reads its range through its own small buffer
//! with positional reads, so memory grows with the number of threads and not
//! with the file. Records are independent, so results do not depend on how the
//! file was cut.

use std::cell::Cell;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;

use memchr::memchr;

use crate::aggregate::{Aggregate, Groups};
use crate::csv::Fields;
use crate::counts::{Counts, Frequencies};
use crate::error::{Error, Result};
use crate::files::Files;
use crate::json::{JsonFields, JsonHeader};
use crate::limits::InputLimits;
use crate::memory::{append, push, reserve, with_room, zeroed};
use crate::number::parse_numeric;
use crate::order::{Best, Unsorted};
use crate::query::{matches, Format, Query, QueryOptions};
use crate::quoting::RecordCount;
use crate::reader::{
    is_blank, open_file, without_cr, ChunkReader, Gap, LineCount, ObjectScan, Shape, BOM, DEFAULT_CHUNK_SIZE,
};
use crate::row::{OwnedRow, Row};
use crate::stats::{self, ColumnStats};
use crate::validate::{CheckOptions, Checked, Checker};

const WORKER_CHUNK: usize = 1024 * 1024;
const MIN_BYTES_PER_THREAD: u64 = 64 * 1024;

/// How many worker threads this process has started. For tests.
static THREADS_STARTED: AtomicUsize = AtomicUsize::new(0);

pub fn threads_started() -> usize {
    THREADS_STARTED.load(Ordering::Relaxed)
}

#[derive(Clone, Copy, Debug)]
struct Range {
    start: u64,
    end: u64,
}

/// An open file read at explicit positions, so threads can share it.
struct SharedFile {
    path: PathBuf,
    /// Not kept open if there are several files: a process can only have so many.
    file: Option<Arc<File>>,
    /// After a byte order mark.
    start: u64,
    size: u64,
    /// For JSON.
    shape: Shape,
    /// Where the first record starts, for JSON that is not one record on each line.
    records: u64,
    /// Behind the `]` of the list, once a thread has found it.
    list_end: AtomicU64,
}

impl SharedFile {
    fn open(path: &Path, keep_open: bool) -> Result<SharedFile> {
        let (file, size) = open_file(path)?;
        let mut head = [0; BOM.len()];
        let has_bom = Self::read_at(&file, &mut head, 0)? == BOM.len() && head == BOM;
        Ok(SharedFile {
            path: path.to_owned(),
            file: keep_open.then(|| Arc::new(file)),
            start: if has_bom { BOM.len() as u64 } else { 0 },
            size,
            shape: Shape::Lines,
            records: 0,
            list_end: AtomicU64::new(0),
        })
    }

    fn file(&self) -> Result<Arc<File>> {
        match &self.file {
            Some(file) => Ok(file.clone()),
            None => Ok(Arc::new(File::open(&self.path)?)),
        }
    }

    fn read_at(file: &File, buf: &mut [u8], pos: u64) -> Result<usize> {
        loop {
            #[cfg(unix)]
            let read = std::os::unix::fs::FileExt::read_at(file, buf, pos);
            #[cfg(windows)]
            let read = std::os::windows::fs::FileExt::seek_read(file, buf, pos);
            // WebAssembly in a browser: one thread, so nothing else moves the position.
            #[cfg(target_os = "wasi")]
            let read = std::io::Seek::seek(&mut &*file, std::io::SeekFrom::Start(pos))
                .and_then(|_| std::io::Read::read(&mut &*file, buf));
            match read {
                Ok(n) => return Ok(n),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// Calls `f` with consecutive pieces of `range`.
    fn for_each_chunk(&self, range: Range, mut f: impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
        let mut buf = zeroed(WORKER_CHUNK.min((range.end - range.start) as usize))?;
        let mut pos = range.start;
        let file = self.file()?;
        while pos < range.end {
            let want = (range.end - pos).min(buf.len() as u64) as usize;
            let n = Self::read_at(&file, &mut buf[..want], pos)?;
            if n == 0 {
                break;
            }
            f(&buf[..n])?;
            pos += n as u64;
        }
        Ok(())
    }

    /// Calls `f` with each line of `range`, without its line ending.
    fn for_each_line(&self, range: Range, mut f: impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
        // The start of a line that began in an earlier chunk.
        let mut partial: Vec<u8> = Vec::new();
        self.for_each_chunk(range, |mut chunk| {
            while let Some(n) = memchr(b'\n', chunk) {
                let part = &chunk[..n];
                chunk = &chunk[n + 1..];
                if partial.is_empty() {
                    f(&part[..without_cr(part)])?;
                } else {
                    append(&mut partial, part)?;
                    f(&partial[..without_cr(&partial)])?;
                    partial.clear();
                }
            }
            append(&mut partial, chunk)
        })?;
        if partial.is_empty() {
            Ok(())
        } else {
            f(&partial[..without_cr(&partial)])
        }
    }

    /// Calls `f` with each `{...}` in `range`, up to the end of the list. If the
    /// records are a list, the range that goes to the end of the file must have
    /// that end.
    fn for_each_object(&self, range: Range, mut f: impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
        let mut partial: Vec<u8> = Vec::new();
        let mut scan = ObjectScan::default();
        let mut ended = false;
        let mut base = range.start;
        let mut gap = Gap::new(self.shape, range.start != self.records);
        self.for_each_chunk(range, |chunk| {
            let mut pos = 0;
            let chunk_start = base;
            base += chunk.len() as u64;
            while !ended {
                let mut start = pos;
                if !scan.started() {
                    let found = gap.next(&chunk[pos..]).map_err(|_| Error::InvalidJson)?;
                    let Some(i) = found else { return Ok(()) };
                    start = pos + i;
                    pos = start + 1;
                    if chunk[start] == b']' {
                        ended = true;
                        self.list_end.store(chunk_start + pos as u64, Ordering::Relaxed);
                        return Ok(());
                    }
                    scan.start();
                }
                let Some(end) = scan.find_end(&chunk[pos..]) else {
                    return append(&mut partial, &chunk[start..]);
                };
                pos += end;
                if partial.is_empty() {
                    f(&chunk[start..pos])?;
                } else {
                    append(&mut partial, &chunk[start..pos])?;
                    f(&partial)?;
                    partial.clear();
                }
            }
            Ok(())
        })?;
        let may_end = range.end < self.size || self.shape != Shape::List;
        let complete = ended || (!scan.started() && may_end);
        if complete { Ok(()) } else { Err(Error::InvalidJson) }
    }

    /// Calls `f` with the position after each object, the first one
    /// at or after `start`. Returns where they end.
    fn for_each_object_end(&self, start: u64, mut f: impl FnMut(u64)) -> Result<u64> {
        let mut scan = ObjectScan::default();
        let mut base = start;
        let mut gap = Gap::new(self.shape, false);
        let mut array_end = None;
        self.for_each_chunk(Range { start, end: self.size }, |chunk| {
            let mut pos = 0;
            while array_end.is_none() {
                if !scan.started() {
                    let found = gap.next(&chunk[pos..]).map_err(|_| Error::InvalidJson)?;
                    let Some(i) = found else { break };
                    pos += i + 1;
                    if chunk[pos - 1] == b']' {
                        array_end = Some(base + pos as u64);
                        break;
                    }
                    scan.start();
                }
                let Some(end) = scan.find_end(&chunk[pos..]) else { break };
                pos += end;
                f(base + pos as u64);
            }
            base += chunk.len() as u64;
            Ok(())
        })?;
        if let Some(end) = array_end {
            self.list_end.store(end, Ordering::Relaxed);
            return Ok(end);
        }
        if self.shape == Shape::List || scan.started() { Err(Error::InvalidJson) } else { Ok(self.size) }
    }

    /// The start of the first line that begins after `pos`.
    fn after_next_newline(&self, pos: u64) -> Result<u64> {
        let mut found = None;
        let mut at = pos;
        let file = self.file()?;
        let mut buf = zeroed(64 * 1024)?;
        while found.is_none() && at < self.size {
            let n = Self::read_at(&file, &mut buf, at)?;
            if n == 0 {
                break;
            }
            found = memchr(b'\n', &buf[..n]).map(|i| at + i as u64 + 1);
            at += n as u64;
        }
        Ok(found.unwrap_or(self.size).min(self.size))
    }

    /// Cuts the lines from `start` on into at most `n` ranges.
    fn split_lines(&self, start: u64, n: usize) -> Result<Vec<Range>> {
        let step = (self.size - start) / n as u64;
        let mut ranges = with_room(n)?;
        let mut from = start;
        while ranges.len() + 1 < n && from < self.size {
            let end = self.after_next_newline(from + step)?;
            ranges.push(Range { start: from, end });
            from = end;
        }
        ranges.push(Range { start: from, end: self.size });
        Ok(ranges)
    }

    /// Cuts the objects into at most `n` ranges.
    fn split_objects(&self, start: u64, n: usize) -> Result<Vec<Range>> {
        if n == 1 {
            return Ok(vec![Range { start, end: self.size }]);
        }
        let step = self.size / n as u64;
        let mut ranges = with_room(n)?;
        let mut from = start;
        let array_end = self.for_each_object_end(start, |end| {
            if end >= from + step && ranges.len() + 1 < n {
                ranges.push(Range { start: from, end });
                from = end;
            }
        })?;
        ranges.push(Range { start: from, end: array_end });
        Ok(ranges)
    }

    /// Behind a list only the rest of the object around it may follow, if there is
    /// one.
    fn check_after_list(&self, at: Option<&[u8]>) -> Result<()> {
        if self.shape != Shape::List {
            return Ok(());
        }
        ChunkReader::check_after_list(&self.path, self.list_end.load(Ordering::Relaxed), at)
    }
}

/// `requested` of zero means one per CPU. Small inputs get fewer, because
/// starting a thread would cost more than it saves.
fn thread_count(requested: usize, bytes: u64) -> usize {
    let requested = if requested == 0 { thread::available_parallelism().map_or(1, |n| n.get()) } else { requested };
    let useful = (bytes / MIN_BYTES_PER_THREAD).max(1);
    requested.min(usize::try_from(useful).unwrap_or(usize::MAX)).max(1)
}

/// Runs `work` on every range, on at most `threads` threads, and returns the
/// results in the order of the ranges.
fn run<R: Copy + Sync, T: Send>(ranges: &[R], threads: usize, work: impl Fn(R) -> Result<T> + Sync) -> Result<Vec<Result<T>>> {
    let threads = threads.min(ranges.len());
    if threads <= 1 {
        return Ok(ranges.iter().map(|&range| work(range)).collect());
    }
    let next = AtomicUsize::new(0);
    let worker = || {
        let mut done = Vec::new();
        while let Some((i, &range)) = Some(next.fetch_add(1, Ordering::Relaxed)).and_then(|i| Some((i, ranges.get(i)?))) {
            done.push((i, work(range)));
        }
        done
    };
    thread::scope(|scope| {
        let mut handles = Vec::with_capacity(threads);
        for _ in 0..threads {
            handles.push(thread::Builder::new().spawn_scoped(scope, worker).map_err(|_| Error::SystemResources)?);
            THREADS_STARTED.fetch_add(1, Ordering::Relaxed);
        }
        let mut done = Vec::with_capacity(ranges.len());
        for handle in handles {
            done.extend(handle.join().map_err(|_| Error::Unexpected)?);
        }
        done.sort_unstable_by_key(|&(i, _)| i);
        Ok(done.into_iter().map(|(_, result)| result).collect())
    })
}

fn sum(counts: Vec<Result<usize>>) -> Result<usize> {
    counts.into_iter().sum()
}

/// The results, or the error of the last worker that failed.
fn all<T>(results: Vec<Result<T>>) -> Result<Vec<T>> {
    let failed = results.iter().rev().find_map(|r| r.as_ref().err().copied());
    match failed {
        Some(e) => Err(e),
        None => Ok(results.into_iter().flatten().collect()),
    }
}

/// How many rows the file has, by counting lines or objects without parsing.
pub fn count_rows(path: impl AsRef<Path>, threads: usize) -> Result<usize> {
    count_rows_as(path.as_ref(), &QueryOptions::default(), threads)
}

fn count_rows_as(path: &Path, options: &QueryOptions, threads: usize) -> Result<usize> {
    let format = options.format.unwrap_or_else(|| Format::of(path));
    if !options.more_files.is_empty() {
        let one = QueryOptions { format: Some(format), delimiter: options.delimiter, at: options.at.clone(), ..Default::default() };
        let table = Table::open(path, options)?;
        // Without a line in it a file has no rows here.
        let count = |part: &Part| match count_rows_as(&part.file.path, &one, threads) {
            Err(Error::EmptyFile) => Ok(0),
            n => n,
        };
        return table.parts.iter().map(count).sum();
    }
    let mut file = SharedFile::open(path, true)?;
    if format == Format::Ndjson {
        let mut reader = ChunkReader::open(path, DEFAULT_CHUNK_SIZE)?;
        let (shape, start, _) = reader.find_records(options.at.as_deref(), &InputLimits::UNLIMITED)?;
        (file.shape, file.records) = (shape, start);
        if shape != Shape::Lines {
            let mut n = 0;
            file.for_each_object_end(start, |_| n += 1)?;
            file.check_after_list(options.at.as_deref())?;
            return Ok(n);
        }
    } else if options.at.is_some() {
        return Err(Error::UnknownList);
    }
    // The rows are not read, but without line ends there is nothing to count.
    if format == Format::Csv && Query::open(path, QueryOptions { format: Some(format), ..Default::default() }).err() == Some(Error::UnsupportedLineEnding) {
        return Err(Error::UnsupportedLineEnding);
    }
    let threads = thread_count(threads, file.size);
    let ranges = file.split_lines(file.start, threads)?;
    let lines = sum(run(&ranges, threads, |range| {
        if format == Format::Csv {
            let mut records = RecordCount::new(options.delimiter());
            file.for_each_chunk(range, |chunk| {
                records.add(chunk);
                Ok(())
            })?;
            return records.total();
        }
        let mut lines = LineCount::default();
        file.for_each_chunk(range, |chunk| {
            lines.add(chunk);
            Ok(())
        })?;
        Ok(lines.total())
    })?)?;
    match format {
        _ if lines == 0 => Err(Error::EmptyFile),
        Format::Csv => Ok(lines - 1),
        Format::Ndjson => Ok(lines),
    }
}

/// The rows of a file, or of several, for several threads.
struct Table<'a> {
    /// In the order of the rows.
    parts: Vec<Part>,
    options: &'a QueryOptions,
    header: Vec<Vec<u8>>,
    /// `None` for CSV.
    json: Option<JsonHeader>,
    /// Which extra columns any thread has seen.
    seen: Vec<AtomicBool>,
}

struct Part {
    file: SharedFile,
    /// Where the rows start.
    start: u64,
    /// See [`crate::files::NextFile::order`].
    order: Option<Vec<usize>>,
}

/// A range of one of the parts.
#[derive(Clone, Copy)]
struct Piece {
    part: usize,
    range: Range,
}

/// Which columns of a row are looked at.
#[derive(Clone, Copy)]
enum Need {
    /// Up to this one, or all. A JSON record that is broken behind it is only
    /// an error if it does not end.
    UpTo(Option<usize>),
    /// Up to this one, but a record that is broken behind it is an error.
    Checked(usize),
    /// Up to this one to decide about a row, and then all of it.
    AllAfter(usize),
}

impl Part {
    /// `records`: for JSON, how the records follow each other and where they
    /// start.
    fn new(mut file: SharedFile, records: Option<(Shape, u64)>, order: Option<Vec<usize>>) -> Result<Part> {
        let start = match records {
            None => file.after_next_newline(0)?,
            Some((Shape::Lines, _)) => file.start,
            Some((shape, start)) => {
                (file.shape, file.records) = (shape, start);
                start
            }
        };
        Ok(Part { file, start, order })
    }

    fn split(&self, n: usize) -> Result<Vec<Range>> {
        match self.file.shape {
            Shape::Lines => self.file.split_lines(self.start, n),
            _ => self.file.split_objects(self.start, n),
        }
    }
}

impl<'a> Table<'a> {
    fn open(path: &'a Path, options: &'a QueryOptions) -> Result<Table<'a>> {
        let several = !options.more_files.is_empty();
        let all = QueryOptions {
            format: options.format,
            delimiter: options.delimiter,
            extra_columns: options.extra_columns.clone(),
            at: options.at.clone(),
            more_files: options.more_files.clone(),
            ..Default::default()
        };
        // Before the query: of a file that cannot be read this error comes first.
        let file = if several { None } else { Some(SharedFile::open(path, true)?) };
        let Files { first, path, rest } = Files::open(path, &all)?;
        let file = match file {
            Some(file) => file,
            None => SharedFile::open(path, false)?,
        };
        let header = first.header().to_vec();
        let (json, records) = match first.into_json_parts() {
            None => (None, None),
            Some((header, shape, start)) => (Some(header), Some((shape, start))),
        };
        let mut parts = vec![Part::new(file, records, None)?];
        for next in rest {
            let records = match &json {
                None => None,
                Some(_) => {
                    let mut reader = ChunkReader::open(&next.path, DEFAULT_CHUNK_SIZE)?;
                    let (shape, start, _) = reader.find_records(options.at.as_deref(), &InputLimits::UNLIMITED)?;
                    Some((shape, start))
                }
            };
            parts.push(Part::new(SharedFile::open(&next.path, false)?, records, next.order)?);
        }
        // Without records nothing says which columns exist.
        let no_records = json.as_ref().is_some_and(|h| h.no_records);
        let seen = options.extra_columns.iter().map(|_| AtomicBool::new(no_records)).collect();
        Ok(Table { parts, options, header, json, seen })
    }

    fn bytes_of(&self, part: &Part) -> u64 {
        part.file.size - if self.json.is_none() { part.start } else { 0 }
    }

    fn bytes(&self) -> u64 {
        self.parts.iter().map(|part| self.bytes_of(part)).sum()
    }

    /// Cuts the rows into about `n` pieces, at least one for each file.
    fn pieces(&self, n: usize) -> Result<Vec<Piece>> {
        let bytes = u128::from(self.bytes().max(1));
        let mut pieces = Vec::new();
        for (i, part) in self.parts.iter().enumerate() {
            // Not more than `n`, because a part is not larger than all of them.
            let share = (n as u128 * u128::from(self.bytes_of(part))).div_ceil(bytes) as usize;
            pieces.extend(part.split(share.max(1))?.into_iter().map(|range| Piece { part: i, range }));
        }
        Ok(pieces)
    }

    /// Calls `take` for the rows of `piece` that match the predicates and that
    /// `wants` accepts.
    fn read<T>(
        &self,
        piece: Piece,
        need: Need,
        out: T,
        wants: impl Fn(&T, Row<'_>) -> bool,
        take: impl Fn(&mut T, Row<'_>) -> Result<()>,
    ) -> Result<T> {
        self.read_records(piece, need, out, wants, |out, row, _| take(out, row))
    }

    /// Like `read`. `take` also gets [`JsonFields::is_usual`].
    fn read_records<T>(
        &self,
        piece: Piece,
        need: Need,
        mut out: T,
        wants: impl Fn(&T, Row<'_>) -> bool,
        take: impl Fn(&mut T, Row<'_>, bool) -> Result<()>,
    ) -> Result<T> {
        let QueryOptions { predicates, negate, .. } = self.options;
        let accepts = |out: &T, row: Row<'_>| matches(row, predicates, *negate) && wants(out, row);
        let Part { file, order, .. } = &self.parts[piece.part];
        let Some(header) = &self.json else {
            let delimiter = self.options.delimiter();
            let stop = match need {
                _ if order.is_some() => None,
                Need::UpTo(column) => column,
                Need::Checked(column) | Need::AllAfter(column) => Some(column),
            };
            let mut fields = Fields::default();
            file.for_each_line(piece.range, |line| {
                fields.split(line, delimiter, &InputLimits::UNLIMITED, stop)?;
                if let Some(order) = order {
                    fields.reorder(order)?;
                }
                if accepts(&out, fields.row(line)) {
                    if let Need::AllAfter(_) = need {
                        fields.split_rest(line, delimiter)?;
                    }
                    take(&mut out, fields.row(line), false)?;
                }
                Ok(())
            })?;
            return Ok(out);
        };
        let all = header.names.len();
        let want = if let Need::UpTo(Some(column)) = need { all.min(column.saturating_add(1)) } else { all };
        let mut fields = JsonFields::default();
        let mut each = |record: &[u8]| {
            fields.read(record, header, want)?;
            if accepts(&out, fields.row(record)) { take(&mut out, fields.row(record), fields.is_usual()) } else { Ok(()) }
        };
        if file.shape != Shape::Lines {
            file.for_each_object(piece.range, each)?;
        } else {
            file.for_each_line(piece.range, |line| if is_blank(line) { Ok(()) } else { each(line) })?;
        }
        for (all, &one) in self.seen.iter().zip(fields.seen()) {
            all.fetch_or(one, Ordering::Relaxed);
        }
        Ok(out)
    }

    /// Reads the file in blocks on several threads. `merge` gets the result of
    /// each block in file order, up to the first that failed, and returns whether
    /// to go on. The next blocks start only after that. So memory depends on the
    /// size of a block and not on that of the file.
    fn read_blocks<S: Sync, T: Send>(
        &self,
        threads: usize,
        block: u64,
        mut state: S,
        read: impl Fn(&S, Piece) -> Result<T> + Sync,
        mut merge: impl FnMut(&mut S, T) -> Result<bool>,
    ) -> Result<S> {
        let bytes = self.bytes();
        let threads = thread_count(threads, bytes);
        // Smaller blocks for a small file, so that every thread has one.
        let n = usize::try_from(bytes.div_ceil(block)).unwrap_or(usize::MAX).max(threads);
        let pieces = self.pieces(n)?;
        let mut pieces = &pieces[..];
        while !pieces.is_empty() {
            // One for each thread, or more of them if they are from small files.
            let mut bytes = 0;
            let fits = |(i, piece): &(usize, &Piece)| {
                bytes += piece.range.end - piece.range.start;
                *i < threads || bytes <= block.saturating_mul(threads as u64)
            };
            let now;
            (now, pieces) = pieces.split_at(pieces.iter().enumerate().take_while(fits).count());
            for part in run(now, threads, |piece| read(&state, piece))? {
                if !merge(&mut state, part?)? {
                    return Ok(state);
                }
            }
        }
        self.finish()?;
        Ok(state)
    }

    /// After the last row: an extra column that no row had does not exist.
    fn finish(&self) -> Result<()> {
        for part in &self.parts {
            part.file.check_after_list(self.options.at.as_deref())?;
        }
        if self.seen.iter().all(|s| s.load(Ordering::Relaxed)) { Ok(()) } else { Err(Error::UnknownColumn) }
    }

    /// How many fields of a row are not extra columns.
    fn visible(&self) -> usize {
        match self.json {
            None => usize::MAX,
            Some(_) => self.header.len() - self.options.extra_columns.len(),
        }
    }

    fn last_column(&self, others: impl IntoIterator<Item = usize>) -> usize {
        crate::last_column(&self.options.predicates, others).unwrap_or(0)
    }
}

/// How many rows match the predicates. Of the options only `format`,
/// `delimiter`, `predicates`, `negate` and `extra_columns` are used.
pub fn count_rows_where(path: impl AsRef<Path>, options: &QueryOptions, threads: usize) -> Result<usize> {
    let path = path.as_ref();
    if options.predicates.is_empty() {
        return if options.negate { Ok(0) } else { count_rows_as(path, options, threads) };
    }
    let table = Table::open(path, options)?;
    // In JSON every line is checked as a whole.
    let need = match table.json {
        None => Need::UpTo(crate::last_column(&options.predicates, [])),
        Some(_) => Need::UpTo(None),
    };
    let threads = thread_count(threads, table.bytes());
    let count = |piece| {
        table.read(piece, need, 0, |_, _| true, |n, _| {
            *n += 1;
            Ok(())
        })
    };
    let total = sum(run(&table.pieces(threads)?, threads, count)?)?;
    table.finish()?;
    Ok(total)
}

/// One column: the values back to back, and where each one ends. `offsets` has
/// one more entry than there are rows and starts with zero.
#[derive(Clone, Debug)]
pub struct Column {
    pub data: Vec<u8>,
    pub offsets: Vec<u32>,
}

impl Column {
    fn push(&mut self, value: &[u8]) -> Result<()> {
        append(&mut self.data, value)?;
        push(&mut self.offsets, u32::try_from(self.data.len()).map_err(|_| Error::ColumnTooLarge)?)
    }
}

/// All rows, column by column.
#[derive(Clone, Debug)]
pub struct Columns {
    pub columns: Vec<Column>,
    pub n_rows: usize,
    /// A row had more or fewer fields than there are columns. Not set if only
    /// some columns were asked for.
    pub ragged: bool,
}

impl Columns {
    pub fn new(n_columns: usize) -> Columns {
        Columns { columns: vec![Column { data: Vec::new(), offsets: vec![0] }; n_columns], n_rows: 0, ragged: false }
    }

    /// Fields past the last column are dropped. Missing ones are empty.
    pub fn push(&mut self, row: Row<'_>) -> Result<()> {
        self.ragged |= row.len() != self.columns.len();
        self.push_fields((0..self.columns.len()).map(|i| row.get(i).unwrap_or_default()))
    }

    fn push_fields<'f>(&mut self, fields: impl Iterator<Item = &'f [u8]>) -> Result<()> {
        for (column, field) in self.columns.iter_mut().zip(fields) {
            column.push(field)?;
        }
        self.n_rows += 1;
        Ok(())
    }

    fn concat(parts: Vec<Columns>, n_columns: usize) -> Result<Columns> {
        let mut parts = parts.into_iter();
        let mut all = parts.next().unwrap_or_else(|| Columns::new(n_columns));
        for part in parts {
            all.n_rows += part.n_rows;
            all.ragged |= part.ragged;
            for (to, from) in all.columns.iter_mut().zip(part.columns) {
                let base = to.data.len();
                if u32::try_from(base + from.data.len()).is_err() {
                    return Err(Error::ColumnTooLarge);
                }
                append(&mut to.data, &from.data)?;
                reserve(&mut to.offsets, from.offsets.len())?;
                to.offsets.extend(from.offsets[1..].iter().map(|&o| base as u32 + o));
            }
        }
        Ok(all)
    }
}

/// Reads the matching rows of a file into columns: those in `options.columns`,
/// or all. `limit`, `limits` and `chunk_size` are not used.
pub fn scan_columns(path: impl AsRef<Path>, options: &QueryOptions, threads: usize) -> Result<Columns> {
    let table = Table::open(path.as_ref(), options)?;
    let n_columns = options.columns.as_ref().map_or(table.header.len() - options.extra_columns.len(), Vec::len);
    if table.bytes() == 0 {
        return Ok(Columns::new(0));
    }
    let need = match (&options.columns, &options.predicates[..]) {
        (None, [_, ..]) => Need::AllAfter(table.last_column([])),
        _ => Need::UpTo(options.stop_after_column),
    };
    let threads = thread_count(threads, table.bytes());
    let parts = run(&table.pieces(threads)?, threads, |piece| {
        table.read(piece, need, Columns::new(n_columns), |_, _| true, |out, row| match &options.columns {
            Some(columns) => out.push_fields(columns.iter().map(|&c| row.get(c).unwrap_or_default())),
            None => out.push(row.head(table.visible())),
        })
    })?;
    let parts = all(parts)?;
    table.finish()?;
    Columns::concat(parts, n_columns)
}

/// Checks the rows of a file for [`crate::Validator`]. `visit` gets the blocks in
/// file order and returns whether to go on. Returns `false` without a call if
/// the file is better read by one thread.
pub(crate) fn check(
    path: &Path,
    format: Format,
    at: Option<Vec<u8>>,
    checker: &Checker,
    options: CheckOptions,
    threads: usize,
    mut visit: impl FnMut(Checked) -> Result<bool>,
) -> Result<bool> {
    let all = QueryOptions { format: Some(format), at, extra_columns: checker.extra_columns().to_vec(), ..Default::default() };
    let table = Table::open(path, &all)?;
    if thread_count(threads, table.bytes()) == 1 {
        return Ok(false);
    }
    let Part { file, start, .. } = &table.parts[0];
    if file.shape != Shape::Lines {
        // Finding the ranges reads the whole file. That is a waste if an early
        // row ends the search, and hides which error comes first.
        if options.stop_at_invalid || file.for_each_object_end(*start, |_| ()).is_err() {
            return Ok(false);
        }
    }
    let read = |_: &(), piece| {
        let stopped = Cell::new(false);
        let part = (Checked::default(), Vec::new());
        let read = table.read(piece, Need::UpTo(None), part, |_, _| true, |(checked, errors), row| {
            checker.add(checked, errors, row, options)?;
            if options.stop_at_invalid && checked.rows_invalid > 0 {
                stopped.set(true);
                return Err(Error::Unexpected);
            }
            Ok(())
        });
        match read {
            Err(_) if stopped.get() => Ok(Checked { rows: 1, rows_invalid: 1, ..Default::default() }),
            read => Ok(read?.0),
        }
    };
    // Rows that are kept take several times the memory of the block they are from.
    let keeps_rows = options.valid_as_csv || options.keep_errors == usize::MAX;
    let block = if keeps_rows { BLOCK / 8 } else { BLOCK };
    table.read_blocks(threads, block, (), read, |_, checked| visit(checked))?;
    Ok(true)
}

/// How much one worker reads before its results are merged.
const BLOCK: u64 = 8 * 1024 * 1024;

/// The options that the functions below leave to one thread.
fn is_special(options: &QueryOptions) -> bool {
    options.columns.is_some() || options.limit.is_some() || options.limits != InputLimits::UNLIMITED
}

/// [`crate::group_by`] for a file.
///
/// Workers only split and parse. The sums are made in file order on one thread,
/// so they are bit for bit the sums of a sequential scan.
pub fn group_by(
    path: impl AsRef<Path>,
    options: &QueryOptions,
    group_column: usize,
    agg_column: usize,
    threads: usize,
) -> Result<Groups> {
    if is_special(options) {
        return crate::group_by(&mut Query::open(path, options.clone())?, group_column, agg_column);
    }
    group_blocks(&Table::open(path.as_ref(), options)?, group_column, agg_column, threads, BLOCK)
}

fn group_blocks(table: &Table<'_>, group_column: usize, agg_column: usize, threads: usize, block: u64) -> Result<Groups> {
    let need = Need::Checked(table.last_column([group_column, agg_column]));
    // One block: its groups, and for each number the group and the value.
    type Block = (Groups, Vec<(u32, f64)>);
    let read = |_: &Groups, piece| {
        table.read(piece, need, Block::default(), |_, _| true, |(groups, values), row| {
            let Some(key) = row.get(group_column) else { return Ok(()) };
            let group = groups.position(key)?;
            if let Some(v) = row.get(agg_column).and_then(parse_numeric) {
                push(values, (u32::try_from(group).map_err(|_| Error::ColumnTooLarge)?, v))?;
            }
            Ok(())
        })
    };
    table.read_blocks(threads, block, Groups::default(), read, |total, (groups, values)| {
        let mut positions = with_room(groups.entries().len())?;
        for (key, _) in groups.entries() {
            positions.push(total.position(key)?);
        }
        for (group, v) in values {
            total.add(positions[group as usize], v);
        }
        Ok(true)
    })
}

/// [`crate::aggregate`] for a file, bit for bit as well.
pub fn aggregate(path: impl AsRef<Path>, options: &QueryOptions, column: usize, threads: usize) -> Result<Aggregate> {
    if is_special(options) {
        return crate::aggregate(&mut Query::open(path, options.clone())?, column);
    }
    let table = Table::open(path.as_ref(), options)?;
    let need = Need::UpTo(options.stop_after_column);
    let read = |_: &Aggregate, piece| {
        table.read(piece, need, Vec::new(), |_, _| true, |values, row| {
            match row.get(column).and_then(parse_numeric) {
                Some(v) => push(values, v),
                None => Ok(()),
            }
        })
    };
    table.read_blocks(threads, BLOCK, Aggregate::default(), read, |total, values| {
        values.into_iter().for_each(|v| total.add(v));
        Ok(true)
    })
}

/// [`crate::frequencies`] for a file, in the same order.
pub fn frequencies(path: impl AsRef<Path>, options: &QueryOptions, column: usize, threads: usize) -> Result<Frequencies> {
    if is_special(options) {
        return crate::frequencies(&mut Query::open(path, options.clone())?, column);
    }
    frequency_blocks(&Table::open(path.as_ref(), options)?, column, threads, BLOCK)
}

fn frequency_blocks(table: &Table<'_>, column: usize, threads: usize, block: u64) -> Result<Frequencies> {
    let need = Need::Checked(table.last_column([column]));
    let read = |_: &Counts, piece| {
        table.read(piece, need, Counts::default(), |_, _| true, |counts, row| counts.add(row.get(column).unwrap_or_default(), 1))
    };
    let counts = table.read_blocks(threads, block, Counts::default(), read, |total, counts| {
        total.merge(&counts)?;
        Ok(true)
    })?;
    counts.sorted()
}

/// [`crate::stats`] for a file, bit for bit.
pub fn stats(path: impl AsRef<Path>, options: &QueryOptions, threads: usize) -> Result<Vec<(Vec<u8>, ColumnStats)>> {
    if is_special(options) {
        return crate::stats(&mut Query::open(path, options.clone())?);
    }
    // The numbers of a block are kept until they are added up.
    stats_blocks(&Table::open(path.as_ref(), options)?, threads, BLOCK / 8)
}

fn stats_blocks(table: &Table<'_>, threads: usize, block: u64) -> Result<Vec<(Vec<u8>, ColumnStats)>> {
    let header = table.json.as_ref();
    let start = stats::Table::new(table.header.len(), header)?;
    let read = |total: &stats::Table, piece| {
        table.read_records(piece, Need::UpTo(None), total.next(header)?, |_, _| true, stats::Table::add)
    };
    let total = table.read_blocks(threads, block, start, read, |total, part| {
        total.merge(part)?;
        Ok(true)
    })?;
    Ok(total.finish(&table.header))
}

/// [`crate::top_k`] for a file, with the same rows in the same order even if
/// keys are equal.
///
/// Which of two equal rows stays depends on what came before. So each worker
/// hands over every row that could have made it, and those are then offered to
/// the real list in file order.
pub fn top_k(
    path: impl AsRef<Path>,
    options: &QueryOptions,
    column: usize,
    k: usize,
    descending: bool,
    threads: usize,
) -> Result<Vec<(f64, OwnedRow)>> {
    if is_special(options) {
        return crate::top_k(&mut Query::open(path, options.clone())?, column, k, descending);
    }
    top_k_blocks(&Table::open(path.as_ref(), options)?, column, k, descending, threads, BLOCK)
}

fn top_k_blocks(
    table: &Table<'_>,
    column: usize,
    k: usize,
    descending: bool,
    threads: usize,
    block: u64,
) -> Result<Vec<(f64, OwnedRow)>> {
    let need = Need::AllAfter(table.last_column([column]));
    let visible = table.visible();
    let key = |row: Row<'_>| row.get(column).and_then(parse_numeric);
    let read = |total: &Best<OwnedRow>, piece| {
        // The keys of the best rows of this block, and all rows that were ever
        // among them.
        let part = (Best::<()>::new(k, descending), Vec::new());
        let wants = |(best, _): &(Best<()>, _), row: Row<'_>| key(row).is_some_and(|key| best.accepts(key) && total.accepts(key));
        let part = table.read(piece, need, part, wants, |(best, rows), row| {
            if let Some(key) = key(row) {
                best.insert(key, ())?;
                push(rows, (key, row.head(visible).to_owned_row()?))?;
            }
            Ok(())
        })?;
        Ok(part.1)
    };
    let best = table.read_blocks(threads, block, Best::new(k, descending), read, |best, rows| {
        for (key, row) in rows {
            if best.accepts(key) {
                best.insert(key, row)?;
            }
        }
        Ok(true)
    })?;
    best.into_sorted()
}

/// [`crate::order_by`] for a file, with the same rows in the same order.
pub fn order_by(
    path: impl AsRef<Path>,
    options: &QueryOptions,
    column: usize,
    descending: bool,
    threads: usize,
) -> Result<Vec<OwnedRow>> {
    if is_special(options) {
        return crate::order_by(&mut Query::open(path, options.clone())?, column, descending);
    }
    let table = Table::open(path.as_ref(), options)?;
    let threads = thread_count(threads, table.bytes());
    let need = Need::AllAfter(table.last_column([]));
    let parts = run(&table.pieces(threads)?, threads, |piece| {
        table.read(piece, need, Unsorted::default(), |_, _| true, |rows, row| {
            rows.push(row.head(table.visible()), row.get(column), column)
        })
    })?;
    let mut rows = Unsorted::default();
    for part in all(parts)? {
        rows.append(part)?;
    }
    table.finish()?;
    rows.sort(column, descending, threads)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn group_by_in_blocks_is_the_sequential_group_by() {
        let mut text = String::from("key,value\n");
        for i in 0..3000u32 {
            // Sums of these depend on the order they are added in.
            let value = f64::from(i % 97) * 0.1 + 1e15 * f64::from(i % 5);
            text += &format!("k{},{}\n", i * i % 41, if i % 50 == 0 { "text".into() } else { value.to_string() });
        }
        text.pop();
        let path = std::env::temp_dir().join(format!("scanio_group_blocks_{}.csv", std::process::id()));
        std::fs::write(&path, &text).unwrap();
        let bits = |g: Groups| -> Vec<_> {
            g.into_entries().into_iter().map(|(k, a)| (k, a.count, a.sum.to_bits(), a.min.map(f64::to_bits), a.max.map(f64::to_bits))).collect()
        };
        let mut q = crate::Query::from_bytes(text.as_bytes(), Format::Csv, Default::default()).unwrap();
        let want = bits(crate::group_by(&mut q, 0, 1).unwrap());
        let options = QueryOptions::default();
        let table = Table::open(&path, &options).unwrap();
        for threads in [1, 2, 3, 8] {
            for block in [9, 100, 4096, 1 << 20] {
                let got = group_blocks(&table, 0, 1, threads, block).unwrap();
                assert_eq!(bits(got), want, "{threads} threads, blocks of {block}");
                // Many equal keys, so which rows stay depends on the order.
                for (k, descending) in [(0, true), (1, true), (7, true), (7, false), (500, true)] {
                    let mut q = Query::open(&path, QueryOptions::default()).unwrap();
                    let want = crate::top_k(&mut q, 1, k, descending).unwrap();
                    assert_eq!(top_k_blocks(&table, 1, k, descending, threads, block).unwrap(), want, "{k} {descending}");
                }
            }
        }
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn statistics_in_blocks_are_the_sequential_ones() {
        let mut text = String::from("id,g,v,when,ok,mixed,none\n");
        for i in 0..3000u64 {
            let (id, v) = (9_007_199_254_740_992 + i * 7919 % 3000, (i % 97) as f64 * 0.1 + 1e15 * (i % 5) as f64);
            let mixed = if i == 2000 { "text".into() } else { i.to_string() };
            text += &format!("{id},k{},{v},2024-01-{:02},{},{mixed},\n", i * i % 41, i % 28 + 1, i % 3 == 0);
        }
        let path = std::env::temp_dir().join(format!("scanio_stats_blocks_{}.csv", std::process::id()));
        std::fs::write(&path, &text).unwrap();
        let open = || Query::open(&path, QueryOptions::default()).unwrap();
        let want = crate::stats(&mut open()).unwrap();
        let named = want.clone();
        let want: Vec<_> = named.iter().map(|(_, c)| c.clone()).collect();
        let types: Vec<_> = want.iter().map(ColumnStats::type_name).collect();
        assert_eq!(types, ["integer", "string", "float", "datetime", "boolean", "string", "empty"]);
        // Their floats are equal.
        assert_eq!(want[0].range(), Some((&b"9007199254740992"[..], &b"9007199254743991"[..])));
        assert_eq!(want[3].range(), Some((&b"2024-01-01"[..], &b"2024-01-28"[..])));
        assert_eq!((want[1].range(), want[5].range(), want[5].avg()), (None, None, None));
        assert_eq!(want[2].avg(), crate::aggregate(&mut open(), 2).unwrap().avg());
        let options = QueryOptions::default();
        let table = Table::open(&path, &options).unwrap();
        for threads in [1, 2, 3, 8] {
            for block in [9, 100, 4096, 1 << 20] {
                assert_eq!(stats_blocks(&table, threads, block).unwrap(), named, "{threads} threads, blocks of {block}");
                let (got, want) = (frequency_blocks(&table, 1, threads, block).unwrap(), crate::frequencies(&mut open(), 1).unwrap());
                assert!(got.iter().eq(want.iter()));
            }
        }
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn json_columns_that_come_late_in_blocks() {
        let mut lines = vec![r#"{"a":1,"user":{"id":1},"n":null}"#.to_string()];
        for i in 0..2000 {
            lines.push(match i % 1000 {
                400 => r#"{"a":1,"user":{"id":2,"late":{"x":5}},"n":0.1}"#.into(),
                401 => r#"{"a":1,"user":null}"#.into(),
                402 => r#"{"b":0.3,"user":{},"n":{"m":[1]}}"#.into(),
                700 => r#"{"a":1,"o":{"p":1}}"#.into(),
                500.. => format!(r#"{{"a":{i},"user":{{"id":3}},"n":2,"b":{}}}"#, i as f64 * 0.1),
                _ => r#"{"a":1,"user":{"id":1},"n":null}"#.into(),
            });
        }
        lines.push(r#"{"o":"text","e":{},"b":7,"b":8,"z":null,"\u0065s\"c":1}"#.into());
        let path = std::env::temp_dir().join(format!("scanio_late_blocks_{}.ndjson", std::process::id()));
        std::fs::write(&path, lines.join("\n")).unwrap();
        let options = QueryOptions::default();
        let want = crate::stats(&mut Query::open(&path, options.clone()).unwrap()).unwrap();
        let of = |name: &str| &want.iter().find(|c| c.0 == name.as_bytes()).unwrap().1;
        let names: Vec<_> = want.iter().map(|c| String::from_utf8_lossy(&c.0)).collect();
        assert_eq!(names, ["a", "user.id", "n", "user.late.x", "b", "n.m", "o", "o.p", "e", "z", "es\"c"]);
        assert_eq!((of("b").count, of("b").range()), (1001, Some((&b"0.3"[..], &b"199.9"[..]))));
        assert_eq!((of("o").type_name(), of("e").count, of("z").type_name()), ("string", 1, "empty"));
        assert!(want.iter().all(|c| c.1.count + c.1.empty == lines.len()));
        let table = Table::open(&path, &options).unwrap();
        for threads in [1, 2, 3, 8] {
            for block in [9, 100, 4096, 1 << 20] {
                assert_eq!(stats_blocks(&table, threads, block).unwrap(), want, "{threads} threads, blocks of {block}");
            }
        }
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn small_inputs_use_one_thread() {
        assert_eq!(thread_count(8, 1000), 1);
        assert_eq!(thread_count(8, 3 * MIN_BYTES_PER_THREAD), 3);
        assert_eq!(thread_count(8, 1 << 30), 8);
        assert!(thread_count(0, 1 << 30) >= 1);
    }
}
