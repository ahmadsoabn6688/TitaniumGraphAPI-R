//! Input decoding: byte order marks, UTF-8 / UTF-16 validation and the
//! characters YAML allows.

use super::SyntaxError;

/// Decodes a document to UTF-8 bytes without a byte order mark.
pub(super) fn decode_input(raw: &[u8]) -> Result<Vec<u8>, SyntaxError> {
    let text = if let Some(rest) = raw.strip_prefix(b"\xff\xfe") {
        decode_utf16(rest, u16::from_le_bytes)?
    } else if let Some(rest) = raw.strip_prefix(b"\xfe\xff") {
        decode_utf16(rest, u16::from_be_bytes)?
    } else {
        decode_utf8(raw.strip_prefix(b"\xef\xbb\xbf").unwrap_or(raw))?
    };
    Ok(text.into_bytes())
}

fn error<T>(problem: &str) -> Result<T, SyntaxError> {
    Err(SyntaxError { line: 0, problem: problem.to_owned() })
}

fn check_char(c: char) -> Result<(), SyntaxError> {
    match c {
        '\t' | '\n' | '\r' | ' '..='~' | '\u{85}' | '\u{a0}'..='\u{d7ff}' | '\u{e000}'..='\u{fffd}' | '\u{10000}'.. => {
            Ok(())
        }
        _ => error("control characters are not allowed"),
    }
}

fn decode_utf8(raw: &[u8]) -> Result<String, SyntaxError> {
    let (valid, bad) = match std::str::from_utf8(raw) {
        Ok(text) => (text, None),
        Err(err) => {
            let (valid, bad) = raw.split_at(err.valid_up_to());
            (std::str::from_utf8(valid).unwrap_or_default(), Some(bad))
        }
    };
    valid.chars().try_for_each(check_char)?;
    match bad {
        None => Ok(valid.to_owned()),
        Some(bad) => error(utf8_problem(bad)),
    }
}

/// Names what is wrong with the UTF-8 sequence that starts `bad`.
fn utf8_problem(bad: &[u8]) -> &'static str {
    let lead = bad.first().copied().unwrap_or_default();
    let (width, bits) = match lead {
        0x00..=0x7f => (1, lead),
        0xc0..=0xdf => (2, lead & 0x1f),
        0xe0..=0xef => (3, lead & 0x0f),
        0xf0..=0xf7 => (4, lead & 0x07),
        _ => return "invalid leading UTF-8 octet",
    };
    let Some(trail) = bad.get(1..width) else { return "incomplete UTF-8 octet sequence" };
    if trail.iter().any(|b| b & 0xc0 != 0x80) {
        return "invalid trailing UTF-8 octet";
    }
    let value = trail.iter().fold(u32::from(bits), |v, b| v << 6 | u32::from(b & 0x3f));
    let shortest = [0, 0, 0x80, 0x800, 0x10000];
    if shortest.get(width).is_some_and(|min| value < *min) {
        return "invalid length of a UTF-8 sequence";
    }
    "invalid Unicode character"
}

fn decode_utf16(raw: &[u8], unit: fn([u8; 2]) -> u16) -> Result<String, SyntaxError> {
    let mut units = raw.chunks(2).map(|pair| match pair {
        [a, b] => Some(unit([*a, *b])),
        _ => None,
    });
    let mut out = String::with_capacity(raw.len() / 2);
    while let Some(next) = units.next() {
        let Some(first) = next else { return error("incomplete UTF-16 character") };
        let code = match first {
            0xdc00..=0xdfff => return error("unexpected low surrogate area"),
            0xd800..=0xdbff => {
                let Some(Some(second)) = units.next() else { return error("incomplete UTF-16 surrogate pair") };
                if !(0xdc00..=0xdfff).contains(&second) {
                    return error("expected low surrogate area");
                }
                0x10000 + (u32::from(first & 0x3ff) << 10) + u32::from(second & 0x3ff)
            }
            _ => u32::from(first),
        };
        let Some(c) = char::from_u32(code) else { return error("invalid Unicode character") };
        check_char(c)?;
        out.push(c);
    }
    Ok(out)
}
