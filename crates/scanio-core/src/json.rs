//! Reading one flat JSON object into fields.
//!
//! [`JsonFields::read_in_order`] handles the common record, whose keys come in
//! header order without escapes. [`JsonFields::read`] handles everything else.
//!
//! The reader is lenient on purpose: numbers are kept as text, unknown keys are
//! ignored, and text after the closing brace is not looked at.

use std::collections::HashMap;

use memchr::{memchr, memchr2};

use crate::error::{Error, Result};
use crate::number::parse_unsigned;
use crate::reader::ObjectScan;
use crate::row::{Row, Span};

/// Objects nested deeper than this are rejected: each level is a recursive call.
const MAX_DEPTH: usize = 1024;

#[derive(Clone, Copy)]
enum Value {
    Text(Span),
    Null,
    Nested,
}

#[derive(Clone, Copy)]
struct Field {
    key: Span,
    value: Value,
}

/// Column names, in the order of the first record.
pub(crate) struct JsonHeader {
    pub(crate) names: Vec<Vec<u8>>,
    index: HashMap<Vec<u8>, usize>,
    /// How many leading names can appear in a record without escapes.
    plain: usize,
}

impl JsonHeader {
    /// Takes the keys of `line`.
    pub(crate) fn from_object(line: &[u8]) -> Result<JsonHeader> {
        let mut parsed = Parsed::default();
        parsed.parse(line)?;
        let names: Vec<Vec<u8>> =
            parsed.fields.iter().map(|f| parsed.resolve(line, f.key).to_vec()).collect();
        let index = names.iter().cloned().enumerate().map(|(i, n)| (n, i)).collect();
        let plain = names.iter().position(|n| memchr2(b'"', b'\\', n).is_some()).unwrap_or(names.len());
        Ok(JsonHeader { names, index, plain })
    }
}

/// How [`JsonFields::read`] treats values a flat row cannot hold.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Nested {
    /// Fail the record.
    Reject,
    /// Leave the field empty.
    Skip,
}

/// Reusable buffers for one record's fields.
#[derive(Default)]
pub(crate) struct JsonFields {
    spans: Vec<Span>,
    parsed: Parsed,
}

impl JsonFields {
    pub(crate) fn row<'a>(&'a self, line: &'a [u8]) -> Row<'a> {
        Row::new(line, &self.parsed.decoded, &self.spans)
    }

    /// Reads the first `want` columns if `line` lists them first, in order,
    /// without escapes or nested values. Otherwise returns `false`, and the
    /// caller falls back to [`JsonFields::read`].
    #[inline]
    pub(crate) fn read_in_order(&mut self, line: &[u8], header: &JsonHeader, want: usize) -> bool {
        self.spans.clear();
        want <= header.plain && self.try_in_order(line, &header.names[..want]).is_some()
    }

    fn try_in_order(&mut self, line: &[u8], names: &[Vec<u8>]) -> Option<()> {
        let skip_spaces = |mut p: usize| {
            while line.get(p) == Some(&b' ') {
                p += 1;
            }
            p
        };
        let mut pos = memchr(b'{', line)? + 1;
        for name in names {
            while matches!(line.get(pos), Some(b' ' | b',')) {
                pos += 1;
            }
            let rest = line.get(pos..)?.strip_prefix(b"\"")?.strip_prefix(name.as_slice())?;
            if rest.first() != Some(&b'"') {
                return None;
            }
            pos = skip_spaces(pos + name.len() + 2);
            if *line.get(pos)? != b':' {
                return None;
            }
            pos = skip_spaces(pos + 1);
            match *line.get(pos)? {
                b'"' => {
                    let start = pos + 1;
                    let end = plain_string_end(line, start)?;
                    self.spans.push(Span::line(start, end));
                    pos = end + 1;
                }
                b'{' | b'[' => return None,
                _ => {
                    let start = pos;
                    // White space other than a space is left to `read`.
                    while !matches!(line.get(pos), None | Some(b',' | b'}' | b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)) {
                        pos += 1;
                    }
                    if pos == start {
                        return None;
                    }
                    let null = line[start..pos] == *b"null";
                    self.spans.push(if null { Span::EMPTY } else { Span::line(start, pos) });
                }
            }
        }
        while matches!(line.get(pos), Some(b' ' | b'\t')) {
            pos += 1;
        }
        match line.get(pos)? {
            b'}' => Some(()),
            // More keys follow. The record must still be complete.
            b',' => (trim(line, b" \t\r\n").last() == Some(&b'}')).then_some(()),
            _ => None,
        }
    }

