//! Types of scalars: what an untagged plain value means and whether a value
//! fits its explicit tag.

use std::borrow::Cow;

use super::SyntaxError;

pub(super) const NULL_TAG: &str = "!!null";
pub(super) const BOOL_TAG: &str = "!!bool";
pub(super) const STR_TAG: &str = "!!str";
pub(super) const INT_TAG: &str = "!!int";
pub(super) const FLOAT_TAG: &str = "!!float";
pub(super) const TIMESTAMP_TAG: &str = "!!timestamp";
pub(super) const SEQ_TAG: &str = "!!seq";
pub(super) const MAP_TAG: &str = "!!map";
pub(super) const BINARY_TAG: &str = "!!binary";
pub(super) const MERGE_TAG: &str = "!!merge";

const LONG_TAG_PREFIX: &str = "tag:yaml.org,2002:";

/// `tag:yaml.org,2002:str` as `!!str`; other tags stay.
pub(super) fn short_tag(tag: &str) -> Cow<'_, str> {
    match tag.strip_prefix(LONG_TAG_PREFIX) {
        Some(name) => Cow::Owned(format!("!!{name}")),
        None => Cow::Borrowed(tag),
    }
}

/// A resolved scalar.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Scalar {
    Null,
    Bool(bool),
    Int(i64),
    /// An integer above `i64::MAX`.
    Uint(u64),
    Float(f64),
    Timestamp,
    /// Text, or any value with a custom tag.
    Str,
}

/// Resolves a scalar with a short tag ("" = untagged) to its type.
pub(super) fn resolve(tag: &str, value: &str) -> Result<(String, Scalar), SyntaxError> {
    if !["", STR_TAG, BOOL_TAG, INT_TAG, FLOAT_TAG, NULL_TAG, TIMESTAMP_TAG].contains(&tag) {
        return Ok((tag.to_owned(), Scalar::Str));
    }
    if tag == STR_TAG {
        return Ok((tag.to_owned(), Scalar::Str));
    }
    let (found, scalar) = plain_type(tag, value);
    match scalar {
        _ if tag.is_empty() || tag == found => Ok((found.to_owned(), scalar)),
        Scalar::Int(v) if tag == FLOAT_TAG => Ok((tag.to_owned(), Scalar::Float(v as f64))),
        _ => Err(SyntaxError { line: 0, problem: format!("cannot decode {found} `{value}` as a {tag}") }),
    }
}

fn plain_type(tag: &str, value: &str) -> (&'static str, Scalar) {
    let named = match value {
        "" | "~" | "null" | "Null" | "NULL" => Some((NULL_TAG, Scalar::Null)),
        "true" | "True" | "TRUE" => Some((BOOL_TAG, Scalar::Bool(true))),
        "false" | "False" | "FALSE" => Some((BOOL_TAG, Scalar::Bool(false))),
        ".nan" | ".NaN" | ".NAN" => Some((FLOAT_TAG, Scalar::Float(f64::NAN))),
        ".inf" | ".Inf" | ".INF" | "+.inf" | "+.Inf" | "+.INF" => Some((FLOAT_TAG, Scalar::Float(f64::INFINITY))),
        "-.inf" | "-.Inf" | "-.INF" => Some((FLOAT_TAG, Scalar::Float(f64::NEG_INFINITY))),
        _ => None,
    };
    if let Some(named) = named {
        return named;
    }
    let number = match value.bytes().next() {
        Some(b'.') => finite_float(value).map(Scalar::Float),
        Some(b'0'..=b'9' | b'+' | b'-') => {
            if (tag.is_empty() || tag == TIMESTAMP_TAG) && is_timestamp(value) {
                return (TIMESTAMP_TAG, Scalar::Timestamp);
            }
            number(&value.replace('_', ""))
        }
        _ => None,
    };
    match number {
        Some(n @ Scalar::Float(_)) => (FLOAT_TAG, n),
        Some(n) => (INT_TAG, n),
        None => (STR_TAG, Scalar::Str),
    }
}

/// An integer (decimal, 0x, 0o, 0b, or octal with a leading 0) or a float.
fn number(s: &str) -> Option<Scalar> {
    if let Some(n) = parse_int(s, 0).or_else(|| parse_uint(s, 0)) {
        return Some(n);
    }
    if is_float(s)
        && let Some(v) = finite_float(s)
    {
        return Some(Scalar::Float(v));
    }
    // A sign may also follow the base prefix.
    for (prefix, base) in [("0b", 2), ("0o", 8)] {
        if let Some(digits) = s.strip_prefix(prefix) {
            return parse_int(digits, base).or_else(|| parse_uint(digits, base));
        }
        if let Some(digits) = s.strip_prefix('-').and_then(|s| s.strip_prefix(prefix)) {
            return parse_int(&format!("-{digits}"), base);
        }
    }
    None
}

/// Parses a signed integer; base 0 takes the base from the prefix.
fn parse_int(s: &str, base: u32) -> Option<Scalar> {
    let (negative, digits) = match s.strip_prefix('-') {
        Some(digits) => (true, digits),
        None => (false, s.strip_prefix('+').unwrap_or(s)),
    };
    let Scalar::Uint(magnitude) = parse_uint(digits, base)? else { return None };
    if negative { 0i64.checked_sub_unsigned(magnitude) } else { i64::try_from(magnitude).ok() }.map(Scalar::Int)
}

/// Parses an unsigned integer without a sign.
fn parse_uint(s: &str, base: u32) -> Option<Scalar> {
    let (base, digits) = match (base, s.as_bytes()) {
        (0, [b'0', b'x' | b'X', _, ..]) => (16, s.get(2..)?),
        (0, [b'0', b'o' | b'O', _, ..]) => (8, s.get(2..)?),
        (0, [b'0', b'b' | b'B', _, ..]) => (2, s.get(2..)?),
        (0, [b'0', _, ..]) => (8, s.get(1..)?),
        (0, _) => (10, s),
        (base, _) => (base, s),
    };
    if digits.starts_with(['+', '-']) {
        return None;
    }
    u64::from_str_radix(digits, base).ok().map(Scalar::Uint)
}

