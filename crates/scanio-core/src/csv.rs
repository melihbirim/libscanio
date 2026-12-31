//! Splitting one CSV record into fields, and writing a field back.
//!
//! RFC 4180 quoting without line breaks inside quotes. A field is quoted only
//! if its first byte is a quote; bytes between a closing quote and the next
//! delimiter are dropped.

use memchr::{memchr, memchr3};

use crate::error::{Error, Result};
use crate::limits::InputLimits;
use crate::memory::{push, reserve};
use crate::row::{Row, Span};

/// Reusable buffers for one record's fields.
#[derive(Default)]
pub(crate) struct Fields {
    spans: Vec<Span>,
    /// Unescaped quoted fields.
    unescaped: Vec<u8>,
    /// Where [`Fields::split`] stopped, if there is more.
    rest: Option<usize>,
    ordered: Vec<Span>,
}

impl Fields {
    #[inline]
    pub(crate) fn row<'a>(&'a self, line: &'a [u8]) -> Row<'a> {
        Row::new(line, &self.unescaped, &self.spans)
    }

    /// Splits `line`. With `stop`, fields after that column are left out. They
    /// are still an error if they are broken or if there are too many of them.
    #[inline]
    pub(crate) fn split(&mut self, line: &[u8], delimiter: u8, limits: &InputLimits, stop: Option<usize>) -> Result<()> {
        self.spans.clear();
        self.unescaped.clear();
        let wanted = stop.map_or(usize::MAX, |s| s.saturating_add(1));
        let may_stop = limits.max_fields.is_none();
        self.rest = self.each_field(line, 0, delimiter, limits, |spans, count, span| {
            if count <= wanted {
                push(spans, span)?;
            }
            Ok(count < wanted || !may_stop)
        })?;
        self.check_rest(line, delimiter)
    }

    /// Adds the fields that [`Fields::split`] left out.
    #[inline]
    pub(crate) fn split_rest(&mut self, line: &[u8], delimiter: u8) -> Result<()> {
        if let Some(pos) = self.rest.take() {
            self.each_field(line, pos, delimiter, &InputLimits::UNLIMITED, |spans, _, span| {
                push(spans, span)?;
                Ok(true)
            })?;
        }
        Ok(())
    }

    /// Puts the field at `order[i]` at `i`, after a split without `stop`. A field
    /// that a short row lacks is empty if others come after it. Fields without a
    /// column stay behind the others.
    pub(crate) fn reorder(&mut self, order: &[usize]) -> Result<()> {
        let n = self.spans.len();
        let filled = order.iter().rposition(|&i| i < n).map_or(0, |i| i + 1);
        self.ordered.clear();
        reserve(&mut self.ordered, order.len().max(n))?;
        self.ordered.extend(order[..filled].iter().map(|&i| self.spans.get(i).copied().unwrap_or(Span::EMPTY)));
        self.ordered.extend(self.spans.iter().skip(order.len()));
        std::mem::swap(&mut self.spans, &mut self.ordered);
        Ok(())
    }

    /// Fails if [`Fields::split_rest`] would, which takes a quote.
    #[inline]
    fn check_rest(&mut self, line: &[u8], delimiter: u8) -> Result<()> {
        match self.rest {
            Some(pos) if memchr(b'"', &line[pos..]).is_some() => self.check_fields(line, pos, delimiter),
            _ => Ok(()),
        }
    }

    #[inline(never)]
    fn check_fields(&mut self, line: &[u8], pos: usize, delimiter: u8) -> Result<()> {
        let unescaped = self.unescaped.len();
        self.each_field(line, pos, delimiter, &InputLimits::UNLIMITED, |_, _, _| Ok(true))?;
        self.unescaped.truncate(unescaped);
        Ok(())
    }

    /// Calls `take` with the number of each field from `pos` on, counted from
    /// one, and the field, until it returns `false`. Returns where the next
    /// field starts, if there is one.
    #[inline(always)]
    fn each_field(
        &mut self,
        line: &[u8],
        mut pos: usize,
        delimiter: u8,
        limits: &InputLimits,
        mut take: impl FnMut(&mut Vec<Span>, usize, Span) -> Result<bool>,
    ) -> Result<Option<usize>> {
        let mut delimiters = Delimiters::new(line, pos, delimiter);
        let mut count = 0;
        loop {
            limits.check_field(count)?;
            count += 1;
            let (span, next) = if line.get(pos) == Some(&b'"') {
                let (span, next) = self.quoted(line, pos + 1, delimiter)?;
                if let Some(next) = next {
                    delimiters.skip_to(next);
                }
                (span, next)
            } else {
                match delimiters.next() {
                    Some(end) => (Span::line(pos, end), Some(end + 1)),
                    None => (Span::line(pos, line.len()), None),
                }
            };
            let go_on = take(&mut self.spans, count, span)?;
            match next {
                Some(next) if go_on => pos = next,
                next => return Ok(next),
            }
        }
    }

