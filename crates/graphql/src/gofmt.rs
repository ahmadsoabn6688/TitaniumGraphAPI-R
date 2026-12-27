//! Go's number and string formatting, where clients can see it: `%v` in
//! coercions and messages, `strconv.Quote` and `strconv.ParseFloat`.

use std::fmt::Write;

use chrono::{NaiveDate, NaiveDateTime, Timelike};

use crate::value::Value;

/// `fmt.Sprintf("%v", value)`.
pub fn format_value(v: &Value) -> String {
    let mut out = String::new();
    write_value(v, false, &mut out);
    out
}

/// Like [`format_value`] for a value decoded from JSON: Go holds every JSON
/// number as a float64, so 3000000000 prints as `3e+09`.
pub fn format_json_value(v: &Value) -> String {
    let mut out = String::new();
    write_value(v, true, &mut out);
    out
}

fn write_value(v: &Value, json: bool, out: &mut String) {
    // Writing to a String cannot fail.
    let _ = match v {
        Value::Null => out.write_str("<nil>"),
        Value::Bool(b) => write!(out, "{b}"),
        Value::Int(n) if json => out.write_str(&format_float(*n as f64)),
        Value::UInt(n) if json => out.write_str(&format_float(*n as f64)),
        Value::Int(n) => write!(out, "{n}"),
        Value::UInt(n) => write!(out, "{n}"),
        Value::Float(f) => out.write_str(&format_float(*f)),
        Value::Str(s) => out.write_str(s),
        Value::Bytes(b) => {
            write_seq(out, "[", "]", b.iter(), |b, out| {
                let _ = write!(out, "{b}");
            });
            Ok(())
        }
        Value::DateTime(t) => write_time(*t, out),
        Value::Date(d) => write_date(*d, out),
        Value::List(l) => {
            write_seq(out, "[", "]", l.iter(), |v, out| write_value(v, json, out));
            Ok(())
        }
        Value::Map(m) => {
            write_seq(out, "map[", "]", m.iter(), |(k, v), out| {
                out.push_str(k);
                out.push(':');
                write_value(v, json, out);
            });
            Ok(())
        }
        Value::Row(r) => {
            let mut entries: Vec<_> = r.iter().collect();
            entries.sort_by_key(|(k, _)| *k);
            write_seq(out, "map[", "]", entries.into_iter(), |(k, v), out| {
                out.push_str(k);
                out.push(':');
                write_value(v, json, out);
            });
            Ok(())
        }
        Value::Any(_) => out.write_str("<opaque>"),
        Value::Error(e) => out.write_str(&e.message),
    };
}

fn write_seq<T>(out: &mut String, open: &str, close: &str, it: impl Iterator<Item = T>, f: impl Fn(T, &mut String)) {
    out.push_str(open);
    for (i, v) in it.enumerate() {
        if i > 0 {
            out.push(' ');
        }
        f(v, out);
    }
    out.push_str(close);
}

fn write_time(t: NaiveDateTime, out: &mut String) -> std::fmt::Result {
    write!(out, "{}", t.format("%Y-%m-%d %H:%M:%S"))?;
    if t.nanosecond() != 0 {
        let frac = format!("{:09}", t.nanosecond());
        write!(out, ".{}", frac.trim_end_matches('0'))?;
    }
    out.write_str(" +0000 UTC")
}

fn write_date(d: NaiveDate, out: &mut String) -> std::fmt::Result {
    write!(out, "{} 00:00:00 +0000 UTC", d.format("%Y-%m-%d"))
}

