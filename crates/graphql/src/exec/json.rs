//! JSON in and out, compatible with Go's encoding/json.

use std::sync::Arc;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use chrono::{Datelike, NaiveDate, NaiveDateTime, Timelike};

use crate::error::{GqlError, PathSegment};
use crate::value::{Map, Value};

/// How deeply arrays and objects may nest in [`parse_json`]. Far above what
/// TiDB stores (100), and low enough for every recursive walk of the value.
pub const MAX_JSON_DEPTH: usize = 512;

const HEX: &[u8; 16] = b"0123456789abcdef";

/// Appends `v` as JSON: DateTime as RFC 3339 with whole seconds, Date as
/// YYYY-MM-DD, Bytes as base64; opaque and error values as null.
pub fn write_json(v: &Value, out: &mut Vec<u8>) {
    match v {
        Value::Null | Value::Any(_) | Value::Error(_) => out.extend_from_slice(b"null"),
        Value::Bool(true) => out.extend_from_slice(b"true"),
        Value::Bool(false) => out.extend_from_slice(b"false"),
        Value::Int(n) => {
            if *n < 0 {
                out.push(b'-');
            }
            write_uint(n.unsigned_abs(), out);
        }
        Value::UInt(n) => write_uint(*n, out),
        Value::Float(f) => write_json_f64(*f, out),
        Value::Str(s) => write_json_str(s, out),
        Value::Bytes(b) => {
            out.push(b'"');
            out.extend_from_slice(STANDARD.encode(b).as_bytes());
            out.push(b'"');
        }
        Value::DateTime(t) => write_datetime(t, out),
        Value::Date(d) => {
            out.push(b'"');
            write_date(d, out);
            out.push(b'"');
        }
        Value::List(l) => {
            out.push(b'[');
            for (i, v) in l.iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                write_json(v, out);
            }
            out.push(b']');
        }
        Value::Map(m) => write_object(m.iter(), out),
        Value::Row(r) => {
            // Sorted, like the map a Go row is.
            let mut entries: Vec<_> = r.iter().collect();
            entries.sort_by_key(|(k, _)| *k);
            write_object(entries.into_iter(), out);
        }
    }
}

fn write_object<'a>(entries: impl Iterator<Item = (&'a Arc<str>, &'a Value)>, out: &mut Vec<u8>) {
    out.push(b'{');
    for (i, (k, v)) in entries.enumerate() {
        if i > 0 {
            out.push(b',');
        }
        write_json_str(k, out);
        out.push(b':');
        write_json(v, out);
    }
    out.push(b'}');
}

pub fn to_json_string(v: &Value) -> String {
    let mut out = Vec::new();
    write_json(v, &mut out);
    into_string(out)
}

