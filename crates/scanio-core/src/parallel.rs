//! Whole-file operations spread over threads.
//!
//! The file is cut into byte ranges that end at line breaks, or between objects
//! for a JSON array. Each worker reads its range through its own small buffer
//! with positional reads, so memory grows with the number of threads and not
//! with the file. Records are independent, so results do not depend on how the
//! file was cut.

use std::fs::File;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

use memchr::memchr;

use crate::aggregate::Groups;
use crate::csv::Fields;
use crate::error::{Error, Result};
use crate::json::{JsonFields, JsonHeader, Nested};
use crate::limits::InputLimits;
use crate::ndjson::starts_an_array;
use crate::number::parse_numeric;
use crate::query::{matches, Format, Predicate, Query, QueryOptions};
use crate::reader::{without_cr, LineCount, ObjectScan};
use crate::row::Row;
use crate::scanner::{Scanner, ScannerOptions};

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
    file: File,
    size: u64,
}

impl SharedFile {
    fn open(path: &Path) -> Result<SharedFile> {
        let file = File::open(path)?;
        let size = file.metadata()?.len();
        if size == 0 {
            return Err(Error::EmptyFile);
        }
        Ok(SharedFile { file, size })
    }

    fn read_at(&self, buf: &mut [u8], pos: u64) -> Result<usize> {
        loop {
            #[cfg(unix)]
            let read = std::os::unix::fs::FileExt::read_at(&self.file, buf, pos);
            #[cfg(windows)]
            let read = std::os::windows::fs::FileExt::seek_read(&self.file, buf, pos);
            match read {
                Ok(n) => return Ok(n),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// Up to `len` bytes from the start of the file.
    fn head(&self, len: u64) -> Result<Vec<u8>> {
        let mut buf = vec![0; len.min(self.size) as usize];
        let n = self.read_at(&mut buf, 0)?;
        buf.truncate(n);
        Ok(buf)
    }

    /// Calls `f` with consecutive pieces of `range`.
    fn for_each_chunk(&self, range: Range, mut f: impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
        let mut buf = vec![0; WORKER_CHUNK.min((range.end - range.start) as usize)];
        let mut pos = range.start;
        while pos < range.end {
            let want = (range.end - pos).min(buf.len() as u64) as usize;
            let n = self.read_at(&mut buf[..want], pos)?;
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
                    partial.extend_from_slice(part);
                    f(&partial[..without_cr(&partial)])?;
                    partial.clear();
                }
            }
            partial.extend_from_slice(chunk);
            Ok(())
        })?;
        if partial.is_empty() {
            Ok(())
        } else {
            f(&partial[..without_cr(&partial)])
        }
    }

    /// Calls `f` with each complete `{...}` in `range`.
    fn for_each_object(&self, range: Range, mut f: impl FnMut(&[u8])) -> Result<()> {
        let mut partial: Vec<u8> = Vec::new();
        let mut scan = ObjectScan::default();
        self.for_each_chunk(range, |chunk| {
            let mut pos = 0;
            loop {
                let mut start = pos;
                if !scan.started() {
                    let Some(i) = memchr(b'{', &chunk[pos..]) else { return Ok(()) };
                    start = pos + i;
                    pos = start + 1;
                    scan.start();
                }
                let Some(end) = scan.find_end(&chunk[pos..]) else {
                    partial.extend_from_slice(&chunk[start..]);
                    return Ok(());
                };
                pos += end;
                if partial.is_empty() {
                    f(&chunk[start..pos]);
                } else {
                    partial.extend_from_slice(&chunk[start..pos]);
                    f(&partial);
                    partial.clear();
                }
            }
        })
    }

    /// Calls `f` with the position after each object of a JSON array.
    fn for_each_object_end(&self, mut f: impl FnMut(u64)) -> Result<()> {
        let mut scan = ObjectScan::default();
        let mut base = 0u64;
        self.for_each_chunk(self.whole(), |chunk| {
            let mut pos = 0;
            loop {
                if !scan.started() {
                    let Some(i) = memchr(b'{', &chunk[pos..]) else { break };
                    pos += i + 1;
                    scan.start();
                }
                let Some(end) = scan.find_end(&chunk[pos..]) else { break };
                pos += end;
                f(base + pos as u64);
            }
            base += chunk.len() as u64;
            Ok(())
        })
    }

    fn whole(&self) -> Range {
        Range { start: 0, end: self.size }
    }