    /// `open` is the position after the opening quote. Returns the field and
    /// where the next one starts, if there is one.
    fn quoted(&mut self, line: &[u8], open: usize, delimiter: u8) -> Result<(Span, Option<usize>)> {
        let after = |q: usize| memchr(delimiter, &line[q + 1..]).map(|d| q + 1 + d + 1);
        let mut from = open;
        let mut out_start = None;
        loop {
            let q = from + memchr(b'"', &line[from..]).ok_or(Error::UnterminatedQuote)?;
            if line.get(q + 1) == Some(&b'"') {
                // A doubled quote: from here on the field needs a copy.
                out_start.get_or_insert(self.unescaped.len());
                // The rest of the line is the most that can follow.
                reserve(&mut self.unescaped, line.len() - from)?;
                self.unescaped.extend_from_slice(&line[from..=q]);
                from = q + 2;
                continue;
            }
            let span = match out_start {
                None => Span::line(open, q),
                Some(start) => {
                    self.unescaped.extend_from_slice(&line[from..q]);
                    Span::alt(start, self.unescaped.len())
                }
            };
            return Ok((span, after(q)));
        }
    }
}

/// The positions of the delimiters in a line, also of those in quotes.
///
/// Fields are usually a few bytes long, so a search for each of them would look
/// at most bytes twice. This looks at 64 bytes at once and keeps what it found.
struct Delimiters<'a> {
    line: &'a [u8],
    delimiter: u8,
    block: usize,
    /// One bit per byte of the block, without the delimiters already returned.
    found: u64,
    /// Where to look when the block has no more.
    next_block: usize,
}

impl<'a> Delimiters<'a> {
    #[inline(always)]
    fn new(line: &'a [u8], from: usize, delimiter: u8) -> Self {
        let mut d = Delimiters { line, delimiter, block: from, found: 0, next_block: from };
        // After a quote it is too early to look: `skip_to` comes first.
        if line.get(from).is_some_and(|b| *b != b'"') {
            d.found = find_in_block(line, from, delimiter);
            d.next_block += BLOCK;
        }
        d
    }

    #[inline(always)]
    fn next(&mut self) -> Option<usize> {
        while self.found == 0 {
            if self.next_block >= self.line.len() {
                return None;
            }
            self.block = self.next_block;
            self.next_block += BLOCK;
            self.found = find_in_block(self.line, self.block, self.delimiter);
        }
        let pos = self.block + self.found.trailing_zeros() as usize;
        self.found &= self.found - 1;
        Some(pos)
    }

    /// Leaves out the delimiters before `pos`, which is not before the last one
    /// returned.
    #[inline(always)]
    fn skip_to(&mut self, pos: usize) {
        if pos < self.next_block {
            self.found &= u64::MAX << (pos - self.block);
        } else {
            self.found = 0;
            self.next_block = pos;
        }
    }
}

pub(crate) const BLOCK: usize = 64;

/// Bit `i` is set if `line[at + i]` is `byte`. `at` is inside the line.
#[inline(always)]
fn find_in_block(line: &[u8], at: usize, byte: u8) -> u64 {
    let rest = &line[at..];
    if let Some(block) = rest.first_chunk() {
        return equal_bytes(block, byte);
    }
    if let Some(block) = line.last_chunk() {
        return equal_bytes(block, byte) >> (BLOCK - rest.len());
    }
    let mut block = [!byte; BLOCK];
    block[..rest.len()].copy_from_slice(rest);
    equal_bytes(&block, byte)
}

/// Bit `i` is set if `block[i]` is `byte`.
///
/// Compilers turn 16 bytes at a time into one comparison where the CPU can.
#[inline(always)]
pub(crate) fn equal_bytes(block: &[u8; BLOCK], byte: u8) -> u64 {
    let mut found = 0;
    for (i, bytes) in block.as_chunks::<16>().0.iter().enumerate() {
        let mut equal = 0u16;
        for (j, b) in bytes.iter().enumerate() {
            equal |= u16::from(*b == byte) << j;
        }
        found |= u64::from(equal) << (16 * i);
    }
    found
}

/// Appends `field`, quoted if a reader would otherwise split it differently.
pub fn write_field(out: &mut Vec<u8>, field: &[u8], delimiter: u8) {
    // For a short field, starting a search takes longer than looking at each byte.
    let plain = if field.len() < 32 {
        !field.iter().fold(false, |found, &c| found | (c == b'"') | (c == b'\r') | (c == b'\n') | (c == delimiter))
    } else {
        memchr3(b'"', b'\r', b'\n', field).is_none() && memchr(delimiter, field).is_none()
    };
    if plain {
        out.extend_from_slice(field);
        return;
    }
    out.push(b'"');
    let mut rest = field;
    while let Some(q) = memchr(b'"', rest) {
        out.extend_from_slice(&rest[..=q]);
        out.push(b'"');
        rest = &rest[q + 1..];
    }
    out.extend_from_slice(rest);
    out.push(b'"');
}

