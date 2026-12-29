//! Input coercion: variables, arguments and literals (graphql-go's
//! values.go plus isValidLiteralValue).

use std::fmt::Write;
use std::sync::Arc;

use crate::ast::{self, ValueKind, ValueNode};
use crate::error::{FieldError, GqlError, Location};
use crate::exec::to_json_string;
use crate::gofmt::{format_json_value, quote};
use crate::schema::Schema;
use crate::types::{Args, EnumDef, TypeDef, TypeRef};
use crate::validation::{MAX_ERROR_BYTES, MAX_ERRORS};
use crate::value::{Map, Value};

/// Null, or a NaN: both complete to null and count as "not supplied".
pub fn is_nullish(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::Float(f) => f.is_nan(),
        _ => false,
    }
}

fn some(v: Option<Value>) -> Option<Value> {
    v.filter(|v| !is_nullish(v))
}

impl From<ast::Loc> for Location {
    fn from(l: ast::Loc) -> Self {
        Location { line: l.line, column: l.column }
    }
}

/// Coerces the request's variables to the types the operation declares.
/// Fails on the first invalid one.
///
/// A variable sent as null is present as null; one not sent at all (and
/// without a default) is absent. The difference matters inside input objects:
/// an absent variable leaves the field out (in a filter, it makes the field
/// an error), a null one sets it to null (see [`value_from_ast`]). graphql-go
/// dropped both, so `{id: {_eq: $v}}` with `$v = null` matched every row.
pub fn get_variable_values(
    schema: &Schema,
    definitions: &[ast::VariableDefinition],
    inputs: &Map,
) -> Result<Map, GqlError> {
    let mut values = Map::new();
    for def in definitions {
        let name = &def.variable.value;
        if let Some(v) = get_variable_value(schema, def, inputs.get(name))? {
            values.insert(name.clone(), v);
        }
    }
    Ok(values)
}

fn get_variable_value(
    schema: &Schema,
    def: &ast::VariableDefinition,
    sent: Option<&Value>,
) -> Result<Option<Value>, GqlError> {
    let input = sent.unwrap_or(&Value::Null);
    let name = &def.variable.value;
    let fail = |message: String| Err(GqlError::at(message, vec![def.loc.into()]));
    let Some(ty) = type_from_ast(schema, &def.ty).filter(|t| schema.is_input_type(t)) else {
        return fail(format!(
            "Variable \"${name}\" expected value of type \"{}\" which cannot be used as an input type.",
            print_type(&def.ty)
        ));
    };
    let (valid, messages) = is_valid_input_value(schema, input, &ty);
    if valid {
        return Ok(match (sent, &def.default_value) {
            (None, Some(default)) => Some(value_from_ast(schema, Some(default), &ty, None)),
            (None, None) => None,
            (Some(_), _) => Some(coerce_value(schema, &ty, input)),
        });
    }
    if sent.is_none() {
        return fail(format!("Variable \"${name}\" of required type \"{}\" was not provided.", print_type(&def.ty)));
    }
    if is_nullish(input) {
        return fail(format!("Variable \"${name}\" of non-null type \"{}\" must not be null.", print_type(&def.ty)));
    }
    let mut message = format!("Variable \"${name}\" got invalid value {}.", html_escape(&to_json_string(input)));
    for m in messages {
        message.push('\n');
        message.push_str(&m);
    }
    fail(message)
}

/// Go's json.Marshal escapes these in strings; the message shows its output.
fn html_escape(json: &str) -> String {
    let mut out = String::with_capacity(json.len());
    for c in json.chars() {
        match c {
            '<' => out.push_str("\\u003c"),
            '>' => out.push_str("\\u003e"),
            '&' => out.push_str("\\u0026"),
            c => out.push(c),
        }
    }
    out
}

/// Coerces the arguments of a field or directive. Arguments that are neither
/// supplied nor defaulted are absent.
pub fn get_argument_values(schema: &Schema, defs: &Args, args: &[ast::Argument], variables: &Map) -> Map {
    let mut out = Map::new();
    for (name, def) in defs {
        // The last one wins, should validation have been skipped.
        let node = args.iter().rev().find(|a| a.name.value == *name).map(|a| &a.value);
        let v = some(Some(value_from_ast(schema, node, &def.ty, Some(variables))));
        if let Some(v) = v.or_else(|| some(def.default_value.clone())) {
            out.insert(name.clone(), v);
        }
    }
    out
}

