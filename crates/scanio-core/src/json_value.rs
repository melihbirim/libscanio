//! A strict JSON parser for schemas and options, and a JSON string writer.

use crate::error::{Error, Result};

const MAX_DEPTH: usize = 256;

#[derive(Clone, Debug, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    Integer(i64),
    Float(f64),
    /// A number no `i64` or finite `f64` can hold, as written.
    BigNumber(String),
    String(String),
    Array(Vec<Json>),
    /// In the order written. Duplicate keys are an error.
    Object(Vec<(String, Json)>),
}

impl Json {
    pub fn parse(text: &[u8]) -> Result<Json> {
        let text = std::str::from_utf8(text).map_err(|_| Error::SyntaxError)?;
        let mut p = Parser { text, pos: 0 };
        let v = p.value(0)?;
        p.skip_space();
        if p.pos != text.len() {
            return Err(Error::SyntaxError);
        }
        Ok(v)
    }

    pub fn as_str(&self) -> Result<&str> {
        match self {
            Json::String(s) => Ok(s),
            _ => Err(Error::UnexpectedToken),
        }
    }

    pub fn as_bool(&self) -> Result<bool> {
        match self {
            Json::Bool(b) => Ok(*b),
            _ => Err(Error::UnexpectedToken),
        }
    }

    pub fn as_usize(&self) -> Result<usize> {
        match self {
            Json::Integer(i) => usize::try_from(*i).map_err(|_| Error::Overflow),
            Json::BigNumber(_) => Err(Error::Overflow),
            _ => Err(Error::UnexpectedToken),
        }
    }

    pub fn as_array(&self) -> Result<&[Json]> {
        match self {
            Json::Array(a) => Ok(a),
            _ => Err(Error::UnexpectedToken),
        }
    }

    pub fn as_object(&self) -> Result<&[(String, Json)]> {
        match self {
            Json::Object(o) => Ok(o),
            _ => Err(Error::UnexpectedToken),
        }
    }

    pub fn is_null(&self) -> bool {
        *self == Json::Null
    }
}

struct Parser<'a> {
    text: &'a str,
    pos: usize,
}

