//! Reading one JSON object into fields.
//!
//! [`JsonFields::read_in_order`] handles the common record, whose keys come in
//! header order without escapes. [`JsonFields::read_any`] handles everything else.
//!
//! Members of nested objects are fields of their own, see [`JsonHeader`]. The
//! reader is lenient on purpose: numbers are kept as text, unknown keys are
//! ignored, and text after the closing brace is not looked at.

use std::collections::HashMap;

use memchr::{memchr, memchr2};

use crate::error::{Error, Result};
use crate::memory::reserve;
use crate::number::parse_unsigned;
use crate::row::{Row, Span};

/// How deep objects may stand inside each other.
pub(crate) const MAX_DEPTH: usize = 1024;

/// An object under a longer key path stays one column, so that a huge key is
/// not copied into the name of every column below it.
pub(crate) const MAX_PREFIX: usize = 4096;

/// Everything that is wrong with a record has this one name.
fn invalid(e: Error) -> Error {
    if e == Error::OutOfMemory { e } else { Error::InvalidJson }
}

/// What the first record has under a key.
enum Child {
    Column(usize),
    Object(Node),
}

/// The members of one object of the first record.
#[derive(Default)]
struct Node {
    members: Vec<(Vec<u8>, Child)>,
    index: HashMap<Vec<u8>, usize>,
}

impl Node {
    /// `i` is where `key` stands in its object. Records mostly repeat the order
    /// of the first one. It also tells apart two members with the same key.
    #[inline]
    fn find(&self, i: usize, key: &[u8]) -> Option<&Child> {
        match self.members.get(i) {
            Some((name, child)) if name == key => Some(child),
            _ => self.index.get(key).map(|&i| &self.members[i].1),
        }
    }
}

/// How to get from the value of one column to the value of the next.
struct Step {
    /// Objects that end first.
    closes: usize,
    /// Keys of the objects that begin.
    opens: Vec<Vec<u8>>,
    key: Vec<u8>,
}

/// The columns, from the first record. An object is not a column, its members
/// are: `{"user":{"id":1}}` has the column `user.id`. Lists and empty objects
/// are columns.
pub(crate) struct JsonHeader {
    pub(crate) names: Vec<Vec<u8>>,
    /// How many of `names` come from the first record. The rest was asked for by
    /// name and is searched for in every record.
    pub(crate) first: usize,
    /// There is no first record: the input is `[]`.
    pub(crate) no_records: bool,
    root: Node,
    steps: Vec<Step>,
    /// How many leading columns have keys that JSON writes without escapes.
    plain: usize,
}

impl JsonHeader {
    pub(crate) fn from_object(line: &[u8]) -> Result<JsonHeader> {
        Self::parse(line).map_err(invalid)
    }

    pub(crate) fn without_records() -> Result<JsonHeader> {
        Ok(JsonHeader { no_records: true, ..Self::from_object(b"{}")? })
    }

    pub(crate) fn add_columns(&mut self, names: &[Vec<u8>]) {
        self.names.extend_from_slice(names);
    }

    /// The names of the objects of the first record that are not columns.
    pub(crate) fn objects(&self) -> Vec<Vec<u8>> {
        fn add(node: &Node, prefix: &[u8], names: &mut Vec<Vec<u8>>) {
            for (key, child) in &node.members {
                if let Child::Object(inner) = child {
                    let name = [prefix, key].concat();
                    let inside = [&name, &b"."[..]].concat();
                    names.push(name);
                    add(inner, &inside, names);
                }
            }
        }
        let mut names = Vec::new();
        add(&self.root, b"", &mut names);
        names
    }

    fn extra(&self) -> &[Vec<u8>] {
        &self.names[self.first..]
    }

    fn parse(line: &[u8]) -> Result<JsonHeader> {
        let mut b = HeaderBuilder::default();
        let (root, _) = b.object(line, object_start(line)?, 1, &mut Vec::new())?;
        let escaped = |k: &Vec<u8>| memchr2(b'"', b'\\', k).is_some();
        let plain = b.steps.iter().position(|s| escaped(&s.key) || s.opens.iter().any(escaped));
        Ok(JsonHeader { no_records: false, first: b.names.len(), names: b.names, root, plain: plain.unwrap_or(b.steps.len()), steps: b.steps })
    }
}

