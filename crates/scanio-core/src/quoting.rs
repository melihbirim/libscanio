//! Where CSV records end, without splitting them into fields.
//!
//! [`Quoting`] knows the same rules as [`crate::csv::Fields`]: a quote opens a
//! quoted field only at the start of a field, and what stands between the closing
//! quote and the next delimiter is not quoted.

use memchr::memchr;

use crate::csv::{equal_bytes, BLOCK};
use crate::error::{Error, Result};

/// A longer record over several lines is an error: it is more likely that a quote
/// is missing, and then the rest of the file would be read into memory.
pub(crate) const MAX_MULTILINE: usize = 16 * 1024 * 1024;

/// In 4 KiB. With more, looking at each of them takes longer than at each byte.
const MANY_QUOTES: usize = 64;

/// Follows a CSV input from the start of a record on.
///
/// The state is in masks, so that [`Quoting::block`] needs no branches for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Quoting {
    /// All bits are set in a quoted field.
    inside: u64,
    /// 1 where a quote opens a quoted field: at the start of a field, and behind a
    /// closing quote, which together with the new one stands for one quote.
    may_open: u64,
    delimiter: u8,
}

impl Quoting {
    pub(crate) fn new(delimiter: u8) -> Quoting {
        Quoting { inside: 0, may_open: 1, delimiter }
    }

    /// After a line that ended inside quotes.
    pub(crate) fn open(delimiter: u8) -> Quoting {
        Quoting { inside: !0, may_open: 0, delimiter }
    }

    /// Whether the input so far ends inside quotes.
    pub(crate) fn is_open(&self) -> bool {
        self.inside != 0
    }

    pub(crate) fn is_open_after(mut self, data: &[u8]) -> bool {
        self.any_quotes(data);
        self.is_open()
    }

    #[inline]
    fn next(&mut self, byte: u8) {
        let quote = byte == b'"';
        (self.inside, self.may_open) = match self.is_open() {
            true if quote => (0, 1),
            true => (!0, 0),
            false if quote && self.may_open != 0 => (!0, 0),
            false => (0, u64::from(byte == b'\n' || byte == self.delimiter)),
        };
    }

    /// Consumes `block`. Bit `i` of the result is set if `block[i]` ends a record.
    #[inline(always)]
    fn block(&mut self, block: &[u8; BLOCK]) -> u64 {
        let quotes = equal_bytes(block, b'"');
        let newlines = equal_bytes(block, b'\n');
        let delimiters = equal_bytes(block, self.delimiter);
        // Bit `i`: whether the input is inside quotes after `block[i]`, if every
        // quote opens or closes. A doubled one does both.
        let mut inside = quotes;
        for shift in [1, 2, 4, 8, 16, 32] {
            inside ^= inside << shift;
        }
        inside ^= self.inside;
        let may_open = (newlines | delimiters | quotes) & !inside;
        if quotes & inside & !(may_open << 1 | self.may_open) != 0 || self.delimiter == b'"' {
            return self.bytes(block);
        }
        self.inside = 0u64.wrapping_sub(inside >> (BLOCK - 1));
        self.may_open = may_open >> (BLOCK - 1);
        newlines & !inside
    }

    /// Like [`Quoting::block`], one byte after the other. For at most 64.
    #[inline(never)]
    fn bytes(&mut self, bytes: &[u8]) -> u64 {
        let mut ends = 0;
        for (i, &byte) in bytes.iter().enumerate() {
            ends |= u64::from(byte == b'\n' && !self.is_open()) << i;
            self.next(byte);
        }
        ends
    }

    /// Consumes `data`. Returns how many records end in it, and the position after
    /// the last one.
    ///
    /// Counts all line breaks, which is fast, and takes away those inside quotes.
    pub(crate) fn count_ends(&mut self, data: &[u8]) -> (usize, usize) {
        self.count_ends_with(data, |_| ())
    }

    /// `look` gets the range of each piece before that is read, so that what it does
    /// with the same bytes is fast.
    #[inline]
    fn count_ends_with(&mut self, data: &[u8], mut look: impl FnMut(std::ops::Range<usize>)) -> (usize, usize) {
        const PIECE: usize = 64 * BLOCK;
        let mut n = 0;
        // The last piece with an end, and the state before it.
        let mut last = None;
        // For how many pieces it is not worth to look whether there are few quotes.
        let mut many_quotes = 0;
        for (i, piece) in data.chunks(PIECE).enumerate() {
            look(i * PIECE..i * PIECE + piece.len());
            let before = *self;
            let few = if many_quotes == 0 { self.few_quotes(piece) } else { None };
            let inside = few.unwrap_or_else(|| {
                many_quotes = if many_quotes == 0 { 32 } else { many_quotes - 1 };
                self.any_quotes(piece)
            });
            let ends = memchr::memchr_iter(b'\n', piece).count() - inside;
            n += ends;
            if ends > 0 {
                last = Some((i * PIECE, piece, before));
            }
        }
        (n, last.map_or(0, |(at, piece, before)| at + before.last_end(piece)))
    }

