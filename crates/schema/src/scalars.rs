//! The custom scalars covering MySQL/TiDB types that GraphQL's builtins
//! can't represent faithfully, and the conversions between database, resolver
//! and bound values. A None from `parse_value` / `parse_literal` is a coercion
//! failure, which surfaces as an input error.

use std::sync::{Arc, LazyLock};

use base64::Engine;
use base64::alphabet;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use chrono::{Datelike, Duration, NaiveDate, NaiveDateTime, NaiveTime};
use gqlgate_catalog::Column;
use gqlgate_graphql::ast::{ValueKind, ValueNode};
use gqlgate_graphql::exec::{parse_json, to_json_string};
use gqlgate_graphql::gofmt::{format_value, parse_float};
use gqlgate_graphql::types::{ParseLiteralFn, ParseValueFn, SerializeFn};
use gqlgate_graphql::{Map, ScalarDef, TypeDef, TypeRef, Value, scalars as builtin};

type Lazy = LazyLock<Arc<ScalarDef>>;

macro_rules! scalars {
    ($($(#[$doc:meta])* $name:ident = $init:expr;)*) => {
        $($(#[$doc])* pub(crate) fn $name() -> &'static Arc<ScalarDef> {
            static DEF: Lazy = Lazy::new(|| $init);
            &DEF
        })*
    };
}

fn custom(
    name: &str,
    description: &str,
    serialize: SerializeFn,
    parse_value: ParseValueFn,
    parse_literal: ParseLiteralFn,
) -> Arc<ScalarDef> {
    Arc::new(ScalarDef {
        name: name.into(),
        description: Some(description.into()),
        serialize,
        parse_value,
        parse_literal,
    })
}

scalars! {
    string = builtin::string();
    int = builtin::int();
    float = builtin::float();
    boolean = builtin::boolean();
    /// 64-bit integers, serialized as JSON numbers (exact in the JSON text;
    /// JavaScript clients should treat ids > 2^53 with care).
    bigint = custom(
        "BigInt",
        "64-bit integer, accepted as a number or a numeric string.",
        |v| match v {
            Value::Int(_) | Value::UInt(_) => Some(v.clone()),
            _ => text(v),
        },
        coerce_bigint,
        |n| coerce_bigint(&literal_value(n)?),
    );
    /// DECIMAL/NUMERIC, kept as strings to preserve exactness.
    decimal = custom(
        "Decimal",
        "Arbitrary-precision decimal, represented as a string.",
        |v| match v {
            Value::Int(_) | Value::Float(_) => Some(format_value(v).into()),
            _ => text(v),
        },
        coerce_decimal,
        |n| coerce_decimal(&literal_value(n)?),
    );
    /// DATETIME/TIMESTAMP columns.
    datetime = custom(
        "DateTime",
        "Timestamp, RFC 3339 on output; accepts RFC 3339 or 'YYYY-MM-DD hh:mm:ss' on input.",
        |v| match v {
            Value::DateTime(t) => Some(format!("{}T{}Z", iso_date(t.date()), t.format("%H:%M:%S")).into()),
            Value::Date(d) => Some(format!("{}T00:00:00Z", iso_date(*d)).into()),
            _ => text(v),
        },
        coerce_datetime,
        |n| coerce_datetime(&literal_value(n)?),
    );
    /// DATE columns, represented as "YYYY-MM-DD" strings and bound to SQL as
    /// strings so no fake midnight time part is introduced.
    date = custom(
        "Date",
        "Calendar date in YYYY-MM-DD form.",
        |v| match v {
            Value::DateTime(t) => Some(iso_date(t.date()).into()),
            Value::Date(d) => Some(iso_date(*d).into()),
            _ => text(v),
        },
        coerce_date,
        |n| coerce_date(&literal_value(n)?),
    );
    /// JSON columns; any JSON value passes through untouched.
    json = custom("JSON", "Arbitrary JSON value.", |v| Some(v.clone()), |v| Some(v.clone()), literal_value);
    /// Binary columns, as base64 strings.
    bytes = custom(
        "Bytes",
        "Binary data, base64-encoded.",
        |v| match v {
            Value::Bytes(b) => Some(BASE64.encode(b).into()),
            Value::Str(s) => Some(BASE64.encode(s.as_bytes()).into()),
            _ => None,
        },
        coerce_bytes,
        |n| coerce_bytes(&literal_value(n)?),
    );
    /// TiDB VECTOR columns, in the bracketed string form TiDB uses, e.g.
    /// "[1,2,3]"; read and bound as that string.
    vector = custom(
        "Vector",
        "TiDB vector (fixed-length float array), e.g. \"[1,2,3]\".",
        text,
        text,
        |n| text(&literal_value(n)?),
    );
}

/// The definitions a schema needs besides GraphQL's builtin scalars.
pub(crate) fn custom_scalars() -> impl Iterator<Item = TypeDef> {
    [bigint(), decimal(), datetime(), date(), json(), bytes(), vector()].into_iter().cloned().map(TypeDef::Scalar)
}

/// A (nullable) reference to a scalar type.
pub(crate) fn type_of(s: &ScalarDef) -> TypeRef {
    TypeRef::Named(s.name.clone())
}

/// The scalar of a `COLUMN_SCALAR_NAMES` name.
pub(crate) fn scalar_by_name(name: &str) -> Option<&'static Arc<ScalarDef>> {
    Some(match name {
        "String" => string(),
        "Int" => int(),
        "Float" => float(),
        "Boolean" => boolean(),
        "BigInt" => bigint(),
        "Decimal" => decimal(),
        "DateTime" => datetime(),
        "Date" => date(),
        "JSON" => json(),
        "Bytes" => bytes(),
        "Vector" => vector(),
        _ => return None,
    })
}

/// Like Go's StdEncoding: padding is required, stray trailing bits are not
/// an error.
const BASE64: GeneralPurpose = GeneralPurpose::new(
    &alphabet::STANDARD,
    GeneralPurposeConfig::new()
        .with_decode_allow_trailing_bits(true)
        .with_decode_padding_mode(DecodePaddingMode::RequireCanonical),
);

/// Text (or bytes holding text) as a string.
fn text(v: &Value) -> Option<Value> {
    match v {
        Value::Str(_) => Some(v.clone()),
        Value::Bytes(b) => Some(String::from_utf8_lossy(b).into_owned().into()),
        _ => None,
    }
}

/// YYYY-MM-DD (chrono signs years past 9999).
fn iso_date(d: NaiveDate) -> String {
    format!("{:04}-{:02}-{:02}", d.year(), d.month(), d.day())
}

fn coerce_bigint(v: &Value) -> Option<Value> {
    const TWO_POW_63: f64 = 9_223_372_036_854_775_808.0;
    match v {
        Value::Int(_) => Some(v.clone()),
        // Every whole float below 2^63 converts exactly.
        Value::Float(f) if f.trunc() == *f && (-TWO_POW_63..TWO_POW_63).contains(f) => Some(Value::Int(*f as i64)),
        Value::Str(s) => s.trim().parse().ok().map(Value::Int),
        _ => None,
    }
}

fn coerce_decimal(v: &Value) -> Option<Value> {
    match v {
        Value::Str(s) => parse_float(s.trim()).map(|_| s.trim().into()),
        // Shortest digits that round-trip, never with an exponent.
        Value::Float(f) => Some(f.to_string().into()),
        Value::Int(n) => Some(n.to_string().into()),
        Value::UInt(n) => Some(n.to_string().into()),
        _ => None,
    }
}

fn coerce_datetime(v: &Value) -> Option<Value> {
    match v {
        Value::Str(s) => parse_datetime(s).map(Value::DateTime),
        Value::DateTime(_) => Some(v.clone()),
        _ => None,
    }
}

fn coerce_date(v: &Value) -> Option<Value> {
    let mut p = TimeParser(v.as_str()?);
    p.date()?;
    p.0.is_empty().then(|| v.clone())
}

fn coerce_bytes(v: &Value) -> Option<Value> {
    // Line breaks inside the text are ignored.
    let s: String = v.as_str()?.chars().filter(|c| !matches!(c, '\r' | '\n')).collect();
    BASE64.decode(s).ok().map(|b| Value::Bytes(b.into()))
}

/// Accepts RFC 3339, the same without a zone, "YYYY-MM-DD hh:mm:ss" and
/// "YYYY-MM-DD", exactly as Go's time.Parse reads those layouts: a fraction
/// of a second may always follow, the hour may have one digit. Times without
/// a zone are UTC.
pub(crate) fn parse_datetime(s: &str) -> Option<NaiveDateTime> {
    let mut p = TimeParser(s);
    let date = p.date()?;
    if p.0.is_empty() {
        return Some(date.and_time(NaiveTime::MIN));
    }
    let zoned = p.eat("T").is_some();
    if !zoned {
        // A space in a layout stands for any run of spaces.
        p.eat(" ")?;
        p.0 = p.0.trim_start_matches(' ');
    }
    let t = date.and_time(p.time()?);
    let offset = if zoned && !p.0.is_empty() { p.zone()? } else { Duration::zero() };
    if !p.0.is_empty() {
        return None;
    }
    t.checked_sub_signed(offset)
}

/// The unparsed rest of a date/time text.
struct TimeParser<'a>(&'a str);

