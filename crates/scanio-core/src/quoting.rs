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
        const PIECE: usize = 64 * BLOCK;
        let mut n = 0;
        // The last piece with an end, and the state before it.
        let mut last = None;
        // For how many pieces it is not worth to look whether there are few quotes.
        let mut many_quotes = 0;
        for (i, piece) in data.chunks(PIECE).enumerate() {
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

/// Counts CSV records over a run of chunks. A last one without a newline counts.
pub(crate) struct RecordCount {
    quoting: Quoting,
    records: usize,
    /// How much there is of the last record, and how many line breaks are in it.
    length: usize,
    breaks: usize,
    too_long: bool,
}

impl RecordCount {
    /// The first chunk starts with a record.
    pub(crate) fn new(delimiter: u8) -> RecordCount {
        RecordCount { quoting: Quoting::new(delimiter), records: 0, length: 0, breaks: 0, too_long: false }
    }

    pub(crate) fn add(&mut self, mut data: &[u8]) {
        if self.length + data.len() > MAX_MULTILINE {
            // One of the records may be too long.
            while let Some(end) = self.quoting.find_end(data) {
                self.go_on(&data[..end]);
                self.records += 1;
                (self.length, self.breaks) = (0, 0);
                data = &data[end + 1..];
            }
        } else {
            let (n, last) = self.quoting.count_ends(data);
            if n > 0 {
                self.records += n;
                (self.length, self.breaks) = (0, 0);
                data = &data[last..];
            }
        }
        self.go_on(data);
    }

    fn go_on(&mut self, data: &[u8]) {
        self.length += data.len();
        self.breaks += memchr::memchr_iter(b'\n', data).count();
        self.too_long |= self.breaks > 0 && self.length > MAX_MULTILINE;
    }

    pub(crate) fn total(&self) -> Result<usize> {
        if self.too_long || self.quoting.is_open() {
            return Err(Error::UnterminatedQuote);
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
                let complete = |&end: &usize| Fields::default().split(&text[start..end], b',', &InputLimits::UNLIMITED, None).is_ok();
                let got = memchr::memchr_iter(b'\n', &text[start..]).map(|n| start + n).find(complete);
                assert_eq!(got, want, "{:?}", String::from_utf8_lossy(&text[start..]));
                let Some(end) = want else { break };
                start = end + 1;
            }
        }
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
            (0..next(300)).map(|_| if next(10) < quotes { b'"' } else { b"\n,,ab\r;\n"[next(8) as usize] }).collect()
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
