//! Splitting one CSV record into fields, and writing a field back.
//!
//! RFC 4180 quoting without line breaks inside quotes. A field is quoted only
//! if its first byte is a quote; bytes between a closing quote and the next
//! delimiter are dropped.

use memchr::{memchr, memchr3};

use crate::error::{Error, Result};
use crate::limits::InputLimits;
use crate::row::{Row, Span};

/// Reusable buffers for one record's fields.
#[derive(Default)]
pub(crate) struct Fields {
    spans: Vec<Span>,
    /// Unescaped quoted fields.
    unescaped: Vec<u8>,
    /// Where [`Fields::split`] stopped, if there is more.
    rest: Option<usize>,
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
        self.rest = None;
        let wanted = stop.map_or(usize::MAX, |s| s.saturating_add(1));
        let mut pos = 0;
        let mut count = 0;
        loop {
            limits.check_field(count)?;
            count += 1;
            let (span, next) = self.field(line, pos, delimiter)?;
            if count <= wanted {
                self.spans.push(span);
                if count == wanted && limits.max_fields.is_none() {
                    self.rest = next;
                    return self.check_rest(line, delimiter);
                }
            }
            match next {
                Some(n) => pos = n,
                None => return Ok(()),
            }
        }
    }

    /// Adds the fields that [`Fields::split`] left out.
    #[inline]
    pub(crate) fn split_rest(&mut self, line: &[u8], delimiter: u8) -> Result<()> {
        while let Some(pos) = self.rest.take() {
            let (span, next) = self.field(line, pos, delimiter)?;
            self.spans.push(span);
            self.rest = next;
        }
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
        let mut next = Some(pos);
        while let Some(pos) = next {
            next = self.field(line, pos, delimiter)?.1;
        }
        self.unescaped.truncate(unescaped);
        Ok(())
    }

    /// The field that starts at `pos`, and where the next one starts.
    #[inline]
    fn field(&mut self, line: &[u8], pos: usize, delimiter: u8) -> Result<(Span, Option<usize>)> {
        if line.get(pos) == Some(&b'"') {
            return self.quoted(line, pos + 1, delimiter);
        }
        Ok(match find_delimiter(line, pos, delimiter) {
            Some(end) => (Span::line(pos, end), Some(end + 1)),
            None => (Span::line(pos, line.len()), None),
        })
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

/// Fields are usually a few bytes long, where checking eight bytes at a time
/// beats calling a vectorised search.
#[inline]
fn find_delimiter(line: &[u8], from: usize, delimiter: u8) -> Option<usize> {
    const LOW: u64 = 0x0101_0101_0101_0101;
    const HIGH: u64 = 0x8080_8080_8080_8080;
    let pattern = LOW * delimiter as u64;
    let mut pos = from;
    for _ in 0..4 {
        let Some(word) = line.get(pos..).and_then(|rest| rest.first_chunk::<8>()) else {
            return line.get(pos..)?.iter().position(|&c| c == delimiter).map(|i| pos + i);
        };
        let x = u64::from_le_bytes(*word) ^ pattern;
        let found = x.wrapping_sub(LOW) & !x & HIGH;
        if found != 0 {
            return Some(pos + found.trailing_zeros() as usize / 8);
        }
        pos += 8;
    }
    memchr(delimiter, &line[pos..]).map(|i| pos + i)
}

/// Appends `field`, quoted if a reader would otherwise split it differently.
pub fn write_field(out: &mut Vec<u8>, field: &[u8], delimiter: u8) {
    if memchr3(b'"', b'\r', b'\n', field).is_none() && memchr(delimiter, field).is_none() {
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