impl TimeParser<'_> {
    fn eat(&mut self, prefix: &str) -> Option<()> {
        self.0 = self.0.strip_prefix(prefix)?;
        Some(())
    }
    /// A number of `min..=max` digits (as many as there are).
    fn digits(&mut self, min: usize, max: usize) -> Option<u32> {
        let n = self.0.bytes().take(max).take_while(u8::is_ascii_digit).count();
        if n < min {
            return None;
        }
        let (num, rest) = self.0.split_at(n);
        self.0 = rest;
        num.parse().ok()
    }
    fn date(&mut self) -> Option<NaiveDate> {
        let y = self.digits(4, 4)?;
        self.eat("-")?;
        let m = self.digits(2, 2)?;
        self.eat("-")?;
        NaiveDate::from_ymd_opt(y.try_into().ok()?, m, self.digits(2, 2)?)
    }
    fn time(&mut self) -> Option<NaiveTime> {
        let h = self.digits(1, 2)?;
        self.eat(":")?;
        let m = self.digits(2, 2)?;
        self.eat(":")?;
        let s = self.digits(2, 2)?;
        let mut nanos = 0;
        let mut rest = self.0.chars();
        if matches!(rest.next(), Some('.' | ',')) && rest.next().is_some_and(|c| c.is_ascii_digit()) {
            let frac = self.0.get(1..)?;
            let len = frac.bytes().take_while(u8::is_ascii_digit).count();
            // Digits beyond nanoseconds are dropped.
            for i in 0..9 {
                let digit = frac.as_bytes().get(i).filter(|_| i < len).map_or(0, |b| b - b'0');
                nanos = nanos * 10 + u32::from(digit);
            }
            self.0 = frac.get(len..)?;
        }
        NaiveTime::from_hms_nano_opt(h, m, s, nanos)
    }
    /// "Z" or "+hh:mm" / "-hh:mm".
    fn zone(&mut self) -> Option<Duration> {
        if self.eat("Z").is_some() {
            return Some(Duration::zero());
        }
        let sign = if self.eat("+").is_some() {
            1
        } else {
            self.eat("-")?;
            -1
        };
        let h = self.digits(2, 2)?;
        self.eat(":")?;
        let m = self.digits(2, 2)?;
        (h <= 24 && m <= 60).then(|| Duration::minutes(sign * i64::from(h * 60 + m)))
    }
}