#[cfg(test)]
mod tests {
    use super::*;

    fn split_with(line: &str, delimiter: u8, stop: Option<usize>, limits: InputLimits) -> Result<Vec<String>> {
        let mut f = Fields::default();
        f.split(line.as_bytes(), delimiter, &limits, stop)?;
        let row = f.row(line.as_bytes());
        Ok(row.iter().map(|b| String::from_utf8(b.to_vec()).unwrap()).collect())
    }

    fn split(line: &str) -> Result<Vec<String>> {
        split_with(line, b',', None, InputLimits::UNLIMITED)
    }

    #[test]
    fn fields() {
        for (line, want) in [
            ("a,b,c", &["a", "b", "c"][..]),
            ("", &[""]),
            (",", &["", ""]),
            ("a,", &["a", ""]),
            (",,", &["", "", ""]),
            (r#""a,b",c"#, &["a,b", "c"]),
            (r#""a""b",c"#, &["a\"b", "c"]),
            (r#""","#, &["", ""]),
            (r#""""""#, &["\""]),
            (r#""a"xyz,c"#, &["a", "c"]),
            (r#"a"b,c"#, &["a\"b", "c"]),
            (r#""a""","b""""c","d""#, &["a\"", "b\"\"c", "d"]),
            ("a_much_longer_field_than_eight_bytes_and_than_thirty_two,b", &["a_much_longer_field_than_eight_bytes_and_than_thirty_two", "b"]),
        ] {
            assert_eq!(split(line).unwrap(), want, "{line}");
        }
    }

    #[test]
    fn delimiters_are_found_wherever_they_are() {
        // Every length around the block size, with bytes that differ from the
        // delimiter in one bit next to it.
        for len in 0..200 {
            for step in [1, 2, 3, 7, 64, 65, 300] {
                for from in [0, 1, 63, 64, 65, 130] {
                    let line: Vec<u8> = (0..len).map(|i| if i % step == 0 { b',' } else { [b'-', 0xac, 0, 0xff][i % 4] }).collect();
                    let mut d = Delimiters::new(&line, from, b',');
                    let want: Vec<usize> = (from..len).filter(|i| i % step == 0).collect();
                    assert_eq!(std::iter::from_fn(|| d.next()).collect::<Vec<_>>(), want, "{len} {step} {from}");
                    for to in [from, from + 1, from + 63, from + 64, from + 90] {
                        let mut d = Delimiters::new(&line, from, b',');
                        d.skip_to(to);
                        let want: Vec<usize> = (to..len).filter(|i| i % step == 0).collect();
                        assert_eq!(std::iter::from_fn(|| d.next()).collect::<Vec<_>>(), want, "{len} {step} {from} {to}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_block_is_compared_byte_by_byte() {
        let block: [u8; BLOCK] = std::array::from_fn(|i| (i * 37 % 256) as u8);
        for byte in 0..=255 {
            let want = (0..BLOCK).filter(|&i| block[i] == byte).fold(0, |all, i| all | 1u64 << i);
            assert_eq!(equal_bytes(&block, byte), want);
        }
        assert_eq!(equal_bytes(&[7; BLOCK], 7), u64::MAX);
    }

    #[test]
    fn unterminated_quotes_are_errors() {
        for line in ["\"abc", "\"", "a,\"b", "\"a\"\"", "\"a\"\"b,c"] {
            assert_eq!(split(line), Err(Error::UnterminatedQuote), "{line}");
        }
    }

    #[test]
    fn stopping_early_still_checks_the_rest_of_the_line() {
        assert_eq!(split_with("a,b,\"c\"", b',', Some(1), InputLimits::UNLIMITED).unwrap(), ["a", "b"]);
        assert_eq!(split_with("a,b,\"c", b',', Some(1), InputLimits::UNLIMITED), Err(Error::UnterminatedQuote));
    }

    #[test]
    fn a_field_limit_still_counts_every_field() {
        let limits = InputLimits { max_fields: Some(2), ..Default::default() };
        assert_eq!(split_with("a,b", b',', Some(0), limits).unwrap(), ["a"]);
        assert_eq!(split_with("a,b,c", b',', Some(0), limits), Err(Error::TooManyFields));
    }

    #[test]
    fn other_delimiters() {
        assert_eq!(split_with("a,b\tc", b'\t', None, InputLimits::UNLIMITED).unwrap(), ["a,b", "c"]);
    }

    #[test]
    fn written_fields_read_back() {
        for field in ["", "a", "a,b", "a\"b", "\"", "\"\"", " x "] {
            let mut out = Vec::new();
            write_field(&mut out, field.as_bytes(), b',');
            assert_eq!(split(std::str::from_utf8(&out).unwrap()).unwrap(), [field]);
        }
        let mut out = Vec::new();
        write_field(&mut out, b"a\nb", b',');
        assert_eq!(out, b"\"a\nb\"");
    }
}