/// The writers only emit UTF-8, so this never replaces anything.
fn into_string(b: Vec<u8>) -> String {
    String::from_utf8(b).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

pub(crate) fn write_uint(mut n: u64, out: &mut Vec<u8>) {
    let mut buf = [0u8; 20];
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    out.extend_from_slice(&buf[i..]);
}

/// The shortest digits that read back exactly, in exponent form below 1e-6
/// and from 1e21 on. NaN and infinities have no JSON form: null.
pub fn write_json_f64(f: f64, out: &mut Vec<u8>) {
    use std::io::Write;
    if !f.is_finite() {
        out.extend_from_slice(b"null");
        return;
    }
    let abs = f.abs();
    if abs < 9e15 && f.trunc() == f && !(f == 0.0 && f.is_sign_negative()) {
        if f < 0.0 {
            out.push(b'-');
        }
        write_uint(abs as u64, out);
        return;
    }
    // Writing to a Vec cannot fail.
    if abs != 0.0 && !(1e-6..1e21).contains(&abs) {
        let s = format!("{f:e}");
        let _ = match s.split_once('e') {
            Some((m, e)) if !e.starts_with('-') => write!(out, "{m}e+{e}"),
            _ => out.write_all(s.as_bytes()),
        };
    } else {
        let _ = write!(out, "{f}");
    }
}

/// Bytes that may need escaping; 0xE2 starts U+2028 and U+2029.
const SPECIAL: [bool; 256] = {
    let mut t = [false; 256];
    let mut i = 0;
    while i < 0x20 {
        t[i] = true;
        i += 1;
    }
    t[b'"' as usize] = true;
    t[b'\\' as usize] = true;
    t[0xE2] = true;
    t
};

/// A quoted, escaped string. `<`, `>` and `&` stay as they are.
pub fn write_json_str(s: &str, out: &mut Vec<u8>) {
    let b = s.as_bytes();
    out.reserve(b.len() + 2);
    out.push(b'"');
    let mut start = 0;
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if !SPECIAL[c as usize] {
            i += 1;
            continue;
        }
        if c == 0xE2 {
            // U+2028 and U+2029 are escaped because JavaScript once broke on them.
            if b.get(i + 1) == Some(&0x80) && matches!(b.get(i + 2), Some(0xA8 | 0xA9)) {
                out.extend_from_slice(&b[start..i]);
                out.extend_from_slice(b"\\u202");
                out.push(HEX[(b[i + 2] & 0xF) as usize]);
                start = i + 3;
            }
            i += 3;
            continue;
        }
        out.extend_from_slice(&b[start..i]);
        match c {
            b'"' => out.extend_from_slice(b"\\\""),
            b'\\' => out.extend_from_slice(b"\\\\"),
            b'\n' => out.extend_from_slice(b"\\n"),
            b'\r' => out.extend_from_slice(b"\\r"),
            b'\t' => out.extend_from_slice(b"\\t"),
            0x08 => out.extend_from_slice(b"\\b"),
            0x0C => out.extend_from_slice(b"\\f"),
            _ => {
                out.extend_from_slice(b"\\u00");
                out.push(HEX[(c >> 4) as usize]);
                out.push(HEX[(c & 0xF) as usize]);
            }
        }
        i += 1;
        start = i;
    }
    out.extend_from_slice(&b[start..]);
    out.push(b'"');
}

fn two(n: u32, out: &mut Vec<u8>) {
    out.push(b'0' + (n / 10 % 10) as u8);
    out.push(b'0' + (n % 10) as u8);
}

fn write_date(d: &NaiveDate, out: &mut Vec<u8>) {
    let y = d.year();
    if y < 0 {
        out.push(b'-');
    }
    let y = y.unsigned_abs();
    if y >= 10_000 {
        write_uint(u64::from(y), out);
    } else {
        two(y / 100, out);
        two(y % 100, out);
    }
    out.push(b'-');
    two(d.month(), out);
    out.push(b'-');
    two(d.day(), out);
}

fn write_datetime(t: &NaiveDateTime, out: &mut Vec<u8>) {
    out.push(b'"');
    write_date(&t.date(), out);
    out.push(b'T');
    two(t.hour(), out);
    out.push(b':');
    two(t.minute(), out);
    out.push(b':');
    two(t.second(), out);
    out.extend_from_slice(b"Z\"");
}

/// Appends the errors as a JSON array, the way a response carries them.
pub fn write_errors(errors: &[GqlError], out: &mut Vec<u8>) {
    out.push(b'[');
    for (i, e) in errors.iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        write_error(e, out);
    }
    out.push(b']');
}

fn write_error(e: &GqlError, out: &mut Vec<u8>) {
    out.extend_from_slice(b"{\"message\":");
    write_json_str(&e.message, out);
    out.extend_from_slice(b",\"locations\":[");
    for (i, l) in e.locations.iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        out.extend_from_slice(b"{\"line\":");
        write_uint(l.line.into(), out);
        out.extend_from_slice(b",\"column\":");
        write_uint(l.column.into(), out);
        out.push(b'}');
    }
    out.push(b']');
    if let Some(path) = e.path.as_deref().filter(|p| !p.is_empty()) {
        out.extend_from_slice(b",\"path\":[");
        for (i, p) in path.iter().enumerate() {
            if i > 0 {
                out.push(b',');
            }
            match p {
                PathSegment::Key(k) => write_json_str(k, out),
                PathSegment::Index(n) => write_uint(*n as u64, out),
            }
        }
        out.push(b']');
    }
    if let Some(ext) = e.extensions.as_deref().filter(|m| !m.is_empty()) {
        out.extend_from_slice(b",\"extensions\":");
        write_object(ext.iter(), out);
    }
    out.push(b'}');
}