/// Converts a literal in a document into a plain value (None for a
/// variable).
pub(crate) fn literal_value(n: &ValueNode) -> Option<Value> {
    Some(match &n.kind {
        ValueKind::Variable(_) => return None,
        ValueKind::String(s) | ValueKind::Enum(s) => Value::Str(s.clone()),
        ValueKind::Boolean(b) => Value::Bool(*b),
        ValueKind::Null => Value::Null,
        ValueKind::Int(s) => s.parse().map(Value::Int).unwrap_or_else(|_| Value::Str(s.clone())),
        ValueKind::Float(s) => parse_float(s).map(Value::Float).unwrap_or_else(|| Value::Str(s.clone())),
        ValueKind::List(items) => Value::list(items.iter().map(|i| literal_value(i).unwrap_or_default()).collect()),
        ValueKind::Object(fields) => {
            let entry = |f: &gqlgate_graphql::ast::ObjectField| {
                (f.name.value.clone(), literal_value(&f.value).unwrap_or_default())
            };
            Value::map(fields.iter().map(entry).collect::<Map>())
        }
    })
}

/// Maps an introspected column to its GraphQL scalar.
pub(crate) fn scalar_for(col: &Column) -> &'static Arc<ScalarDef> {
    match &*col.data_type {
        "tinyint" if col.column_type.starts_with("tinyint(1)") => boolean(),
        "tinyint" | "smallint" | "mediumint" | "year" => int(),
        // An unsigned int exceeds GraphQL's 32-bit Int.
        "int" | "integer" if col.column_type.contains("unsigned") => bigint(),
        "int" | "integer" => int(),
        "bigint" => bigint(),
        "float" | "double" | "real" => float(),
        "decimal" | "numeric" => decimal(),
        "date" => date(),
        "datetime" | "timestamp" => datetime(),
        "json" => json(),
        "binary" | "varbinary" | "blob" | "tinyblob" | "mediumblob" | "longblob" | "bit" => bytes(),
        "vector" => vector(),
        // char, varchar, *text, enum, set, time, ...
        _ => string(),
    }
}

