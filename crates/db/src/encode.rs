//! Statement arguments and statement text.

use std::borrow::Cow;
use std::fmt::Write as _;
use std::time::Duration;

use chrono::{Datelike, NaiveDateTime, NaiveTime, TimeDelta, Timelike};
use gqlgate_graphql::value::Value;
use mysql_async::Value as Raw;

use crate::DbError;
use crate::options::{TimeZone, zero_time};

/// Converts arguments for binding. Times are sent as text, which the server
/// converts to whatever the other operand is.
pub(crate) fn encode(args: &[Value], loc: TimeZone, truncate: Duration) -> Result<Vec<Raw>, DbError> {
    let unsupported = |i: usize, what: &str| {
        Err(DbError::Other(format!("sql: converting argument ${} type: unsupported type {what}", i + 1)))
    };
    let mut out = Vec::with_capacity(args.len());
    for (i, arg) in args.iter().enumerate() {
        out.push(match arg {
            Value::Null => Raw::NULL,
            Value::Bool(b) => Raw::Int((*b).into()),
            Value::Int(n) => Raw::Int(*n),
            Value::UInt(n) => Raw::UInt(*n),
            Value::Float(f) => Raw::Double(*f),
            Value::Str(s) => Raw::Bytes(s.as_bytes().to_vec()),
            Value::Bytes(b) => Raw::Bytes(b.to_vec()),
            Value::DateTime(t) => Raw::Bytes(time_text(*t, loc, truncate)?.into_bytes()),
            Value::Date(d) => {
                Raw::Bytes(time_text(d.and_time(NaiveTime::MIN), TimeZone::Utc, Duration::ZERO)?.into_bytes())
            }
            Value::List(_) => return unsupported(i, "list"),
            Value::Map(_) => return unsupported(i, "map"),
            Value::Row(_) => return unsupported(i, "row"),
            Value::Any(_) => return unsupported(i, "opaque value"),
            Value::Error(_) => return unsupported(i, "error"),
        });
    }
    Ok(out)
}

/// `YYYY-MM-DD[ HH:MM:SS[.fraction]]`, without a midnight clock and without
/// trailing zeros; the zero time as the zero date.
fn time_text(utc: NaiveDateTime, loc: TimeZone, truncate: Duration) -> Result<String, DbError> {
    if utc == zero_time() {
        return Ok("0000-00-00".to_owned());
    }
    let mut t = loc.to_wall(utc);
    if !truncate.is_zero() {
        let since = utc.signed_duration_since(zero_time());
        let nanos = i128::from(since.num_seconds()) * 1_000_000_000 + i128::from(since.subsec_nanos());
        let excess = nanos.rem_euclid(i128::try_from(truncate.as_nanos()).unwrap_or(1));
        let back = TimeDelta::new(
            i64::try_from(excess / 1_000_000_000).unwrap_or(0),
            u32::try_from(excess % 1_000_000_000).unwrap_or(0),
        );
        t = back.and_then(|b| t.checked_sub_signed(b)).unwrap_or(t);
    }
    if !(1..=9999).contains(&t.year()) {
        return Err(DbError::Other(format!("year is not in the range [1, 9999]: {}", t.year())));
    }
    let mut text = t.format("%Y-%m-%d").to_string();
    if t.time() != NaiveTime::MIN {
        // Writing to a String cannot fail.
        let _ = write!(text, " {:02}:{:02}:{:02}", t.hour(), t.minute(), t.second());
        let nanos = t.nanosecond() % 1_000_000_000;
        if nanos != 0 {
            let _ = write!(text, ".{nanos:09}");
            text.truncate(text.trim_end_matches('0').len());
        }
    }
    Ok(text)
}

/// Whether the text could hold more than one statement. A ';' inside a
/// literal counts too; the answer only picks the protocol, and preparing a
/// statement (which refuses several at once) works for both.
pub(crate) fn maybe_multiple(sql: &str) -> bool {
    sql.trim_end_matches(|c: char| c == ';' || c.is_whitespace()).contains(';')
}

