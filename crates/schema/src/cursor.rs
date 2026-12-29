//! Cursor pagination uses the KEYSET (seek) method on the clustered primary
//! key: each page is `WHERE <filter> AND (pk...) > (cursor...) ORDER BY pk
//! LIMIT n`. Because TiDB stores rows in clustered-key order, this is a range
//! scan with no sort and no offset scan, O(page) regardless of how deep the
//! client has paged.
//!
//! The cursor carries the key values of the last row of the previous page (as
//! strings, so large BIGINT ids stay exact in every JSON parser; raw-byte keys
//! base64-encoded) plus a "shape" hash of the table and filter, so a cursor
//! can't be misapplied to a different query: that is rejected rather than
//! silently mispaging.
//!
//! The tokens are byte-identical to the Go gateway's, so a client can go on
//! paging across a migration. That fixes the JSON form hashed and encoded
//! here ([`go_json`]).

use base64::Engine;
use base64::alphabet::URL_SAFE;
use base64::engine::general_purpose::{GeneralPurpose, NO_PAD, STANDARD, URL_SAFE_NO_PAD};
use chrono::Timelike;
use gqlgate_graphql::exec::{parse_json, write_json};
use gqlgate_graphql::gofmt::format_value;
use gqlgate_graphql::{FieldError, Map, Value};

use crate::errors::CODE_INVALID_CURSOR;
use crate::sql::{Condition, placeholders, quote_ident, quoted_list};

/// Accepts non-zero trailing bits, as Go does.
const LENIENT: GeneralPurpose = GeneralPurpose::new(&URL_SAFE, NO_PAD.with_decode_allow_trailing_bits(true));

/// `v` as Go's encoding/json writes it: like [`write_json`], but with `<`,
/// `>` and `&` escaped and the fraction of timestamps kept.
pub(crate) fn go_json(v: &Value) -> String {
    let mut out = Vec::new();
    write(v, &mut out);
    escape_html(out)
}

/// [`go_json`] of an object.
pub(crate) fn go_json_map(m: &Map) -> String {
    let mut out = Vec::new();
    write_map(m, &mut out);
    escape_html(out)
}

fn escape_html(out: Vec<u8>) -> String {
    let mut text = Vec::with_capacity(out.len());
    for c in out {
        // Outside of strings, JSON has none of these.
        match c {
            b'<' => text.extend_from_slice(b"\\u003c"),
            b'>' => text.extend_from_slice(b"\\u003e"),
            b'&' => text.extend_from_slice(b"\\u0026"),
            c => text.push(c),
        }
    }
    String::from_utf8(text).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

fn write(v: &Value, out: &mut Vec<u8>) {
    match v {
        Value::DateTime(t) if t.nanosecond() != 0 => {
            let fraction = format!("{:09}", t.nanosecond());
            let text = format!("{}.{}Z", t.format("%Y-%m-%dT%H:%M:%S"), fraction.trim_end_matches('0'));
            write_json(&text.into(), out);
        }
        Value::List(items) => {
            out.push(b'[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                write(item, out);
            }
            out.push(b']');
        }
        Value::Map(m) => write_map(m, out),
        v => write_json(v, out),
    }
}

fn write_map(m: &Map, out: &mut Vec<u8>) {
    out.push(b'{');
    for (i, (k, v)) in m.iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        write_json(&Value::Str(k.clone()), out);
        out.push(b':');
        write(v, out);
    }
    out.push(b'}');
}

/// Builds the opaque token from the last row's key values, as [`cursor_key`]
/// renders them.
pub(crate) fn encode_cursor(keys: &[Value], shape: &str) -> String {
    let mut texts = Vec::with_capacity(keys.len());
    // The positions holding raw bytes (a BINARY / VARBINARY key), which JSON
    // strings cannot carry.
    let mut binary = Vec::new();
    for (i, k) in keys.iter().enumerate() {
        match k {
            Value::Bytes(b) => {
                texts.push(STANDARD.encode(b).into());
                binary.push(i.into());
            }
            k => texts.push(cursor_key(k)),
        }
    }
    let mut json = format!("{{\"k\":{}", go_json(&Value::list(texts)));
    if !binary.is_empty() {
        json += &format!(",\"b\":{}", go_json(&Value::list(binary)));
    }
    json += &format!(",\"s\":{}}}", go_json(&shape.into()));
    URL_SAFE_NO_PAD.encode(json)
}