#[derive(Default)]
struct HeaderBuilder {
    names: Vec<Vec<u8>>,
    steps: Vec<Step>,
    closes: usize,
    opens: Vec<Vec<u8>>,
}

impl HeaderBuilder {
    /// The object that starts at `open`, and the position after it.
    fn object(&mut self, line: &[u8], open: usize, depth: usize, prefix: &mut Vec<u8>) -> Result<(Node, usize)> {
        if depth > MAX_DEPTH {
            return Err(Error::TooDeep);
        }
        let mut node = Node::default();
        let mut pos = open + 1;
        loop {
            let (start, end, colon) = match next_member(line, pos)? {
                Member::End(after) => return Ok((node, after)),
                Member::At(start, end, colon) => (start, end, colon),
            };
            let mut key = Vec::new();
            decode_string(&line[start..end], &mut key)?;
            let outer = prefix.len();
            prefix.extend_from_slice(&key);
            let (value, after) = read_value(line, colon, depth, &mut Vec::new())?;
            pos = after;
            let mut child = None;
            if let Value::Object(at) = value {
                if prefix.len() > MAX_PREFIX {
                    pos = JsonFields::default().object(line, at, depth + 1, None)?;
                } else {
                    prefix.push(b'.');
                    self.opens.push(key.clone());
                    let (inner, after) = self.object(line, at, depth + 1, prefix)?;
                    prefix.pop();
                    pos = after;
                    if inner.members.is_empty() {
                        self.opens.pop();
                    } else {
                        self.closes += 1;
                        child = Some(Child::Object(inner));
                    }
                }
            }
            let child = child.unwrap_or_else(|| {
                self.names.push(prefix.clone());
                self.steps.push(Step {
                    closes: std::mem::take(&mut self.closes),
                    opens: std::mem::take(&mut self.opens),
                    key: key.clone(),
                });
                Child::Column(self.names.len() - 1)
            });
            prefix.truncate(outer);
            node.index.insert(key.clone(), node.members.len());
            node.members.push((key, child));
        }
    }
}

/// The fields of one record, in header order.
#[derive(Default)]
pub(crate) struct JsonFields {
    spans: Vec<Span>,
    /// Strings that had escapes.
    decoded: Vec<u8>,
    /// Which of the columns that are not in the first record were in any record.
    seen: Vec<bool>,
    usual: bool,
}

impl JsonFields {
    /// Whether each extra column was in at least one of the records read.
    pub(crate) fn seen(&self) -> &[bool] {
        &self.seen
    }

    /// Whether the record has the keys of the first one and no others. Only known
    /// if all of its columns were read.
    pub(crate) fn is_usual(&self) -> bool {
        self.usual
    }

    pub(crate) fn seen_all(&self, header: &JsonHeader) -> bool {
        self.seen.len() == header.extra().len() && self.seen.iter().all(|&s| s)
    }

    pub(crate) fn row<'a>(&'a self, line: &'a [u8]) -> Row<'a> {
        Row::new(line, &self.decoded, &self.spans)
    }

    /// Reads the first `want` columns of a record.
    #[inline]
    pub(crate) fn read(&mut self, line: &[u8], header: &JsonHeader, want: usize) -> Result<()> {
        let known = want.min(header.first);
        self.spans.clear();
        reserve(&mut self.spans, header.names.len())?;
        if !self.read_in_order(line, header, known) {
            self.read_any(line, header, known).map_err(invalid)?;
        }
        if want > known {
            self.read_extra(line, header).map_err(invalid)?;
        }
        Ok(())
    }

    fn read_extra(&mut self, line: &[u8], header: &JsonHeader) -> Result<()> {
        self.seen.resize(header.extra().len(), false);
        for (i, name) in header.extra().iter().enumerate() {
            let mut found = None;
            self.find(line, object_start(line)?, 1, name, &mut found)?;
            self.seen[i] |= found.is_some();
            self.spans.push(found.unwrap_or(Span::EMPTY));
        }
        Ok(())
    }