/// Coerces an (already valid) runtime value, e.g. a variable, to a type.
pub fn coerce_value(schema: &Schema, ty: &TypeRef, value: &Value) -> Value {
    if is_nullish(value) {
        return Value::Null;
    }
    match ty {
        TypeRef::NonNull(t) => coerce_value(schema, t, value),
        TypeRef::List(t) => match value {
            Value::List(items) => Value::list(items.iter().map(|v| coerce_value(schema, t, v)).collect()),
            _ => Value::list(vec![coerce_value(schema, t, value)]),
        },
        TypeRef::Named(name) => match schema.get_type(name) {
            Some(TypeDef::InputObject(def)) => {
                let mut obj = Map::new();
                for (name, field) in &def.fields {
                    // A field sent as null stays null; one not sent gets its
                    // default, if any.
                    let v = match value.as_map().and_then(|m| m.get(name)) {
                        Some(v) => Some(coerce_value(schema, &field.ty, v)),
                        None => some(field.default_value.clone()),
                    };
                    if let Some(v) = v {
                        obj.insert(name.clone(), v);
                    }
                }
                Value::map(obj)
            }
            Some(TypeDef::Scalar(s)) => some((s.parse_value)(value)).unwrap_or_default(),
            Some(TypeDef::Enum(e)) => parse_enum(e, value).unwrap_or_default(),
            _ => Value::Null,
        },
    }
}

fn parse_enum(e: &EnumDef, value: &Value) -> Option<Value> {
    some(e.values.get(value.as_str()?).map(|v| v.value.clone()))
}

/// The internal value of a literal; null when it does not fit the type, or
/// is `null`. Variables are taken as they are (they were coerced already).
pub fn value_from_ast(schema: &Schema, node: Option<&ValueNode>, ty: &TypeRef, variables: Option<&Map>) -> Value {
    let Some(node) = node.filter(|n| !matches!(n.kind, ValueKind::Null)) else {
        return Value::Null;
    };
    if let ValueKind::Variable(name) = &node.kind {
        return variables.and_then(|v| v.get(&name.value)).cloned().unwrap_or_default();
    }
    match ty {
        TypeRef::NonNull(t) => value_from_ast(schema, Some(node), t, variables),
        TypeRef::List(t) => match &node.kind {
            ValueKind::List(items) => {
                Value::list(items.iter().map(|n| value_from_ast(schema, Some(n), t, variables)).collect())
            }
            _ => Value::list(vec![value_from_ast(schema, Some(node), t, variables)]),
        },
        TypeRef::Named(name) => match schema.get_type(name) {
            Some(TypeDef::InputObject(def)) => {
                let ValueKind::Object(fields) = &node.kind else {
                    return Value::Null;
                };
                let mut obj = Map::new();
                for (name, field) in &def.fields {
                    // A field given as a variable that was not sent is left
                    // out (or defaulted), except in a filter; one sent as null
                    // is null, so that a null comparison or value reaches the
                    // resolver instead of vanishing from the filter.
                    let v = match fields.iter().rev().find(|f| f.name.value == *name) {
                        Some(f) => match &f.value.kind {
                            ValueKind::Variable(var) => match variables.and_then(|v| v.get(&var.value)) {
                                Some(v) => Some(v.clone()),
                                None => some(field.default_value.clone()).or_else(|| def.filter.then(|| unsent(var))),
                            },
                            _ => Some(value_from_ast(schema, Some(&f.value), &field.ty, variables)),
                        },
                        None => some(field.default_value.clone()),
                    };
                    if let Some(v) = v {
                        obj.insert(name.clone(), v);
                    }
                }
                Value::map(obj)
            }
            Some(TypeDef::Scalar(s)) => (s.parse_literal)(node).unwrap_or_default(),
            Some(TypeDef::Enum(e)) => enum_from_literal(e, node).unwrap_or_default(),
            _ => Value::Null,
        },
    }
}

/// What a filter field given an unsent variable is coerced to.
fn unsent(var: &ast::Name) -> Value {
    let message = format!("variable ${} was not provided; send it or remove the condition", var.value);
    Value::Error(Arc::new(FieldError::new(message)))
}

fn enum_from_literal(e: &EnumDef, node: &ValueNode) -> Option<Value> {
    match &node.kind {
        ValueKind::Enum(name) => e.values.get(name).map(|v| v.value.clone()),
        _ => None,
    }
}

