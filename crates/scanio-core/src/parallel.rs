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
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;

use memchr::{memchr, memchr2};

use crate::aggregate::{Aggregate, Groups};
use crate::csv::{write_record, Copier, Fields};
use crate::counts::{Counts, Frequencies};
use crate::error::{Error, Result};
use crate::files::Files;
use crate::json::{JsonFields, JsonHeader};
use crate::limits::InputLimits;
use crate::memory::{append, push, reserve, with_room, zeroed};
use crate::number::parse_numeric;
use crate::order::{Best, Unsorted};
use crate::query::{matches, Format, Query, QueryOptions};
use crate::quoting::{Quoting, RecordCount, MAX_MULTILINE};
use crate::reader::{
    is_blank, open_file, without_cr, ChunkReader, Gap, LineCount, ObjectScan, Shape, BOM, DEFAULT_CHUNK_SIZE,
};
use crate::row::{OwnedRow, Row};
use crate::stats::{self, ColumnStats};
use crate::validate::{CheckOptions, Checked, Checker};

const WORKER_CHUNK: usize = 1024 * 1024;
/// How much is read to find out whether a line break is inside quotes. Little in
/// the tests of this file, so that they are often wrong about it.
const LOOK_AHEAD: usize = if cfg!(test) { 12 } else { 64 * 1024 };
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

    /// Calls `f` with each CSV record of `range`, without its line ending, and whether
    /// there may be a CR in it. `f` says that it is an [`Error::UnterminatedQuote`] if
    /// the record goes on after this line, and then gets all of it.
    fn for_each_record(&self, range: Range, delimiter: u8, mut f: impl FnMut(&[u8], bool) -> Result<()>) -> Result<()> {
        // The start of a record that began in an earlier chunk.
        let mut partial: Vec<u8> = Vec::new();
        // Set once `partial` has a line break.
        let mut open: Option<Quoting> = None;
        self.for_each_chunk(range, |mut chunk| {
            loop {
                if let Some(quoting) = &mut open {
                    let end = quoting.find_end(chunk);
                    let part = &chunk[..end.unwrap_or(chunk.len())];
                    if partial.len() + part.len() > MAX_MULTILINE {
                        return Err(Error::UnterminatedQuote);
                    }
                    append(&mut partial, part)?;
                    let Some(end) = end else { return Ok(()) };
                    f(&partial[..without_cr(&partial)], true)?;
                    partial.clear();
                    open = None;
                    chunk = &chunk[end + 1..];
                }
                let Some((n, may_have_cr)) = find_line_end(chunk) else { return append(&mut partial, chunk) };
                let part = &chunk[..n];
                let done = if partial.is_empty() {
                    f(&part[..without_cr(part)], may_have_cr)
                } else {
                    append(&mut partial, part)?;
                    f(&partial[..without_cr(&partial)], true)
                };
                match done {
                    Ok(()) => partial.clear(),
                    Err(Error::UnterminatedQuote) => {
                        if partial.is_empty() {
                            append(&mut partial, part)?;
                        }
                        push(&mut partial, b'\n')?;
                        open = Some(Quoting::open(delimiter));
                    }
                    Err(e) => return Err(e),
                }
                chunk = &chunk[n + 1..];
            }
        })?;
        match open {
            Some(quoting) if quoting.is_open() => Err(Error::UnterminatedQuote),
            None if partial.is_empty() => Ok(()),
            _ => f(&partial[..without_cr(&partial)], true),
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

    /// Where the first line from `pos` on is that is not blank.
    fn after_blank_lines(&self, pos: u64) -> Result<u64> {
        let file = self.file()?;
        let mut buf = zeroed(64 * 1024)?;
        let (mut line, mut at) = (pos, pos);
        while at < self.size {
            let n = Self::read_at(&file, &mut buf, at)?;
            if n == 0 {
                break;
            }
            for &byte in &buf[..n] {
                match byte {
                    b'\n' => line = at + 1,
                    b'\r' if at == line => {}
                    _ => return Ok(line),
                }
                at += 1;
            }
        }
        Ok(line)
    }

    /// Where the CSV record ends that is in the state `quoting` at `pos`.
    fn end_of_record(&self, mut quoting: Quoting, pos: u64) -> Result<u64> {
        let file = self.file()?;
        let mut buf = zeroed(64 * 1024)?;
        let mut at = pos;
        while at < self.size {
            let n = Self::read_at(&file, &mut buf, at)?;
            if n == 0 {
                break;
            }
            if let Some(end) = quoting.find_end(&buf[..n]) {
                return Ok((at + end as u64 + 1).min(self.size));
            }
            at += n as u64;
        }
        Ok(self.size)
    }

    /// The start of a CSV record after `pos`. If there are no quotes behind the
    /// next line break nothing says whether it is inside some. Then this is where
    /// the next line starts, and [`Table::recut`] helps if that was wrong.
    fn after_next_record(&self, pos: u64, delimiter: u8) -> Result<u64> {
        let line = self.after_next_newline(pos)?;
        let mut buf = zeroed(LOOK_AHEAD.min((self.size - line) as usize))?;
        let mut n = 0;
        let file = self.file()?;
        while n < buf.len() {
            match Self::read_at(&file, &mut buf[n..], line + n as u64)? {
                0 => break,
                read => n += read,
            }
        }
        match Quoting::after_any_line(delimiter, &buf[..n]) {
            Some((quoting, at)) => self.end_of_record(quoting, line + at as u64),
            None => Ok(line),
        }
    }

    /// Cuts the lines from `start` on into at most `n` ranges. `next` finds the
    /// first place to cut after a position.
    fn split_lines(&self, start: u64, n: usize, next: impl Fn(u64) -> Result<u64>) -> Result<Vec<Range>> {
        let step = (self.size - start) / n as u64;
        let mut ranges = with_room(n)?;
        let mut from = start;
        while ranges.len() + 1 < n && from < self.size {
            let end = next(from + step)?;
            ranges.push(Range { start: from, end });
            from = end;
        }
        ranges.push(Range { start: from, end: self.size });
        Ok(ranges)
    }

    /// Cuts the CSV records from `start` on into ranges of about `step` bytes. This
    /// reads all of them.
    fn split_records(&self, start: u64, step: u64, delimiter: u8) -> Result<Vec<Range>> {
        let mut ranges = Vec::new();
        let mut quoting = Quoting::new(delimiter);
        let (mut from, mut base) = (start, start);
        self.for_each_chunk(Range { start, end: self.size }, |chunk| {
            let mut pos = 0;
            while pos < chunk.len() {
                let skip = (from + step).saturating_sub(base + pos as u64).min((chunk.len() - pos) as u64) as usize;
                quoting.count_ends(&chunk[pos..pos + skip]);
                pos += skip;
                let Some(end) = quoting.find_end(&chunk[pos..]) else { break };
                pos += end + 1;
                push(&mut ranges, Range { start: from, end: base + pos as u64 })?;
                from = base + pos as u64;
            }
            base += chunk.len() as u64;
            Ok(())
        })?;
        if from < self.size || ranges.is_empty() {
            push(&mut ranges, Range { start: from, end: self.size })?;
        }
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

/// Where the first line of `data` ends, and whether there may be a CR in it that is not
/// part of its end.
#[inline]
fn find_line_end(data: &[u8]) -> Option<(usize, bool)> {
    let at = memchr2(b'\n', b'\r', data)?;
    if data[at] == b'\n' {
        return Some((at, false));
    }
    if data.get(at + 1) == Some(&b'\n') {
        return Some((at + 1, false));
    }
    memchr(b'\n', &data[at..]).map(|n| (at + n, true))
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

/// Runs `work` on every piece, on `threads` threads, and `take` on the results in
/// the order of the pieces, on this thread. `take` returns the next `hint`, or `None`
/// to end. The pieces that are being worked on follow the last taken one closely.
fn in_order<R: Copy + Sync, H: Clone + Send, T: Send>(
    pieces: &[R],
    threads: usize,
    mut hint: H,
    work: impl Fn(H, R) -> Result<T> + Sync,
    mut take: impl FnMut(Result<T>) -> Result<Option<H>>,
) -> Result<()> {
    let threads = threads.min(pieces.len());
    if threads <= 1 {
        for &piece in pieces {
            match take(work(hint.clone(), piece))? {
                Some(next) => hint = next,
                None => break,
            }
        }
        return Ok(());
    }
    let queue = Mutex::new(Queue { next: 0, taken: 0, hint, results: Vec::new(), end: false });
    let changed = Condvar::new();
    let ahead = 2 * threads;
    let worker = || {
        let _guard = EndQueue(&queue, &changed, false);
        let mut now = lock(&queue);
        loop {
            while !now.end && now.next >= now.taken + ahead && now.next < pieces.len() {
                now = changed.wait(now).unwrap_or_else(PoisonError::into_inner);
            }
            let (i, hint) = (now.next, now.hint.clone());
            let Some(&piece) = pieces.get(i).filter(|_| !now.end) else { return };
            now.next += 1;
            drop(now);
            let result = work(hint, piece);
            now = lock(&queue);
            now.results.push((i, result));
            changed.notify_all();
        }
    };
    thread::scope(|scope| {
        // However this ends, the workers do too.
        let _guard = EndQueue(&queue, &changed, true);
        let workers: Vec<_> = (0..threads).map_while(|_| thread::Builder::new().spawn_scoped(scope, worker).ok()).collect();
        THREADS_STARTED.fetch_add(workers.len(), Ordering::Relaxed);
        if workers.is_empty() {
            return Err(Error::SystemResources);
        }
        let result = (0..pieces.len()).try_for_each(|i| {
            let mut now = lock(&queue);
            let result = loop {
                if let Some(at) = now.results.iter().position(|(n, _)| *n == i) {
                    break now.results.swap_remove(at).1;
                }
                if now.end {
                    return Err(Some(Error::Unexpected));
                }
                now = changed.wait(now).unwrap_or_else(PoisonError::into_inner);
            };
            drop(now);
            let hint = take(result).map_err(Some)?.ok_or(None)?;
            let mut now = lock(&queue);
            (now.taken, now.hint) = (i + 1, hint);
            changed.notify_all();
            Ok(())
        });
        end(&queue, &changed);
        // Not a panic of this thread too.
        workers.into_iter().for_each(|worker| drop(worker.join()));
        match result {
            Err(Some(e)) => Err(e),
            _ => Ok(()),
        }
    })
}

/// What the threads of [`in_order`] share.
struct Queue<H, T> {
    /// The next piece to work on.
    next: usize,
    /// How many results were taken.
    taken: usize,
    hint: H,
    results: Vec<(usize, T)>,
    end: bool,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn end<H, T>(queue: &Mutex<Queue<H, T>>, changed: &Condvar) {
    lock(queue).end = true;
    changed.notify_all();
}

/// Ends the work if this thread panics, or always.
struct EndQueue<'a, H, T>(&'a Mutex<Queue<H, T>>, &'a Condvar, bool);

impl<H, T> Drop for EndQueue<'_, H, T> {
    fn drop(&mut self) {
        if self.2 || thread::panicking() {
            end(self.0, self.1);
        }
    }
}

/// How many rows the file has, by counting lines or objects without parsing.
pub fn count_rows(path: impl AsRef<Path>, threads: usize) -> Result<usize> {
    count_rows_as(path.as_ref(), &QueryOptions::default(), threads)
}

fn count_rows_as(path: &Path, options: &QueryOptions, threads: usize) -> Result<usize> {
    let format = options.format.unwrap_or_else(|| Format::of(path));
    if format == Format::Csv {
        let table = Table::open(path, options)?;
        let count = |piece: Piece| {
            let mut records = RecordCount::new(options.delimiter());
            table.parts[piece.part].file.for_each_chunk(piece.range, |chunk| {
                records.add(chunk);
                Ok(())
            })?;
            records.total()
        };
        return Ok(table.read_all(threads, count)?.into_iter().sum());
    }
    if !options.more_files.is_empty() {
        let one = QueryOptions { format: Some(format), at: options.at.clone(), ..Default::default() };
        let table = Table::open(path, options)?;
        // Without a line in it a file has no rows here.
        let count = |part: &Part| match count_rows_as(&part.file.path, &one, threads) {
            Err(Error::EmptyFile) => Ok(0),
            n => n,
        };
        return table.parts.iter().map(count).sum();
    }
    let mut file = SharedFile::open(path, true)?;
    let mut reader = ChunkReader::open(path, DEFAULT_CHUNK_SIZE)?;
    let (shape, start, _) = reader.find_records(options.at.as_deref(), &InputLimits::UNLIMITED)?;
    (file.shape, file.records) = (shape, start);
    if shape != Shape::Lines {
        let mut n = 0;
        file.for_each_object_end(start, |_| n += 1)?;
        file.check_after_list(options.at.as_deref())?;
        return Ok(n);
    }
    let threads = thread_count(threads, file.size);
    let ranges = file.split_lines(file.start, threads, |pos| file.after_next_newline(pos))?;
    let counts = run(&ranges, threads, |range| {
        let mut lines = LineCount::default();
        file.for_each_chunk(range, |chunk| {
            lines.add(chunk);
            Ok(())
        })?;
        Ok(lines.total())
    })?;
    match counts.into_iter().sum::<Result<usize>>()? {
        0 => Err(Error::EmptyFile),
        lines => Ok(lines),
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
    /// It is known to end with a record. See [`SharedFile::after_next_record`].
    is_certain: bool,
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
    fn new(mut file: SharedFile, records: Option<(Shape, u64)>, order: Option<Vec<usize>>, delimiter: u8) -> Result<Part> {
        let start = match records {
            None => file.end_of_record(Quoting::new(delimiter), file.after_blank_lines(file.start)?)?,
            Some((Shape::Lines, _)) => file.start,
            Some((shape, start)) => {
                (file.shape, file.records) = (shape, start);
                start
            }
        };
        Ok(Part { file, start, order })
    }

    /// `csv`: the delimiter, if it is not JSON.
    fn split(&self, n: usize, csv: Option<u8>) -> Result<Vec<Range>> {
        match (self.file.shape, csv) {
            (_, Some(delimiter)) => self.file.split_lines(self.start, n, |pos| self.file.after_next_record(pos, delimiter)),
            (Shape::Lines, _) => self.file.split_lines(self.start, n, |pos| self.file.after_next_newline(pos)),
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
        let mut parts = vec![Part::new(file, records, None, options.delimiter())?];
        for next in rest {
            let records = match &json {
                None => None,
                Some(_) => {
                    let mut reader = ChunkReader::open(&next.path, DEFAULT_CHUNK_SIZE)?;
                    let (shape, start, _) = reader.find_records(options.at.as_deref(), &InputLimits::UNLIMITED)?;
                    Some((shape, start))
                }
            };
            parts.push(Part::new(SharedFile::open(&next.path, false)?, records, next.order, options.delimiter())?);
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
            let csv = self.json.is_none().then(|| self.options.delimiter());
            let piece = |range: Range| Piece { part: i, range, is_certain: csv.is_none() || range.end == part.file.size };
            pieces.extend(part.split(share.max(1), csv)?.into_iter().map(piece));
        }
        Ok(pieces)
    }

    /// `pieces[0]` ended inside quotes, with this error. If it was cut there, so
    /// the next piece does not start with a record: other pieces for the same rows,
    /// where those of the same file are right.
    fn recut(&self, pieces: &[Piece], error: Error) -> Result<Vec<Piece>> {
        let first = pieces[0];
        if error != Error::UnterminatedQuote || first.is_certain {
            return Err(error);
        }
        let same = pieces.iter().take_while(|p| p.part == first.part).count();
        let step = pieces[..same].iter().map(|p| p.range.end - p.range.start).max().unwrap_or(1).max(1);
        let ranges = self.parts[first.part].file.split_records(first.range.start, step, self.options.delimiter())?;
        let mut new: Vec<Piece> = ranges.into_iter().map(|range| Piece { range, is_certain: true, ..first }).collect();
        new.extend(&pieces[same..]);
        Ok(new)
    }

    /// Runs `read` on all rows, cut into a piece for each thread, and returns the
    /// results in the order of the rows, or the first error.
    fn read_all<T: Send>(&self, threads: usize, read: impl Fn(Piece) -> Result<T> + Sync) -> Result<Vec<T>> {
        let threads = thread_count(threads, self.bytes());
        let mut pieces = self.pieces(threads)?;
        let mut all = Vec::new();
        'cut: loop {
            for (i, result) in run(&pieces, threads, &read)?.into_iter().enumerate() {
                match result {
                    Ok(result) => all.push(result),
                    Err(e) => {
                        pieces = self.recut(&pieces[i..], e)?;
                        continue 'cut;
                    }
                }
            }
            return Ok(all);
        }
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
            file.for_each_record(piece.range, delimiter, |line, may_have_cr| {
                fields.split_line(line, may_have_cr, delimiter, &InputLimits::UNLIMITED, stop)?;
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
    /// to go on. It is called on this thread. No thread is more than a few blocks
    /// ahead of it, so memory depends on the size of a block and not on that of the
    /// file.
    ///
    /// `read` also gets the `hint` about what was merged when it starts, which is
    /// not the same in every run.
    fn read_blocks<S, H: Clone + Send, T: Send>(
        &self,
        threads: usize,
        block: u64,
        mut state: S,
        hint: impl Fn(&S) -> H,
        read: impl Fn(H, Piece) -> Result<T> + Sync,
        mut merge: impl FnMut(&mut S, T) -> Result<bool>,
    ) -> Result<S> {
        let bytes = self.bytes();
        let threads = thread_count(threads, bytes);
        // Smaller blocks for a small file, so that every thread has one.
        let n = usize::try_from(bytes.div_ceil(block)).unwrap_or(usize::MAX).max(threads);
        let mut pieces = self.pieces(n)?;
        loop {
            let mut done = 0;
            let mut error = None;
            in_order(&pieces, threads, hint(&state), &read, |part| {
                let part = match part {
                    Ok(part) => part,
                    Err(e) => {
                        error = Some(e);
                        return Ok(None);
                    }
                };
                if !merge(&mut state, part)? {
                    return Ok(None);
                }
                done += 1;
                Ok(Some(hint(&state)))
            })?;
            match error {
                Some(e) => pieces = self.recut(&pieces[done..], e)?,
                None if done == pieces.len() => {
                    self.finish()?;
                    return Ok(state);
                }
                None => return Ok(state),
            }
        }
    }

    /// See [`write_rows`]. `write` turns a piece into bytes.
    fn write_blocks(
        &self,
        threads: usize,
        block: u64,
        write: impl Fn(Piece, &mut Vec<u8>) -> Result<()> + Sync,
        mut visit: impl FnMut(&[u8]) -> bool + Send,
    ) -> Result<()> {
        // Not cut yet, so that this does not take long. `is_certain` is set if it is.
        let mut pieces = Vec::new();
        for (i, part) in self.parts.iter().enumerate() {
            let mut start = part.start;
            while start < part.file.size {
                let end = start.saturating_add(block).min(part.file.size);
                push(&mut pieces, Piece { part: i, range: Range { start, end }, is_certain: false })?;
                start = end;
            }
        }
        loop {
            let turn = Mutex::new(Turn { piece: 0, end: None, visit: &mut visit });
            let (changed, next) = (Condvar::new(), AtomicUsize::new(0));
            let worker = || {
                let _guard = EndOnPanic(&turn, &changed);
                let mut out = Vec::new();
                while let Some((i, &piece)) = Some(next.fetch_add(1, Ordering::Relaxed)).and_then(|i| Some((i, pieces.get(i)?))) {
                    out.clear();
                    let mut range = piece.range;
                    let result = self.cut(piece).and_then(|cut| {
                        range = cut.range;
                        // The guess about the end was wrong.
                        if range.end < range.start {
                            return Err(Error::UnterminatedQuote);
                        }
                        write(cut, &mut out)
                    });
                    let mut now = turn.lock().unwrap_or_else(PoisonError::into_inner);
                    while now.piece != i && now.end.is_none() {
                        now = changed.wait(now).unwrap_or_else(PoisonError::into_inner);
                    }
                    if now.end.is_some() {
                        return;
                    }
                    let is_certain = piece.is_certain || range.end == self.parts[piece.part].file.size;
                    if result == Err(Error::UnterminatedQuote) && !is_certain {
                        now.end = Some(End::Recut(i, Range { end: range.end.max(range.start), ..range }));
                    } else if !out.is_empty() && !(now.visit)(&out) {
                        now.end = Some(End::Done(Ok(())));
                    } else if result.is_err() {
                        now.end = Some(End::Done(result));
                    }
                    now.piece += 1;
                    drop(now);
                    changed.notify_all();
                }
            };
            thread::scope(|scope| {
                let workers: Vec<_> = (1..threads.min(pieces.len())).map_while(|_| thread::Builder::new().spawn_scoped(scope, worker).ok()).collect();
                THREADS_STARTED.fetch_add(workers.len(), Ordering::Relaxed);
                worker();
                // Not a panic of this thread too.
                workers.into_iter().for_each(|worker| drop(worker.join()));
            });
            match turn.into_inner().unwrap_or_else(PoisonError::into_inner).end {
                None => return self.finish(),
                Some(End::Done(result)) => return result,
                Some(End::Recut(i, range)) => {
                    pieces[i].range = range;
                    pieces = self.recut(&pieces[i..], Error::UnterminatedQuote)?;
                }
            }
        }
    }

    /// `piece` with its ends moved to where records start. If a guess about that was
    /// wrong, the end may be before the start.
    fn cut(&self, piece: Piece) -> Result<Piece> {
        if piece.is_certain {
            return Ok(piece);
        }
        let Part { file, start, .. } = &self.parts[piece.part];
        let cut = |pos: u64| match &self.json {
            _ if pos == *start || pos == file.size => Ok(pos),
            None => file.after_next_record(pos, self.options.delimiter()),
            Some(_) => file.after_next_newline(pos),
        };
        Ok(Piece { range: Range { start: cut(piece.range.start)?, end: cut(piece.range.end)? }, ..piece })
    }

    fn write_piece(&self, piece: Piece, out: &mut Vec<u8>, write: impl Fn(&mut Vec<u8>, Row<'_>) -> Result<()>) -> Result<()> {
        let need = match (&self.options.columns, &self.options.predicates[..]) {
            (None, [_, ..]) => Need::AllAfter(self.last_column([])),
            _ => Need::UpTo(self.options.stop_after_column),
        };
        self.read(piece, need, (out, &mut Vec::new()), |_, _| true, |(out, projected), row| match &self.options.columns {
            Some(columns) => write(out, row.project(columns, projected)?),
            None => write(out, row.head(self.visible())),
        })?;
        Ok(())
    }

    /// Like `write_piece` with [`write_record`].
    fn copy_piece(&self, piece: Piece, out: &mut Vec<u8>) -> Result<()> {
        if self.json.is_some() || self.parts[piece.part].order.is_some() {
            return self.write_piece(piece, out, write_record);
        }
        let copier = Copier::new(self.options.columns.as_deref(), self.options.delimiter())?;
        if self.options.predicates.is_empty() && !self.options.negate {
            let Part { file, .. } = &self.parts[piece.part];
            let mut copier = copier;
            return file.for_each_record(piece.range, self.options.delimiter(), |line, _| copier.copy(line, out));
        }
        self.read(piece, Need::UpTo(Some(self.last_column([]))), (out, copier), |_, _| true, |(out, copier), row| copier.copy(row.parts().0, out))?;
        Ok(())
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
    let count = |piece| {
        table.read(piece, need, 0, |_, _| true, |n, _| {
            *n += 1;
            Ok(())
        })
    };
    let total = table.read_all(threads, count)?.into_iter().sum();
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
    let parts = table.read_all(threads, |piece| {
        table.read(piece, need, Columns::new(n_columns), |_, _| true, |out, row| match &options.columns {
            Some(columns) => out.push_fields(columns.iter().map(|&c| row.get(c).unwrap_or_default())),
            None => out.push(row.head(table.visible())),
        })
    })?;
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
    let read = |(), piece| {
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
    table.read_blocks(threads, block, (), |_| (), read, |_, checked| visit(checked))?;
    Ok(true)
}

/// What the workers of [`Table::write_blocks`] share. Each waits for its turn.
struct Turn<V> {
    /// The piece whose output is next.
    piece: usize,
    end: Option<End>,
    visit: V,
}

enum End {
    Done(Result<()>),
    /// This piece was cut inside quotes. It starts and was to end here.
    Recut(usize, Range),
}

/// Lets the other workers end if this one panics, instead of waiting for it.
struct EndOnPanic<'a, V>(&'a Mutex<Turn<V>>, &'a Condvar);

impl<V> Drop for EndOnPanic<'_, V> {
    fn drop(&mut self) {
        if thread::panicking() {
            let mut turn = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            turn.end = Some(End::Done(Err(Error::Unexpected)));
            self.1.notify_all();
        }
    }
}

/// Turns the matching rows of a file into bytes with `write`, on several threads.
/// `visit` gets the bytes in the order of the rows and returns whether to go on. It
/// is called for all rows before an error.
///
/// Memory depends on `threads` and on how long the rows are, not on the file.
///
/// Returns `false` without a call if the file is better read with a [`Query`]: if it
/// is small, a JSON list or a JSON object over several lines, or if there is a limit.
/// `chunk_size` is not used.
pub fn write_rows(
    path: impl AsRef<Path>,
    options: &QueryOptions,
    threads: usize,
    write: impl Fn(&mut Vec<u8>, Row<'_>) -> Result<()> + Sync,
    visit: impl FnMut(&[u8]) -> bool + Send,
) -> Result<bool> {
    write_with(path.as_ref(), options, threads, |table, piece, out| table.write_piece(piece, out, &write), visit)
}

/// Like [`write_rows`], for CSV with a comma. Faster if the file is CSV too: most rows
/// are copied without looking at each field.
pub fn write_csv(path: impl AsRef<Path>, options: &QueryOptions, threads: usize, visit: impl FnMut(&[u8]) -> bool + Send) -> Result<bool> {
    write_with(path.as_ref(), options, threads, |table, piece, out| table.copy_piece(piece, out), visit)
}

fn write_with(
    path: &Path,
    options: &QueryOptions,
    threads: usize,
    write: impl Fn(&Table<'_>, Piece, &mut Vec<u8>) -> Result<()> + Sync,
    visit: impl FnMut(&[u8]) -> bool + Send,
) -> Result<bool> {
    if options.limit.is_some() || options.limits != InputLimits::UNLIMITED {
        return Ok(false);
    }
    let table = Table::open(path, options)?;
    let threads = thread_count(threads, table.bytes());
    if threads == 1 || (table.json.is_some() && table.parts.iter().any(|p| p.file.shape != Shape::Lines)) {
        return Ok(false);
    }
    // How much of the input a worker turns into output at once. Every worker has its
    // output in memory, so with many of them it is less.
    let block = (2 * 1024 * 1024 / threads as u64).clamp(128 * 1024, 512 * 1024);
    table.write_blocks(threads, block, |piece, out| write(&table, piece, out), visit)?;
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
    let read = |(), piece| {
        table.read(piece, need, Block::default(), |_, _| true, |(groups, values), row| {
            let Some(key) = row.get(group_column) else { return Ok(()) };
            let group = groups.position(key)?;
            if let Some(v) = row.get(agg_column).and_then(parse_numeric) {
                push(values, (u32::try_from(group).map_err(|_| Error::ColumnTooLarge)?, v))?;
            }
            Ok(())
        })
    };
    table.read_blocks(threads, block, Groups::default(), |_| (), read, |total, (groups, values)| {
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
    let read = |(), piece| {
        table.read(piece, need, Vec::new(), |_, _| true, |values, row| {
            match row.get(column).and_then(parse_numeric) {
                Some(v) => push(values, v),
                None => Ok(()),
            }
        })
    };
    table.read_blocks(threads, BLOCK, Aggregate::default(), |_| (), read, |total, values| {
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
    let read = |(), piece| {
        table.read(piece, need, Counts::default(), |_, _| true, |counts, row| counts.add(row.get(column).unwrap_or_default(), 1))
    };
    let counts = table.read_blocks(threads, block, Counts::default(), |_| (), read, |total, counts| {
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
    let read = |kinds: Arc<[ColumnStats]>, piece| {
        table.read_records(piece, Need::UpTo(None), stats::Table::after(&kinds, header)?, |_, _| true, stats::Table::add)
    };
    let total = table.read_blocks(threads, block, start, stats::Table::kinds, read, |total, part| {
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
    let read = |worst: Option<f64>, piece| {
        // The keys of the best rows of this block, and all rows that were ever
        // among them.
        let part = (Best::<()>::new(k, descending), Vec::new());
        let wants = |(best, _): &(Best<()>, _), row: Row<'_>| key(row).is_some_and(|key| best.accepts(key) && worst.is_none_or(|worst| best.is_better(key, worst)));
        let part = table.read(piece, need, part, wants, |(best, rows), row| {
            if let Some(key) = key(row) {
                best.insert(key, ())?;
                push(rows, (key, row.head(visible).to_owned_row()?))?;
            }
            Ok(())
        })?;
        Ok(part.1)
    };
    let best = table.read_blocks(threads, block, Best::new(k, descending), Best::worst, read, |best, rows| {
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
    let parts = table.read_all(threads, |piece| {
        table.read(piece, need, Unsorted::default(), |_, _| true, |rows, row| {
            rows.push(row.head(table.visible()), row.get(column), column)
        })
    })?;
    let mut rows = Unsorted::default();
    for part in parts {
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
            let value = f64::from(i % 97) * 0.1 + 1e15 * (f64::from(i % 5) - 2.0);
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
    fn results_are_taken_in_order() {
        let pieces: Vec<usize> = (0..200).collect();
        for threads in [1, 2, 7] {
            for stop in [0, 1, 50, 199, 200] {
                let mut taken = Vec::new();
                let busy = AtomicUsize::new(0);
                let work = |hint: usize, i: usize| {
                    // Later pieces are often done first, but none is far ahead.
                    thread::sleep(std::time::Duration::from_micros((i * 37 % 5) as u64 * 40));
                    assert!(hint <= i && i < hint + 2 * threads.max(1) + 1);
                    busy.fetch_add(1, Ordering::Relaxed);
                    if i % 3 == 0 { Err(Error::OutOfMemory) } else { Ok(i) }
                };
                in_order(&pieces, threads, 0, work, |result| {
                    let i = taken.len();
                    assert_eq!(result, if i % 3 == 0 { Err(Error::OutOfMemory) } else { Ok(i) });
                    taken.push(i);
                    Ok((i < stop).then_some(i + 1))
                })
                .unwrap();
                assert_eq!(taken.len(), 200.min(stop + 1));
                assert!(busy.into_inner() <= taken.len() + 2 * threads);
            }
            let end = in_order(&pieces, threads, (), |(), i| Ok(i), |_| Err::<Option<()>, _>(Error::InvalidJson));
            assert_eq!(end, Err(Error::InvalidJson));
        }
        let panics = |(), i: usize| if i == 60 { panic!("on purpose") } else { Ok(i) };
        assert_eq!(in_order(&pieces, 4, (), panics, |_| Ok(Some(()))), Err(Error::Unexpected));
    }

    /// With line breaks in quotes, at every place to cut.
    #[test]
    fn records_over_several_lines() {
        let path = std::env::temp_dir().join(format!("scanio_multiline_{}.csv", std::process::id()));
        let mut seed = 7u64;
        let mut next = |n: u64| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) % n
        };
        for round in 0..300 {
            let newline = ["\n", "\r\n"][round % 2];
            let mut text = format!("key,\"the{newline}value\",text{newline}");
            // A row that ends with a CR alone, in some files.
            let broken = if round % 4 == 3 { next(100) } else { u64::MAX };
            let mut is_broken = false;
            for i in 0..next(200) {
                if i == broken {
                    is_broken = true;
                    text += &format!("k1,\"5\n\r\",x\rk2,6,y{newline}");
                }
                let words = ["plain", "a \"\"b\"\" c", ",", "\n", "\r\n", "\n1,2,3\n", "\n\n", "\r", "\n1,2\r3,4\r", "\"\",\"\"", "long text with nothing in it"];
                let quoted: String = (0..next(6)).map(|_| words[next(words.len() as u64) as usize]).collect();
                text += &match next(4) {
                    0 => format!("k{},{}.1,bare \" quote{newline}", i % 7, next(100)),
                    1 => format!("\"{quoted}\",{},x{newline}", next(100)),
                    _ => format!("k{},\"{}\",\"{quoted}\"{newline}", i % 7, next(100)),
                };
            }
            if round % 5 == 4 {
                text += "k,1,\"no end\n1,2,3\n";
            } else if round % 3 == 0 {
                text.truncate(text.len() - newline.len());
            }
            std::fs::write(&path, &text).unwrap();
            let options = QueryOptions { predicates: vec![], ..Default::default() };
            let open = || Query::open(&path, options.clone()).unwrap();
            let mut copied = Vec::new();
            let mut rows = Vec::new();
            let mut q = open();
            let read = loop {
                match q.advance() {
                    Ok(true) => {
                        rows.push(q.row().to_owned_row().unwrap());
                        write_record(&mut copied, q.row()).unwrap();
                    }
                    end => break end.map(|_| rows.len()),
                }
            };
            assert_eq!(read, if is_broken { Err(Error::UnsupportedLineEnding) } else if round % 5 == 4 { Err(Error::UnterminatedQuote) } else { Ok(rows.len()) });
            assert_eq!(open().count(), read);
            let groups = |g: Result<Groups>| g.map(|g| format!("{:?}", g.into_entries()));
            let want = groups(crate::group_by(&mut open(), 0, 1));
            let top = crate::top_k(&mut open(), 1, 5, true);
            let table = Table::open(&path, &options).unwrap();
            for (threads, block) in [(1, 30), (2, 9), (3, 50), (8, 200)] {
                assert_eq!(groups(group_blocks(&table, 0, 1, threads, block)), want, "{text:?} {threads} {block}");
                assert_eq!(top_k_blocks(&table, 1, 5, true, threads, block), top, "{text:?}");
                let mut written = Vec::new();
                let write = |out: &mut Vec<u8>, row: Row<'_>| append(out, format!("{:?}\n", row.to_owned_row()?).as_bytes());
                let end = table.write_blocks(threads, block, |piece, out| table.write_piece(piece, out, write), |bytes| {
                    written.extend_from_slice(bytes);
                    true
                });
                assert_eq!(end.map(|()| rows.len()), read, "{text:?} {threads} {block}");
                assert_eq!(String::from_utf8_lossy(&written), rows.iter().map(|r| format!("{r:?}\n")).collect::<String>(), "{text:?} {threads} {block}");
                let mut written = Vec::new();
                let end = table.write_blocks(threads, block, |piece, out| table.copy_piece(piece, out), |bytes| {
                    written.extend_from_slice(bytes);
                    true
                });
                assert_eq!((end.map(|()| rows.len()), String::from_utf8_lossy(&written)), (read, String::from_utf8_lossy(&copied)), "{text:?} {threads} {block}");
                // `read_all`, whatever the size of the file.
                let mut pieces = table.pieces(threads * 3).unwrap();
                let mut n = Ok(0);
                while let Some(&piece) = pieces.first() {
                    let mut count = RecordCount::new(b',');
                    table.parts[0].file.for_each_chunk(piece.range, |chunk| {
                        count.add(chunk);
                        Ok(())
                    }).unwrap();
                    match count.total().or_else(|e| table.recut(&pieces, e).map(|new| pieces = new).map(|_| usize::MAX)) {
                        Ok(usize::MAX) => continue,
                        Ok(more) => n = n.map(|n| n + more),
                        Err(e) => {
                            n = Err(e);
                            break;
                        }
                    }
                    pieces.remove(0);
                }
                assert_eq!(n, read, "{text:?}");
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