/// Parses one JSON document. Integers stay exact (`Int`/`UInt`), every other
/// number is a `Float`; the last of duplicate keys wins. The error texts are
/// those of Go's encoding/json.
pub fn parse_json(input: &[u8]) -> Result<Value, String> {
    let mut p = Parser { b: input, i: 0 };
    p.skip_ws();
    let v = p.value(0)?;
    p.skip_ws();
    if p.i < p.b.len() {
        return Err(p.invalid("after top-level value"));
    }
    Ok(v)
}

const UNEXPECTED_END: &str = "unexpected end of JSON input";

struct Parser<'a> {
    b: &'a [u8],
    i: usize,
}

impl Parser<'_> {
    fn peek(&self) -> Option<u8> {
        self.b.get(self.i).copied()
    }

    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\r' | b'\n')) {
            self.i += 1;
        }
    }

    /// The error for the byte at the cursor.
    fn invalid(&self, context: &str) -> String {
        match self.peek() {
            Some(c) => invalid_char(c, context),
            None => UNEXPECTED_END.into(),
        }
    }
    /// Go probes the end of input with a space, which these states reject.
    fn invalid_or_space(&self, context: &str) -> String {
        invalid_char(self.peek().unwrap_or(b' '), context)
    }

    fn value(&mut self, depth: usize) -> Result<Value, String> {
        match self.peek() {
            Some(b'"') => Ok(Value::Str(self.string()?)),
            Some(b'{') => self.object(depth + 1),
            Some(b'[') => self.array(depth + 1),
            Some(b't') => self.literal("true", Value::Bool(true)),
            Some(b'f') => self.literal("false", Value::Bool(false)),
            Some(b'n') => self.literal("null", Value::Null),
            Some(b'-' | b'0'..=b'9') => self.number(),
            _ => Err(self.invalid("looking for beginning of value")),
        }
    }

    fn literal(&mut self, word: &str, v: Value) -> Result<Value, String> {
        for c in word.bytes() {
            if self.peek() != Some(c) {
                return Err(self.invalid_or_space(&format!("in literal {word} (expecting '{}')", c as char)));
            }
            self.i += 1;
        }
        Ok(v)
    }

    fn array(&mut self, depth: usize) -> Result<Value, String> {
        if depth > MAX_JSON_DEPTH {
            return Err("exceeded max depth".into());
        }
        self.i += 1;
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.i += 1;
            return Ok(Value::list(items));
        }
        loop {
            self.skip_ws();
            items.push(self.value(depth)?);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.i += 1,
                Some(b']') => {
                    self.i += 1;
                    return Ok(Value::list(items));
                }
                _ => return Err(self.invalid("after array element")),
            }
        }
    }

    fn object(&mut self, depth: usize) -> Result<Value, String> {
        if depth > MAX_JSON_DEPTH {
            return Err("exceeded max depth".into());
        }
        self.i += 1;
        let mut map = Map::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.i += 1;
            return Ok(Value::map(map));
        }
        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                return Err(self.invalid("looking for beginning of object key string"));
            }
            let key = self.string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err(self.invalid("after object key"));
            }
            self.i += 1;
            self.skip_ws();
            let v = self.value(depth)?;
            map.insert(key, v);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.i += 1,
                Some(b'}') => {
                    self.i += 1;
                    return Ok(Value::map(map));
                }
                _ => return Err(self.invalid("after object key:value pair")),
            }
        }
    }

    fn digits(&mut self) {
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.i += 1;
        }
    }

    fn number(&mut self) -> Result<Value, String> {
        let start = self.i;
        if self.peek() == Some(b'-') {
            self.i += 1;
        }
        match self.peek() {
            Some(b'0') => self.i += 1,
            Some(b'1'..=b'9') => self.digits(),
            _ => return Err(self.invalid_or_space("in numeric literal")),
        }
        let mut integer = true;
        if self.peek() == Some(b'.') {
            integer = false;
            self.i += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(self.invalid_or_space("after decimal point in numeric literal"));
            }
            self.digits();
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            integer = false;
            self.i += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.i += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(self.invalid_or_space("in exponent of numeric literal"));
            }
            self.digits();
        }
        let text = std::str::from_utf8(&self.b[start..self.i]).unwrap_or_default();
        if integer && text != "-0" {
            if let Ok(n) = text.parse::<i64>() {
                return Ok(Value::Int(n));
            }
            if let Ok(n) = text.parse::<u64>() {
                return Ok(Value::UInt(n));
            }
        }
        match text.parse::<f64>() {
            Ok(f) if f.is_finite() => Ok(Value::Float(f)),
            _ => Err(format!("json: cannot unmarshal number {text} into Go value of type float64")),
        }
    }

    /// A string starting at the cursor. Invalid UTF-8 and lone surrogates
    /// become U+FFFD.
    fn string(&mut self) -> Result<Arc<str>, String> {
        self.i += 1;
        let start = self.i;
        self.plain();
        if self.peek() == Some(b'"') {
            let s = String::from_utf8_lossy(&self.b[start..self.i]);
            self.i += 1;
            return Ok(s.as_ref().into());
        }
        let mut buf = self.b[start..self.i].to_vec();
        loop {
            match self.peek() {
                Some(b'"') => {
                    self.i += 1;
                    return Ok(String::from_utf8_lossy(&buf).as_ref().into());
                }
                Some(b'\\') => {
                    self.i += 1;
                    self.escape(&mut buf)?;
                }
                _ => return Err(self.invalid("in string literal")),
            }
            let from = self.i;
            self.plain();
            buf.extend_from_slice(&self.b[from..self.i]);
        }
    }

    /// Skips to the next quote, backslash or control character.
    fn plain(&mut self) {
        while self.peek().is_some_and(|c| c >= 0x20 && c != b'"' && c != b'\\') {
            self.i += 1;
        }
    }

    fn escape(&mut self, buf: &mut Vec<u8>) -> Result<(), String> {
        let c = match self.peek() {
            Some(c @ (b'"' | b'\\' | b'/')) => c,
            Some(b'b') => 0x08,
            Some(b'f') => 0x0C,
            Some(b'n') => b'\n',
            Some(b'r') => b'\r',
            Some(b't') => b'\t',
            Some(b'u') => {
                self.i += 1;
                let mut unit = self.hex4()?;
                if (0xD800..0xDC00).contains(&unit) && self.b[self.i..].starts_with(b"\\u") {
                    let back = self.i;
                    self.i += 2;
                    let low = self.hex4()?;
                    if (0xDC00..0xE000).contains(&low) {
                        unit = 0x10000 + ((unit - 0xD800) << 10) + (low - 0xDC00);
                    } else {
                        // Not a pair: the second escape stands for itself.
                        self.i = back;
                    }
                }
                let c = char::from_u32(unit).unwrap_or(char::REPLACEMENT_CHARACTER);
                buf.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
                return Ok(());
            }
            _ => return Err(self.invalid_or_space("in string escape code")),
        };
        buf.push(c);
        self.i += 1;
        Ok(())
    }

    fn hex4(&mut self) -> Result<u32, String> {
        let mut n = 0;
        for _ in 0..4 {
            match self.peek().and_then(|c| (c as char).to_digit(16)) {
                Some(d) => n = n << 4 | d,
                None => return Err(self.invalid_or_space("in \\u hexadecimal character escape")),
            }
            self.i += 1;
        }
        Ok(n)
    }
}

/// Go names the offending byte (not character) in quotes.
fn invalid_char(c: u8, context: &str) -> String {
    let shown = match c {
        b'\'' => "\\'".to_string(),
        b'"' => "\"".to_string(),
        c => {
            let q = crate::gofmt::quote(&char::from(c).to_string());
            q[1..q.len() - 1].to_string()
        }
    };
    format!("invalid character '{shown}' {context}")
}

#[cfg(test)]
#[path = "json_tests.rs"]
mod tests;