impl Parser<'_> {
    fn peek(&self) -> Result<u8> {
        self.text.as_bytes().get(self.pos).copied().ok_or(Error::UnexpectedEndOfInput)
    }

    fn skip_space(&mut self) {
        while matches!(self.peek(), Ok(b' ' | b'\t' | b'\n' | b'\r')) {
            self.pos += 1;
        }
    }

    fn eat(&mut self, c: u8) -> bool {
        let found = self.peek() == Ok(c);
        self.pos += found as usize;
        found
    }

    fn value(&mut self, depth: usize) -> Result<Json> {
        if depth > MAX_DEPTH {
            return Err(Error::SyntaxError);
        }
        self.skip_space();
        match self.peek()? {
            b'{' => self.object(depth),
            b'[' => self.array(depth),
            b'"' => Ok(Json::String(self.string()?)),
            b'n' => self.word("null", Json::Null),
            b't' => self.word("true", Json::Bool(true)),
            b'f' => self.word("false", Json::Bool(false)),
            _ => self.number(),
        }
    }

    fn word(&mut self, word: &str, v: Json) -> Result<Json> {
        let rest = &self.text[self.pos..];
        if rest.starts_with(word) {
            self.pos += word.len();
            Ok(v)
        } else if word.starts_with(rest) {
            Err(Error::UnexpectedEndOfInput)
        } else {
            Err(Error::SyntaxError)
        }
    }

    fn array(&mut self, depth: usize) -> Result<Json> {
        self.pos += 1;
        let mut items = Vec::new();
        self.skip_space();
        if self.eat(b']') {
            return Ok(Json::Array(items));
        }
        loop {
            items.push(self.value(depth + 1)?);
            self.skip_space();
            if self.eat(b']') {
                return Ok(Json::Array(items));
            }
            self.expect(b',')?;
        }
    }

    fn object(&mut self, depth: usize) -> Result<Json> {
        self.pos += 1;
        let mut fields: Vec<(String, Json)> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        self.skip_space();
        if self.eat(b'}') {
            return Ok(Json::Object(fields));
        }
        loop {
            self.skip_space();
            if self.peek()? != b'"' {
                return Err(Error::SyntaxError);
            }
            let key = self.string()?;
            self.skip_space();
            self.expect(b':')?;
            let value = self.value(depth + 1)?;
            if !seen.insert(key.clone()) {
                return Err(Error::DuplicateField);
            }
            fields.push((key, value));
            self.skip_space();
            if self.eat(b'}') {
                return Ok(Json::Object(fields));
            }
            self.expect(b',')?;
        }
    }

    fn expect(&mut self, c: u8) -> Result<()> {
        if self.peek()? != c {
            return Err(Error::SyntaxError);
        }
        self.pos += 1;
        Ok(())
    }

    fn string(&mut self) -> Result<String> {
        self.pos += 1;
        let mut out = String::new();
        loop {
            let rest = &self.text[self.pos..];
            let n = rest.find(|c: char| c == '"' || c == '\\' || c < ' ').ok_or(Error::UnexpectedEndOfInput)?;
            out.push_str(&rest[..n]);
            self.pos += n + 1;
            match rest.as_bytes()[n] {
                b'"' => return Ok(out),
                b'\\' => out.push(self.escape()?),
                _ => return Err(Error::SyntaxError),
            }
        }
    }

    fn escape(&mut self) -> Result<char> {
        let c = self.peek()?;
        self.pos += 1;
        Ok(match c {
            b'"' | b'\\' | b'/' => c as char,
            b'b' => '\u{8}',
            b'f' => '\u{c}',
            b'n' => '\n',
            b'r' => '\r',
            b't' => '\t',
            b'u' => {
                let mut code = self.hex4()?;
                if (0xd800..0xdc00).contains(&code) {
                    self.expect(b'\\')?;
                    self.expect(b'u')?;
                    let low = self.hex4()?;
                    if !(0xdc00..0xe000).contains(&low) {
                        return Err(Error::SyntaxError);
                    }
                    code = 0x10000 + ((code - 0xd800) << 10) + (low - 0xdc00);
                }
                char::from_u32(code).ok_or(Error::SyntaxError)?
            }
            _ => return Err(Error::SyntaxError),
        })
    }

    fn hex4(&mut self) -> Result<u32> {
        let mut v = 0;
        for _ in 0..4 {
            v = v * 16 + (self.peek()? as char).to_digit(16).ok_or(Error::SyntaxError)?;
            self.pos += 1;
        }
        Ok(v)
    }

    fn digits(&mut self) -> Result<()> {
        if !self.peek()?.is_ascii_digit() {
            return Err(Error::SyntaxError);
        }
        while self.peek().is_ok_and(|c| c.is_ascii_digit()) {
            self.pos += 1;
        }
        Ok(())
    }

    fn number(&mut self) -> Result<Json> {
        let start = self.pos;
        self.eat(b'-');
        if !self.eat(b'0') {
            self.digits()?;
        }
        let mut integer = true;
        if self.eat(b'.') {
            integer = false;
            self.digits()?;
        }
        if self.eat(b'e') || self.eat(b'E') {
            integer = false;
            let _ = self.eat(b'+') || self.eat(b'-');
            self.digits()?;
        }
        let text = &self.text[start..self.pos];
        if integer && text != "-0" {
            return Ok(text.parse().map_or_else(|_| Json::BigNumber(text.into()), Json::Integer));
        }
        match text.parse::<f64>() {
            Ok(f) if f.is_finite() => Ok(Json::Float(f)),
            _ => Ok(Json::BigNumber(text.into())),
        }
    }
}

