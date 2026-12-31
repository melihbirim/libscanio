//! Where CSV records end, without splitting them into fields.
//!
//! [`Quoting`] knows the same rules as [`crate::csv::Fields`]: a quote opens a
//! quoted field only at the start of a field, and what stands between the closing
//! quote and the next delimiter is not quoted.

use memchr::memchr;

use crate::csv::{equal_bytes, BLOCK};
use crate::error::{Error, Result};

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

    /// Consumes `data` and returns how many records end in it.
    pub(crate) fn count_ends(&mut self, data: &[u8]) -> usize {
        let mut n = 0;
        // Most data has no quotes, and then this is faster.
        for piece in data.chunks(4096) {
            if !self.is_open() && memchr(b'"', piece).is_none() {
                n += memchr::memchr_iter(b'\n', piece).count();
                self.state = self.next_after(piece[piece.len() - 1]);
                continue;
            }
            let (blocks, rest) = piece.as_chunks();
            n += blocks.iter().map(|b| self.block(b).count_ones() as usize).sum::<usize>();
            n += self.bytes(rest).count_ones() as usize;
        }
        n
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
    newlines: usize,
    last: u8,
}

impl RecordCount {
    /// The first chunk starts with a record.
    pub(crate) fn new(delimiter: u8) -> RecordCount {
        RecordCount { quoting: Quoting::new(delimiter), records: 0, newlines: 0, last: b'\n' }
    }

    pub(crate) fn add(&mut self, data: &[u8]) {
        let Some(&last) = data.last() else { return };
        self.last = last;
        self.records += self.quoting.count_ends(data);
        self.newlines += memchr::memchr_iter(b'\n', data).count();
    }

    /// A line break inside quotes is an error, as it is when the rows are read.
    pub(crate) fn total(&self) -> Result<usize> {
        if self.newlines != self.records || self.quoting.is_open() {
            return Err(Error::UnterminatedQuote);
        }
        Ok(self.records + (self.last != b'\n') as usize)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Texts of the bytes that matter, in every order that is likely to be wrong.
    pub(super) fn texts() -> impl Iterator<Item = Vec<u8>> {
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
                let want: u32 = text.chunks(64).map(|c| slow.bytes(c).count_ones()).sum();
                let (a, b) = text.split_at(text.len() / 3);
                assert_eq!((fast.count_ends(a) + fast.count_ends(b), fast), (want as usize, slow), "{:?}", String::from_utf8_lossy(&text));
            }
        }
    }
}