/// A float64 with `%v`: the shortest exact digits, in exponent form below
/// 1e-4 and from 1e+06 on.
pub fn format_float(f: f64) -> String {
    if f.is_nan() {
        return "NaN".into();
    }
    if f.is_infinite() {
        return if f > 0.0 { "+Inf".into() } else { "-Inf".into() };
    }
    let sci = format!("{f:e}");
    let (mantissa, exp) = sci.split_once('e').unwrap_or((&sci, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    if f == 0.0 || (-4..6).contains(&exp) {
        return format!("{f}");
    }
    let sign = if exp < 0 { '-' } else { '+' };
    format!("{mantissa}e{sign}{:02}", exp.abs())
}

/// `strconv.ParseFloat(s, 64)`; `None` on a syntax or range error.
pub fn parse_float(s: &str) -> Option<f64> {
    let (negative, body) = match s.as_bytes().first()? {
        b'-' => (true, &s[1..]),
        b'+' => (false, &s[1..]),
        _ => (false, s),
    };
    if body.starts_with(['+', '-']) {
        return None;
    }
    let signed = |f: f64| if negative { -f } else { f };
    if body.eq_ignore_ascii_case("inf") || body.eq_ignore_ascii_case("infinity") {
        return Some(signed(f64::INFINITY));
    }
    if s.eq_ignore_ascii_case("nan") {
        return Some(f64::NAN);
    }
    let hex = body.len() > 2 && body.as_bytes()[0] == b'0' && body.as_bytes()[1] | 0x20 == b'x';
    if !hex && !body.bytes().all(|c| c.is_ascii_digit() || matches!(c, b'.' | b'e' | b'E' | b'+' | b'-' | b'_')) {
        return None;
    }
    let cleaned;
    let digits = if body.contains('_') {
        if !underscores_ok(body, hex) {
            return None;
        }
        cleaned = body.replace('_', "");
        &cleaned
    } else {
        body
    };
    let f = if hex { parse_hex(&digits[2..])? } else { digits.parse::<f64>().ok()? };
    // Overflow is an error, not infinity.
    f.is_finite().then(|| signed(f))
}

/// Underscores may only separate digits (or follow the base prefix).
fn underscores_ok(body: &str, hex: bool) -> bool {
    let b = body.as_bytes();
    let is_digit = |c: u8| if hex { c.is_ascii_hexdigit() } else { c.is_ascii_digit() };
    b.iter().enumerate().filter(|(_, c)| **c == b'_').all(|(i, _)| {
        let before = i > 0 && (is_digit(b[i - 1]) || (hex && i == 2));
        before && b.get(i + 1).is_some_and(|c| is_digit(*c))
    })
}

/// The part of a hexadecimal float after `0x`; the `p` exponent is required.
fn parse_hex(s: &str) -> Option<f64> {
    let (mantissa, exp) = s.split_once(['p', 'P'])?;
    let mut exp: i64 = exp.parse::<i32>().ok()?.into();
    let (int, frac) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    if int.is_empty() && frac.is_empty() {
        return None;
    }
    let mut m: u64 = 0;
    let mut sticky = false;
    for (c, fractional) in int.bytes().map(|c| (c, false)).chain(frac.bytes().map(|c| (c, true))) {
        let d = u64::from((c as char).to_digit(16)?);
        if m >> 58 == 0 {
            m = m << 4 | d;
            exp -= if fractional { 4 } else { 0 };
        } else {
            sticky |= d != 0;
            exp += if fractional { 0 } else { 4 };
        }
    }
    if m == 0 {
        return Some(0.0);
    }
    // Rounds once: the u64 to f64 conversion is to nearest even and the
    // sticky bit keeps a tail beyond 60 bits from looking like a tie.
    let f = (m | u64::from(sticky)) as f64;
    // Scale in steps so the factor itself stays finite.
    let mut e = exp.clamp(-2200, 2200);
    let mut f = f;
    while e != 0 {
        let step = e.clamp(-1000, 1000);
        f *= 2f64.powi(step as i32);
        e -= step;
    }
    Some(f)
}

/// `strconv.Quote`.
pub fn quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        let _ = match c {
            '"' => out.write_str("\\\""),
            '\\' => out.write_str("\\\\"),
            '\x07' => out.write_str("\\a"),
            '\x08' => out.write_str("\\b"),
            '\x0c' => out.write_str("\\f"),
            '\n' => out.write_str("\\n"),
            '\r' => out.write_str("\\r"),
            '\t' => out.write_str("\\t"),
            '\x0b' => out.write_str("\\v"),
            c if c < ' ' || c == '\x7f' => write!(out, "\\x{:02x}", c as u32),
            c if c.is_ascii() || is_print(c) => out.write_char(c),
            c if (c as u32) < 0x10000 => write!(out, "\\u{:04x}", c as u32),
            c => write!(out, "\\U{:08x}", c as u32),
        };
    }
    out.push('"');
    out
}