/// Appends `s` as a JSON string. Bytes that are not valid UTF-8 cannot be one,
/// so they become an array of numbers.
pub fn write_json_string(out: &mut Vec<u8>, s: &[u8]) {
    if std::str::from_utf8(s).is_err() {
        out.push(b'[');
        for (i, b) in s.iter().enumerate() {
            if i > 0 {
                out.push(b',');
            }
            write_integer(out, *b as u64);
        }
        out.push(b']');
        return;
    }
    out.push(b'"');
    let mut from = 0;
    for (i, &c) in s.iter().enumerate() {
        if c >= b' ' && c != b'"' && c != b'\\' {
            continue;
        }
        out.extend_from_slice(&s[from..i]);
        from = i + 1;
        match c {
            b'"' | b'\\' => out.extend([b'\\', c]),
            0x08 => out.extend(b"\\b"),
            0x0c => out.extend(b"\\f"),
            b'\n' => out.extend(b"\\n"),
            b'\r' => out.extend(b"\\r"),
            b'\t' => out.extend(b"\\t"),
            _ => {
                const HEX: &[u8; 16] = b"0123456789abcdef";
                out.extend(b"\\u00");
                out.extend([HEX[(c >> 4) as usize], HEX[(c & 15) as usize]]);
            }
        }
    }
    out.extend_from_slice(&s[from..]);
    out.push(b'"');
}

/// Appends `["a","b"]`.
pub fn write_json_strings<'a>(out: &mut Vec<u8>, items: impl IntoIterator<Item = &'a [u8]>) {
    out.push(b'[');
    for (i, item) in items.into_iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        write_json_string(out, item);
    }
    out.push(b']');
}

pub fn write_integer(out: &mut Vec<u8>, mut n: u64) {
    let mut buf = [0u8; 20];
    let mut at = buf.len();
    loop {
        at -= 1;
        buf[at] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    out.extend_from_slice(&buf[at..]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values() {
        let v = Json::parse(br#" {"a":[1,-2.5,1e999,99999999999999999999,-0],"b":"\u00e9\ud83d\ude00\n","c":null,"d":true} "#).unwrap();
        assert_eq!(
            v,
            Json::Object(vec![
                ("a".into(), Json::Array(vec![
                    Json::Integer(1),
                    Json::Float(-2.5),
                    Json::BigNumber("1e999".into()),
                    Json::BigNumber("99999999999999999999".into()),
                    Json::Float(-0.0),
                ])),
                ("b".into(), Json::String("é😀\n".into())),
                ("c".into(), Json::Null),
                ("d".into(), Json::Bool(true)),
            ])
        );
    }

    #[test]
    fn rejects_what_json_does_not_allow() {
        for bad in ["", "{", "[1,]", "{\"a\":1,}", "01", "1.", ".5", "+1", "nul", "tru e", "\"\\x\"", "\"a\nb\"", "\"\\ud800\"", "\"\\udc00\"", "1 2", "{a:1}", "{\"a\":1,\"a\":2}", "NaN", "1e"] {
            assert!(Json::parse(bad.as_bytes()).is_err(), "{bad:?}");
        }
        assert!(Json::parse(b"\"\xff\"").is_err());
        assert!(Json::parse("[".repeat(100_000).as_bytes()).is_err());
    }

    #[test]
    fn strings_are_written_escaped() {
        let written = |s: &[u8]| {
            let mut out = Vec::new();
            write_json_string(&mut out, s);
            String::from_utf8(out).unwrap()
        };
        assert_eq!(written("a\"b\\c/\n\r\t\u{8}\u{c}\u{1}\u{1f}\u{7f}é".as_bytes()), "\"a\\\"b\\\\c/\\n\\r\\t\\b\\f\\u0001\\u001f\u{7f}é\"");
        assert_eq!(written(b"b\xff"), "[98,255]");
        assert_eq!(written(b""), "\"\"");
    }
}