/// Guards statement text against the driver, which replaces `:name` by a
/// placeholder before preparing, and whose scanner skips the character after
/// a `-` or `/`, so that it misses the start of a literal there (`a-':x'`).
/// SQL has no `:name`, so a real one gets a space to reach the server and be
/// rejected there; such literals are set apart from the operator (nothing
/// else is, `1e-5` is one token), and comments dropped. Text without `:name`
/// anywhere is left alone.
pub(crate) fn guard_names(sql: &str) -> Cow<'_, str> {
    let b = sql.as_bytes();
    let name_start = |c: Option<&u8>| matches!(c, Some(b'a'..=b'z' | b'_'));
    if !b.iter().enumerate().any(|(i, c)| *c == b':' && name_start(b.get(i + 1))) {
        return Cow::Borrowed(sql);
    }
    // Every cut below is next to an ASCII byte, so slices stay valid UTF-8.
    let mut out = String::with_capacity(sql.len() + 16);
    let mut from = 0;
    let mut i = 0;
    while let Some(&c) = b.get(i) {
        let next = b.get(i + 1);
        match c {
            b'\'' | b'"' | b'`' => i = quoted_end(b, i),
            b'#' => {
                push(&mut out, sql, from, i);
                i = line_end(b, i);
                from = i;
            }
            b'-' if next == Some(&b'-')
                && b.get(i + 2).is_none_or(|c| c.is_ascii_whitespace() || c.is_ascii_control()) =>
            {
                push(&mut out, sql, from, i);
                i = line_end(b, i);
                from = i;
            }
            b'/' if next == Some(&b'*') && !matches!(b.get(i + 2), Some(b'!' | b'+' | b'T' | b'M')) => {
                push(&mut out, sql, from, i);
                i = comment_end(b, i);
                from = i;
            }
            // A hint or version comment is code: keep its opening intact.
            b'/' if next == Some(&b'*') => i += 3,
            b'-' | b'/' if matches!(next, Some(b'\'' | b'"' | b'`' | b'-' | b'/' | b'#')) => {
                i += 1;
                push(&mut out, sql, from, i);
                from = i;
            }
            b':' if name_start(next) => {
                i += 1;
                push(&mut out, sql, from, i);
                from = i;
            }
            _ => i += 1,
        }
    }
    out.push_str(sql.get(from..).unwrap_or_default());
    Cow::Owned(out)
}

/// Appends `sql[from..to]` and a separating space.
fn push(out: &mut String, sql: &str, from: usize, to: usize) {
    out.push_str(sql.get(from..to).unwrap_or_default());
    out.push(' ');
}

/// The index after the quoted token starting at `at`. A doubled quote ends
/// one token and starts the next, which comes to the same.
fn quoted_end(b: &[u8], at: usize) -> usize {
    let quote = b[at];
    let mut i = at + 1;
    while let Some(&c) = b.get(i) {
        i += 1;
        if c == quote {
            return i;
        }
        if c == b'\\' && quote != b'`' {
            i += 1;
        }
    }
    b.len()
}

fn line_end(b: &[u8], at: usize) -> usize {
    b[at..].iter().position(|c| *c == b'\n').map_or(b.len(), |n| at + n)
}