/// Parses a cursor and verifies it belongs to the current query shape,
/// returning the key values to seek after: strings, and bytes for raw-byte
/// keys (bound as bytes, so the comparison stays binary-exact).
pub(crate) fn decode_cursor(cursor: &str, shape: &str, key_len: usize) -> Result<Vec<Value>, FieldError> {
    let invalid = || FieldError::coded(CODE_INVALID_CURSOR, "invalid cursor");
    let token: String = cursor.chars().filter(|c| !matches!(c, '\r' | '\n')).collect();
    let raw = LENIENT.decode(token).map_err(|_| invalid())?;
    let data = parse_json(&raw).map_err(|_| invalid())?;
    if !matches!(data, Value::Map(_)) {
        return Err(invalid());
    }
    let mut keys = match data.key("k") {
        Value::List(keys) if keys.iter().all(|k| matches!(k, Value::Str(_))) => keys.to_vec(),
        Value::Null => Vec::new(),
        _ => return Err(invalid()),
    };
    let binary = match data.key("b") {
        Value::List(positions) => positions.to_vec(),
        Value::Null => Vec::new(),
        _ => return Err(invalid()),
    };
    match data.key("s") {
        Value::Str(s) if **s == *shape => {}
        Value::Str(_) | Value::Null => {
            return Err(FieldError::coded(
                CODE_INVALID_CURSOR,
                "cursor does not match this query's filter; start a fresh page without `after`",
            ));
        }
        _ => return Err(invalid()),
    }
    if keys.len() != key_len {
        return Err(invalid());
    }
    for i in binary {
        let slot = i.as_i64().and_then(|i| usize::try_from(i).ok()).and_then(|i| keys.get_mut(i));
        // A position listed twice is no longer a string the second time.
        let Some((slot, text)) = slot.and_then(|s| s.as_str().map(str::to_owned).map(|t| (s, t))) else {
            return Err(invalid());
        };
        *slot = Value::Bytes(STANDARD.decode(text).map_err(|_| invalid())?.into());
    }
    Ok(keys)
}

/// Hashes the table name and filter, so cursors are scoped to one query.
/// Ordering is always by the key, so it isn't part of the shape.
pub(crate) fn cursor_shape(table: &str, where_: Option<&Map>) -> String {
    let filter = where_.map_or_else(|| "null".to_owned(), go_json_map);
    let json = format!("{{\"t\":{},\"w\":{filter}}}", go_json(&table.into()));
    // 64-bit FNV-1a.
    let hash = json.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3));
    base36(hash)
}

fn base36(mut n: u64) -> String {
    let mut digits = Vec::new();
    loop {
        digits.push(char::from_digit((n % 36) as u32, 36).unwrap_or('0'));
        n /= 36;
        if n == 0 {
            return digits.into_iter().rev().collect();
        }
    }
}

/// Renders a fetched key value for the cursor: raw bytes stay bytes
/// ([`encode_cursor`] carries them losslessly), anything else becomes an exact
/// string.
pub(crate) fn cursor_key(v: &Value) -> Value {
    match v {
        Value::Bytes(_) | Value::Str(_) => v.clone(),
        Value::Null => "".into(),
        v => format_value(v).into(),
    }
}

