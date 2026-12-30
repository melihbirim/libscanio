//! Whether a text is JSON, without reading its values.
//!
//! Every record is checked to its end, also what is not asked for, so that the
//! same file is right or wrong for every question. `NaN`, `Infinity` and
//! `-Infinity` are not JSON, but accepted: Python writes them.

use crate::json::{decode_string, MAX_DEPTH};

const LOW: u64 = 0x0101_0101_0101_0101;
const HIGH: u64 = 0x8080_8080_8080_8080;

/// The end of a string whose content starts at `pos`, and whether it has escapes.
#[inline]
pub(crate) fn string_end(text: &[u8], mut pos: usize) -> Option<(usize, bool)> {
    let mut escapes = false;
    loop {
        // Eight bytes at a time up to a quote, a backslash or a control character.
        // The first bit that is set is never a false one.
        while let Some(bytes) = text.get(pos..).and_then(|t| t.first_chunk::<8>()) {
            let word = u64::from_le_bytes(*bytes);
            let equal = |c: u8| {
                let x = word ^ (LOW * c as u64);
                x.wrapping_sub(LOW) & !x
            };
            let control = word.wrapping_sub(LOW * 0x20) & !word;
            let found = (equal(b'"') | equal(b'\\') | control) & HIGH;
            if found != 0 {
                pos += (found.trailing_zeros() / 8) as usize;
                break;
            }
            pos += 8;
        }
        match *text.get(pos)? {
            b'"' => return Some((pos, escapes)),
            b'\\' => {
                escapes = true;
                pos += escape_len(&text[pos..])?;
            }
            0..=0x1f => return None,
            _ => pos += 1,
        }
    }
}

#[cold]
fn escape_len(text: &[u8]) -> Option<usize> {
    let len = match (text.get(1)?, text.get(2..4)) {
        (b'u', Some([b'd' | b'D', b'8'..=b'9' | b'a'..=b'f' | b'A'..=b'F'])) => 12,
        (b'u', _) => 6,
        _ => 2,
    };
    decode_string(text.get(..len)?, &mut Vec::new()).ok().map(|()| len)
}

/// The end of the number, `true`, `false` or `null` that starts at `pos`.
#[inline]
pub(crate) fn literal_end(text: &[u8], mut pos: usize) -> Option<usize> {
    let word = |pos: usize, word: &[u8]| text[pos..].starts_with(word).then_some(pos + word.len());
    let digits = |from: usize| {
        let mut pos = from;
        while text.get(pos).is_some_and(u8::is_ascii_digit) {
            pos += 1;
        }
        (pos > from).then_some(pos)
    };
    if text.get(pos) == Some(&b'-') {
        pos += 1;
        if text.get(pos) == Some(&b'I') {
            return word(pos, b"Infinity");
        }
    } else {
        match text.get(pos)? {
            b't' => return word(pos, b"true"),
            b'f' => return word(pos, b"false"),
            b'n' => return word(pos, b"null"),
            b'N' => return word(pos, b"NaN"),
            b'I' => return word(pos, b"Infinity"),
            _ => {}
        }
    }
    pos = if text.get(pos) == Some(&b'0') { pos + 1 } else { digits(pos)? };
    if text.get(pos) == Some(&b'.') {
        pos = digits(pos + 1)?;
    }
    if let Some(b'e' | b'E') = text.get(pos) {
        let sign = matches!(text.get(pos + 1), Some(b'+' | b'-')) as usize;
        pos = digits(pos + 1 + sign)?;
    }
    Some(pos)
}

#[inline]
pub(crate) fn skip_space(text: &[u8], mut pos: usize) -> usize {
    while let Some(b' ' | b'\t' | b'\n' | b'\r') = text.get(pos) {
        pos += 1;
    }
    pos
}

/// Whether `text` is one object and nothing else.
pub(crate) fn is_object(text: &[u8]) -> bool {
    let start = skip_space(text, 0);
    let end = if text.get(start) == Some(&b'{') { value_end(text, start, 0) } else { None };
    end.is_some_and(|end| skip_space(text, end) == text.len())
}

/// Whether the text from `pos` on ends `depth` objects and nothing follows. A
/// member of the innermost one has just ended.
pub(crate) fn ends_objects(text: &[u8], pos: usize, depth: usize) -> bool {
    walk(text, pos, depth, 0, true).is_some_and(|end| skip_space(text, end) == text.len())
}

/// The end of the value that starts at `pos`, inside `depth` objects.
pub(crate) fn value_end(text: &[u8], pos: usize, depth: usize) -> Option<usize> {
    walk(text, pos, depth, depth, false)
}