/// `strconv.IsPrint` for a non-ASCII character.
fn is_print(c: char) -> bool {
    // Rust escapes the same categories, plus combining marks, which Go
    // prints. Those are mostly alphabetic; the rest is in a few blocks.
    c.escape_debug().len() == 1
        || c.is_alphanumeric()
        || matches!(
            c,
            '\u{300}'..='\u{36f}'
                | '\u{483}'..='\u{489}'
                | '\u{591}'..='\u{5bd}'
                | '\u{610}'..='\u{61a}'
                | '\u{64b}'..='\u{65f}'
                | '\u{e47}'..='\u{e4e}'
                | '\u{1ab0}'..='\u{1abd}'
                | '\u{1dc0}'..='\u{1dff}'
                | '\u{20d0}'..='\u{20f0}'
                | '\u{3099}'..='\u{309a}'
                | '\u{fe00}'..='\u{fe0f}'
                | '\u{fe20}'..='\u{fe2f}'
                | '\u{e0100}'..='\u{e01ef}'
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::value::Map;

    #[test]
    fn floats_print_like_go() {
        for (f, want) in [
            (100000.0, "100000"),
            (5.0, "5"),
            (-2.5, "-2.5"),
            (0.0001, "0.0001"),
            (0.00001, "1e-05"),
            (1.5e-7, "1.5e-07"),
            (1e6, "1e+06"),
            (123456789.0, "1.23456789e+08"),
            (3e9, "3e+09"),
            (1e21, "1e+21"),
            (1e100, "1e+100"),
            (0.0, "0"),
            (f64::INFINITY, "+Inf"),
        ] {
            assert_eq!(format_float(f), want);
        }
    }

    #[test]
    fn parse_float_accepts_what_go_accepts() {
        for (s, want) in [
            ("1_000", Some(1000.0)),
            ("1_23.50_0_0e+1_2", Some(1.235e14)),
            ("_1", None),
            ("1_", None),
            ("1__0", None),
            ("0x1p-2", Some(0.25)),
            ("0x_1p4", Some(16.0)),
            ("0x1.8p1", Some(3.0)),
            ("0x1", None),
            ("1.", Some(1.0)),
            (".5", Some(0.5)),
            (".", None),
            ("+5", Some(5.0)),
            ("infinity", Some(f64::INFINITY)),
            ("-INF", Some(f64::NEG_INFINITY)),
            ("1e400", None),
            ("1e-400", Some(0.0)),
            (" 1", None),
            ("-nan", None),
            ("0b1", None),
            ("1e", None),
            ("i", None),
            ("", None),
            ("--1", None),
            ("+-1", None),
        ] {
            assert_eq!(parse_float(s), want, "{s:?}");
        }
        assert!(parse_float("NaN").is_some_and(f64::is_nan));
    }

    #[test]
    fn values_print_like_go() {
        let m = Map::from_iter([
            ("b".into(), Value::Float(1.0)),
            ("a".into(), Value::list(vec!["x".into(), Value::Null, true.into()])),
        ]);
        assert_eq!(format_value(&Value::map(m)), "map[a:[x <nil> true] b:1]");
        let t = NaiveDate::from_ymd_opt(2024, 1, 2).and_then(|d| d.and_hms_milli_opt(3, 4, 5, 123)).unwrap();
        assert_eq!(format_value(&t.into()), "2024-01-02 03:04:05.123 +0000 UTC");
        assert_eq!(format_value(&Value::Bytes(b"hi"[..].into())), "[104 105]");
        assert_eq!(format_value(&Value::Int(3_000_000_000)), "3000000000");
        assert_eq!(format_json_value(&Value::Int(3_000_000_000)), "3e+09");
    }

    #[test]
    fn quote_matches_strconv() {
        assert_eq!(
            quote("a\u{301}\u{a0}é\x01\x7f\n\"\\\u{200b}😀\u{e000}\u{e0001}"),
            "\"a\u{301}\\u00a0é\\x01\\x7f\\n\\\"\\\\\\u200b😀\\ue000\\U000e0001\""
        );
    }
}