/// Turns one database value of a column into its resolver value.
pub(crate) type Converter = fn(&Column, Value) -> Result<Value, String>;

/// The conversion for a column's values. Look it up once per column of a
/// result set, not once per value. NULL stays null.
pub(crate) fn converter(col: &Column) -> Converter {
    fn num<T: std::str::FromStr<Err = E>, E: std::fmt::Display>(c: &Column, s: &str) -> Result<T, String> {
        s.parse().map_err(|e| format!("column {}: {e}", c.name))
    }
    fn as_text(v: Value) -> Value {
        match v {
            Value::Bytes(_) => text(&v).unwrap_or_default(),
            v => v,
        }
    }
    match &*scalar_for(col).name {
        "Int" => |c, v| match as_text(v) {
            Value::Str(s) => num(c, &s).map(Value::Int),
            v => Ok(v),
        },
        "BigInt" => |_, v| {
            Ok(match as_text(v) {
                Value::Str(s) => s.parse().map(Value::Int).unwrap_or(Value::Str(s)),
                v => v,
            })
        },
        "Float" => |c, v| match as_text(v) {
            Value::Str(s) => num(c, &s).map(Value::Float),
            v => Ok(v),
        },
        "Boolean" => |_, v| {
            Ok(match as_text(v) {
                Value::Int(n) => Value::Bool(n != 0),
                Value::UInt(n) => Value::Bool(n != 0),
                Value::Str(s) => Value::Bool(&*s != "0" && !s.is_empty()),
                v => v,
            })
        },
        "String" | "Decimal" | "Vector" => |_, v| Ok(as_text(v)),
        "JSON" => |c, v| match v {
            Value::Str(s) => parse_document(c, s.as_bytes()),
            Value::Bytes(b) => parse_document(c, &b),
            v => Ok(v),
        },
        // DateTime, Date, Bytes: their serializers take every form.
        _ => |_, v| Ok(v),
    }
}

fn parse_document(c: &Column, raw: &[u8]) -> Result<Value, String> {
    parse_json(raw).map_err(|e| format!("column {} holds invalid JSON: {e}", c.name))
}

/// Normalizes a database value for the column's scalar, so that serializing
/// it always sees a type it understands.
pub(crate) fn convert_value(col: &Column, v: Value) -> Result<Value, String> {
    converter(col)(col, v)
}

/// Normalizes a coerced GraphQL input value for the database driver.
pub(crate) fn bind_value(col: &Column, v: &Value) -> Result<Value, String> {
    if v.is_null() {
        return Ok(Value::Null);
    }
    Ok(bind_scalar(&scalar_for(col).name, v))
}