    /// Reads any object. Columns it does not have are empty, and so is `null`.
    pub(crate) fn read(&mut self, line: &[u8], header: &JsonHeader, want: usize, nested: Nested) -> Result<()> {
        self.parsed.parse(line)?;
        self.spans.clear();
        self.spans.resize(header.names.len(), Span::EMPTY);
        for (i, field) in self.parsed.fields.iter().enumerate() {
            let key = self.parsed.resolve(line, field.key);
            let in_place = nested == Nested::Reject && header.names.get(i).is_some_and(|n| n == key);
            let column = if in_place {
                i
            } else {
                match header.index.get(key) {
                    Some(&c) => c,
                    None => continue,
                }
            };
            self.spans[column] = match field.value {
                Value::Text(span) => span,
                Value::Null => Span::EMPTY,
                Value::Nested if nested == Nested::Reject => return Err(Error::NestedValueNotSupported),
                Value::Nested => continue,
            };
        }
        self.spans.truncate(want);
        Ok(())
    }
}

/// The end of a string that has no escapes. `None` if it has one.
#[inline]
fn plain_string_end(line: &[u8], start: usize) -> Option<usize> {
    for (i, &c) in line[start..].iter().take(16).enumerate() {
        if c == b'"' {
            return Some(start + i);
        }
        if c == b'\\' {
            return None;
        }
    }
    let from = (start + 16).min(line.len());
    let end = from + memchr2(b'"', b'\\', &line[from..])?;
    (line[end] == b'"').then_some(end)
}

#[derive(Default)]
struct Parsed {
    fields: Vec<Field>,
    /// Keys and values that had escapes.
    decoded: Vec<u8>,
}

impl Parsed {
    fn resolve<'a>(&'a self, line: &'a [u8], span: Span) -> &'a [u8] {
        Row::new(line, &self.decoded, &[]).resolve(span)
    }

    fn parse(&mut self, line: &[u8]) -> Result<()> {
        self.parse_at(line, 1)
    }

    fn parse_at(&mut self, line: &[u8], depth: usize) -> Result<()> {
        if depth > MAX_DEPTH {
            return Err(Error::TooDeep);
        }
        self.fields.clear();
        self.decoded.clear();
        let first = next_structural(line, 0);
        if first.map(|p| line[p]) != Some(b'{') {
            return Err(Error::InvalidJSON);
        }
        let mut pos = first.unwrap_or(0) + 1;
        loop {
            let open = next_structural(line, pos).ok_or(Error::UnexpectedEnd)?;
            match line[open] {
                b'}' => return Ok(()),
                b',' => {
                    pos = open + 1;
                    continue;
                }
                b'"' => {}
                _ => return Err(Error::ExpectedQuote),
            }
            let key_end = string_end(line, open + 1).ok_or(Error::MalformedKey)?;
            let key = self.string(line, open + 1, key_end)?;
            let colon = next_structural(line, key_end + 1);
            let colon = colon.filter(|&p| line[p] == b':').ok_or(Error::ExpectedColon)?;
            let value;
            (value, pos) = self.value(line, colon, depth)?;
            self.fields.push(Field { key, value });
        }
    }