    /// Consumes `piece` and returns how many line breaks are inside quotes. If there
    /// are too many quotes for this to be fast, returns `None` and consumes nothing.
    #[inline]
    fn few_quotes(&mut self, piece: &[u8]) -> Option<usize> {
        let line_breaks = |bytes: &[u8]| bytes.iter().filter(|&&b| b == b'\n').count();
        let mut now = *self;
        let mut inside = 0;
        let mut pos = 0;
        for (i, quote) in memchr::memchr_iter(b'"', piece).enumerate() {
            if i == MANY_QUOTES || self.delimiter == b'"' {
                return None;
            }
            if now.is_open() {
                inside += line_breaks(&piece[pos..quote]);
            } else if quote > pos {
                now.next(piece[quote - 1]);
            }
            now.next(b'"');
            pos = quote + 1;
        }
        if now.is_open() {
            inside += line_breaks(&piece[pos..]);
        } else if pos < piece.len() {
            now.next(piece[piece.len() - 1]);
        }
        *self = now;
        Some(inside)
    }

    /// Like [`Quoting::few_quotes`], for any number of them.
    fn any_quotes(&mut self, piece: &[u8]) -> usize {
        let mut inside = 0;
        let (blocks, rest) = piece.as_chunks();
        for block in blocks {
            let ends = self.block(block);
            let within = equal_bytes(block, b'\n') & !ends;
            // Rare, and counting bits is slow without an instruction for it.
            if within != 0 {
                inside += within.count_ones() as usize;
            }
        }
        for &byte in rest {
            inside += usize::from(byte == b'\n' && self.is_open());
            self.next(byte);
        }
        inside
    }

    /// The position after the last end of a record in `piece`, or 0.
    fn last_end(mut self, piece: &[u8]) -> usize {
        let mut last = 0;
        for (i, part) in piece.chunks(BLOCK).enumerate() {
            let ends = self.bytes(part);
            if ends != 0 {
                last = (i + 1) * BLOCK - ends.leading_zeros() as usize;
            }
        }
        last
    }

    /// Consumes `data` up to the end of the record. Returns the position of the
    /// line break that ends it, or `None` if `data` ends first.
    pub(crate) fn find_end(&mut self, data: &[u8]) -> Option<usize> {
        let (blocks, rest) = data.as_chunks();
        for (i, block) in blocks.iter().enumerate() {
            let ends = self.block(block);
            if ends != 0 {
                *self = Quoting::new(self.delimiter);
                return Some(i * BLOCK + ends.trailing_zeros() as usize);
            }
        }
        let ends = self.bytes(rest);
        if ends == 0 {
            return None;
        }
        *self = Quoting::new(self.delimiter);
        Some(blocks.len() * BLOCK + ends.trailing_zeros() as usize)
    }

    /// A line break ended the last line, but nothing says whether it was inside
    /// quotes. Reads on from there until that makes no difference any more. Returns
    /// the state then and the position, or `None` if `data` ends first.
    pub(crate) fn after_any_line(delimiter: u8, data: &[u8]) -> Option<(Quoting, usize)> {
        // Without a quote it always makes a difference.
        let mut pos = memchr(b'"', data)?.saturating_sub(1);
        let mut outside = Quoting::new(delimiter);
        let mut inside = Quoting::open(delimiter);
        while let Some(&byte) = data.get(pos) {
            outside.next(byte);
            inside.next(byte);
            pos += 1;
            if outside == inside {
                return Some((outside, pos));
            }
            // Of the bytes up to the next quote only the last one matters.
            let rest = &data[pos..];
            pos += memchr(b'"', rest).unwrap_or(rest.len()).saturating_sub(1);
        }
        None
    }
}

/// Whether there is a carriage return outside quotes in `record`, which is without its
/// line ending. Some programs end a row there.
#[cold]
pub(crate) fn has_lone_cr(record: &[u8], delimiter: u8) -> bool {
    let mut quoting = Quoting::new(delimiter);
    let mut from = 0;
    delimiter != b'\r'
        && memchr::memchr_iter(b'\r', record).any(|i| {
            quoting.count_ends(&record[from..i]);
            from = i;
            !quoting.is_open()
        })
}

/// Whether there is a carriage return in `data[piece]` that no line break follows, also
/// in quotes. Nothing says what follows the last byte of `data`.
#[inline]
fn has_cr_without_lf(data: &[u8], piece: std::ops::Range<usize>) -> bool {
    let Some(first) = memchr(b'\r', &data[piece.clone()]) else { return false };
    let bytes = &data[piece.start + first..piece.end];
    let next = &data[piece.start + first + 1..data.len().min(piece.end + 1)];
    // Where every line ends with both, a search for each of them takes longer.
    let found = bytes.iter().zip(next).fold(false, |found, (&a, &b)| found | ((a == b'\r') & (b != b'\n')));
    found || (piece.end == data.len() && data.last() == Some(&b'\r'))
}

