//! Result columns: their metadata and the decoding of their values.

use std::sync::Arc;

use chrono::{NaiveDate, NaiveDateTime, NaiveTime, TimeDelta};
use gqlgate_graphql::value::Value;
use mysql_async::consts::{ColumnFlags, ColumnType};
use mysql_async::{Column, Row, Value as Raw};

use crate::DbError;
use crate::options::{TimeZone, zero_time};

/// The collation id of binary strings.
const BINARY: u16 = 63;
/// `decimals` of a type without a fixed scale.
const NOT_FIXED: u8 = 0x1f;

/// What the server says about a result column.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColumnMeta {
    pub name: Arc<str>,
    /// go-sql-driver's DatabaseTypeName: "BIGINT", "UNSIGNED INT", "TEXT", ...
    pub type_name: &'static str,
    pub nullable: Option<bool>,
    /// Precision and scale; `i64::MAX` where the type has no fixed one.
    pub decimal: Option<(i64, i64)>,
    /// The display length in the connection character set's bytes.
    pub length: u32,
}

/// How the values of a column are decoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Int,
    BigUnsigned,
    Float,
    Double,
    Text,
    Bytes,
    Date,
    DateTime,
    /// With its number of fractional digits.
    Time(u8),
}

/// The prepared decoding of one result set shape.
#[derive(Clone, Debug)]
pub(crate) struct Shape {
    pub(crate) metas: Arc<Vec<ColumnMeta>>,
    kinds: Vec<Kind>,
    loc: TimeZone,
}

impl Shape {
    pub(crate) fn new(columns: &[Column], with_alias: bool, loc: TimeZone) -> Self {
        Shape {
            metas: Arc::new(columns.iter().map(|c| meta(c, with_alias)).collect()),
            kinds: columns.iter().map(kind).collect(),
            loc,
        }
    }

    pub(crate) fn decode(&self, row: Row) -> Result<Vec<Value>, DbError> {
        let raw = row.unwrap_raw();
        let mut out = Vec::with_capacity(raw.len());
        for (value, kind) in raw.into_iter().zip(&self.kinds) {
            out.push(match value {
                None | Some(Raw::NULL) => Value::Null,
                Some(value) => decode(value, *kind, self.loc)?,
            });
        }
        Ok(out)
    }
}

fn meta(c: &Column, with_alias: bool) -> ColumnMeta {
    let name = c.name_str();
    let table = c.table_str();
    let name = if with_alias && !table.is_empty() { format!("{table}.{name}").into() } else { Arc::from(&*name) };
    let decimals = i64::from(c.decimals());
    let length = i64::from(c.column_length());
    use ColumnType::*;
    let decimal = match c.column_type() {
        // The length counts the sign and the decimal point.
        MYSQL_TYPE_DECIMAL | MYSQL_TYPE_NEWDECIMAL if decimals > 0 => Some((length - 2, decimals)),
        MYSQL_TYPE_DECIMAL | MYSQL_TYPE_NEWDECIMAL => Some((length - 1, decimals)),
        MYSQL_TYPE_TIMESTAMP | MYSQL_TYPE_DATETIME | MYSQL_TYPE_TIME => Some((decimals, decimals)),
        MYSQL_TYPE_FLOAT | MYSQL_TYPE_DOUBLE if c.decimals() == NOT_FIXED => Some((i64::MAX, i64::MAX)),
        MYSQL_TYPE_FLOAT | MYSQL_TYPE_DOUBLE => Some((i64::MAX, decimals)),
        _ => None,
    };
    ColumnMeta {
        name,
        type_name: type_name(c),
        nullable: Some(!c.flags().contains(ColumnFlags::NOT_NULL_FLAG)),
        decimal,
        length: c.column_length(),
    }
}

