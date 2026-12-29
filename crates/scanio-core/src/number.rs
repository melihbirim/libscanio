//! Number parsing.
//!
//! What counts as a number decides whether a comparison is numeric or textual,
//! so the accepted grammar is fixed here: an optional sign, decimal digits with
//! an optional point and exponent, or a `0x` hexadecimal float. `_` may separate
//! digits. Infinity and NaN are text.

const POWERS: [f64; 23] = [
    1e0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10, 1e11, 1e12, 1e13, 1e14, 1e15, 1e16,
    1e17, 1e18, 1e19, 1e20, 1e21, 1e22,
];

/// The finite value of `s`, or `None` if `s` is not a number.
#[inline]
pub fn parse_numeric(s: &[u8]) -> Option<f64> {
    let (negative, digits) = match s.first()? {
        b'-' => (true, &s[1..]),
        b'+' => (false, &s[1..]),
        b'0'..=b'9' | b'.' => (false, s),
        _ => return None,
    };

    // Up to 15 digits: the digits and the power of ten are both exact doubles,
    // so one division rounds correctly.
    if digits.len() <= 16 {
        let mut mantissa = 0u64;
        let mut point = None;
        let mut plain = true;
        for (i, &c) in digits.iter().enumerate() {
            let d = c.wrapping_sub(b'0');
            if d <= 9 {
                mantissa = mantissa * 10 + d as u64;
            } else if c == b'.' && point.is_none() {
                point = Some(i);
            } else {
                plain = false;
                break;
            }
        }
        let n_digits = digits.len() - point.is_some() as usize;
        if plain && n_digits == 0 {
            return None;
        }
        if plain && n_digits <= 15 {
            let mut v = mantissa as f64;
            if let Some(p) = point {
                v /= POWERS[digits.len() - p - 1];
            }
            return Some(if negative { -v } else { v });
        }
    }
    parse_general(digits, negative)
}

fn parse_general(s: &[u8], negative: bool) -> Option<f64> {
    if s.len() >= 2 && s[0] == b'0' && s[1] | 0x20 == b'x' {
        return parse_hex(&s[2..], negative);
    }
    let text = without_separators(s, |c| c.is_ascii_digit())?;
    let s = text.as_deref().unwrap_or(s);

    let int = count_while(s, |c| c.is_ascii_digit());
    let mut pos = int;
    let mut frac = 0;
    if s.get(pos) == Some(&b'.') {
        frac = count_while(&s[pos + 1..], |c| c.is_ascii_digit());
        pos += 1 + frac;
    }
    if int + frac == 0 {
        return None;
    }
    if let Some(c) = s.get(pos) {
        if c | 0x20 != b'e' {
            return None;
        }
        pos += 1;
        if matches!(s.get(pos), Some(b'+' | b'-')) {
            pos += 1;
        }
        let exp = count_while(&s[pos..], |c| c.is_ascii_digit());
        if exp == 0 || pos + exp != s.len() {
            return None;
        }
    }
    let v: f64 = std::str::from_utf8(s).ok()?.parse().ok()?;
    if !v.is_finite() {
        return None;
    }
    Some(if negative { -v } else { v })
}

fn count_while(s: &[u8], f: impl Fn(u8) -> bool) -> usize {
    s.iter().position(|&c| !f(c)).unwrap_or(s.len())
}

/// `None` if a `_` is not between two digits. `Some(None)` if there is no `_`.
fn without_separators(s: &[u8], is_digit: impl Fn(u8) -> bool) -> Option<Option<Vec<u8>>> {
    if memchr::memchr(b'_', s).is_none() {
        return Some(None);
    }
    for i in memchr::memchr_iter(b'_', s) {
        if i == 0 || i + 1 == s.len() || !is_digit(s[i - 1]) || !is_digit(s[i + 1]) {
            return None;
        }
    }
    Some(Some(s.iter().copied().filter(|&c| c != b'_').collect()))
}

fn hex_value(c: u8) -> Option<u64> {
    (c as char).to_digit(16).map(u64::from)
}