    /// Searches the object at `open` for `name`, which may lead into the objects
    /// inside it. Returns the position after the object.
    fn find(&mut self, line: &[u8], open: usize, depth: usize, name: &[u8], found: &mut Option<Span>) -> Result<usize> {
        let mut pos = open + 1;
        loop {
            let (start, end, colon) = match next_member(line, pos)? {
                Member::End(after) => return Ok(after),
                Member::At(start, end, colon) => (start, end, colon),
            };
            let key = read_string(line, start, end, &mut self.decoded)?;
            let rest = name.strip_prefix(Row::new(line, &self.decoded, &[]).resolve(key));
            let (value, after) = read_value(line, colon, depth, &mut self.decoded)?;
            pos = after;
            let span = match value {
                Value::Text(span) => span,
                Value::Null => Span::EMPTY,
                Value::Object(at) => {
                    pos = match rest {
                        Some([b'.', inside @ ..]) if depth < MAX_DEPTH => self.find(line, at, depth + 1, inside, found)?,
                        _ => self.object(line, at, depth + 1, None)?,
                    };
                    Span::line(at, pos)
                }
            };
            if rest == Some(b"") {
                *found = Some(span);
            }
        }
    }

    /// Reads a record whose keys come in header order, without escapes. `false`
    /// means the record is not like that, or is not valid.
    #[inline]
    fn read_in_order(&mut self, line: &[u8], header: &JsonHeader, want: usize) -> bool {
        self.spans.clear();
        self.decoded.clear();
        let read = if want <= header.plain { self.try_in_order(line, &header.steps[..want]) } else { None };
        self.usual = read == Some(End::Record);
        read.is_some()
    }