    /// The start of the first line that begins after `pos`.
    fn after_next_newline(&self, pos: u64) -> Result<u64> {
        let mut found = None;
        let mut at = pos;
        let mut buf = vec![0; 64 * 1024];
        while found.is_none() && at < self.size {
            let n = self.read_at(&mut buf, at)?;
            if n == 0 {
                break;
            }
            found = memchr(b'\n', &buf[..n]).map(|i| at + i as u64 + 1);
            at += n as u64;
        }
        Ok(found.unwrap_or(self.size).min(self.size))
    }

    fn split_lines(&self, start: u64, threads: usize) -> Result<Vec<Range>> {
        let step = (self.size - start) / threads as u64;
        let mut ranges = Vec::with_capacity(threads);
        let mut from = start;
        for _ in 1..threads {
            let end = self.after_next_newline(from + step)?;
            ranges.push(Range { start: from, end });
            from = end;
        }
        ranges.push(Range { start: from, end: self.size });
        Ok(ranges)
    }

    fn split_objects(&self, threads: usize) -> Result<Vec<Range>> {
        if threads == 1 {
            return Ok(vec![self.whole()]);
        }
        let step = self.size / threads as u64;
        let mut ranges = Vec::with_capacity(threads);
        let mut from = 0;
        self.for_each_object_end(|end| {
            if end >= from + step && ranges.len() + 1 < threads {
                ranges.push(Range { start: from, end });
                from = end;
            }
        })?;
        ranges.push(Range { start: from, end: self.size });
        Ok(ranges)
    }

    fn is_json_array(&self) -> Result<bool> {
        Ok(starts_an_array(&self.head(256)?))
    }

    /// Where the rows start: after the header line of a CSV file.
    fn data_start(&self, format: Format) -> Result<u64> {
        match format {
            Format::Csv => self.after_next_newline(0),
            Format::Ndjson => Ok(0),
        }
    }

    fn ndjson_header(&self) -> Result<JsonHeader> {
        let head = self.head(WORKER_CHUNK as u64)?;
        let line = &head[..memchr(b'\n', &head).unwrap_or(head.len())];
        JsonHeader::from_object(&line[..without_cr(line)])
    }

    fn array_header(&self) -> Result<JsonHeader> {
        let mut window = WORKER_CHUNK as u64;
        loop {
            let head = self.head(window)?;
            let mut scan = ObjectScan::default();
            if let Some(start) = memchr(b'{', &head) {
                scan.start();
                if let Some(n) = scan.find_end(&head[start + 1..]) {
                    return JsonHeader::from_object(&head[start..start + 1 + n]);
                }
            }
            if window >= self.size {
                return Err(Error::MalformedJsonArray);
            }
            window *= 2;
        }
    }
}

/// `requested` of zero means one per CPU. Small inputs get fewer, because
/// starting a thread would cost more than it saves.
fn thread_count(requested: usize, bytes: u64) -> usize {
    let requested = if requested == 0 { thread::available_parallelism().map_or(1, |n| n.get()) } else { requested };
    let useful = (bytes / MIN_BYTES_PER_THREAD).max(1);
    requested.min(usize::try_from(useful).unwrap_or(usize::MAX)).max(1)
}