/// `s` is what follows `0x`.
fn parse_hex(s: &[u8], negative: bool) -> Option<f64> {
    const MAX_DIGITS: usize = 16;
    // Past this value a long mantissa stops collecting digits.
    const ENOUGH: u64 = 1_000_000_000_000_000;

    let text = without_separators(s, |c| c.is_ascii_hexdigit())?;
    let s = text.as_deref().unwrap_or(s);

    let int = count_while(s, |c| c.is_ascii_hexdigit());
    let mut pos = int;
    let mut frac = 0;
    if s.get(pos) == Some(&b'.') {
        frac = count_while(&s[pos + 1..], |c| c.is_ascii_hexdigit());
        pos += 1 + frac;
    }
    if int + frac == 0 {
        return None;
    }
    let mut exp_number = 0i64;
    if let Some(c) = s.get(pos) {
        if c | 0x20 != b'p' {
            return None;
        }
        pos += 1;
        let exp_negative = s.get(pos) == Some(&b'-');
        if matches!(s.get(pos), Some(b'+' | b'-')) {
            pos += 1;
        }
        let exp = &s[pos..];
        if exp.is_empty() || !exp.iter().all(u8::is_ascii_digit) {
            return None;
        }
        for &c in exp {
            if exp_number < 0x1000_0000 {
                exp_number = exp_number * 10 + (c - b'0') as i64;
            }
        }
        if exp_negative {
            exp_number = -exp_number;
        }
    }

    let digits = |part: &[u8], start: u64, max: u64| {
        let (mut m, mut used) = (start, 0usize);
        for &c in part {
            if m >= max {
                break;
            }
            m = (m << 4) | hex_value(c).unwrap_or(0);
            used += 1;
        }
        (m, used)
    };
    let int_part = &s[..int];
    let frac_part = if frac > 0 { &s[int + 1..int + 1 + frac] } else { &[][..] };

    let leading_zeros = s.iter().take_while(|&&c| c == b'0' || c == b'.').filter(|&&c| c == b'0').count();
    let many_digits = int + frac > MAX_DIGITS && int + frac - leading_zeros > MAX_DIGITS;

    let (mantissa, exponent) = if many_digits {
        let (m, used) = digits(int_part, 0, ENOUGH);
        if m >= ENOUGH {
            (m, (int - used) as i64 * 4)
        } else {
            let (m, used) = digits(frac_part, m, ENOUGH);
            (m, -(used as i64) * 4)
        }
    } else {
        let (m, _) = digits(int_part, 0, u64::MAX);
        let (m, _) = digits(frac_part, m, u64::MAX);
        (m, -(frac as i64) * 4)
    };
    let v = hex_to_f64(mantissa, exponent + exp_number, many_digits);
    if !v.is_finite() {
        return None;
    }
    Some(if negative { -v } else { v })
}

/// `mantissa * 2^exponent`, rounded half to even. `sticky` marks dropped digits.
fn hex_to_f64(mut mantissa: u64, mut exponent: i64, sticky: bool) -> f64 {
    const BITS: u32 = 52;
    const MIN_EXP: i64 = -1022;
    const MAX_EXP: i64 = 1023;
    if mantissa == 0 {
        return 0.0;
    }
    exponent += BITS as i64;
    while mantissa >> (BITS + 2) == 0 {
        mantissa <<= 1;
        exponent -= 1;
    }
    if sticky {
        mantissa |= 1;
    }
    let halve = |m: u64| (m >> 1) | (m & 1);
    while mantissa >> (BITS + 3) != 0 {
        mantissa = halve(mantissa);
        exponent += 1;
    }
    while mantissa > 1 && exponent < MIN_EXP - 2 {
        mantissa = halve(mantissa);
        exponent += 1;
    }
    let mut round = mantissa & 3;
    mantissa >>= 2;
    round |= mantissa & 1;
    exponent += 2;
    if round == 3 {
        mantissa += 1;
        if mantissa == 1 << (BITS + 1) {
            mantissa >>= 1;
            exponent += 1;
        }
    }
    if mantissa >> BITS == 0 {
        exponent = MIN_EXP - 1;
    }
    if exponent > MAX_EXP {
        return f64::INFINITY;
    }
    f64::from_bits((mantissa & ((1 << BITS) - 1)) | (((exponent - (MIN_EXP - 1)) as u64 & 0x7ff) << BITS))
}

/// An unsigned integer with an optional sign and `_` separators. `None` if it is
/// malformed, negative or above `max`.
pub fn parse_unsigned(s: &[u8], base: u32, max: u64) -> Option<u64> {
    let (negative, digits) = match s.first()? {
        b'-' => (true, &s[1..]),
        b'+' => (false, &s[1..]),
        _ => (false, s),
    };
    if *digits.first()? == b'_' || *digits.last()? == b'_' {
        return None;
    }
    let mut v = 0u64;
    for &c in digits {
        if c == b'_' {
            continue;
        }
        let d = (c as char).to_digit(base)? as u64;
        v = v.checked_mul(base as u64)?.checked_add(d).filter(|&v| v <= max)?;
    }
    (!negative || v == 0).then_some(v)
}