fn type_name(c: &Column) -> &'static str {
    let binary = c.character_set() == BINARY;
    let unsigned = c.flags().contains(ColumnFlags::UNSIGNED_FLAG);
    let pick = |cond: bool, yes: &'static str, no: &'static str| if cond { yes } else { no };
    use ColumnType::*;
    match c.column_type() {
        MYSQL_TYPE_BIT => "BIT",
        MYSQL_TYPE_TINY_BLOB => pick(binary, "TINYBLOB", "TINYTEXT"),
        MYSQL_TYPE_BLOB => pick(binary, "BLOB", "TEXT"),
        MYSQL_TYPE_MEDIUM_BLOB => pick(binary, "MEDIUMBLOB", "MEDIUMTEXT"),
        MYSQL_TYPE_LONG_BLOB => pick(binary, "LONGBLOB", "LONGTEXT"),
        MYSQL_TYPE_DATE | MYSQL_TYPE_NEWDATE => "DATE",
        MYSQL_TYPE_DATETIME => "DATETIME",
        MYSQL_TYPE_TIMESTAMP => "TIMESTAMP",
        MYSQL_TYPE_TIME => "TIME",
        MYSQL_TYPE_YEAR => "YEAR",
        MYSQL_TYPE_DECIMAL | MYSQL_TYPE_NEWDECIMAL => "DECIMAL",
        MYSQL_TYPE_FLOAT => "FLOAT",
        MYSQL_TYPE_DOUBLE => "DOUBLE",
        MYSQL_TYPE_TINY => pick(unsigned, "UNSIGNED TINYINT", "TINYINT"),
        MYSQL_TYPE_SHORT => pick(unsigned, "UNSIGNED SMALLINT", "SMALLINT"),
        MYSQL_TYPE_INT24 => pick(unsigned, "UNSIGNED MEDIUMINT", "MEDIUMINT"),
        MYSQL_TYPE_LONG => pick(unsigned, "UNSIGNED INT", "INT"),
        MYSQL_TYPE_LONGLONG => pick(unsigned, "UNSIGNED BIGINT", "BIGINT"),
        MYSQL_TYPE_ENUM => "ENUM",
        MYSQL_TYPE_SET => "SET",
        MYSQL_TYPE_STRING if c.flags().contains(ColumnFlags::ENUM_FLAG) => "ENUM",
        MYSQL_TYPE_STRING if c.flags().contains(ColumnFlags::SET_FLAG) => "SET",
        MYSQL_TYPE_STRING => pick(binary, "BINARY", "CHAR"),
        MYSQL_TYPE_VARCHAR | MYSQL_TYPE_VAR_STRING => pick(binary, "VARBINARY", "VARCHAR"),
        MYSQL_TYPE_JSON => "JSON",
        // TiDB sends its VECTOR columns as LONGTEXT; this is MySQL's own type.
        MYSQL_TYPE_VECTOR => "VECTOR",
        MYSQL_TYPE_GEOMETRY => "GEOMETRY",
        MYSQL_TYPE_NULL => "NULL",
        _ => "",
    }
}

fn kind(c: &Column) -> Kind {
    use ColumnType::*;
    match c.column_type() {
        MYSQL_TYPE_TINY | MYSQL_TYPE_SHORT | MYSQL_TYPE_INT24 | MYSQL_TYPE_LONG | MYSQL_TYPE_YEAR => Kind::Int,
        MYSQL_TYPE_LONGLONG if c.flags().contains(ColumnFlags::UNSIGNED_FLAG) => Kind::BigUnsigned,
        MYSQL_TYPE_LONGLONG => Kind::Int,
        MYSQL_TYPE_FLOAT => Kind::Float,
        MYSQL_TYPE_DOUBLE => Kind::Double,
        MYSQL_TYPE_DATE | MYSQL_TYPE_NEWDATE => Kind::Date,
        MYSQL_TYPE_DATETIME | MYSQL_TYPE_TIMESTAMP => Kind::DateTime,
        MYSQL_TYPE_TIME => Kind::Time(c.decimals()),
        MYSQL_TYPE_BIT | MYSQL_TYPE_GEOMETRY => Kind::Bytes,
        MYSQL_TYPE_STRING if c.flags().intersects(ColumnFlags::ENUM_FLAG | ColumnFlags::SET_FLAG) => Kind::Text,
        MYSQL_TYPE_STRING
        | MYSQL_TYPE_VARCHAR
        | MYSQL_TYPE_VAR_STRING
        | MYSQL_TYPE_TINY_BLOB
        | MYSQL_TYPE_BLOB
        | MYSQL_TYPE_MEDIUM_BLOB
        | MYSQL_TYPE_LONG_BLOB
            if c.character_set() == BINARY =>
        {
            Kind::Bytes
        }
        // Strings, DECIMAL, ENUM, SET, JSON, VECTOR.
        _ => Kind::Text,
    }
}

