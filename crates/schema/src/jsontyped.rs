//! Typed JSON columns (json_types + `tables.<t>.columns.<c>.json_type`).
//!
//! A JSON column with a declared shape is exposed as a GraphQL object type (or
//! a list of one) instead of the opaque JSON scalar, so clients select
//! sub-fields and introspection shows the shape. The column is still read
//! whole; each field then reads its key from the decoded object. The database
//! does not enforce the shape, so every field is nullable: a missing key is
//! null, and a value of the wrong kind (a string where an Int is declared, an
//! array where an object is) is null with a json_shape_mismatch error on that
//! field (or, inside a list, on that element); the rest of the response is
//! unaffected.
//!
//! A role that cannot read a column does not even see its types: definitions
//! nothing refers to are not part of the schema. Writes and `where` keep
//! taking the JSON scalar.

use std::sync::Arc;

use gqlgate_catalog::Column;
use gqlgate_config::{JsonTypeRef, is_json_scalar, parse_json_type_ref};
use gqlgate_graphql::{FieldDef, FieldError, ObjectDef, Resolved, Resolver, TypeDef, TypeRef, Value};

use crate::errors::CODE_JSON_SHAPE_MISMATCH;
use crate::runtime::{RoleView, TableInfo};

/// The output field of a JSON column with a declared shape (without its docs).
pub(crate) fn column_field(ti: &TableInfo, col: &Column, shape: &JsonTypeRef) -> FieldDef {
    let place = format!("{}.{}", ti.type_name, ti.field_of(&col.name));
    typed_field(shape.clone(), col.name.clone(), place)
}

