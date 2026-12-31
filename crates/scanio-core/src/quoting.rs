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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    /// At the start of a field.
    Start,
    /// In a field without quotes, or behind the closing one.
    Bare,
    Quoted,
    /// Behind a quote in a quoted field. It was the closing one, unless another
    /// one follows.
    Quote,
}

/// Follows a CSV input from the start of a record on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Quoting {
    state: State,
    delimiter: u8,
}

impl Quoting {
    pub(crate) fn new(delimiter: u8) -> Quoting {
        Quoting { state: State::Start, delimiter }
    }

    /// After a line that ended inside quotes.
    pub(crate) fn open(delimiter: u8) -> Quoting {
        Quoting { state: State::Quoted, delimiter }
    }

    /// Whether the input so far ends inside quotes.
    pub(crate) fn is_open(&self) -> bool {
        self.state == State::Quoted
    }

    #[inline]
    fn next(&self, byte: u8) -> State {
        match (self.state, byte) {
            (State::Quoted, b'"') => State::Quote,
            (State::Quoted, _) => State::Quoted,
            (State::Start | State::Quote, b'"') => State::Quoted,
            (_, b'\n') => State::Start,
            (_, c) if c == self.delimiter => State::Start,
            _ => State::Bare,
        }
    }

    /// Consumes `block`. Bit `i` of the result is set if `block[i]` ends a record.
    #[inline(always)]
    fn block(&mut self, block: &[u8; BLOCK]) -> u64 {
        let quotes = equal_bytes(block, b'"');
        let newlines = equal_bytes(block, b'\n');
        // Bit `i`: whether the input is inside quotes after `block[i]`, if every
        // quote opens or closes. A doubled one does both.
        let mut inside = quotes;
        for shift in [1, 2, 4, 8, 16, 32] {
            inside ^= inside << shift;
        }
        if self.is_open() {
            inside = !inside;
        }
        let ends = newlines & !inside;
        if quotes != 0 {
            let may_open = ends | (equal_bytes(block, self.delimiter) | quotes) & !inside;
            let at_start = matches!(self.state, State::Start | State::Quote) as u64;
            if quotes & inside & !(may_open << 1 | at_start) != 0 || self.delimiter == b'"' {
                return self.bytes(block);
            }
        }
        self.state = if inside >> (BLOCK - 1) != 0 {
            State::Quoted
        } else {
            match block[BLOCK - 1] {
                b'"' => State::Quote,
                b'\n' => State::Start,
                c if c == self.delimiter => State::Start,
                _ => State::Bare,
            }
        };
        ends
    }

    /// Like [`Quoting::block`], one byte after the other. For at most 64.
    fn bytes(&mut self, bytes: &[u8]) -> u64 {
        let mut ends = 0;
        for (i, &byte) in bytes.iter().enumerate() {
            ends |= u64::from(byte == b'\n' && !self.is_open()) << i;
            self.state = self.next(byte);
        }
        ends
    }

    /// Consumes `data`. Returns how many records end in it, and the position after
    /// the last one.
    pub(crate) fn count_ends(&mut self, data: &[u8]) -> (usize, usize) {
        const PIECE: usize = 16 * BLOCK;
        let (mut n, mut last) = (0, 0);
        for (i, piece) in data.chunks(PIECE).enumerate() {
            let at = i * PIECE;
            // Most data has no quotes, and then this is faster.
            if !self.is_open() && memchr(b'"', piece).is_none() {
                n += memchr::memchr_iter(b'\n', piece).count();
                last = memchr::memrchr(b'\n', piece).map_or(last, |end| at + end + 1);
                self.state = self.next_after(piece[piece.len() - 1]);
                continue;
            }
            let mut add = |at: usize, ends: u64| {
                n += ends.count_ones() as usize;
                if ends != 0 {
                    last = at + BLOCK - ends.leading_zeros() as usize;
                }
            };
            let (blocks, rest) = piece.as_chunks();
            for (i, block) in blocks.iter().enumerate() {
                add(at + i * BLOCK, self.block(block));
            }
            add(at + blocks.len() * BLOCK, self.bytes(rest));
        }
        (n, last)
    }

    /// Consumes `data` up to the end of the record. Returns the position of the
    /// line break that ends it, or `None` if `data` ends first.
    pub(crate) fn find_end(&mut self, data: &[u8]) -> Option<usize> {
        let (blocks, rest) = data.as_chunks();
        for (i, block) in blocks.iter().enumerate() {
            let ends = self.block(block);
            if ends != 0 {
                self.state = State::Start;
                return Some(i * BLOCK + ends.trailing_zeros() as usize);
            }
        }
        let ends = self.bytes(rest);
        if ends == 0 {
            return None;
        }
        self.state = State::Start;
        Some(blocks.len() * BLOCK + ends.trailing_zeros() as usize)
    }

    /// A line break ended the last line, but nothing says whether it was inside
    /// quotes. Reads on from there until that makes no difference any more. Returns
    /// the state then and the position, or `None` if `data` ends first.
    pub(crate) fn after_any_line(delimiter: u8, data: &[u8]) -> Option<(Quoting, usize)> {
        // Without a quote it always makes a difference.
        memchr(b'"', data)?;
        let mut outside = Quoting::new(delimiter);
        let mut inside = Quoting::open(delimiter);
        for (i, &byte) in data.iter().enumerate() {
            outside.state = outside.next(byte);
            inside.state = inside.next(byte);
            if outside == inside {
                return Some((outside, i + 1));
            }
        }
        None
    }

    /// The state after `byte`, which is not a quote, outside quotes.
    fn next_after(&self, byte: u8) -> State {
        Quoting { state: State::Bare, ..*self }.next(byte)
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
            for start in [State::Start, State::Bare, State::Quoted, State::Quote] {
                let mut slow = Quoting { state: start, delimiter: b',' };
                let mut fast = slow;
                let ends: Vec<usize> = (0..text.len()).filter(|&i| slow.bytes(&text[i..=i]) != 0).collect();
                let (a, b) = text.split_at(text.len() / 3);
                let name = String::from_utf8_lossy(&text);
                let in_a = ends.partition_point(|&end| end < a.len());
                assert_eq!(fast.count_ends(a), (in_a, ends[..in_a].last().map_or(0, |e| e + 1)), "{name:?}");
                assert_eq!(fast.count_ends(b), (ends.len() - in_a, ends[in_a..].last().map_or(0, |e| e + 1 - a.len())), "{name:?}");
                assert_eq!(fast, slow, "{name:?}");

                let mut one = Quoting { state: start, delimiter: b',' };
                assert_eq!(one.find_end(&text), ends.first().copied(), "{name:?}");
            }
        }
    }
}
