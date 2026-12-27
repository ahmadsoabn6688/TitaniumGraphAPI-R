//! The built-in scalars with graphql-go's coercions (its scalars.go).

use std::sync::{Arc, LazyLock};

use crate::ast::ValueKind;
use crate::gofmt::{format_value, parse_float};
use crate::types::{ParseLiteralFn, ParseValueFn, ScalarDef};
use crate::value::Value;

type Lazy = LazyLock<Arc<ScalarDef>>;

fn scalar(name: &str, description: &str, coerce: ParseValueFn, parse_literal: ParseLiteralFn) -> Arc<ScalarDef> {
    Arc::new(ScalarDef {
        name: name.into(),
        description: Some(description.into()),
        serialize: coerce,
        parse_value: coerce,
        parse_literal,
    })
}

static INT: Lazy = Lazy::new(|| {
    scalar(
        "Int",
        "The `Int` scalar type represents non-fractional signed whole numeric values. Int can represent values \
         between -(2^31) and 2^31 - 1. ",
        coerce_int,
        |n| match &n.kind {
            // Literals are not limited to 32 bits.
            ValueKind::Int(s) => s.parse().ok().map(Value::Int),
            _ => None,
        },
    )
});
static FLOAT: Lazy = Lazy::new(|| {
    scalar(
        "Float",
        "The `Float` scalar type represents signed double-precision fractional values as specified by \
         [IEEE 754](http://en.wikipedia.org/wiki/IEEE_floating_point). ",
        coerce_float,
        |n| match &n.kind {
            ValueKind::Float(s) | ValueKind::Int(s) => parse_float(s).map(Value::Float),
            _ => None,
        },
    )
});
static STRING: Lazy = Lazy::new(|| {
    scalar(
        "String",
        "The `String` scalar type represents textual data, represented as UTF-8 character sequences. The String \
         type is most often used by GraphQL to represent free-form human-readable text.",
        coerce_string,
        |n| match &n.kind {
            ValueKind::String(s) => Some(Value::Str(s.clone())),
            _ => None,
        },
    )
});
static BOOLEAN: Lazy = Lazy::new(|| {
    scalar("Boolean", "The `Boolean` scalar type represents `true` or `false`.", coerce_bool, |n| match n.kind {
        ValueKind::Boolean(b) => Some(Value::Bool(b)),
        _ => None,
    })
});
static ID: Lazy = Lazy::new(|| {
    scalar(
        "ID",
        "The `ID` scalar type represents a unique identifier, often used to refetch an object or as key for a \
         cache. The ID type appears in a JSON response as a String; however, it is not intended to be \
         human-readable. When expected as an input type, any string (such as `\"4\"`) or integer (such as `4`) \
         input value will be accepted as an ID.",
        coerce_string,
        |n| match &n.kind {
            ValueKind::Int(s) | ValueKind::String(s) => Some(Value::Str(s.clone())),
            _ => None,
        },
    )
});

pub fn int() -> Arc<ScalarDef> {
    INT.clone()
}
pub fn float() -> Arc<ScalarDef> {
    FLOAT.clone()
}
pub fn string() -> Arc<ScalarDef> {
    STRING.clone()
}
pub fn boolean() -> Arc<ScalarDef> {
    BOOLEAN.clone()
}
pub fn id() -> Arc<ScalarDef> {
    ID.clone()
}
pub(crate) fn builtin() -> [Arc<ScalarDef>; 5] {
    [int(), float(), string(), boolean(), id()]
}

/// A 32-bit integer. Fractions are truncated, numeric strings parsed.
pub fn coerce_int(v: &Value) -> Option<Value> {
    match v {
        Value::Bool(b) => Some(Value::Int((*b).into())),
        Value::Int(n) => i32::try_from(*n).ok().map(Value::from),
        Value::Float(f) => (*f >= f64::from(i32::MIN) && *f <= f64::from(i32::MAX)).then_some(Value::Int(*f as i64)),
        Value::Str(s) => coerce_int(&Value::Float(parse_float(s)?)),
        _ => None,
    }
}

pub fn coerce_float(v: &Value) -> Option<Value> {
    Some(Value::Float(match v {
        Value::Bool(b) => f64::from(u8::from(*b)),
        Value::Int(n) => *n as f64,
        Value::UInt(n) => *n as f64,
        Value::Float(f) => *f,
        Value::Str(s) => parse_float(s)?,
        _ => return None,
    }))
}

/// Any value, printed like Go's `%v`.
pub fn coerce_string(v: &Value) -> Option<Value> {
    match v {
        Value::Str(_) => Some(v.clone()),
        Value::Null | Value::Any(_) | Value::Error(_) => None,
        _ => Some(format_value(v).into()),
    }
}