    /// Returns the value and where to go on after it.
    fn value(&mut self, line: &[u8], colon: usize, depth: usize) -> Result<(Value, usize)> {
        let at = next_structural(line, colon + 1).ok_or(Error::UnexpectedEnd)?;
        match line[at] {
            b'"' => {
                let end = string_end(line, at + 1).ok_or(Error::MalformedString)?;
                Ok((Value::Text(self.string(line, at + 1, end)?), end + 1))
            }
            b'{' => {
                let mut scan = ObjectScan::default();
                scan.start();
                let end = at + 1 + scan.find_end(&line[at + 1..]).ok_or(Error::UnexpectedEnd)?;
                Parsed::default().parse_at(&line[at..end], depth + 1)?;
                Ok((Value::Nested, end))
            }
            b'[' => {
                let end = array_end(line, at).ok_or(Error::UnexpectedEnd)?;
                check_array(&line[at + 1..end - 1], depth)?;
                Ok((Value::Nested, end))
            }
            b',' | b'}' => {
                let literal = trim(&line[colon + 1..at], b" \t\n\r\x0b\x0c");
                if literal == b"null" {
                    return Ok((Value::Null, at));
                }
                let start = colon + 1 + (at - colon - 1 - trim_start(&line[colon + 1..at], b" \t\n\r\x0b\x0c").len());
                Ok((Value::Text(Span::line(start, start + literal.len())), at))
            }
            _ => Err(Error::UnexpectedToken),
        }
    }

    fn string(&mut self, line: &[u8], start: usize, end: usize) -> Result<Span> {
        let raw = &line[start..end];
        if memchr(b'\\', raw).is_none() {
            return Ok(Span::line(start, end));
        }
        let from = self.decoded.len();
        decode_string(raw, &mut self.decoded)?;
        Ok(Span::alt(from, self.decoded.len()))
    }
}

#[inline]
fn is_structural(c: u8) -> bool {
    matches!(c, b'{' | b'}' | b'[' | b']' | b'"' | b':' | b',')
}

#[inline]
fn next_structural(line: &[u8], from: usize) -> Option<usize> {
    line.get(from..)?.iter().position(|&c| is_structural(c)).map(|i| from + i)
}

/// The first quote at or after `start` that is not escaped.
fn string_end(line: &[u8], start: usize) -> Option<usize> {
    let mut pos = start;
    loop {
        pos += memchr2(b'"', b'\\', line.get(pos..)?)?;
        if line[pos] == b'"' {
            return Some(pos);
        }
        pos += 2;
    }
}

/// The position after the `]` that closes the array opened at `open`.
fn array_end(line: &[u8], open: usize) -> Option<usize> {
    let (mut depth, mut pos) = (0usize, open);
    while pos < line.len() {
        match line[pos] {
            b'"' => pos = string_end(line, pos + 1)?,
            b'[' => depth += 1,
            b']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(pos + 1);
                }
            }
            _ => {}
        }
        pos += 1;
    }
    None
}

/// Array values are never returned, but a malformed one fails the record.
fn check_array(content: &[u8], depth_outside: usize) -> Result<()> {
    let (mut start, mut depth, mut in_string) = (0, 0i64, false);
    for (i, &c) in content.iter().enumerate() {
        if c == b'"' && (i == 0 || content[i - 1] != b'\\') {
            in_string = !in_string;
        }
        if in_string {
            continue;
        }
        match c {
            b'{' | b'[' => depth += 1,
            b'}' | b']' => depth -= 1,
            _ => {}
        }
        let separator = c == b',' && depth == 0;
        if separator || i == content.len() - 1 {
            check_element(trim(&content[start..if separator { i } else { i + 1 }], b" \t\r\n"), depth_outside)?;
            start = i + 1;
        }
    }
    Ok(())
}

fn check_element(element: &[u8], depth: usize) -> Result<()> {
    match element {
        [b'{', ..] => Parsed::default().parse_at(element, depth + 1),
        [b'"', raw @ .., b'"'] => decode_string(raw, &mut Vec::new()),
        [b'"', ..] => Err(Error::MalformedString),
        _ => Ok(()),
    }
}

fn trim_start<'a>(s: &'a [u8], set: &[u8]) -> &'a [u8] {
    &s[s.iter().position(|c| !set.contains(c)).unwrap_or(s.len())..]
}

pub(crate) fn trim<'a>(s: &'a [u8], set: &[u8]) -> &'a [u8] {
    let s = trim_start(s, set);
    &s[..s.iter().rposition(|c| !set.contains(c)).map_or(0, |i| i + 1)]
}