/// The type a document names; `None` when the schema does not have it.
pub fn type_from_ast(schema: &Schema, ty: &ast::Type) -> Option<TypeRef> {
    Some(match ty {
        ast::Type::Named(n) => TypeRef::Named(schema.get_type(&n.name.value)?.name().clone()),
        ast::Type::List(t, _) => type_from_ast(schema, t)?.list(),
        ast::Type::NonNull(t, _) => type_from_ast(schema, t)?.non_null(),
    })
}

/// Why a value does not fit its type. Each reason starts with the fields and
/// list elements that lead to it, so together they can be far larger than the
/// value: 1 MiB of variables could make GBs. They are written once, with the
/// path of the moment, and only up to the limits of [`crate::validation`].
#[derive(Default)]
struct Reasons<'a> {
    path: Vec<Step<'a>>,
    list: Vec<String>,
    bytes: usize,
    /// The limit was exceeded: nothing more is looked at.
    cut: bool,
}

enum Step<'a> {
    Field(&'a str),
    /// With the number of reasons there were before this element. graphql-go
    /// numbers the reasons of one element, not the elements; clients see "In
    /// element #1" for every simple mismatch.
    Element(usize),
}

impl<'a> Reasons<'a> {
    fn add(&mut self, reason: impl FnOnce() -> String) {
        if self.cut {
            return;
        }
        if self.list.len() >= MAX_ERRORS || self.bytes >= MAX_ERROR_BYTES {
            self.cut = true;
            return self.list.push("Too many errors, error limit reached.".into());
        }
        let mut message = String::new();
        for step in &self.path {
            // Writing to a String cannot fail.
            let _ = match step {
                Step::Field(name) => write!(message, "In field \"{name}\": "),
                Step::Element(before) => write!(message, "In element #{}: ", self.list.len() - before + 1),
            };
        }
        message.push_str(&reason());
        self.bytes += message.len();
        self.list.push(message);
    }

    fn at(&mut self, step: Step<'a>, check: impl FnOnce(&mut Self)) {
        self.path.push(step);
        check(self);
        self.path.pop();
    }

    fn check_input(&mut self, schema: &'a Schema, value: &Value, ty: &'a TypeRef) {
        if self.cut {
            return;
        }
        if is_nullish(value) {
            if let TypeRef::NonNull(t) = ty {
                self.add(|| found_null(t));
            }
            return;
        }
        let name = match ty {
            TypeRef::NonNull(t) => return self.check_input(schema, value, t),
            TypeRef::List(t) => {
                let Value::List(items) = value else { return self.check_input(schema, value, t) };
                for v in items.iter() {
                    self.at(Step::Element(self.list.len()), |r| r.check_input(schema, v, t));
                }
                return;
            }
            TypeRef::Named(name) => name,
        };
        let ok = match schema.get_type(name) {
            Some(TypeDef::InputObject(def)) => {
                let Some(map) = value.as_map() else { return self.add(|| not_an_object(name)) };
                for k in map.keys().filter(|k| !def.fields.contains_key(*k)) {
                    self.add(|| unknown_field(k));
                }
                // The others are absent and may be.
                let mut fields: Vec<_> =
                    def.fields.iter().filter(|(n, f)| f.ty.is_non_null() || map.contains_key(*n)).collect();
                fields.sort_unstable_by_key(|(n, _)| *n);
                for (name, field) in fields {
                    self.at(Step::Field(name), |r| r.check_input(schema, value.key(name), &field.ty));
                }
                return;
            }
            Some(TypeDef::Scalar(s)) => some((s.parse_value)(value)).is_some(),
            Some(TypeDef::Enum(e)) => parse_enum(e, value).is_some(),
            _ => true,
        };
        if !ok {
            self.add(|| format!("Expected type \"{name}\", found \"{}\".", format_json_value(value)));
        }
    }
}

/// Whether a runtime value (a variable) is acceptable for an input type,
/// with the reasons when it is not (the first ones, if there are very many).
pub fn is_valid_input_value(schema: &Schema, value: &Value, ty: &TypeRef) -> (bool, Vec<String>) {
    let mut reasons = Reasons::default();
    reasons.check_input(schema, value, ty);
    (reasons.list.is_empty(), reasons.list)
}

