use super::*;
use crate::error::{FieldError, Location};
use crate::value::{Row, RowShape};

fn f(v: f64) -> String {
    to_json_string(&Value::Float(v))
}

#[test]
fn floats_are_formatted_like_go() {
    for (v, want) in [
        (5.0, "5"),
        (-5.0, "-5"),
        (0.0, "0"),
        (-0.0, "-0"),
        (0.1, "0.1"),
        (1234.5678, "1234.5678"),
        (1e6, "1000000"),
        (1e20, "100000000000000000000"),
        (1e21, "1e+21"),
        (-1.5e300, "-1.5e+300"),
        (0.000001, "0.000001"),
        (0.0000001, "1e-7"),
        (1.5e-7, "1.5e-7"),
        (1e-10, "1e-10"),
        (9007199254740993.0, "9007199254740992"),
        (f64::MAX, "1.7976931348623157e+308"),
        (f64::NAN, "null"),
        (f64::INFINITY, "null"),
    ] {
        assert_eq!(f(v), want);
    }
}

#[test]
fn values_serialize() {
    let t = NaiveDate::from_ymd_opt(2024, 1, 2).unwrap();
    let row = Row::new(RowShape::new(["b", "a"]), vec![Value::Int(1), Value::Null]);
    for (v, want) in [
        (Value::Null, "null"),
        (true.into(), "true"),
        (Value::Int(i64::MIN), "-9223372036854775808"),
        (Value::Int(0), "0"),
        (Value::UInt(u64::MAX), "18446744073709551615"),
        (Value::Bytes(b"\xff\x00a"[..].into()), "\"/wBh\""),
        (t.into(), "\"2024-01-02\""),
        (t.and_hms_micro_opt(3, 4, 5, 999_999).into(), "\"2024-01-02T03:04:05Z\""),
        (NaiveDate::from_ymd_opt(7, 1, 2).into(), "\"0007-01-02\""),
        (row.into(), r#"{"a":null,"b":1}"#),
        (Value::any(1), "null"),
        (FieldError::new("x").into(), "null"),
        (vec![Value::Int(1), "a".into()].into(), r#"[1,"a"]"#),
        (Value::list(vec![]), "[]"),
        (Value::map(Map::new()), "{}"),
    ] {
        assert_eq!(to_json_string(&v), want);
    }
}

#[test]
fn strings_are_escaped_like_go_without_html_escaping() {
    let s = "\u{8}\u{c}\n\r\t\u{1}\u{7f}<>&\u{2028}\u{2029}é€\"\\/\u{1f}";
    assert_eq!(to_json_string(&s.into()), "\"\\b\\f\\n\\r\\t\\u0001\u{7f}<>&\\u2028\\u2029é€\\\"\\\\/\\u001f\"");
}

#[test]
fn errors_serialize_like_go() {
    let mut out = Vec::new();
    let mut e = GqlError::at("m", vec![Location { line: 1, column: 2 }]);
    e.path = Some(vec![PathSegment::Key("a".into()), PathSegment::Index(0)]);
    e.extensions = FieldError::coded("c", "").extensions;
    write_errors(&[e, GqlError::new("x")], &mut out);
    assert_eq!(
        String::from_utf8(out).unwrap(),
        r#"[{"message":"m","locations":[{"line":1,"column":2}],"path":["a",0],"extensions":{"code":"c"}},{"message":"x","locations":[]}]"#
    );
}

#[test]
fn parses_values() {
    for (src, want) in [
        ("null", Value::Null),
        (" true ", true.into()),
        ("5", Value::Int(5)),
        ("-5", Value::Int(-5)),
        ("5.0", Value::Float(5.0)),
        ("1e2", Value::Float(100.0)),
        ("-0", Value::Float(-0.0)),
        ("9223372036854775807", Value::Int(i64::MAX)),
        ("9223372036854775808", Value::UInt(1 << 63)),
        ("18446744073709551616", Value::Float(18446744073709551616.0)),
        ("-9223372036854775809", Value::Float(-9223372036854775809.0)),
        (r#""a\"\\\/\b\f\n\r\tA\u00e9\ud83d\ude00é""#, "a\"\\/\u{8}\u{c}\n\r\tAé😀é".into()),
        (r#""\ud800""#, "\u{fffd}".into()),
        (r#""\ud800A""#, "\u{fffd}A".into()),
        (r#""\ud800\u0041""#, "\u{fffd}A".into()),
        ("[]", Value::list(vec![])),
        ("[ 1 , [2] ]", Value::list(vec![Value::Int(1), Value::list(vec![Value::Int(2)])])),
        ("{}", Value::map(Map::new())),
    ] {
        assert_eq!(parse_json(src.as_bytes()), Ok(want), "{src}");
    }
    assert_eq!(parse_json(b"\"a\xffb\""), Ok("a\u{fffd}b".into()));
    let v = parse_json(br#"{"a":1,"b":{"c":null},"a":2}"#).unwrap();
    assert_eq!(to_json_string(&v), r#"{"a":2,"b":{"c":null}}"#);
}

#[test]
fn parse_errors_read_like_go() {
    let end = "unexpected end of JSON input";
    for (src, want) in [
        ("", end),
        ("  ", end),
        ("{", end),
        ("[", end),
        ("[1,", end),
        ("{\"a\"", end),
        ("{\"a\":", end),
        ("\"a", end),
        ("tru", "invalid character ' ' in literal true (expecting 'e')"),
        ("trux", "invalid character 'x' in literal true (expecting 'e')"),
        ("{\"a\" 1}", "invalid character '1' after object key"),
        ("{a:1}", "invalid character 'a' looking for beginning of object key string"),
        ("{\"a\":1,}", "invalid character '}' looking for beginning of object key string"),
        ("[1 2]", "invalid character '2' after array element"),
        ("[1,]", "invalid character ']' looking for beginning of value"),
        ("{\"a\":1 \"b\"}", "invalid character '\"' after object key:value pair"),
        ("1 2", "invalid character '2' after top-level value"),
        ("01", "invalid character '1' after top-level value"),
        ("1.", "invalid character ' ' after decimal point in numeric literal"),
        ("1ex", "invalid character 'x' in exponent of numeric literal"),
        ("-", "invalid character ' ' in numeric literal"),
        ("\"\\x\"", "invalid character 'x' in string escape code"),
        ("\"\\u12g4\"", "invalid character 'g' in \\u hexadecimal character escape"),
        ("\"a\nb\"", "invalid character '\\n' in string literal"),
        ("1e400", "json: cannot unmarshal number 1e400 into Go value of type float64"),
        ("é", "invalid character 'Ã' looking for beginning of value"),
        ("'", "invalid character '\\'' looking for beginning of value"),
    ] {
        assert_eq!(parse_json(src.as_bytes()), Err(want.to_string()), "{src:?}");
    }
}

#[test]
fn nesting_is_bounded() {
    let nested = |n: usize| "[".repeat(n) + &"]".repeat(n);
    assert!(parse_json(nested(MAX_JSON_DEPTH).as_bytes()).is_ok());
    assert_eq!(parse_json(nested(MAX_JSON_DEPTH + 1).as_bytes()), Err("exceeded max depth".into()));
    assert_eq!(parse_json("[".repeat(1_000_000).as_bytes()), Err("exceeded max depth".into()));
}

/// Everything that walks a value recurses, dropping it included. The deepest
/// one a request can make is a literal (500 levels, see
/// [`crate::parser::MAX_DEPTH`]) around a variable (`MAX_JSON_DEPTH`); a
/// result never becomes a value while serving. This leaves a wide margin on
/// the stack of a tokio worker thread, 2 MiB, even without optimization.
#[test]
fn the_deepest_values_of_a_request_fit_the_stack() {
    let depth = 2 * (crate::parser::MAX_DEPTH + MAX_JSON_DEPTH);
    let make = move || {
        (0..depth).fold(Value::Null, |v, i| match i % 2 {
            0 => Value::list(vec![v]),
            _ => Value::map(Map::from_iter([("k".into(), v)])),
        })
    };
    let walk = move || {
        let (a, b) = (make(), make());
        assert_eq!(a, b);
        assert_eq!(to_json_string(&a).matches('[').count(), depth / 2);
        assert_eq!(crate::gofmt::format_value(&a).matches("map[").count(), depth / 2);
        drop((a, b));
    };
    std::thread::Builder::new().stack_size(2 << 20).spawn(walk).unwrap().join().unwrap();
}