    fn try_in_order(&mut self, line: &[u8], steps: &[Step]) -> Option<End> {
        let skip_spaces = |mut p: usize| {
            while line.get(p) == Some(&b' ') {
                p += 1;
            }
            p
        };
        // From before a key to its value.
        let find_value = |mut pos: usize, key: &[u8]| {
            while matches!(line.get(pos), Some(b' ' | b',')) {
                pos += 1;
            }
            let rest = line.get(pos..)?.strip_prefix(b"\"")?.strip_prefix(key)?;
            if rest.first() != Some(&b'"') {
                return None;
            }
            pos = skip_spaces(pos + key.len() + 2);
            (*line.get(pos)? == b':').then(|| skip_spaces(pos + 1))
        };
        let mut pos = memchr(b'{', line)? + 1;
        let mut depth = 1;
        for step in steps {
            for _ in 0..step.closes {
                pos = skip_spaces(pos);
                if *line.get(pos)? != b'}' {
                    return None;
                }
                pos += 1;
            }
            for key in &step.opens {
                pos = find_value(pos, key)?;
                if *line.get(pos)? != b'{' {
                    return None;
                }
                pos += 1;
            }
            depth = depth + step.opens.len() - step.closes;
            pos = find_value(pos, &step.key)?;
            match *line.get(pos)? {
                b'"' => {
                    let start = pos + 1;
                    let end = plain_string_end(line, start)?;
                    self.spans.push(Span::line(start, end));
                    pos = end + 1;
                }
                b'[' => {
                    let end = list_end(line, pos, depth).ok()?;
                    self.spans.push(Span::line(pos, end));
                    pos = end;
                }
                b'{' => return None,
                _ => {
                    let start = pos;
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
        loop {
            while matches!(line.get(pos), Some(b' ' | b'\t')) {
                pos += 1;
            }
            match line.get(pos)? {
                b'}' if depth == 1 => return Some(End::Record),
                b'}' => {
                    depth -= 1;
                    pos += 1;
                }
                // The rest is not looked at, but it must at least end.
                b',' => return (trim(line, b" \t\r\n").last() == Some(&b'}')).then_some(End::Column),
                _ => return None,
            }
        }
    }

    /// Reads any record. A value without a column is checked and left out.
    fn read_any(&mut self, line: &[u8], header: &JsonHeader, want: usize) -> Result<()> {
        self.decoded.clear();
        self.spans.clear();
        self.spans.resize(header.first, Span::EMPTY);
        self.object(line, object_start(line)?, 1, Some(&header.root))?;
        self.spans.truncate(want);
        Ok(())
    }

    /// Reads the object that starts at `open`. Returns the position after it.
    fn object(&mut self, line: &[u8], open: usize, depth: usize, node: Option<&Node>) -> Result<usize> {
        if depth > MAX_DEPTH {
            return Err(Error::TooDeep);
        }
        let mut pos = open + 1;
        for i in 0.. {
            let (start, end, colon) = match next_member(line, pos)? {
                Member::End(after) => return Ok(after),
                Member::At(start, end, colon) => (start, end, colon),
            };
            let key = read_string(line, start, end, &mut self.decoded)?;
            let child = node.and_then(|n| n.find(i, Row::new(line, &self.decoded, &[]).resolve(key)));
            let (value, after) = read_value(line, colon, depth, &mut self.decoded)?;
            pos = after;
            let span = match value {
                Value::Text(span) => span,
                Value::Null => Span::EMPTY,
                Value::Object(at) => {
                    let inner = match child {
                        Some(Child::Object(inner)) => Some(inner),
                        _ => None,
                    };
                    pos = self.object(line, at, depth + 1, inner)?;
                    Span::line(at, pos)
                }
            };
            if let Some(&Child::Column(column)) = child {
                self.spans[column] = span;
            }
        }
        unreachable!("the loop ends at the closing brace or at an error")
    }
}

/// What comes after the last column that was asked for.
#[derive(PartialEq)]
enum End {
    Record,
    /// Another member, which was not looked at.
    Column,
}

/// Checks a record as strictly as reading all of its columns does.
pub(crate) fn check_object(line: &[u8]) -> Result<()> {
    skip_object(line, object_start(line)?, 1).map(|_| ())
}

/// Checks the object at `open`. Returns the position after it.
pub(crate) fn skip_object(line: &[u8], open: usize, depth: usize) -> Result<usize> {
    JsonFields::default().object(line, open, depth, None)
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

pub(crate) fn object_start(line: &[u8]) -> Result<usize> {
    next_structural(line, 0).filter(|&p| line[p] == b'{').ok_or(Error::InvalidJSON)
}

pub(crate) enum Member {
    /// The object ended before this position.
    End(usize),
    /// Start and end of the key, and the colon.
    At(usize, usize, usize),
}

pub(crate) fn next_member(line: &[u8], mut pos: usize) -> Result<Member> {
    loop {
        let at = next_structural(line, pos).ok_or(Error::UnexpectedEnd)?;
        match line[at] {
            b'}' => return Ok(Member::End(at + 1)),
            b',' => pos = at + 1,
            b'"' => {
                let end = string_end(line, at + 1).ok_or(Error::MalformedKey)?;
                let colon = next_structural(line, end + 1).filter(|&p| line[p] == b':').ok_or(Error::ExpectedColon)?;
                return Ok(Member::At(at + 1, end, colon));
            }
            _ => return Err(Error::ExpectedQuote),
        }
    }
}

pub(crate) enum Value {
    /// A string without its quotes. A number, a literal or a list as it is
    /// written.
    Text(Span),
    Null,
    /// Where an object starts. It is not read yet.
    Object(usize),
}

/// The value after `colon`, and the position after it.
pub(crate) fn read_value(line: &[u8], colon: usize, depth: usize, decoded: &mut Vec<u8>) -> Result<(Value, usize)> {
    let at = next_structural(line, colon + 1).ok_or(Error::UnexpectedEnd)?;
    match line[at] {
        b'"' => {
            let end = string_end(line, at + 1).ok_or(Error::MalformedString)?;
            Ok((Value::Text(read_string(line, at + 1, end, decoded)?), end + 1))
        }
        b'{' => Ok((Value::Object(at), at)),
        b'[' => {
            let end = list_end(line, at, depth)?;
            Ok((Value::Text(Span::line(at, end)), end))
        }
        b',' | b'}' => {
            let space = b" \t\n\r\x0b\x0c";
            let start = at - trim_start(&line[colon + 1..at], space).len();
            let literal = trim(&line[start..at], space);
            if literal == b"null" {
                return Ok((Value::Null, at));
            }
            Ok((Value::Text(Span::line(start, start + literal.len())), at))
        }
        _ => Err(Error::UnexpectedToken),
    }
}

pub(crate) fn read_string(line: &[u8], start: usize, end: usize, decoded: &mut Vec<u8>) -> Result<Span> {
    let raw = &line[start..end];
    if memchr(b'\\', raw).is_none() {
        return Ok(Span::line(start, end));
    }
    let from = decoded.len();
    decode_string(raw, decoded)?;
    Ok(Span::alt(from, decoded.len()))
}

/// The position after the list that starts at `open`, once its elements are checked.
fn list_end(line: &[u8], open: usize, depth: usize) -> Result<usize> {
    let end = array_end(line, open).ok_or(Error::UnexpectedEnd)?;
    check_array(&line[open + 1..end - 1], depth)?;
    Ok(end)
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

/// Checks each element of a list. `content` is what stands between the brackets.
fn check_array(content: &[u8], depth_outside: usize) -> Result<()> {
    let (mut start, mut depth, mut pos) = (0, 0i64, 0);
    while pos < content.len() {
        match content[pos] {
            b'"' => pos = string_end(content, pos + 1).ok_or(Error::MalformedString)?,
            b'{' | b'[' => depth += 1,
            b'}' | b']' => depth -= 1,
            b',' if depth == 0 => {
                check_element(trim(&content[start..pos], b" \t\r\n"), depth_outside)?;
                start = pos + 1;
            }
            _ => {}
        }
        pos += 1;
    }
    check_element(trim(&content[start..], b" \t\r\n"), depth_outside)
}

fn check_element(element: &[u8], depth: usize) -> Result<()> {
    match element {
        [b'{', ..] => JsonFields::default().object(element, 0, depth + 1, None).map(|_| ()),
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
pub(crate) fn decode_string(raw: &[u8], out: &mut Vec<u8>) -> Result<()> {
    let unit = |at: usize| {
        let digits = raw.get(at..at + 4).ok_or(Error::InvalidUnicodeEscape)?;
        parse_unsigned(digits, 16, 0xffff).map(|v| v as u32).ok_or(Error::InvalidUnicodeEscape)
    };
    // An escape is never shorter than what it stands for.
    reserve(out, raw.len())?;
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
        let h = JsonHeader::parse(header.as_bytes())?;
        let mut f = JsonFields::default();
        f.read_any(line.as_bytes(), &h, h.names.len())?;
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

    fn names(header: &str) -> Vec<String> {
        let h = JsonHeader::from_object(header.as_bytes()).unwrap();
        h.names.into_iter().map(|n| String::from_utf8(n).unwrap()).collect()
    }

    const NESTED: &str = r#"{"a":1,"u":{"id":2,"at":{"x":3,"y":4}},"l":[1,{"k":2}],"e":{},"z":5}"#;

    #[test]
    fn members_of_objects_are_columns() {
        assert_eq!(names(NESTED), ["a", "u.id", "u.at.x", "u.at.y", "l", "e", "z"]);
        assert_eq!(read(NESTED, NESTED).unwrap(), ["1", "2", "3", "4", r#"[1,{"k":2}]"#, "{}", "5"]);
        // Any order, missing members, null for an object.
        let line = r#"{"z":9,"u":{"at":{"y":"\u0041"},"id":7},"l":null}"#;
        assert_eq!(read(NESTED, line).unwrap(), ["", "7", "", "A", "", "", "9"]);
        assert_eq!(read(NESTED, r#"{"u":null,"z":1}"#).unwrap(), ["", "", "", "", "", "", "1"]);
        // No column: a value where the first record has an object, a new member.
        assert_eq!(read(NESTED, r#"{"u":"text","z":1}"#).unwrap(), ["", "", "", "", "", "", "1"]);
        assert_eq!(read(NESTED, r#"{"id":1,"u":{"new":1,"z":2}}"#).unwrap(), [""; 7]);
        // An object where the first record has a plain value is kept as text.
        assert_eq!(read(AB, r#"{"a":{"x": "}"},"b":[ 1, "]" ]}"#).unwrap(), [r#"{"x": "}"}"#, r#"[ 1, "]" ]"#]);
    }

    #[test]
    fn columns_that_are_not_in_the_first_record() {
        let mut h = JsonHeader::parse(br#"{"a":1,"u":{"id":1}}"#).unwrap();
        h.add_columns(&["u.new", "x.y.z", "u"].map(|n| n.as_bytes().to_vec()));
        let mut f = JsonFields::default();
        let mut read = |line: &str| {
            f.read(line.as_bytes(), &h, h.names.len()).unwrap();
            (texts(&f, line), f.seen_all(&h))
        };
        let row = |fields: [&str; 5]| fields.map(String::from).to_vec();
        assert_eq!(read(r#"{"a":1,"u":{"id":2}}"#), (row(["1", "2", "", "", r#"{"id":2}"#]), false));
        assert_eq!(read(r#"{"a":1,"u":{"id":2,"new":"\u0041"},"x":{"y":3}}"#), (row(["1", "2", "A", "", r#"{"id":2,"new":"\u0041"}"#]), false));
        // A key may have dots itself. `null` counts as being there.
        assert_eq!(read(r#"{"x.y":{"z":7},"u":null}"#), (row(["", "", "", "7", ""]), true));
        assert_eq!(read(r#"{"x":{"y.z":[8]},"xx":{"y":1}}"#), (row(["", "", "", "[8]", ""]), true));
        assert_eq!(f.read(br#"{"a":1,"u":{"id":2},"x":{"y" 1}}"#, &h, 5), Err(Error::InvalidJson));
    }

    #[test]
    fn keys_with_dots_and_equal_keys_stay_apart() {
        let h = r#"{"a.b":1,"a":{"b":2},"c":3,"c":4}"#;
        assert_eq!(names(h), ["a.b", "a.b", "c", "c"]);
        assert_eq!(read(h, h).unwrap(), ["1", "2", "3", "4"]);
    }

    #[test]
    fn values_without_a_column_are_still_checked() {
        assert_eq!(read(AB, r#"{"z":["\q"],"b":2}"#), Err(Error::InvalidEscape));
        assert_eq!(read(AB, r#"{"z":{"y":"\q"},"b":2}"#), Err(Error::InvalidEscape));
        assert_eq!(read(AB, r#"{"z":["]",{"x":1}],"b":2}"#).unwrap(), ["", "2"]);
        assert_eq!(read(AB, r#"{"z":["C:\\", "x", ["\\\"", 1]],"b":2}"#).unwrap(), ["", "2"]);
        assert_eq!(read(AB, r#"{"z":["a\\",{"y":"\q"}],"b":2}"#), Err(Error::InvalidEscape));
    }

    #[test]
    fn a_huge_key_is_not_repeated_in_every_name() {
        let key = "k".repeat(MAX_PREFIX + 1);
        let line = format!(r#"{{"{key}":{{"a":1,"b":2}}}}"#);
        assert_eq!(names(&line), [key]);
        assert_eq!(read(&line, &line).unwrap(), [r#"{"a":1,"b":2}"#]);
    }

    #[test]
    fn nested_in_order_reads_what_the_general_reader_reads() {
        let header = r#"{"u":{"id":1,"at":{"x":1}},"l":[],"z":1}"#;
        for line in [
            header,
            r#"{ "u" : { "id" : 1 , "at" : { "x" : "s" } } , "l" : [1, "]"] , "z" : null }"#,
            r#"{"u":{"id":1,"at":{"x":1}},"l":[{"a":1}],"z":1,"more":{"q":1}}"#,
        ] {
            assert_eq!(in_order(header, line), Some(read(header, line).unwrap()), "{line}");
        }
        let last_inside = r#"{"z":1,"u":{"at":{"x":1}}}"#;
        assert_eq!(in_order(last_inside, last_inside).unwrap(), ["1", "1"]);
        assert_eq!(in_order(last_inside, r#"{"z":1,"u":{"at":{"x":1 } } }"#).unwrap(), ["1", "1"]);
        for line in [
            r#"{"z":1,"u":{"at":{"x":1}}"#,
            r#"{"z":1,"u":{"at":{"x":1"#,
            r#"{"z":1,"u":{"new":1,"at":{"x":1}}}"#,
            r#"{"z":1,"u":null}"#,
            r#"{"z":1,"u":{"at":{"x":{"y":1}}}}"#,
            r#"{"z":1,"u":{"at":{"x":["\q"]}}}"#,
        ] {
            assert_eq!(in_order(last_inside, line), None, "{line}");
        }
        assert_eq!(in_order(header, r#"{"u":{"id":1,"new":2,"at":{"x":1}},"l":[],"z":1}"#), None);
        assert_eq!(in_order(header, r#"{"u":{"id":1,"at":{"x":1},"new":2},"l":[],"z":1}"#), None);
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
            r#"{"a":1,"b":{"c":1}}"#,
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