/// Counts CSV records over a run of chunks. A last one without a newline counts.
pub(crate) struct RecordCount {
    quoting: Quoting,
    records: usize,
    /// How much there is of the last record, and how many line breaks are in it.
    length: usize,
    breaks: usize,
    /// The input so far ends with a carriage return outside quotes.
    ends_with_cr: bool,
    /// The last record has one that no line break follows.
    lone_cr: bool,
    /// Of the first record that has one.
    error: Option<Error>,
}

impl RecordCount {
    /// The first chunk starts with a record.
    pub(crate) fn new(delimiter: u8) -> RecordCount {
        let quoting = Quoting::new(delimiter);
        RecordCount { quoting, records: 0, length: 0, breaks: 0, ends_with_cr: false, lone_cr: false, error: None }
    }

    pub(crate) fn add(&mut self, data: &[u8]) {
        let mut look_closely = self.ends_with_cr || self.length + data.len() > MAX_MULTILINE;
        let before = self.quoting;
        if !look_closely {
            let (n, last) = self.quoting.count_ends_with(data, |piece| look_closely |= has_cr_without_lf(data, piece));
            if !look_closely {
                if n > 0 {
                    self.end_record(n);
                }
                return self.go_on(&data[last..]);
            }
            self.quoting = before;
        }
        self.add_closely(data);
    }

    #[cold]
    fn add_closely(&mut self, mut data: &[u8]) {
        let lone_cr = self.find_lone_cr(data);
        if self.length + data.len() > MAX_MULTILINE || lone_cr.is_some() {
            // One of the records may be too long.
            let mut pos = 0;
            while let Some(end) = self.quoting.find_end(data) {
                self.lone_cr |= lone_cr.is_some_and(|at| (pos..pos + end).contains(&at));
                self.go_on(&data[..end]);
                self.end_record(1);
                data = &data[end + 1..];
                pos += end + 1;
            }
            self.lone_cr |= lone_cr.is_some_and(|at| at >= pos);
        } else {
            let (n, last) = self.quoting.count_ends(data);
            if n > 0 {
                self.end_record(n);
                data = &data[last..];
            }
        }
        self.go_on(data);
    }

    fn end_record(&mut self, n: usize) {
        if self.lone_cr {
            self.error.get_or_insert(Error::UnsupportedLineEnding);
        }
        self.records += n;
        (self.length, self.breaks, self.lone_cr) = (0, 0, false);
    }

    /// Where the first carriage return outside quotes is that no line break follows.
    /// 0 if it was the last byte before `data`.
    #[inline]
    fn find_lone_cr(&mut self, data: &[u8]) -> Option<usize> {
        let mut quoting = self.quoting;
        let mut from = 0;
        if data.is_empty() {
            return None;
        }
        if std::mem::take(&mut self.ends_with_cr) && data[0] != b'\n' {
            return Some(0);
        }
        for i in memchr::memchr_iter(b'\r', data) {
            let next = data.get(i + 1);
            if next == Some(&b'\n') || quoting.delimiter == b'\r' {
                continue;
            }
            quoting.count_ends(&data[from..i]);
            from = i;
            if !quoting.is_open() {
                if next.is_some() {
                    return Some(i);
                }
                self.ends_with_cr = true;
            }
        }
        None
    }

    fn go_on(&mut self, data: &[u8]) {
        self.length += data.len();
        self.breaks += memchr::memchr_iter(b'\n', data).count();
        if self.breaks > 0 && self.length > MAX_MULTILINE {
            self.error.get_or_insert(Error::UnterminatedQuote);
        }
    }