/// `[-+]?(\.[0-9]+|[0-9]+(\.[0-9]*)?)([eE][-+]?[0-9]+)?`
fn is_float(s: &str) -> bool {
    let digits = |s: &str| s.bytes().take_while(u8::is_ascii_digit).count();
    let mut rest = s.strip_prefix(['-', '+']).unwrap_or(s);
    let whole = digits(rest);
    rest = &rest[whole..];
    if let Some(frac) = rest.strip_prefix('.') {
        let n = digits(frac);
        if whole == 0 && n == 0 {
            return false;
        }
        rest = &frac[n..];
    } else if whole == 0 {
        return false;
    }
    match rest.strip_prefix(['e', 'E']) {
        Some(exp) => {
            let exp = exp.strip_prefix(['-', '+']).unwrap_or(exp);
            !exp.is_empty() && digits(exp) == exp.len()
        }
        None => rest.is_empty(),
    }
}

/// Parses a float; out of range is no float.
fn finite_float(s: &str) -> Option<f64> {
    s.parse().ok().filter(|v: &f64| v.is_finite())
}

/// Whether `s` is a date or date-time in one of the accepted forms:
/// `2006-1-2`, `2006-1-2 15:4:5.999`, `2006-1-2T15:4:5.999Z` (or `t`, or an
/// offset `+07:00`).
fn is_timestamp(s: &str) -> bool {
    timestamp(s).is_some()
}

fn timestamp(s: &str) -> Option<()> {
    let ok = |cond: bool| cond.then_some(());
    let year: u32 = s.get(..4)?.parse().ok().filter(|_| s.bytes().take(4).all(|c| c.is_ascii_digit()))?;
    let (month, rest) = one_or_two_digits(s.get(4..)?.strip_prefix('-')?)?;
    let (day, rest) = one_or_two_digits(rest.strip_prefix('-')?)?;
    let leap = year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400));
    let days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return None,
    };
    ok((1..=days).contains(&day))?;
    if rest.is_empty() {
        return Some(());
    }
    let zoned = !rest.starts_with(' ');
    let (hour, rest) = one_or_two_digits(rest.strip_prefix([' ', 'T', 't'])?)?;
    let (minute, rest) = one_or_two_digits(rest.strip_prefix(':')?)?;
    let (second, mut rest) = one_or_two_digits(rest.strip_prefix(':')?)?;
    ok(hour < 24 && minute < 60 && second < 60)?;
    if let Some(frac) = rest.strip_prefix(['.', ',']) {
        let digits = frac.bytes().take_while(u8::is_ascii_digit).count();
        ok(digits > 0)?;
        rest = &frac[digits..];
    }
    if !zoned {
        return ok(rest.is_empty());
    }
    if rest == "Z" {
        return Some(());
    }
    match rest.strip_prefix(['+', '-'])?.as_bytes() {
        [h1, h2, b':', m1, m2] if [h1, h2, m1, m2].iter().all(|c| c.is_ascii_digit()) => {
            let two = |a: &u8, b: &u8| (a - b'0') * 10 + (b - b'0');
            ok(two(h1, h2) <= 24 && two(m1, m2) <= 60)
        }
        _ => None,
    }
}

fn one_or_two_digits(s: &str) -> Option<(u32, &str)> {
    let n = s.bytes().take(2).take_while(u8::is_ascii_digit).count();
    let (digits, rest) = s.split_at_checked(n)?;
    Some((digits.parse().ok()?, rest))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_scalars() {
        for (value, want) in [
            ("", Scalar::Null),
            ("~", Scalar::Null),
            ("True", Scalar::Bool(true)),
            ("yes", Scalar::Str),
            ("12", Scalar::Int(12)),
            ("1_000", Scalar::Int(1000)),
            ("-0x1F", Scalar::Int(-31)),
            ("017", Scalar::Int(15)),
            ("0o17", Scalar::Int(15)),
            ("08", Scalar::Float(8.0)),
            ("0b101", Scalar::Int(5)),
            ("-0b11", Scalar::Int(-3)),
            ("0b+1", Scalar::Int(1)),
            ("-9223372036854775808", Scalar::Int(i64::MIN)),
            ("9223372036854775808", Scalar::Uint(1 << 63)),
            ("1e3", Scalar::Float(1000.0)),
            ("1.", Scalar::Float(1.0)),
            (".5", Scalar::Float(0.5)),
            ("1e400", Scalar::Str),
            ("0x", Scalar::Str),
            ("-", Scalar::Str),
            ("1.2.3", Scalar::Str),
            ("2024-02-29", Scalar::Timestamp),
            ("2023-02-29", Scalar::Str),
            ("2024-1-2 3:4:5.678", Scalar::Timestamp),
            ("2024-01-02T03:04:05+07:00", Scalar::Timestamp),
            ("2024-01-02T03:04:05", Scalar::Str),
        ] {
            assert_eq!(resolve("", value).unwrap().1, want, "{value:?}");
        }
    }

    #[test]
    fn explicit_tags() {
        assert_eq!(resolve(FLOAT_TAG, "3").unwrap().1, Scalar::Float(3.0));
        assert_eq!(resolve("!custom", "3").unwrap(), ("!custom".into(), Scalar::Str));
        let err = resolve(INT_TAG, "abc").unwrap_err();
        assert_eq!(err.to_string(), "yaml: cannot decode !!str `abc` as a !!int");
    }
}