/// Goes on until only `outside` objects are open. `ended`: `pos` is behind a value,
/// not in front of one.
fn walk(text: &[u8], mut pos: usize, mut depth: usize, outside: usize, mut ended: bool) -> Option<usize> {
    // One bit for each open bracket, set for a list.
    let mut lists = [0u64; MAX_DEPTH / 64 + 1];
    let is_list = |lists: &[u64], depth: usize| lists[depth / 64] >> (depth % 64) & 1 == 1;
    // From before a key to behind the colon.
    let key = |pos: usize| {
        let start = text.get(pos..)?.strip_prefix(b"\"").map(|_| pos + 1)?;
        let colon = skip_space(text, string_end(text, start)?.0 + 1);
        (text.get(colon) == Some(&b':')).then_some(colon + 1)
    };
    loop {
        if ended {
            if depth == outside {
                return Some(pos);
            }
            pos = skip_space(text, pos);
            let in_list = is_list(&lists, depth);
            match text.get(pos)? {
                b',' => {
                    pos = if in_list { pos + 1 } else { key(skip_space(text, pos + 1))? };
                    ended = false;
                }
                b']' if in_list => (pos, depth) = (pos + 1, depth - 1),
                b'}' if !in_list => (pos, depth) = (pos + 1, depth - 1),
                _ => return None,
            }
            continue;
        }
        pos = skip_space(text, pos);
        ended = true;
        match *text.get(pos)? {
            b'"' => pos = string_end(text, pos + 1)?.0 + 1,
            open @ (b'{' | b'[') => {
                if depth == MAX_DEPTH {
                    return None;
                }
                depth += 1;
                let bit = 1 << (depth % 64);
                let close = if open == b'[' {
                    lists[depth / 64] |= bit;
                    b']'
                } else {
                    lists[depth / 64] &= !bit;
                    b'}'
                };
                pos = skip_space(text, pos + 1);
                if text.get(pos) == Some(&close) {
                    pos += 1;
                    depth -= 1;
                } else {
                    ended = false;
                    if open == b'{' {
                        pos = key(pos)?;
                    }
                }
            }
            _ => pos = literal_end(text, pos)?,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn objects() {
        let deep = |n: usize| format!("{}{}", "{\"a\":".repeat(n - 1) + "{", "}".repeat(n));
        let lists = |n: usize| format!("{{\"a\":{}{}}}", "[".repeat(n), "]".repeat(n));
        let (deepest, deepest_lists) = (deep(MAX_DEPTH), lists(MAX_DEPTH - 1));
        for good in [
            "{}",
            " { } \r",
            r#"{"a":1}"#,
            r#"{"a" : [ ] , "b":[1,[],{}, {"c":[{}]}],"d":{"e":{}}}"#,
            r#"{"a":-0.5e+3,"b":0,"c":10E2,"d":true,"e":false,"f":null}"#,
            r#"{"a":NaN,"b":Infinity,"c":-Infinity}"#,
            r#"{"":"\"\\\/\b\f\n\r\t\u00e9\ud83d\ude00","long text é ü":"1234567\"89"}"#,
            &deepest,
            &deepest_lists,
        ] {
            assert!(is_object(good.as_bytes()), "{good}");
        }
        let (too_deep, too_deep_lists) = (deep(MAX_DEPTH + 1), lists(MAX_DEPTH));
        for bad in [
            "", " ", "{", "}", "1", "[]", "null", "{}{}", "{} x", "x {}", "{,}", r#"{"a"}"#, r#"{"a":}"#, r#"{"a":1,}"#, r#"{,"a":1}"#,
            r#"{"a":1,,"b":2}"#, r#"{"a":1 "b":2}"#, r#"{"a" 1}"#, r#"{"a"::1}"#, r#"{a:1}"#, r#"{"a":1]"#, r#"{"a":[1}"#, r#"{"a":[1,]}"#,
            r#"{"a":[,1]}"#, r#"{"a":[1 2]}"#, r#"{"a":["b":1]}"#, r#"{"a":oops}"#, r#"{"a":01}"#, r#"{"a":-}"#, r#"{"a":1.}"#, r#"{"a":.5}"#,
            r#"{"a":1e}"#, r#"{"a":+1}"#, r#"{"a":1x}"#, r#"{"a":nul}"#, r#"{"a":truefalse}"#, r#"{"a":-NaN}"#, r#"{"a":nan}"#, r#"{"a":"x}"#,
            r#"{"a":"\x"}"#, r#"{"a":"\u12g4"}"#, r#"{"a":"\u12"}"#, r#"{"a":"\ud800"}"#, r#"{"a":"\ud800\u0041"}"#, r#"{"a":"\udc00"}"#,
            "{\"a\":\"\t\"}", "{\"a\":\"1234567890\u{1f}\"}", "{\"a\":\"\n\"}", "{\"a\":1\u{b}}", &too_deep, &too_deep_lists,
        ] {
            assert!(!is_object(bad.as_bytes()), "{bad}");
        }
    }
}