/// The object types of every declared JSON shape.
pub(crate) fn types(rv: &RoleView) -> Vec<TypeDef> {
    let object = |(name, jt): (&Arc<str>, &gqlgate_config::JsonType)| {
        let field = |(field, def): (&String, &Option<gqlgate_config::JsonField>)| {
            // Validated with the config.
            let def = def.as_ref()?;
            let shape = parse_json_type_ref(&def.r#type).ok()?;
            let typed = typed_field(shape, def.json_key(field).into(), format!("{name}.{field}"));
            Some((field.as_str().into(), typed.describe(&def.description).deprecate(&def.deprecated)))
        };
        TypeDef::Object(ObjectDef {
            name: name.clone(),
            description: Some(jt.description.clone()).filter(|d| !d.is_empty()),
            fields: jt.fields.iter().filter_map(field).collect(),
            ..Default::default()
        })
    };
    rv.shared.model.json_types.iter().map(object).collect()
}

/// A field reading `key` of its parent and checking it against `shape`.
fn typed_field(shape: JsonTypeRef, key: Arc<str>, place: String) -> FieldDef {
    let mut ty = TypeRef::named(shape.name.as_str());
    for _ in 0..shape.lists {
        ty = ty.list();
    }
    FieldDef::new(ty, Resolver::new(move |p| Resolved::Ready(coerce_json(&shape, p.source.key(&key), &place))))
}

/// Checks a decoded JSON value against a declared type and returns it in the
/// form the GraphQL type serializes. Objects are only checked to be objects
/// (their fields check themselves when selected); lists are checked element by
/// element. A mismatch is a json_shape_mismatch error; inside a list only the
/// mismatched element is null, so one bad element does not discard the others.
fn coerce_json(shape: &JsonTypeRef, v: &Value, place: &str) -> Result<Value, FieldError> {
    coerce(&shape.name, shape.lists, v, place, &mut Vec::new())
}

/// `path` holds the list indexes from `place` down to `v`.
fn coerce(name: &str, lists: usize, v: &Value, place: &str, path: &mut Vec<usize>) -> Result<Value, FieldError> {
    let fits = match (name, v) {
        (_, Value::Null) => return Ok(Value::Null),
        _ if lists > 0 => match v {
            Value::List(items) => {
                let mut out = Vec::with_capacity(items.len());
                for (i, item) in items.iter().enumerate() {
                    path.push(i);
                    out.push(coerce(name, lists - 1, item, place, path).unwrap_or_else(Value::from));
                    path.pop();
                }
                return Ok(Value::list(out));
            }
            _ => false,
        },
        ("JSON", _) | ("String", Value::Str(_)) | ("Boolean", Value::Bool(_)) => true,
        ("Float", v) => match json_number(v) {
            Some(f) => return Ok(Value::Float(f)),
            None => false,
        },
        ("Int", v) => match json_number(v) {
            Some(f) if f.trunc() == f && in_int_range(f) => return Ok(Value::Int(f as i64)),
            _ => false,
        },
        ("String" | "Boolean", _) => false,
        // A declared object type.
        (_, v) => matches!(v, Value::Map(_)),
    };
    if fits {
        return Ok(v.clone());
    }
    let index: String = path.iter().map(|i| format!("[{i}]")).collect();
    Err(FieldError::coded(
        CODE_JSON_SHAPE_MISMATCH,
        format!("{place}{index}: the stored JSON holds {} where {} is declared", json_kind(v), describe(name, lists)),
    ))
}

fn json_number(v: &Value) -> Option<f64> {
    match v {
        Value::Float(f) => Some(*f),
        Value::Int(n) => Some(*n as f64),
        Value::UInt(n) => Some(*n as f64),
        _ => None,
    }
}

fn in_int_range(f: f64) -> bool {
    (f64::from(i32::MIN)..=f64::from(i32::MAX)).contains(&f)
}

fn describe(name: &str, lists: usize) -> String {
    let shape = format!("{}{name}{}", "[".repeat(lists), "]".repeat(lists));
    let article = if lists > 0 {
        "a list"
    } else if name == "Int" {
        "an"
    } else if is_json_scalar(name) {
        "a"
    } else {
        "an object"
    };
    format!("{article} {shape}")
}

/// Names the kind of a decoded JSON value for error messages (never the value
/// itself).
fn json_kind(v: &Value) -> &'static str {
    match v {
        Value::Str(_) => "a string",
        Value::Bool(_) => "a boolean",
        Value::Map(_) => "an object",
        Value::List(_) => "an array",
        v => match json_number(v) {
            Some(f) if f.trunc() != f => "a fractional number",
            Some(f) if !in_int_range(f) => "a number outside the 32-bit Int range",
            Some(_) => "a number",
            None => "another kind of value",
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::json;

    fn shape(s: &str) -> JsonTypeRef {
        parse_json_type_ref(s).expect(s)
    }

    #[test]
    fn values_are_checked_against_their_type() {
        for (ty, stored, want) in [
            ("Int", "3", Ok("3")),
            ("Int", "3.0", Ok("3")),
            (
                "Int",
                "3e10",
                Err("f: the stored JSON holds a number outside the 32-bit Int range where an Int is declared"),
            ),
            ("Int", "1.5", Err("f: the stored JSON holds a fractional number where an Int is declared")),
            ("Int", r#""3""#, Err("f: the stored JSON holds a string where an Int is declared")),
            ("Int", "null", Ok("null")),
            ("Float", "2.5", Ok("2.5")),
            ("Float", "true", Err("f: the stored JSON holds a boolean where a Float is declared")),
            ("Boolean", "true", Ok("true")),
            ("Boolean", "1", Err("f: the stored JSON holds a number where a Boolean is declared")),
            ("String", r#""s""#, Ok(r#""s""#)),
            ("JSON", r#"["x"]"#, Ok(r#"["x"]"#)),
            ("[[Int]]", "[[1], null]", Ok("[[1], null]")),
            ("[[Int]]", r#""x""#, Err("f: the stored JSON holds a string where a list [[Int]] is declared")),
            ("Thing", "{}", Ok("{}")),
            ("Thing", "[1]", Err("f: the stored JSON holds an array where an object Thing is declared")),
        ] {
            match (coerce_json(&shape(ty), &json(stored), "f"), want) {
                (Ok(got), Ok(want)) => assert_eq!(got, json(want), "{ty} {stored}"),
                (Err(got), Err(want)) => {
                    assert_eq!(got.message, want);
                    assert_eq!(got.code(), Some(CODE_JSON_SHAPE_MISMATCH));
                }
                (got, want) => panic!("{ty} {stored} = {got:?}, want {want:?}"),
            }
        }
        // A whole Int is a Float too.
        assert_eq!(coerce_json(&shape("Float"), &json("2"), "f").expect("a number"), Value::Float(2.0));
    }

    /// A mismatched element fails alone; the others are kept.
    #[test]
    fn one_bad_element_does_not_discard_the_list() {
        for (ty, stored, path, want) in [
            ("[[Int]]", "[1, [2]]", &[0][..], "f[0]: the stored JSON holds a number where a list [Int] is declared"),
            (
                "[[Int]]",
                r#"[[2], [2, "x"]]"#,
                &[1, 1],
                "f[1][1]: the stored JSON holds a string where an Int is declared",
            ),
            ("[String]", r#"["a", 2, "c"]"#, &[1], "f[1]: the stored JSON holds a number where a String is declared"),
            (
                "[Thing]",
                r#"[{}, "oops"]"#,
                &[1],
                "f[1]: the stored JSON holds a string where an object Thing is declared",
            ),
        ] {
            let list = coerce_json(&shape(ty), &json(stored), "f").expect("the list itself must not fail");
            let mut errors = Vec::new();
            find_errors(&list, &mut Vec::new(), &mut errors);
            assert_eq!(errors, [(path.to_vec(), want.to_string())], "{ty} {stored}");
        }
    }

    fn find_errors(v: &Value, path: &mut Vec<usize>, out: &mut Vec<(Vec<usize>, String)>) {
        match v {
            Value::Error(e) => out.push((path.clone(), e.message.clone())),
            Value::List(items) => {
                for (i, item) in items.iter().enumerate() {
                    path.push(i);
                    find_errors(item, path, out);
                    path.pop();
                }
            }
            _ => {}
        }
    }
}
