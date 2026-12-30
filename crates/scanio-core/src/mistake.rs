//! What is wrong with a JSON text, for people. Only used after reading failed, so
//! it is strict and not fast.

use crate::json::{decode_string, MAX_DEPTH};

/// Where reading JSON failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mistake {
    /// Starts at one.
    pub line: usize,
    pub what: &'static str,
}

#[derive(Clone, Copy, PartialEq)]
enum Expect {
    Value,
    ValueOrEnd,
    Key,
    KeyOrEnd,
    Colon,
    CommaOrEnd,
}

/// The first mistake in the value that `text` starts with, and its position.
pub(crate) fn find_mistake(text: &[u8]) -> Option<(usize, &'static str)> {
    let mut open: Vec<u8> = Vec::new();
    let mut expect = Expect::Value;
    let (mut pos, mut before) = (0, 0);
    loop {
        while text.get(pos).is_some_and(|c| matches!(c, b' ' | b'\t' | b'\n' | b'\r')) {
            pos += 1;
        }
        let Some(&c) = text.get(pos) else {
            return Some((before, if open.last() == Some(&b'[') { "a list without its closing ]" } else { "an object without its closing }" }));
        };
        let in_list = open.last() == Some(&b'[');
        let ends = c == if in_list { b']' } else { b'}' };
        let at = pos;
        match expect {
            Expect::Colon if c == b':' => {
                pos += 1;
                expect = Expect::Value;
            }
            Expect::Colon => return Some((before, "expected : after a key")),
            Expect::CommaOrEnd if c == b',' => {
                pos += 1;
                expect = if in_list { Expect::Value } else { Expect::Key };
            }
            Expect::CommaOrEnd | Expect::ValueOrEnd | Expect::KeyOrEnd if ends => {
                pos += 1;
                open.pop();
                expect = Expect::CommaOrEnd;
            }
            Expect::CommaOrEnd if in_list => return Some((before, "expected a comma or ] after a value")),
            Expect::CommaOrEnd => return Some((before, "expected a comma or } after a value")),
            Expect::Key if ends => return Some((before, "a comma before }")),
            Expect::Value if ends && in_list => return Some((before, "a comma before ]")),
            Expect::Key | Expect::KeyOrEnd if c != b'"' => return Some((at, "expected a key in double quotes")),
            Expect::Value | Expect::ValueOrEnd if matches!(c, b'{' | b'[') => {
                if open.len() == MAX_DEPTH {
                    return Some((at, "nested too deeply"));
                }
                pos += 1;
                open.push(c);
                expect = if c == b'{' { Expect::KeyOrEnd } else { Expect::ValueOrEnd };
            }
            _ if c == b'"' => {
                pos = match string(text, at) {
                    Ok(end) => end,
                    Err(e) => return Some(e),
                };
                expect = if matches!(expect, Expect::Key | Expect::KeyOrEnd) { Expect::Colon } else { Expect::CommaOrEnd };
            }
            _ => {
                let rest = &text[at..];
                pos += rest.iter().position(|c| b",:{}[]\" \t\r\n".contains(c)).unwrap_or(rest.len());
                if pos == at {
                    return Some((before, "expected a value"));
                }
                if !is_literal(&text[at..pos]) {
                    return Some((at, "a value that is not a string, a number, true, false or null"));
                }
                expect = Expect::CommaOrEnd;
            }
        }
        before = pos;
        if open.is_empty() {
            return None;
        }
    }
}

/// The position after the string that starts at `at`.
fn string(text: &[u8], at: usize) -> Result<usize, (usize, &'static str)> {
    let mut pos = at + 1;
    loop {
        match text.get(pos) {
            None => return Err((at, "a string without its closing quote")),
            Some(b'"') => break,
            Some(b'\\') => pos += 2,
            Some(b'\n' | b'\r') => return Err((at, "a string without its closing quote on the same line")),
            Some(_) => pos += 1,
        }
    }
    match decode_string(&text[at + 1..pos], &mut Vec::new()) {
        Ok(()) => Ok(pos + 1),
        Err(_) => Err((at, "a string with a wrong \\ escape")),
    }
}

fn is_literal(text: &[u8]) -> bool {
    if matches!(text, b"true" | b"false" | b"null") {
        return true;
    }
    let digits = |s: &[u8]| s.iter().take_while(|c| c.is_ascii_digit()).count();
    let s = text.strip_prefix(b"-").unwrap_or(text);
    let whole = digits(s);
    if whole == 0 || (whole > 1 && s[0] == b'0') {
        return false;
    }
    let mut s = &s[whole..];
    if let Some(fraction) = s.strip_prefix(b".") {
        let n = digits(fraction);
        if n == 0 {
            return false;
        }
        s = &fraction[n..];
    }
    if let [b'e' | b'E', exponent @ ..] = s {
        let exponent = exponent.strip_prefix(b"+").or(exponent.strip_prefix(b"-")).unwrap_or(exponent);
        return !exponent.is_empty() && digits(exponent) == exponent.len();
    }
    s.is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mistakes() {
        for good in [r#"{}"#, r#"{"a":[1,-0.5e+3,{}],"b":{"c":null}} x"#, "[\n]", r#""\u00e9""#] {
            assert_eq!(find_mistake(good.as_bytes()), None, "{good}");
        }
        for (bad, at, what) in [
            (r#"{"a" 1}"#, 4, "expected :"),
            (r#"{"a":1 "b":2}"#, 6, "expected a comma or }"),
            (r#"{"a":[1 2]}"#, 7, "expected a comma or ]"),
            (r#"{"a":1,}"#, 7, "a comma before }"),
            (r#"[1,]"#, 3, "a comma before ]"),
            (r#"{a:1}"#, 1, "expected a key"),
            (r#"{"a":}"#, 5, "expected a value"),
            (r#"{"a":01}"#, 5, "a value that"),
            (r#"{"a":"x"#, 5, "a string without"),
            ("{\"a\":\"x\ny\"}", 5, "a string without"),
            (r#"{"a":"\x"}"#, 5, "a string with a wrong"),
            (r#"{"a":[1"#, 7, "a list without"),
            (r#"{"a":1"#, 6, "an object without"),
            (r#"{"a":1]"#, 6, "expected a comma or }"),
        ] {
            let (position, text) = find_mistake(bad.as_bytes()).unwrap();
            assert!(position == at && text.starts_with(what), "{bad}: {position} {text}");
        }
        assert!(find_mistake(&[b'['; 5000]).unwrap().1.contains("deeply"));
    }
}