fn comment_end(b: &[u8], at: usize) -> usize {
    b.get(at + 2..).and_then(|rest| rest.windows(2).position(|w| w == b"*/")).map_or(b.len(), |n| at + n + 4)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(t: &str, loc: TimeZone, truncate: Duration) -> Result<String, String> {
        time_text(t.parse().unwrap(), loc, truncate).map_err(|e| e.to_string())
    }

    #[test]
    fn times() {
        for (t, want) in [
            ("2024-01-02T03:04:05.000006", "2024-01-02 03:04:05.000006"),
            ("2024-01-02T03:04:05.5", "2024-01-02 03:04:05.5"),
            ("2024-01-02T03:04:50", "2024-01-02 03:04:50"),
            ("2024-01-02T00:00:00", "2024-01-02"),
            ("2024-01-02T00:00:00.1", "2024-01-02 00:00:00.1"),
            ("0033-01-02T00:00:00", "0033-01-02"),
            ("0001-01-01T00:00:00", "0000-00-00"),
        ] {
            assert_eq!(text(t, TimeZone::Utc, Duration::ZERO).unwrap(), want);
        }
        let err = text("0000-05-05T00:00:00", TimeZone::Utc, Duration::ZERO).unwrap_err();
        assert_eq!(err, "year is not in the range [1, 9999]: 0");
        let berlin = TimeZone::Named(chrono_tz::Europe::Berlin);
        assert_eq!(text("2024-07-01T22:00:00", berlin, Duration::ZERO).unwrap(), "2024-07-02");
        assert_eq!(
            text("2024-01-02T03:04:05.678912", TimeZone::Utc, Duration::from_millis(1)).unwrap(),
            "2024-01-02 03:04:05.678"
        );
        assert_eq!(
            text("2024-01-02T03:59:05", TimeZone::Utc, Duration::from_secs(3600)).unwrap(),
            "2024-01-02 03:00:00"
        );
    }

    #[test]
    fn unsupported_arguments() {
        for (value, what) in
            [(Value::list(vec![]), "list"), (Value::map(Default::default()), "map"), (Value::any(1), "opaque value")]
        {
            let err = encode(&[Value::Null, value], TimeZone::Utc, Duration::ZERO).unwrap_err();
            assert_eq!(err.to_string(), format!("sql: converting argument $2 type: unsupported type {what}"));
        }
    }

    #[test]
    fn several_statements() {
        for (sql, want) in
            [("SELECT 1", false), ("SELECT 1 ; \n", false), ("SELECT 1; SELECT 2", true), ("SELECT ';'", true)]
        {
            assert_eq!(maybe_multiple(sql), want, "{sql}");
        }
    }

    #[test]
    fn names() {
        for (sql, want) in [
            ("SELECT ?, a--b", None),
            ("SELECT ':X', ?", None),
            ("SELECT x-':a', ?", Some("SELECT x- ':a', ?")),
            ("SELECT x--':a'", Some("SELECT x- - ':a'")),
            ("SELECT j->'$.a:b', j->>'$.x'", Some("SELECT j->'$.a:b', j->>'$.x'")),
            ("SELECT :a, ?", Some("SELECT : a, ?")),
            ("SELECT ?*1e-5, 2.E-3/4, -?, ':a'", Some("SELECT ?*1e-5, 2.E-3/4, -?, ':a'")),
            ("SELECT x-`a:b`/-\":c\"", Some("SELECT x- `a:b`/ - \":c\"")),
            ("SELECT ?/':a''-:b', \"\\\":c\"", Some("SELECT ?/ ':a''-:b', \"\\\":c\"")),
            ("SELECT 1 -- it's :a\n, `x:y`-- z", Some("SELECT 1  \n, `x:y` ")),
            ("SELECT /* 'é:a */ 'é:b'# :c", Some("SELECT   'é:b' ")),
            ("SELECT /*+ MAX_EXECUTION_TIME(1) */':a'", Some("SELECT /*+ MAX_EXECUTION_TIME(1) */ ':a'")),
            ("SELECT /**/ ':a' /* x", Some("SELECT   ':a'  ")),
            ("SELECT ':a", Some("SELECT ':a")),
        ] {
            assert_eq!(guard_names(sql), want.unwrap_or(sql), "{sql}");
            assert_eq!(matches!(guard_names(sql), Cow::Borrowed(_)), want.is_none(), "{sql}");
        }
    }
}