/// Appends the shortest decimal text that reads back as `v`, without an
/// exponent. Of two equally short and equally close texts it takes the even
/// one, as JavaScript and Python do; `f64`'s `Display` does not.
pub fn write_float(out: &mut Vec<u8>, v: f64) {
    if !v.is_finite() {
        out.extend(if v.is_nan() { "nan" } else if v > 0.0 { "inf" } else { "-inf" }.bytes());
        return;
    }
    let mut buffer = ryu::Buffer::new();
    let text = buffer.format_finite(v);
    let (mantissa, exponent) = match text.split_once('e') {
        Some((m, e)) => (m, e.parse::<i32>().unwrap_or(0)),
        None => (text, 0),
    };
    let mantissa = match mantissa.strip_prefix('-') {
        Some(m) => {
            out.push(b'-');
            m
        }
        None => mantissa,
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let fraction = fraction.trim_end_matches('0');
    // Where the decimal point goes in `whole` followed by `fraction`.
    let point = whole.len() as i32 + exponent;
    let digits = whole.bytes().chain(fraction.bytes());
    if point <= 0 {
        out.extend(b"0.");
        out.extend(std::iter::repeat_n(b'0', -point as usize));
        out.extend(digits);
        return;
    }
    let (point, n_digits) = (point as usize, whole.len() + fraction.len());
    out.extend(digits.clone().take(point));
    out.extend(std::iter::repeat_n(b'0', point.saturating_sub(n_digits)));
    if n_digits > point {
        out.push(b'.');
        out.extend(digits.skip(point));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> Option<f64> {
        parse_numeric(s.as_bytes())
    }

    #[test]
    fn accepts_the_documented_grammar() {
        for (text, want) in [
            ("0", 0.0),
            ("42", 42.0),
            ("+7", 7.0),
            ("-3.5", -3.5),
            ("1.", 1.0),
            (".5", 0.5),
            ("1e3", 1000.0),
            ("1E-2", 0.01),
            ("1_000", 1000.0),
            ("1_0.0_1", 10.01),
            ("0.1", 0.1),
            ("123456789012345678", 123456789012345680.0),
            ("0x10", 16.0),
            ("0x1.8p1", 3.0),
            ("0xF_F", 255.0),
            ("1e-400", 0.0),
        ] {
            assert_eq!(p(text), Some(want), "{text}");
        }
    }

    #[test]
    fn everything_else_is_text() {
        for text in [
            "", "+", "-", ".", "e", "1e", "1e+", "abc", " 1", "1 ", "1a", "_1", "1_", "1__0",
            "1_.0", "1_e5", "inf", "-inf", "nan", "infinity", "1e999", "0x", "0x.", "0xg", "1.2.3",
            "--1", "+-1", "0x1p", "1f",
        ] {
            assert_eq!(p(text), None, "{text:?}");
        }
    }

    #[test]
    fn negative_zero_keeps_its_sign() {
        assert!(p("-0").unwrap().is_sign_negative());
    }

    #[test]
    fn unsigned_integers() {
        let max = u64::MAX;
        assert_eq!(parse_unsigned(b"1_000", 10, max), Some(1000));
        assert_eq!(parse_unsigned(b"+5", 10, max), Some(5));
        assert_eq!(parse_unsigned(b"-0", 10, max), Some(0));
        assert_eq!(parse_unsigned(b"ff", 16, 0xffff), Some(255));
        for bad in [&b""[..], b"-1", b"_1", b"1_", b"1.0", b"99999999999999999999", b"+"] {
            assert_eq!(parse_unsigned(bad, 10, max), None);
        }
        assert_eq!(parse_unsigned(b"100", 10, 99), None);
    }

    #[test]
    fn floats_as_text() {
        let text = |v: f64| {
            let mut out = Vec::new();
            write_float(&mut out, v);
            String::from_utf8(out).unwrap()
        };
        for (v, want) in [
            (0.0, "0"),
            (-0.0, "-0"),
            (1.0, "1"),
            (-12.5, "-12.5"),
            (0.001, "0.001"),
            (1.5e-7, "0.00000015"),
            (1e23, "100000000000000000000000"),
            (123456789012345680000.0, "123456789012345680000"),
            (1801439850948399.25, "1801439850948399.2"),
            (f64::INFINITY, "inf"),
            (f64::NEG_INFINITY, "-inf"),
            (f64::NAN, "nan"),
        ] {
            assert_eq!(text(v), want);
        }
        assert_eq!(text(f64::MIN_POSITIVE).len(), 326);
        for i in 0..200_000u64 {
            let v = f64::from_bits(i.wrapping_mul(0x9e3779b97f4a7c15));
            if v.is_finite() {
                assert_eq!(text(v).parse::<f64>().unwrap().to_bits(), v.to_bits());
            }
        }
    }
}
