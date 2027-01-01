//! Splitting one CSV record into fields, and writing a field back.
//!
//! RFC 4180 quoting without line breaks inside quotes. A field is quoted only
//! if its first byte is a quote. What stands between the closing quote and the
//! next delimiter is part of the field as it is: `"a"b` is `ab`.

use memchr::{memchr, memchr2, memchr3};

use crate::error::{Error, Result};
use crate::limits::InputLimits;
use crate::memory::{push, reserve};
use crate::quoting::{has_lone_cr, Quoting};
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
    /// are still an error if they are broken or if there are too many of them. A CR
    /// outside quotes is one too: `line` is without its line ending.
    #[inline]
    pub(crate) fn split(&mut self, line: &[u8], delimiter: u8, limits: &InputLimits, stop: Option<usize>) -> Result<()> {
        self.split_line(line, memchr(b'\r', line).is_some(), delimiter, limits, stop)
    }

    /// [`Fields::split`], if it is known whether there may be a CR in `line`.
    #[inline]
    pub(crate) fn split_line(&mut self, line: &[u8], may_have_cr: bool, delimiter: u8, limits: &InputLimits, stop: Option<usize>) -> Result<()> {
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
        self.check_rest(line, delimiter)?;
        if may_have_cr && has_lone_cr(line, delimiter) { Err(Error::UnsupportedLineEnding) } else { Ok(()) }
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
        if delimiter != b'"' {
            return if Quoting::new(delimiter).is_open_after(&line[pos..]) { Err(Error::UnterminatedQuote) } else { Ok(()) };
        }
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
            if line.get(pos) == Some(&b'"') {
                return self.each_field_with_quotes(line, pos, count, delimiter, limits, take);
            }
            limits.check_field(count)?;
            count += 1;
            let (span, next) = match delimiters.next() {
                Some(end) => (Span::line(pos, end), Some(end + 1)),
                None => (Span::line(pos, line.len()), None),
            };
            let go_on = take(&mut self.spans, count, span)?;
            match next {
                Some(next) if go_on => pos = next,
                next => return Ok(next),
            }
        }
    }

    /// Like `each_field`, from a quoted field on. `count`: the fields before `pos`.
    #[inline(never)]
    fn each_field_with_quotes(
        &mut self,
        line: &[u8],
        mut pos: usize,
        mut count: usize,
        delimiter: u8,
        limits: &InputLimits,
        mut take: impl FnMut(&mut Vec<Span>, usize, Span) -> Result<bool>,
    ) -> Result<Option<usize>> {
        let mut delimiters = Unquoted::new(line, pos, delimiter);
        loop {
            limits.check_field(count)?;
            count += 1;
            let quoted = line.get(pos) == Some(&b'"');
            let (span, next) = match delimiters.next() {
                Some(end) if !quoted => (Span::line(pos, end), Some(end + 1)),
                Some(end) if delimiters.is_plain(pos, end) => (Span::line(pos + 1, end - 1), Some(end + 1)),
                Some(end) => (self.quoted(line, pos + 1, delimiter)?.0, Some(end + 1)),
                None if quoted => self.quoted(line, pos + 1, delimiter)?,
                None => match memchr(delimiter, &line[pos..]) {
                    Some(n) => (Span::line(pos, pos + n), Some(pos + n + 1)),
                    None => (Span::line(pos, line.len()), None),
                },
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
            let end = memchr(delimiter, &line[q + 1..]).map(|n| q + 1 + n);
            let text = &line[q + 1..end.unwrap_or(line.len())];
            let span = match out_start {
                None if text.is_empty() => Span::line(open, q),
                Some(start) if text.is_empty() => {
                    self.unescaped.extend_from_slice(&line[from..q]);
                    Span::alt(start, self.unescaped.len())
                }
                _ => {
                    let start = out_start.unwrap_or(self.unescaped.len());
                    reserve(&mut self.unescaped, q - from + text.len())?;
                    self.unescaped.extend_from_slice(&line[from..q]);
                    self.unescaped.extend_from_slice(text);
                    Span::alt(start, self.unescaped.len()).with_text_after_quote()
                }
            };
            return Ok((span, end.map(|end| end + 1)));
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
        // A line that starts with a quote is not for this.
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
}

/// The positions of the delimiters in a line that are not in quotes.
struct Unquoted<'a> {
    line: &'a [u8],
    delimiter: u8,
    block: usize,
    /// Like in [`Delimiters`].
    found: u64,
    next_block: usize,
    /// All bits are set if the next block starts inside quotes.
    inside: u64,
    /// 1 if a quote at the start of the next block may open a field.
    may_open: u64,
    /// Whether the last block ended with a quote.
    quote_before: u64,
    /// Whether two quotes in a row were found.
    doubled: bool,
}

impl<'a> Unquoted<'a> {
    /// `from` is the start of a field.
    #[inline(always)]
    fn new(line: &'a [u8], from: usize, delimiter: u8) -> Self {
        // This does not know a quote as the delimiter: then it finds nothing.
        let next_block = if delimiter == b'"' { usize::MAX } else { from };
        Unquoted { line, delimiter, block: from, found: 0, next_block, inside: 0, may_open: 1, quote_before: 0, doubled: false }
    }

    /// `None`: there are no more, or there is a quote where a quoted field cannot
    /// start. Then nothing more is found.
    #[inline(always)]
    fn next(&mut self) -> Option<usize> {
        while self.found == 0 {
            if self.next_block >= self.line.len() {
                return None;
            }
            self.block = self.next_block;
            self.next_block += BLOCK;
            let quotes = find_in_block(self.line, self.block, b'"');
            let delimiters = find_in_block(self.line, self.block, self.delimiter);
            // Every quote opens or closes. A doubled one does both.
            let mut inside = quotes;
            for shift in [1, 2, 4, 8, 16, 32] {
                inside ^= inside << shift;
            }
            inside ^= self.inside;
            let may_open = (delimiters | quotes) & !inside;
            if quotes & inside & !(may_open << 1 | self.may_open) != 0 {
                self.next_block = usize::MAX;
                return None;
            }
            self.doubled |= quotes & (quotes << 1 | self.quote_before) != 0;
            self.quote_before = quotes >> (BLOCK - 1);
            self.inside = 0u64.wrapping_sub(inside >> (BLOCK - 1));
            self.may_open = may_open >> (BLOCK - 1);
            self.found = delimiters & !inside;
        }
        let pos = self.block + self.found.trailing_zeros() as usize;
        self.found &= self.found - 1;
        Some(pos)
    }

    /// After `None`: whether the line ends here and nothing in it was unknown.
    #[inline(always)]
    fn is_at_the_end(&self) -> bool {
        self.next_block != usize::MAX && self.inside == 0
    }

    /// Whether a quoted field is what stands between its first and last byte.
    #[inline(always)]
    fn is_plain(&self, start: usize, end: usize) -> bool {
        end - start >= 2 && self.line[end - 1] == b'"' && !(self.doubled && memchr(b'"', &self.line[start + 1..end - 1]).is_some())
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

/// Writes columns of CSV records as CSV: what [`write_field`] makes of each field,
/// but by copying the bytes of the record where they are the same.
pub(crate) struct Copier<'a> {
    /// `None`: every field a record has.
    columns: Option<&'a [usize]>,
    /// The columns, those that follow each other as one: the first and the last.
    runs: Vec<(usize, usize)>,
    /// How many fields to look at.
    wanted: usize,
    /// Which of the first ones are written.
    is_written: Vec<bool>,
    delimiter: u8,
    /// Where the fields start and end, as they are written.
    found: Vec<(usize, usize)>,
    fields: Fields,
    projected: Vec<Span>,
    /// For how many lines with quotes it is not worth to try.
    skip: u32,
}

impl<'a> Copier<'a> {
    pub(crate) fn new(columns: Option<&'a [usize]>, delimiter: u8) -> Result<Self> {
        let mut runs: Vec<(usize, usize)> = Vec::new();
        for &column in columns.unwrap_or_default() {
            match runs.last_mut() {
                Some((_, last)) if last.checked_add(1) == Some(column) => *last = column,
                _ => push(&mut runs, (column, column))?,
            }
        }
        let wanted = columns.map_or(usize::MAX, |c| c.iter().max().map_or(0, |m| m.saturating_add(1)));
        let mut is_written = vec![false; if columns.is_some() { wanted.min(1024) } else { 0 }];
        for &column in columns.unwrap_or_default() {
            if let Some(is_written) = is_written.get_mut(column) {
                *is_written = true;
            }
        }
        Ok(Copier { columns, runs, wanted, is_written, delimiter, found: Vec::new(), fields: Fields::default(), projected: Vec::new(), skip: 0 })
    }

    /// Fails if [`Fields::split`] does.
    #[inline]
    pub(crate) fn copy(&mut self, line: &[u8], out: &mut Vec<u8>) -> Result<()> {
        // A CR is an error outside quotes, and another delimiter is replaced.
        let special = memchr2(b'"', b'\r', line);
        if self.delimiter == b',' {
            match special {
                None if self.columns.is_none() => {
                    reserve(out, line.len() + 1)?;
                    out.extend_from_slice(line);
                    out.push(b'\n');
                    return Ok(());
                }
                None if self.find(line)? => return self.write(line, out, true),
                Some(_) if self.skip > 0 => self.skip -= 1,
                Some(at) if memchr(b'\r', &line[at..]).is_none() => {
                    if let Some(exact) = self.find_with_quotes(line)? {
                        return self.write(line, out, exact);
                    }
                    self.skip = 16;
                }
                _ => {}
            }
        }
        self.copy_slowly(line, out)
    }

    /// Finds the fields of a line without quotes. Returns `false` if there are too few.
    #[inline]
    fn find(&mut self, line: &[u8]) -> Result<bool> {
        self.found.clear();
        let mut delimiters = Delimiters::new(line, 0, self.delimiter);
        let mut start = 0;
        while self.found.len() < self.wanted {
            let end = delimiters.next();
            push(&mut self.found, (start, end.unwrap_or(line.len())))?;
            match end {
                Some(end) => start = end + 1,
                None => break,
            }
        }
        Ok(self.found.len() == self.wanted)
    }

    /// Finds the fields without the quotes that are not needed. Returns whether those
    /// that are written are written as they are, or `None` if this cannot tell what is written.
    #[inline(never)]
    fn find_with_quotes(&mut self, line: &[u8]) -> Result<Option<bool>> {
        self.found.clear();
        let mut delimiters = Unquoted::new(line, 0, self.delimiter);
        let (mut start, mut exact, mut ended) = (0, true, false);
        while self.found.len() < self.wanted {
            let next = delimiters.next();
            let end = match next {
                Some(end) => end,
                None if delimiters.is_at_the_end() => line.len(),
                None => return Ok(None),
            };
            let mut field = (start, end);
            if line.get(start) == Some(&b'"') {
                if end - start < 2 || line[end - 1] != b'"' {
                    return Ok(None);
                }
                // Quotes inside are doubled, or `next` would not have found the end.
                let is_written = self.is_written.get(self.found.len()).is_none_or(|w| *w);
                if is_written && !needs_quotes(&line[start + 1..end - 1], self.delimiter) {
                    field = (start + 1, end - 1);
                    exact = false;
                }
            }
            push(&mut self.found, field)?;
            match next {
                Some(end) => start = end + 1,
                None => {
                    ended = true;
                    break;
                }
            }
        }
        // A field that is not wanted may be broken.
        if !ended && Quoting::new(self.delimiter).is_open_after(&line[start..]) {
            return Ok(None);
        }
        let enough = self.columns.is_none() || self.found.len() == self.wanted;
        Ok(enough.then_some(exact))
    }

    /// Writes what was found. `exact`: between the fields there are only delimiters.
    #[inline]
    fn write(&self, line: &[u8], out: &mut Vec<u8>, exact: bool) -> Result<()> {
        let mut copy = |i: usize, start: usize, end: usize| -> Result<()> {
            reserve(out, end - start + 2)?;
            if i > 0 {
                out.push(b',');
            }
            out.extend_from_slice(&line[start..end]);
            Ok(())
        };
        if self.columns.is_none() && exact {
            copy(0, 0, line.len())?;
        } else if exact {
            for (i, &(first, last)) in self.runs.iter().enumerate() {
                copy(i, self.found[first].0, self.found[last].1)?;
            }
        } else if let Some(columns) = self.columns {
            for (i, &column) in columns.iter().enumerate() {
                copy(i, self.found[column].0, self.found[column].1)?;
            }
        } else {
            for (i, &(start, end)) in self.found.iter().enumerate() {
                copy(i, start, end)?;
            }
        }
        push(out, b'\n')
    }

    #[inline(never)]
    fn copy_slowly(&mut self, line: &[u8], out: &mut Vec<u8>) -> Result<()> {
        self.fields.split(line, self.delimiter, &InputLimits::UNLIMITED, self.wanted.checked_sub(1))?;
        let row = self.fields.row(line);
        match self.columns {
            Some(columns) => write_record(out, row.project(columns, &mut self.projected)?),
            None => write_record(out, row),
        }
    }
}

/// Appends `row` as a line of CSV.
pub(crate) fn write_record(out: &mut Vec<u8>, row: Row<'_>) -> Result<()> {
    // Every byte may be a quote.
    reserve(out, row.iter().map(|f| 2 * f.len() + 3).sum::<usize>() + 1)?;
    for (i, field) in row.iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        write_field(out, field, b',');
    }
    out.push(b'\n');
    Ok(())
}

/// Whether a reader would split `field` differently without quotes.
#[inline]
fn needs_quotes(field: &[u8], delimiter: u8) -> bool {
    // For a short field, starting a search takes longer than looking at each byte.
    if field.len() < 32 {
        field.iter().fold(false, |found, &c| found | (c == b'"') | (c == b'\r') | (c == b'\n') | (c == delimiter))
    } else {
        memchr3(b'"', b'\r', b'\n', field).is_some() || memchr(delimiter, field).is_some()
    }
}

/// Appends `field`, quoted if a reader would otherwise split it differently.
pub fn write_field(out: &mut Vec<u8>, field: &[u8], delimiter: u8) {
    if !needs_quotes(field, delimiter) {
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
            (r#""a"xyz,c"#, &["axyz", "c"]),
            (r#""a""b"c"d","e" ,"" """#, &["a\"bc\"d\"", "e ", " \"\""]),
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
                }
            }
        }
    }

    /// One byte after the other.
    fn slowly(line: &str) -> Result<Vec<String>> {
        let mut fields = vec![];
        let mut rest = line.chars().peekable();
        loop {
            let mut field = String::new();
            if rest.next_if_eq(&'"').is_some() {
                loop {
                    match rest.next().ok_or(Error::UnterminatedQuote)? {
                        '"' if rest.next_if_eq(&'"').is_none() => break,
                        c => field.push(c),
                    }
                }
            }
            field.extend(std::iter::from_fn(|| rest.next_if(|c| *c != ',')));
            fields.push(field);
            if rest.next().is_none() {
                return Ok(fields);
            }
        }
    }

    #[test]
    fn quotes_in_every_place() {
        let mut fields = Fields::default();
        let before = ["", ",", "\"\",", "\"a,\"\"\","].map(String::from).into_iter();
        // The start of the next block at every place.
        let before = before.chain((52..66).flat_map(|n| [format!("{},", "x".repeat(n)), format!("\"{}\",", ",".repeat(n)), format!("a,\"{}", "x".repeat(n))]));
        for before in before {
            for n in 0..3usize.pow(7) {
                let mut digits = n;
                let line = before.clone() + &String::from_iter((0..7).map(|_| (['a', ',', '"'][digits % 3], digits /= 3).0));
                let want = slowly(&line);
                for stop in [None, Some(0), Some(1), Some(3)] {
                    let got = fields.split(line.as_bytes(), b',', &InputLimits::UNLIMITED, stop);
                    let strings = |f: &Fields| f.row(line.as_bytes()).iter().map(|b| String::from_utf8(b.to_vec()).unwrap()).collect::<Vec<_>>();
                    let Ok(want) = &want else {
                        assert_eq!(got, Err(Error::UnterminatedQuote), "{line} {stop:?}");
                        continue;
                    };
                    assert_eq!(got, Ok(()), "{line} {stop:?}");
                    assert_eq!(strings(&fields), want[..want.len().min(stop.map_or(99, |s| s + 1))], "{line} {stop:?}");
                    fields.split_rest(line.as_bytes(), b',').unwrap();
                    assert_eq!(strings(&fields), *want, "{line} {stop:?}");
                }
            }
        }
    }

    #[test]
    fn a_copied_record_is_what_its_fields_are() {
        let columns: [Option<&[usize]>; 8] = [None, Some(&[]), Some(&[0]), Some(&[1, 2]), Some(&[1, 0]), Some(&[0, 0, 1]), Some(&[3, 1, 2, 3]), Some(&[usize::MAX, 1, 2000])];
        let before = ["".to_string(), "\"a,b\",".to_string(), "x,\"y\",\"\",\"a\"\"b\",".to_string(), "x".repeat(60) + ",", format!("\"{}", "y".repeat(61)), format!("a,\"{}\",", ",".repeat(59))];
        for (before, columns) in before.iter().flat_map(|b| columns.map(|c| (b, c))) {
            for delimiter in [b',', b';'] {
                let mut fields = Fields::default();
                let mut copier = Copier::new(columns, delimiter).unwrap();
                for n in 0..6usize.pow(5) {
                    let mut digits = n;
                    let line = before.clone() + &String::from_iter((0..5).map(|_| (['a', ',', '"', '\r', '\n', ';'][digits % 6], digits /= 6).0));
                    let line = line.as_bytes();
                    // A line break outside quotes ends a record.
                    if Quoting::new(delimiter).find_end(line).is_some() {
                        continue;
                    }
                    // Try this one, whatever the last one was.
                    copier.skip = 0;
                    let (mut want, mut got) = (Vec::new(), Vec::new());
                    let split = fields.split(line, delimiter, &InputLimits::UNLIMITED, None);
                    if split.is_ok() {
                        let row = fields.row(line);
                        let mut spans = Vec::new();
                        write_record(&mut want, if let Some(c) = columns { row.project(c, &mut spans).unwrap() } else { row }).unwrap();
                    }
                    let end = copier.copy(line, &mut got);
                    assert_eq!((end, String::from_utf8_lossy(&got)), (split, String::from_utf8_lossy(&want)), "{:?} {columns:?}", String::from_utf8_lossy(line));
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