/// The seek predicate "(pk...) > (?, ...)" that skips everything up to and
/// including the cursor row. Single-column keys use the plain form; composite
/// keys use TiDB's row-value comparison.
pub(crate) fn keyset_condition<S: AsRef<str>>(cols: &[S], vals: Vec<Value>) -> Condition {
    if let [col] = cols {
        return Condition::new(format!("{} > ?", quote_ident(col.as_ref())), vals);
    }
    Condition::new(format!("({}) > ({})", quoted_list(cols), placeholders(cols.len())), vals)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::json_map;

    fn strings(keys: &[&str]) -> Vec<Value> {
        keys.iter().map(|k| Value::from(*k)).collect()
    }

    #[test]
    fn tokens_are_byte_identical_to_go() {
        let filter = r#"{"title": {"_like": "<a> & \u2028é"},
            "_or": [{"id": {"_in": [1, 2]}}, {"id": {"_is_null": true}}]}"#;
        for (table, where_, shape) in [
            ("posts", None, "2cfaubqzwwwe4"),
            ("posts", Some(filter), "2vi4u0zdtz03e"),
            ("t", Some(r#"{"x": {"_gt": 0.5}}"#), "h1mf3ysh3y2h"),
            ("t", Some(r#"{"x": {"_eq": 1e21}, "y": {"_eq": 1e-7}}"#), "53u8fovpu307"),
        ] {
            assert_eq!(cursor_shape(table, where_.map(json_map).as_ref()), shape, "{table} {where_:?}");
        }
        for (keys, shape, token) in [
            (strings(&["42"]), "2cfaubqzwwwe4", "eyJrIjpbIjQyIl0sInMiOiIyY2ZhdWJxend3d2U0In0"),
            (strings(&["7", "ab<c"]), "2vi4u0zdtz03e", "eyJrIjpbIjciLCJhYlx1MDAzY2MiXSwicyI6IjJ2aTR1MHpkdHowM2UifQ"),
            (
                vec![Value::Bytes([0x9f, 0x3a, 1, 0xff].as_slice().into()), "7".into()],
                "3twnc281u7xc0",
                "eyJrIjpbIm56b0Ivdz09IiwiNyJdLCJiIjpbMF0sInMiOiIzdHduYzI4MXU3eGMwIn0",
            ),
        ] {
            assert_eq!(encode_cursor(&keys, shape), token);
            assert_eq!(decode_cursor(token, shape, keys.len()).expect("own cursor"), keys);
        }
    }

    #[test]
    fn a_cursor_belongs_to_one_table_and_filter() {
        let plain = cursor_shape("posts", None);
        let cursor = encode_cursor(&strings(&["5"]), &plain);
        for shape in [cursor_shape("users", None), cursor_shape("posts", Some(&json_map(r#"{"a": 1}"#)))] {
            let err = decode_cursor(&cursor, &shape, 1).unwrap_err();
            assert_eq!(err.message, "cursor does not match this query's filter; start a fresh page without `after`");
        }
        // An empty filter is not the same request as none.
        assert_ne!(cursor_shape("posts", Some(&Map::new())), plain);
    }

    #[test]
    fn damaged_cursors_are_rejected() {
        let token = |json: &str| URL_SAFE_NO_PAD.encode(json);
        let two = encode_cursor(&strings(&["1", "2"]), "s");
        for (cursor, what) in [
            ("!!not-base64!!".to_owned(), "no base64"),
            (token("[1]"), "no object"),
            (token("{"), "no JSON"),
            (two, "wrong number of keys"),
            (token(r#"{"s":"s"}"#), "no keys"),
            (token(r#"{"k":[1],"s":"s"}"#), "a key that is no string"),
            (token(r#"{"k":["x"],"b":[3],"s":"s"}"#), "binary position out of range"),
            (token(r#"{"k":["x"],"b":[-1],"s":"s"}"#), "negative binary position"),
            (token(r#"{"k":["*"],"b":[0],"s":"s"}"#), "binary key that is no base64"),
        ] {
            assert_eq!(decode_cursor(&cursor, "s", 1).expect_err(what).message, "invalid cursor", "{what}");
        }
    }

    #[test]
    fn key_values_stay_exact() {
        assert_eq!(cursor_key(&Value::Int(9_007_199_254_740_993)), "9007199254740993".into());
        assert_eq!(cursor_key(&"abc".into()), "abc".into());
        let raw = Value::Bytes(b"uid-7".as_slice().into());
        assert_eq!(cursor_key(&raw), raw);
        // Binary keys come back as bytes even when they are valid text.
        let cursor = encode_cursor(&[cursor_key(&raw)], "s");
        assert_eq!(decode_cursor(&cursor, "s", 1).expect("own cursor"), [raw]);
    }

    #[test]
    fn seek_predicates() {
        let c = keyset_condition(&["id"], strings(&["7"]));
        assert_eq!((c.sql.as_str(), c.args), ("`id` > ?", strings(&["7"])));
        let c = keyset_condition(&["a", "b"], strings(&["1", "2"]));
        assert_eq!((c.sql.as_str(), c.args), ("(`a`, `b`) > (?, ?)", strings(&["1", "2"])));
    }
}