/// Runs `work` on every range and returns the results in range order.
fn run<T: Send>(ranges: Vec<Range>, work: impl Fn(Range) -> Result<T> + Sync) -> Result<Vec<Result<T>>> {
    if let [range] = ranges[..] {
        return Ok(vec![work(range)]);
    }
    thread::scope(|scope| {
        let work = &work;
        let mut handles = Vec::with_capacity(ranges.len());
        for range in ranges {
            let handle = thread::Builder::new().spawn_scoped(scope, move || work(range));
            handles.push(handle.map_err(|_| Error::SystemResources)?);
            THREADS_STARTED.fetch_add(1, Ordering::Relaxed);
        }
        Ok(handles.into_iter().map(|h| h.join().unwrap_or(Err(Error::Unexpected))).collect())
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
    let path = path.as_ref();
    let file = SharedFile::open(path)?;
    if file.is_json_array()? {
        let mut n = 0;
        file.for_each_object_end(|_| n += 1)?;
        return Ok(n);
    }
    let ranges = file.split_lines(0, thread_count(threads, file.size))?;
    let lines = sum(run(ranges, |range| {
        let mut lines = LineCount::default();
        file.for_each_chunk(range, |chunk| {
            lines.add(chunk);
            Ok(())
        })?;
        Ok(lines.total())
    })?)?;
    match Format::of(path) {
        _ if lines == 0 => Err(Error::EmptyFile),
        Format::Csv => Ok(lines - 1),
        Format::Ndjson => Ok(lines),
    }
}

/// One line of NDJSON in a parallel scan. Blank and malformed lines are
/// skipped, and nested values are empty.
fn read_ndjson_line(fields: &mut JsonFields, line: &[u8], header: &JsonHeader) -> bool {
    let want = header.names.len();
    !line.is_empty()
        && (fields.read_in_order(line, header, want) || fields.read(line, header, want, Nested::Skip).is_ok())
}

/// How many rows match `predicates`.
pub fn count_rows_where(
    path: impl AsRef<Path>,
    delimiter: u8,
    predicates: &[Predicate],
    negate: bool,
    threads: usize,
) -> Result<usize> {
    let path = path.as_ref();
    if predicates.is_empty() {
        return if negate { Ok(0) } else { count_rows(path, threads) };
    }
    let file = SharedFile::open(path)?;
    let accepts = |row: Row<'_>| matches(row, predicates, negate);

    if file.is_json_array()? {
        let header = file.array_header()?;
        let ranges = file.split_objects(thread_count(threads, file.size))?;
        return sum(run(ranges, |range| {
            let mut fields = JsonFields::default();
            let mut n = 0;
            file.for_each_object(range, |object| {
                let read = fields.read(object, &header, header.names.len(), Nested::Skip);
                n += (read.is_ok() && accepts(fields.row(object))) as usize;
            })?;
            Ok(n)
        })?);
    }

    let format = Format::of(path);
    let start = file.data_start(format)?;
    if start >= file.size {
        return Ok(0);
    }
    let ranges = file.split_lines(start, thread_count(threads, file.size - start))?;
    match format {
        Format::Csv => {
            let last_column = predicates.iter().map(Predicate::column).max();
            sum(run(ranges, |range| {
                let mut fields = Fields::default();
                let mut n = 0;
                file.for_each_line(range, |line| {
                    fields.split(line, delimiter, &InputLimits::UNLIMITED, last_column)?;
                    n += accepts(fields.row(line)) as usize;
                    Ok(())
                })?;
                Ok(n)
            })?)
        }
        Format::Ndjson => {
            let header = file.ndjson_header()?;
            sum(run(ranges, |range| {
                let mut fields = JsonFields::default();
                let mut n = 0;
                file.for_each_line(range, |line| {
                    n += (read_ndjson_line(&mut fields, line, &header) && accepts(fields.row(line))) as usize;
                    Ok(())
                })?;
                Ok(n)
            })?)
        }
    }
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
        self.data.extend_from_slice(value);
        self.offsets.push(u32::try_from(self.data.len()).map_err(|_| Error::ColumnTooLarge)?);
        Ok(())
    }
}

/// All rows, column by column.
#[derive(Clone, Debug)]
pub struct Columns {
    pub columns: Vec<Column>,
    pub n_rows: usize,
}

impl Columns {
    pub fn new(n_columns: usize) -> Columns {
        Columns { columns: vec![Column { data: Vec::new(), offsets: vec![0] }; n_columns], n_rows: 0 }
    }

    /// Fields past the last column are dropped. Missing ones are empty.
    pub fn push(&mut self, row: Row<'_>) -> Result<()> {
        for (i, column) in self.columns.iter_mut().enumerate() {
            column.push(row.get(i).unwrap_or_default())?;
        }
        self.n_rows += 1;
        Ok(())
    }

    fn concat(parts: Vec<Columns>, n_columns: usize) -> Result<Columns> {
        let mut parts = parts.into_iter();
        let mut all = parts.next().unwrap_or_else(|| Columns::new(n_columns));
        for part in parts {
            all.n_rows += part.n_rows;
            for (to, from) in all.columns.iter_mut().zip(part.columns) {
                let base = to.data.len();
                if u32::try_from(base + from.data.len()).is_err() {
                    return Err(Error::ColumnTooLarge);
                }
                to.data.extend_from_slice(&from.data);
                to.offsets.extend(from.offsets[1..].iter().map(|&o| base as u32 + o));
            }
        }
        Ok(all)
    }
}

/// Reads the matching rows of a file into columns.
pub fn scan_columns(
    path: impl AsRef<Path>,
    delimiter: u8,
    predicates: &[Predicate],
    negate: bool,
    threads: usize,
) -> Result<Columns> {
    let path = path.as_ref();
    let file = SharedFile::open(path)?;
    if file.is_json_array()? {
        let options =
            QueryOptions { predicates: predicates.to_vec(), negate, format: Some(Format::Ndjson), ..Default::default() };
        let mut q = Query::open(path, options)?;
        let mut columns = Columns::new(q.header().len());
        while q.advance()? {
            columns.push(q.row())?;
        }
        return Ok(columns);
    }

    let format = Format::of(path);
    let start = file.data_start(format)?;
    if start >= file.size {
        return Ok(Columns::new(0));
    }
    let ranges = file.split_lines(start, thread_count(threads, file.size - start))?;
    match format {
        Format::Csv => {
            let n_columns = Scanner::open(path, ScannerOptions { delimiter, ..Default::default() })?.header().len();
            let parts = run(ranges, |range| {
                let mut fields = Fields::default();
                let mut columns = Columns::new(n_columns);
                file.for_each_line(range, |line| {
                    fields.split(line, delimiter, &InputLimits::UNLIMITED, None)?;
                    let row = fields.row(line);
                    if matches(row, predicates, negate) {
                        columns.push(row)?;
                    }
                    Ok(())
                })?;
                Ok(columns)
            })?;
            Columns::concat(all(parts)?, n_columns)
        }
        Format::Ndjson => {
            let header = file.ndjson_header()?;
            let n_columns = header.names.len();
            let parts = run(ranges, |range| {
                let mut fields = JsonFields::default();
                let mut columns = Columns::new(n_columns);
                file.for_each_line(range, |line| {
                    if read_ndjson_line(&mut fields, line, &header) && matches(fields.row(line), predicates, negate) {
                        columns.push(fields.row(line))?;
                    }
                    Ok(())
                })?;
                Ok(columns)
            })?;
            Columns::concat(all(parts)?, n_columns)
        }
    }
}

/// The most one worker of [`group_by`] reads before the sums are made.
const GROUP_BLOCK: u64 = 8 * 1024 * 1024;

/// [`crate::group_by`] for a whole file. JSON is read by one thread.
///
/// Workers only split and parse. The sums are made in file order on one thread,
/// so they are bit for bit the sums of a sequential scan. That happens after
/// every block, so memory does not grow with the file, only with the groups.
pub fn group_by(
    path: impl AsRef<Path>,
    delimiter: u8,
    group_column: usize,
    agg_column: usize,
    threads: usize,
) -> Result<Groups> {
    let path = path.as_ref();
    if Format::of(path) == Format::Ndjson {
        return crate::group_by(&mut Query::open(path, QueryOptions::default())?, group_column, agg_column);
    }
    let file = SharedFile::open(path)?;
    let start = file.data_start(Format::Csv)?;
    if start >= file.size {
        return Ok(Groups::default());
    }
    let threads = thread_count(threads, file.size - start);
    // Smaller blocks for a small file, so that every thread has one.
    let block = GROUP_BLOCK.min((file.size - start).div_ceil(threads as u64));
    group_blocks(&file, start, delimiter, group_column, agg_column, threads, block)
}

fn group_blocks(
    file: &SharedFile,
    start: u64,
    delimiter: u8,
    group_column: usize,
    agg_column: usize,
    threads: usize,
    block: u64,
) -> Result<Groups> {
    // One block: its groups, and for each row the group and the value.
    let read_block = |range| {
        let mut fields = Fields::default();
        let mut groups = Groups::default();
        let mut values: Vec<(u32, f64)> = Vec::new();
        file.for_each_line(range, |line| {
            fields.split(line, delimiter, &InputLimits::UNLIMITED, None)?;
            let row = fields.row(line);
            if let Some(key) = row.get(group_column) {
                let group = groups.position(key);
                if let Some(v) = row.get(agg_column).and_then(parse_numeric) {
                    values.push((u32::try_from(group).map_err(|_| Error::ColumnTooLarge)?, v));
                }
            }
            Ok(())
        })?;
        Ok((groups, values))
    };

    let mut total = Groups::default();
    let mut from = start;
    while from < file.size {
        let mut ranges = Vec::with_capacity(threads);
        while ranges.len() < threads && from < file.size {
            let end = file.after_next_newline(from + block)?;
            ranges.push(Range { start: from, end });
            from = end;
        }
        for (groups, values) in all(run(ranges, read_block)?)? {
            let positions: Vec<usize> = groups.entries().iter().map(|(key, _)| total.position(key)).collect();
            for (group, v) in values {
                total.add(positions[group as usize], v);
            }
        }
    }
    Ok(total)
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
        let file = SharedFile::open(&path).unwrap();
        for threads in [1, 2, 3, 8] {
            for block in [0, 1, 9, 100, 4096, 1 << 20] {
                let got = group_blocks(&file, 10, b',', 0, 1, threads, block).unwrap();
                assert_eq!(bits(got), want, "{threads} threads, blocks of {block}");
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