/// Decodes a non-null value. The text protocol delivers everything as bytes,
/// the binary one numbers and times in native form; both end up the same.
fn decode(raw: Raw, kind: Kind, loc: TimeZone) -> Result<Value, DbError> {
    match (kind, raw) {
        (_, Raw::Int(n)) => Ok(Value::Int(n)),
        (_, Raw::UInt(n)) => Ok(Value::from(n)),
        // Widened, so 1.1 becomes 1.100000023841858 whatever the protocol.
        (_, Raw::Float(f)) => Ok(Value::Float(f.into())),
        (_, Raw::Double(f)) => Ok(Value::Float(f)),
        (Kind::Date, Raw::Date(y, m, d, ..)) => Ok(Value::Date(date(y, m, d)?)),
        (_, Raw::Date(y, m, d, hour, min, sec, micro)) => {
            date_time(y, m, d, (hour.into(), min.into(), sec.into(), micro), loc).map(Value::DateTime)
        }
        (Kind::Time(decimals), Raw::Time(neg, days, h, m, s, us)) => Ok(time(decimals, neg, days, h, m, s, us)),
        (_, Raw::Time(neg, days, h, m, s, us)) => Ok(time(6, neg, days, h, m, s, us)),
        (Kind::Bytes, Raw::Bytes(b)) => Ok(Value::Bytes(b.into())),
        (Kind::Int, Raw::Bytes(b)) => number::<i64>(&b).map(Value::Int),
        (Kind::BigUnsigned, Raw::Bytes(b)) => number::<u64>(&b).map(Value::from),
        (Kind::Float, Raw::Bytes(b)) => number::<f32>(&b).map(|f| Value::Float(f.into())),
        (Kind::Double, Raw::Bytes(b)) => number::<f64>(&b).map(Value::Float),
        (Kind::Date, Raw::Bytes(b)) => parse_date(&b).map(Value::Date),
        (Kind::DateTime, Raw::Bytes(b)) => parse_date_time(&b, loc).map(Value::DateTime),
        // Text in another charset, or raw bytes read through a character
        // expression, may not be UTF-8.
        (Kind::Text | Kind::Time(_), Raw::Bytes(b)) => Ok(Value::Str(String::from_utf8_lossy(&b).into())),
        (_, Raw::NULL) => Ok(Value::Null),
    }
}

fn number<T: std::str::FromStr>(b: &[u8]) -> Result<T, DbError> {
    std::str::from_utf8(b)
        .ok()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| DbError::Other(format!("invalid number {:?}", String::from_utf8_lossy(b))))
}

fn time(decimals: u8, neg: bool, days: u32, h: u8, m: u8, s: u8, us: u32) -> Value {
    let sign = if neg { "-" } else { "" };
    let hours = u64::from(days) * 24 + u64::from(h);
    let mut text = format!("{sign}{hours:02}:{m:02}:{s:02}");
    if (1..=6).contains(&decimals) {
        text.push('.');
        text.extend(format!("{us:06}").chars().take(decimals.into()));
    }
    Value::str(text)
}

fn bad_date() -> DbError {
    DbError::Other("time value out of range".to_owned())
}

/// A calendar date. The zero date becomes the zero time's date, and a zero
/// month or day (allowed by some SQL modes) counts back from the first, both
/// as Go does it.
fn date(y: u16, m: u8, d: u8) -> Result<NaiveDate, DbError> {
    if (y, m, d) == (0, 0, 0) {
        return Ok(zero_time().date());
    }
    if let Some(date) = NaiveDate::from_ymd_opt(y.into(), m.into(), d.into()) {
        return Ok(date);
    }
    let months = i32::from(y) * 12 + i32::from(m) - 1;
    u32::try_from(months.rem_euclid(12) + 1)
        .ok()
        .and_then(|month| NaiveDate::from_ymd_opt(months.div_euclid(12), month, 1))
        .and_then(|first| first.checked_add_signed(TimeDelta::days(i64::from(d) - 1)))
        .ok_or_else(bad_date)
}

fn date_time(
    y: u16,
    m: u8,
    d: u8,
    (hour, min, sec, micro): (u32, u32, u32, u32),
    loc: TimeZone,
) -> Result<NaiveDateTime, DbError> {
    if (y, m, d, hour, min, sec, micro) == (0, 0, 0, 0, 0, 0, 0) {
        return Ok(zero_time());
    }
    let clock = NaiveTime::from_hms_micro_opt(hour, min, sec, micro).ok_or_else(bad_date)?;
    Ok(loc.to_utc(date(y, m, d)?.and_time(clock)))
}

/// Reads `len` ASCII digits at `at`.
fn digits(b: &[u8], at: usize, len: usize) -> Option<u32> {
    b.get(at..at + len)?.iter().try_fold(0u32, |n, c| c.is_ascii_digit().then(|| n * 10 + u32::from(c - b'0')))
}