/// Truthiness: everything that is not a bool, string or number is false.
pub fn coerce_bool(v: &Value) -> Option<Value> {
    Some(Value::Bool(match v {
        Value::Bool(b) => *b,
        Value::Str(s) => !matches!(&**s, "" | "false"),
        Value::Float(f) => *f != 0.0,
        Value::Int(n) => *n != 0,
        Value::UInt(n) => *n != 0,
        _ => false,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::{Loc, ValueNode};

    fn s(v: &str) -> Value {
        v.into()
    }

    // scalars_serialization_test.go and scalars_test.go.
    #[test]
    fn int_coercion() {
        for (v, want) in [
            (Value::Int(1), Some(1)),
            (Value::Int(0), Some(0)),
            (Value::Int(-1), Some(-1)),
            (Value::Int(2147483647), Some(2147483647)),
            (Value::Int(-2147483648), Some(-2147483648)),
            (Value::Int(2147483648), None),
            (Value::Int(-2147483649), None),
            (Value::UInt(u64::MAX), None),
            (Value::Float(0.1), Some(0)),
            (Value::Float(1.1), Some(1)),
            (Value::Float(-1.1), Some(-1)),
            (Value::Float(1e5), Some(100000)),
            (Value::Float(5.0), Some(5)),
            (Value::Float(9876504321.0), None),
            (Value::Float(-9876504321.0), None),
            (Value::Float(1e100), None),
            (Value::Float(-1e100), None),
            (Value::Float(f64::NAN), None),
            (s("-1.1"), Some(-1)),
            (s("one"), None),
            (s(""), None),
            (Value::Bool(false), Some(0)),
            (Value::Bool(true), Some(1)),
            (Value::list(vec![]), None),
            (Value::Bytes(b"1"[..].into()), None),
        ] {
            assert_eq!(coerce_int(&v), want.map(|n: i64| Value::Int(n)), "{v:?}");
        }
    }

    #[test]
    fn float_coercion() {
        for (v, want) in [
            (Value::Int(1), Some(1.0)),
            (Value::Int(-1), Some(-1.0)),
            (Value::UInt(u64::MAX), Some(1.8446744073709552e19)),
            (Value::Float(1.1), Some(1.1)),
            (s("-1.1"), Some(-1.1)),
            (s("one"), None),
            (Value::Bool(false), Some(0.0)),
            (Value::Bool(true), Some(1.0)),
            (Value::list(vec![]), None),
        ] {
            assert_eq!(coerce_float(&v), want.map(Value::Float), "{v:?}");
        }
    }

    #[test]
    fn string_coercion() {
        for (v, want) in [
            (s("string"), "string"),
            (Value::Int(1), "1"),
            (Value::Float(-1.1), "-1.1"),
            (Value::Bool(true), "true"),
            (Value::Bool(false), "false"),
            (Value::list(vec![Value::Int(1), Value::Int(2)]), "[1 2]"),
        ] {
            assert_eq!(coerce_string(&v), Some(s(want)), "{v:?}");
        }
        assert_eq!(coerce_string(&Value::any(1)), None);
    }

    #[test]
    fn bool_coercion() {
        for (v, want) in [
            (s("true"), true),
            (s("false"), false),
            (s("string"), true),
            (s(""), false),
            (Value::Int(1), true),
            (Value::Int(0), false),
            (Value::Float(0.5), true),
            (Value::UInt(u64::MAX), true),
            (Value::Bool(true), true),
            (Value::Bool(false), false),
            (Value::list(vec![Value::Bool(true)]), false),
        ] {
            assert_eq!(coerce_bool(&v), Some(Value::Bool(want)), "{v:?}");
        }
    }

    #[test]
    fn literals() {
        let node = |kind| ValueNode { kind, loc: Loc::default() };
        let parse = |t: &Arc<ScalarDef>, k: ValueKind| (t.parse_literal)(&node(k));
        assert_eq!(parse(&INT, ValueKind::Int("3000000000".into())), Some(Value::Int(3_000_000_000)));
        assert_eq!(parse(&INT, ValueKind::Int("99999999999999999999".into())), None);
        assert_eq!(parse(&INT, ValueKind::Float("1.0".into())), None);
        assert_eq!(parse(&INT, ValueKind::String("1".into())), None);
        assert_eq!(parse(&FLOAT, ValueKind::Int("2".into())), Some(Value::Float(2.0)));
        assert_eq!(parse(&FLOAT, ValueKind::Float("1e400".into())), None);
        assert_eq!(parse(&STRING, ValueKind::String("x".into())), Some(s("x")));
        assert_eq!(parse(&STRING, ValueKind::Enum("x".into())), None);
        assert_eq!(parse(&BOOLEAN, ValueKind::Boolean(false)), Some(Value::Bool(false)));
        assert_eq!(parse(&BOOLEAN, ValueKind::String("true".into())), None);
        assert_eq!(parse(&ID, ValueKind::Int("007".into())), Some(s("007")));
        assert_eq!(parse(&ID, ValueKind::String("a".into())), Some(s("a")));
        assert_eq!(parse(&ID, ValueKind::Boolean(true)), None);
    }
}