/// Appends the value of a JSON string whose content is `raw`.
fn decode_string(raw: &[u8], out: &mut Vec<u8>) -> Result<()> {
    let unit = |at: usize| {
        let digits = raw.get(at..at + 4).ok_or(Error::InvalidUnicodeEscape)?;
        parse_unsigned(digits, 16, 0xffff).map(|v| v as u32).ok_or(Error::InvalidUnicodeEscape)
    };
    let mut i = 0;
    while let Some(n) = memchr(b'\\', &raw[i..]) {
        out.extend_from_slice(&raw[i..i + n]);
        i += n + 1;
        let c = *raw.get(i).ok_or(Error::InvalidEscape)?;
        i += 1;
        out.push(match c {
            b'"' | b'\\' | b'/' => c,
            b'b' => 0x08,
            b'f' => 0x0c,
            b'n' => b'\n',
            b'r' => b'\r',
            b't' => b'\t',
            b'u' => {
                let mut code = unit(i)?;
                i += 4;
                if (0xd800..0xdc00).contains(&code) {
                    if raw.get(i..i + 2) != Some(b"\\u") {
                        return Err(Error::InvalidUnicodeEscape);
                    }
                    let low = unit(i + 2)?;
                    if !(0xdc00..0xe000).contains(&low) {
                        return Err(Error::InvalidUnicodeEscape);
                    }
                    code = 0x10000 + ((code - 0xd800) << 10) + (low - 0xdc00);
                    i += 6;
                }
                let ch = char::from_u32(code).ok_or(Error::InvalidUnicodeEscape)?;
                out.extend_from_slice(ch.encode_utf8(&mut [0; 4]).as_bytes());
                continue;
            }
            _ => return Err(Error::InvalidEscape),
        });
    }
    out.extend_from_slice(&raw[i..]);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(header: &str, line: &str) -> Result<Vec<String>> {
        let h = JsonHeader::from_object(header.as_bytes())?;
        let mut f = JsonFields::default();
        f.read(line.as_bytes(), &h, h.names.len(), Nested::Reject)?;
        Ok(texts(&f, line))
    }

    fn texts(f: &JsonFields, line: &str) -> Vec<String> {
        f.row(line.as_bytes()).iter().map(|b| String::from_utf8(b.to_vec()).unwrap()).collect()
    }

    fn in_order(header: &str, line: &str) -> Option<Vec<String>> {
        let h = JsonHeader::from_object(header.as_bytes()).unwrap();
        let mut f = JsonFields::default();
        f.read_in_order(line.as_bytes(), &h, h.names.len()).then(|| texts(&f, line))
    }

    const AB: &str = r#"{"a":1,"b":2}"#;

    #[test]
    fn values() {
        assert_eq!(read(AB, r#"{"a":"x","b":-1.5}"#).unwrap(), ["x", "-1.5"]);
        assert_eq!(read(AB, r#"{"b": true , "a": null}"#).unwrap(), ["", "true"]);
        assert_eq!(read(AB, r#"{"b":1}"#).unwrap(), ["", "1"]);
        assert_eq!(read(AB, r#"{"a":1,"c":{"x":[1]},"b":2} trailing"#).unwrap(), ["1", "2"]);
        assert_eq!(read(AB, "{}").unwrap(), ["", ""]);
    }

    #[test]
    fn escapes() {
        assert_eq!(read(AB, r#"{"a":"q\"\\\/\b\f\n\r\t","b":"\u00e9\ud83d\ude00"}"#).unwrap(), ["q\"\\/\u{8}\u{c}\n\r\t", "é😀"]);
        assert_eq!(read(AB, r#"{"\u0061":"x"}"#).unwrap(), ["x", ""]);
        for (bad, want) in [
            (r#"{"a":"\x"}"#, Error::InvalidEscape),
            (r#"{"a":"\u12"}"#, Error::InvalidUnicodeEscape),
            (r#"{"a":"\ud83d"}"#, Error::InvalidUnicodeEscape),
            (r#"{"a":"\ud83dabcdef"}"#, Error::InvalidUnicodeEscape),
            (r#"{"a":"\udc00"}"#, Error::InvalidUnicodeEscape),
        ] {
            assert_eq!(read(AB, bad), Err(want), "{bad}");
        }
    }

    #[test]
    fn malformed_objects() {
        for (bad, want) in [
            ("", Error::InvalidJSON),
            ("[1]", Error::InvalidJSON),
            (r#"{"a":1"#, Error::UnexpectedEnd),
            (r#"{"a":1,"#, Error::UnexpectedEnd),
            (r#"{"a"}"#, Error::ExpectedColon),
            (r#"{"a"#, Error::MalformedKey),
            (r#"{"a":"x"#, Error::MalformedString),
            (r#"{:1}"#, Error::ExpectedQuote),
            (r#"{"a":]}"#, Error::UnexpectedToken),
            (r#"{"a":{"x":1}"#, Error::UnexpectedEnd),
            (r#"{"a":[1,2}"#, Error::UnexpectedEnd),
        ] {
            assert_eq!(read(AB, bad), Err(want), "{bad}");
        }
    }

    #[test]
    fn nested_values_fail_loudly_unless_ignored() {
        assert_eq!(read(AB, r#"{"a":{"x":"}"},"b":2}"#), Err(Error::NestedValueNotSupported));
        assert_eq!(read(AB, r#"{"a":["]",{"x":1}],"b":2}"#), Err(Error::NestedValueNotSupported));
        assert_eq!(read(AB, r#"{"z":["]",{"x":1}],"b":2}"#).unwrap(), ["", "2"]);
        assert_eq!(read(AB, r#"{"z":["\q"],"b":2}"#), Err(Error::InvalidEscape));
        let h = JsonHeader::from_object(AB.as_bytes()).unwrap();
        let mut f = JsonFields::default();
        let line = r#"{"a":[1],"b":2}"#;
        f.read(line.as_bytes(), &h, 2, Nested::Skip).unwrap();
        assert_eq!(texts(&f, line), ["", "2"]);
    }

    #[test]
    fn in_order_reads_what_the_general_reader_reads() {
        for line in [r#"{"a":"x","b":2}"#, r#"{ "a" : 1 , "b" : "a long string value, past sixteen" }"#, r#"{"a":true,"b":"","c":[1]}"#, r#"{"a":null,"b": null }"#, r#"{"a":"null","b":nullx}"#, "{\"a\":1,\"b\":null\t}"] {
            assert_eq!(in_order(AB, line), Some(read(AB, line).unwrap()), "{line}");
        }
    }

    #[test]
    fn in_order_gives_up_rather_than_guess() {
        for line in [
            r#"{"b":1,"a":2}"#,
            r#"{"a":1}"#,
            r#"{"a":"\n","b":2}"#,
            r#"{"a":1,"b":[1]}"#,
            r#"{"a":1,"b":2"#,
            r#"{"a":1,"b":2,"c":"#,
            r#"{"a":,"b":2}"#,
            r#"{"aa":1,"b":2}"#,
            "{\"a\":null\t,\"b\":2}",
            "{\"a\":1,\"b\":2\n}",
            "",
        ] {
            assert_eq!(in_order(AB, line), None, "{line}");
        }
        assert_eq!(in_order(r#"{"a\"b":1}"#, r#"{"a"b":1}"#), None);
    }

    #[test]
    fn objects_can_have_any_number_of_fields() {
        let object = format!("{{{},\"b\":2}}", vec![r#""k":1"#; 100_000].join(","));
        assert_eq!(read(AB, &object).unwrap(), ["", "2"]);
    }

    #[test]
    fn nesting_has_a_limit() {
        let nest = |open: &str, close: &str, n: usize| format!("{{\"z\":{}1{}}}", open.repeat(n), close.repeat(n));
        for (open, close) in [(r#"{"z":"#, "}"), (r#"[{"z":"#, "}]")] {
            assert!(read(AB, &nest(open, close, MAX_DEPTH - 1)).is_ok());
            assert_eq!(read(AB, &nest(open, close, MAX_DEPTH)), Err(Error::TooDeep));
            // Much deeper must fail too, not overflow the stack.
            assert_eq!(read(AB, &nest(open, close, 20_000)), Err(Error::TooDeep));
        }
        // Arrays alone do not recurse.
        assert!(read(AB, &nest("[", "]", 100_000)).is_ok());
    }
}