    pub(crate) fn total(&self) -> Result<usize> {
        match self.error {
            Some(e) => return Err(e),
            None if self.quoting.is_open() => return Err(Error::UnterminatedQuote),
            None if self.lone_cr => return Err(Error::UnsupportedLineEnding),
            None => {}
        }
        Ok(self.records + (self.length > 0) as usize)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::csv::Fields;
    use crate::limits::InputLimits;

    #[test]
    fn whatever_was_before_a_line() {
        let mut found = 0;
        for text in texts() {
            if let Some((state, at)) = Quoting::after_any_line(b',', &text) {
                found += 1;
                for mut start in [Quoting::new(b','), Quoting::open(b',')] {
                    start.count_ends(&text[..at]);
                    assert_eq!(start, state);
                }
            }
        }
        assert!(found > 10_000, "{found}");
    }

    /// Splitting a record into fields and looking for its end are two programs.
    #[test]
    fn a_record_ends_where_its_fields_do() {
        for text in texts() {
            let mut start = 0;
            loop {
                let want = Quoting::new(b',').find_end(&text[start..]).map(|n| start + n);
                // The first line break up to which all fields end.
                let complete = |&end: &usize| Fields::default().split(&text[start..end], b',', &InputLimits::UNLIMITED, None) != Err(Error::UnterminatedQuote);
                let got = memchr::memchr_iter(b'\n', &text[start..]).map(|n| start + n).find(complete);
                assert_eq!(got, want, "{:?}", String::from_utf8_lossy(&text[start..]));
                let Some(end) = want else { break };
                start = end + 1;
            }
        }
    }

    /// What [`RecordCount`] finds is what splitting one record after the other does,
    /// wherever the input is cut.
    #[test]
    fn counting_finds_the_errors_of_splitting() {
        let mut found = [0; 3];
        for (i, text) in texts().enumerate() {
            let mut want = Ok(0);
            let mut rest = &text[..];
            while let (Ok(n), false) = (want, rest.is_empty()) {
                let end = Quoting::new(b',').find_end(rest).unwrap_or(rest.len());
                let line = &rest[..end];
                let line = line.strip_suffix(b"\r").unwrap_or(line);
                want = Fields::default().split(line, b',', &InputLimits::UNLIMITED, Some(i % 3)).map(|()| n + 1);
                // One byte after the other, as the rule says it.
                let mut quoting = Quoting::new(b',');
                let mut lone = false;
                for &byte in line {
                    lone |= byte == b'\r' && !quoting.is_open();
                    quoting.next(byte);
                }
                assert_eq!(want == Err(Error::UnsupportedLineEnding), lone && !quoting.is_open(), "{:?}", String::from_utf8_lossy(line));
                rest = rest.get(end + 1..).unwrap_or_default();
            }
            found[match want { Ok(_) => 0, Err(Error::UnsupportedLineEnding) => 1, _ => 2 }] += 1;
            for size in [1, 2, 7, 64, 100, 1000] {
                let mut count = RecordCount::new(b',');
                text.chunks(size).for_each(|chunk| {
                    count.add(chunk);
                    count.add(b"");
                });
                assert_eq!(count.total(), want, "{size} {:?}", String::from_utf8_lossy(&text));
            }
        }
        assert!(found.iter().all(|&n| n > 1000), "{found:?}");
    }

    /// Texts of the bytes that matter, in every order that is likely to be wrong.
    fn texts() -> impl Iterator<Item = Vec<u8>> {
        let mut seed = 1u64;
        (0..20_000).map(move |i| {
            let mut next = |n: u64| {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                (seed >> 33) % n
            };
            let quotes = [0, 1, 3, 9][i % 4];
            let bytes: Vec<u8> = (0..next(300)).map(|_| if next(10) < quotes { b'"' } else { b"\n,,ab\r;\n"[next(8) as usize] }).collect();
            // In half of them most carriage returns are before a line break, or there are none.
            match i / 4 % 4 {
                0 => bytes.iter().flat_map(|b| if *b == b'\r' { &b"\r\n"[..] } else { std::slice::from_ref(b) }).copied().collect(),
                1 => bytes.into_iter().filter(|b| *b != b'\r').collect(),
                _ => bytes,
            }
        })
    }

    #[test]
    fn blocks_are_like_bytes() {
        for text in texts() {
            let bare = Quoting { may_open: 0, ..Quoting::new(b',') };
            for start in [Quoting::new(b','), bare, Quoting::open(b',')] {
                let mut slow = start;
                let mut fast = slow;
                let ends: Vec<usize> = (0..text.len()).filter(|&i| slow.bytes(&text[i..=i]) != 0).collect();
                let (a, b) = text.split_at(text.len() / 3);
                let name = String::from_utf8_lossy(&text);
                let in_a = ends.partition_point(|&end| end < a.len());
                assert_eq!(fast.count_ends(a), (in_a, ends[..in_a].last().map_or(0, |e| e + 1)), "{name:?}");
                assert_eq!(fast.count_ends(b), (ends.len() - in_a, ends[in_a..].last().map_or(0, |e| e + 1 - a.len())), "{name:?}");
                assert_eq!(fast, slow, "{name:?}");

                let inside = text.iter().filter(|&&b| b == b'\n').count() - ends.len();
                let mut any = start;
                assert_eq!((any.any_quotes(&text), any), (inside, slow), "{name:?}");
                let mut few = start;
                let many = text.iter().filter(|&&b| b == b'"').count() > MANY_QUOTES;
                assert_eq!((few.few_quotes(&text), few), if many { (None, start) } else { (Some(inside), slow) }, "{name:?}");

                let mut one = start;
                assert_eq!(one.find_end(&text), ends.first().copied(), "{name:?}");
            }
        }
    }
}