/// Whether a literal (`None` = absent) is acceptable for an input type, with
/// the reasons when it is not. Variables are assumed to fit. The reasons are
/// not limited here: [`crate::validate`] checks beforehand what they cost.
pub fn is_valid_literal_value(schema: &Schema, ty: &TypeRef, node: Option<&ValueNode>) -> (bool, Vec<String>) {
    // `null` fits where leaving the value out does.
    let Some(node) = node.filter(|n| !matches!(n.kind, ValueKind::Null)) else {
        return match ty {
            TypeRef::NonNull(t) => (false, vec![found_null(t)]),
            _ => (true, Vec::new()),
        };
    };
    if matches!(node.kind, ValueKind::Variable(_)) {
        return (true, Vec::new());
    }
    match ty {
        TypeRef::NonNull(t) => is_valid_literal_value(schema, t, Some(node)),
        TypeRef::List(t) => match &node.kind {
            ValueKind::List(items) => all_elements(items.iter().map(|n| is_valid_literal_value(schema, t, Some(n)).1)),
            _ => is_valid_literal_value(schema, t, Some(node)),
        },
        TypeRef::Named(name) => {
            let ok = match schema.get_type(name) {
                Some(TypeDef::InputObject(def)) => {
                    let ValueKind::Object(given) = &node.kind else {
                        return (false, vec![not_an_object(name)]);
                    };
                    let mut messages: Vec<String> = given
                        .iter()
                        .filter(|f| !def.fields.contains_key(&f.name.value))
                        .map(|f| unknown_field(&f.name.value))
                        .collect();
                    let mut fields: Vec<_> = def.fields.iter().collect();
                    fields.sort_unstable_by_key(|(n, _)| *n);
                    for (name, field) in fields {
                        let v = given.iter().rev().find(|f| f.name.value == *name).map(|f| &f.value);
                        let (_, inner) = is_valid_literal_value(schema, &field.ty, v);
                        messages.extend(inner.iter().map(|m| in_field(name, m)));
                    }
                    return (messages.is_empty(), messages);
                }
                Some(TypeDef::Scalar(s)) => some((s.parse_literal)(node)).is_some(),
                Some(TypeDef::Enum(e)) => some(enum_from_literal(e, node)).is_some(),
                _ => true,
            };
            if ok {
                return (true, Vec::new());
            }
            (false, vec![format!("Expected type \"{name}\", found {}.", print_value(node))])
        }
    }
}

/// graphql-go numbers the messages of one element, not the elements; clients
/// see "In element #1" for every simple mismatch.
fn all_elements(elements: impl Iterator<Item = Vec<String>>) -> (bool, Vec<String>) {
    let messages: Vec<String> =
        elements.flat_map(|m| m.into_iter().enumerate().map(|(i, m)| format!("In element #{}: {m}", i + 1))).collect();
    (messages.is_empty(), messages)
}

fn found_null(of: &TypeRef) -> String {
    format!("Expected \"{of}!\", found null.")
}
fn not_an_object(name: &str) -> String {
    format!("Expected \"{name}\", found not an object.")
}
fn unknown_field(name: &str) -> String {
    format!("In field \"{name}\": Unknown field.")
}
fn in_field(name: &str, message: &str) -> String {
    format!("In field \"{name}\": {message}")
}

/// A type reference as written in a document.
pub fn print_type(t: &ast::Type) -> String {
    match t {
        ast::Type::Named(n) => n.name.value.to_string(),
        ast::Type::List(t, _) => format!("[{}]", print_type(t)),
        ast::Type::NonNull(t, _) => format!("{}!", print_type(t)),
    }
}

/// A literal, formatted by graphql-go's printer.
pub fn print_value(n: &ValueNode) -> String {
    let mut out = String::new();
    write_node(n, &mut out);
    out
}

fn write_node(n: &ValueNode, out: &mut String) {
    match &n.kind {
        ValueKind::Variable(name) => {
            out.push('$');
            out.push_str(&name.value);
        }
        ValueKind::Int(s) | ValueKind::Float(s) | ValueKind::Enum(s) => out.push_str(s),
        ValueKind::String(s) => out.push_str(&quote(s)),
        ValueKind::Boolean(b) => out.push_str(if *b { "true" } else { "false" }),
        ValueKind::Null => out.push_str("null"),
        ValueKind::List(items) => {
            out.push('[');
            for (i, v) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_node(v, out);
            }
            out.push(']');
        }
        ValueKind::Object(fields) => {
            out.push('{');
            for (i, f) in fields.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                out.push_str(&f.name.value);
                out.push_str(": ");
                write_node(&f.value, out);
            }
            out.push('}');
        }
    }
}

/// The name of the enum value with this internal value.
pub(crate) fn serialize_enum(e: &EnumDef, value: &Value) -> Option<Arc<str>> {
    e.values.iter().find(|(_, v)| v.value == *value).map(|(n, _)| n.clone())
}

#[cfg(test)]
#[path = "values_tests.rs"]
mod tests;