fn parse_date(b: &[u8]) -> Result<NaiveDate, DbError> {
    let parts = || {
        if b.get(4) != Some(&b'-') || b.get(7) != Some(&b'-') {
            return None;
        }
        Some((digits(b, 0, 4)?.try_into().ok()?, digits(b, 5, 2)?.try_into().ok()?, digits(b, 8, 2)?.try_into().ok()?))
    };
    let (y, m, d) = parts().ok_or_else(|| invalid_time(b))?;
    date(y, m, d)
}

/// `YYYY-MM-DD[ HH:MM:SS[.ffffff]]`
fn parse_date_time(b: &[u8], loc: TimeZone) -> Result<NaiveDateTime, DbError> {
    let parts = || {
        if b.get(4) != Some(&b'-') || b.get(7) != Some(&b'-') {
            return None;
        }
        let clock = match b.len() {
            10 => (0, 0, 0, 0),
            19 | 21..=26 if b[10] == b' ' && b[13] == b':' && b[16] == b':' => {
                let fraction = b.len().saturating_sub(20);
                let micro = match fraction {
                    0 => 0,
                    _ if b[19] != b'.' => return None,
                    n => digits(b, 20, n)? * 10u32.pow(6 - u32::try_from(n).ok()?),
                };
                (digits(b, 11, 2)?, digits(b, 14, 2)?, digits(b, 17, 2)?, micro)
            }
            _ => return None,
        };
        let ymd =
            (digits(b, 0, 4)?.try_into().ok()?, digits(b, 5, 2)?.try_into().ok()?, digits(b, 8, 2)?.try_into().ok()?);
        Some((ymd, clock))
    };
    let ((y, m, d), clock) = parts().ok_or_else(|| invalid_time(b))?;
    date_time(y, m, d, clock, loc)
}

fn invalid_time(b: &[u8]) -> DbError {
    DbError::Other(format!("invalid time bytes: {}", String::from_utf8_lossy(b)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        for (text, want) in [
            ("2024-02-29", "2024-02-29T00:00:00"),
            ("2024-02-29 01:02:03", "2024-02-29T01:02:03"),
            ("2024-02-29 01:02:03.4", "2024-02-29T01:02:03.400"),
            ("2024-02-29 01:02:03.000456", "2024-02-29T01:02:03.000456"),
            ("0000-00-00", "0001-01-01T00:00:00"),
            ("0000-00-00 00:00:00.000", "0001-01-01T00:00:00"),
            ("2024-00-10 00:00:00", "2023-12-10T00:00:00"),
            ("2024-03-00 05:06:07", "2024-02-29T05:06:07"),
            ("0000-01-01 00:00:00", "0000-01-01T00:00:00"),
            ("9999-12-31 23:59:59.999999", "9999-12-31T23:59:59.999999"),
        ] {
            let want: NaiveDateTime = want.parse().unwrap();
            assert_eq!(parse_date_time(text.as_bytes(), TimeZone::Utc).unwrap(), want, "{text}");
            assert_eq!(parse_date(text.as_bytes()).unwrap(), want.date(), "{text}");
        }
        for text in [
            "",
            "2024",
            "2024-02-29 01:02",
            "2024/02/29",
            "2024-02-29T01:02:03",
            "2024-02-29 25:00:00",
            "2024-02-29 01:02:03,5",
        ] {
            assert!(parse_date_time(text.as_bytes(), TimeZone::Utc).is_err(), "{text}");
        }
        // A zero date is no point in time; a zone does not move it.
        let tz = TimeZone::Named(chrono_tz::Asia::Tokyo);
        assert_eq!(parse_date_time(b"0000-00-00 00:00:00", tz).unwrap(), zero_time());
        assert_eq!(parse_date_time(b"2024-01-01 09:00:00", tz).unwrap().to_string(), "2024-01-01 00:00:00");
    }

    #[test]
    fn times() {
        for (args, want) in [
            ((0, true, 34, 22, 59, 59, 0), "-838:59:59"),
            ((3, false, 0, 10, 11, 12, 500_000), "10:11:12.500"),
            ((6, true, 0, 0, 0, 1, 2), "-00:00:01.000002"),
            ((NOT_FIXED, false, 1, 0, 0, 0, 7), "24:00:00"),
            ((3, false, 0, 0, 0, 0, 0), "00:00:00.000"),
        ] {
            let (dec, neg, days, h, m, s, us) = args;
            assert_eq!(time(dec, neg, days, h, m, s, us).as_str(), Some(want));
        }
    }
}