/// The same for a value of a named scalar: JSON is bound as its text.
pub(crate) fn bind_scalar(scalar: &str, v: &Value) -> Value {
    if scalar == "JSON" { to_json_string(v).into() } else { v.clone() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::col;

    fn shown(v: Option<Value>) -> Option<String> {
        v.map(|v| to_json_string(&v))
    }

    #[test]
    fn scalars_of_columns() {
        for (column_type, want) in [
            ("tinyint(1)", "Boolean"),
            ("tinyint(1) unsigned", "Boolean"),
            ("tinyint(4)", "Int"),
            ("year(4)", "Int"),
            ("int(11)", "Int"),
            ("int unsigned", "BigInt"),
            ("bigint unsigned", "BigInt"),
            ("double", "Float"),
            ("decimal(10,2)", "Decimal"),
            ("date", "Date"),
            ("timestamp(3)", "DateTime"),
            ("json", "JSON"),
            ("bit(8)", "Bytes"),
            ("varbinary(4)", "Bytes"),
            ("vector(3)", "Vector"),
            ("enum('a')", "String"),
            ("longtext", "String"),
            ("time", "String"),
        ] {
            let scalar = scalar_for(&col("c", column_type));
            assert_eq!(&*scalar.name, want, "{column_type}");
            assert!(scalar_by_name(want).is_some_and(|s| Arc::ptr_eq(s, scalar)));
        }
    }

    #[test]
    fn input_values() {
        for (scalar, input, want) in [
            (bigint(), "9007199254740993", Some("9007199254740993")),
            (bigint(), r#"" -9223372036854775808 ""#, Some("-9223372036854775808")),
            (bigint(), "3.0", Some("3")),
            (bigint(), "3.5", None),
            (bigint(), r#""x""#, None),
            (bigint(), "9223372036854775808", None),
            (bigint(), "true", None),
            (decimal(), r#"" 1.10 ""#, Some(r#""1.10""#)),
            (decimal(), "1.5", Some(r#""1.5""#)),
            (decimal(), "1e21", Some(r#""1000000000000000000000""#)),
            (decimal(), r#""1,5""#, None),
            (date(), r#""2024-02-29""#, Some(r#""2024-02-29""#)),
            (date(), r#""2023-02-29""#, None),
            (date(), r#""2024-02-29 00:00:00""#, None),
            (bytes(), r#""AQI=""#, Some("AQI=")),
            (bytes(), r#""AQI""#, None),
            (vector(), r#""[1,2]""#, Some(r#""[1,2]""#)),
            (vector(), "[1,2]", None),
            (json(), r#"{"a":[1,null]}"#, Some(r#"{"a":[1,null]}"#)),
        ] {
            let got = (scalar.parse_value)(&crate::testutil::json(input));
            let got = match got {
                Some(Value::Bytes(b)) => Some(BASE64.encode(b)),
                v => shown(v),
            };
            assert_eq!(got.as_deref(), want, "{} {input}", scalar.name);
        }
    }

    #[test]
    fn datetimes() {
        for (input, want) in [
            ("2024-05-06T07:08:09Z", Some("2024-05-06 07:08:09")),
            ("2024-05-06T07:08:09.123456Z", Some("2024-05-06 07:08:09.123456")),
            ("2024-05-06T07:08:09+02:00", Some("2024-05-06 05:08:09")),
            ("2024-05-06T07:08:09", Some("2024-05-06 07:08:09")),
            ("2024-05-06 07:08:09.5", Some("2024-05-06 07:08:09.500")),
            ("2024-05-06", Some("2024-05-06 00:00:00")),
            ("2024-05-06 7:08:09", Some("2024-05-06 07:08:09")),
            ("2024-05-06 07:08:09Z", None),
            ("2024-05-06T07:08", None),
            ("2024-13-06", None),
            ("2024-05-06T25:00:00", None),
            ("yesterday", None),
            ("", None),
        ] {
            assert_eq!(parse_datetime(input).map(|t| t.to_string()).as_deref(), want, "{input:?}");
        }
    }

    #[test]
    fn output_values() {
        let at = parse_datetime("2024-05-06 07:08:09.5").map(Value::DateTime).unwrap_or_default();
        for (scalar, value, want) in [
            (bigint(), Value::UInt(u64::MAX), Some("18446744073709551615")),
            (bigint(), "18446744073709551616".into(), Some(r#""18446744073709551616""#)),
            (bigint(), Value::Bool(true), None),
            // RFC 3339 without a fraction.
            (datetime(), at.clone(), Some(r#""2024-05-06T07:08:09Z""#)),
            (date(), at, Some(r#""2024-05-06""#)),
            (datetime(), "0000-00-00 00:00:00".into(), Some(r#""0000-00-00 00:00:00""#)),
            (decimal(), "1.10".into(), Some(r#""1.10""#)),
            (bytes(), Value::Bytes(vec![1, 2].into()), Some(r#""AQI=""#)),
            (bytes(), Value::Int(1), None),
        ] {
            assert_eq!(shown((scalar.serialize)(&value)).as_deref(), want, "{} {value:?}", scalar.name);
        }
    }

    #[test]
    fn database_values() {
        let bytes = |s: &str| Value::Bytes(s.as_bytes().to_vec().into());
        for (column_type, value, want) in [
            ("int", bytes("7"), Some("7")),
            ("int", bytes("x"), None),
            ("bigint unsigned", bytes("18446744073709551615"), Some(r#""18446744073709551615""#)),
            ("tinyint(1)", Value::Int(2), Some("true")),
            ("tinyint(1)", bytes("0"), Some("false")),
            ("double", bytes("1.5"), Some("1.5")),
            ("varchar(9)", bytes("ab"), Some(r#""ab""#)),
            ("json", bytes(r#"{"n": 9007199254740993}"#), Some(r#"{"n":9007199254740993}"#)),
            ("json", bytes("{"), None),
            ("json", Value::Null, Some("null")),
            ("int", Value::Null, Some("null")),
        ] {
            let got = convert_value(&col("c", column_type), value.clone()).ok();
            assert_eq!(shown(got).as_deref(), want, "{column_type} {value:?}");
        }
        // JSON is bound as its text, everything else as it is.
        let bound = bind_value(&col("c", "json"), &crate::testutil::json(r#"{"a":1}"#)).ok();
        assert_eq!(shown(bound).as_deref(), Some(r#""{\"a\":1}""#));
        assert_eq!(shown(bind_value(&col("c", "int"), &Value::Int(1)).ok()).as_deref(), Some("1"));
    }
}
