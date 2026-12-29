//! Helpers of the unit tests: terse schema definitions and execution.

use std::sync::Arc;

use crate::ast::Document;
use crate::exec::*;
use crate::gofmt;
use crate::types::*;
use crate::value::{Map, Value};
use crate::{GqlError, Schema};

/// `[posts!]!`
pub fn ty(s: &str) -> TypeRef {
    if let Some(t) = s.strip_suffix('!') {
        return ty(t).non_null();
    }
    match s.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        Some(t) => ty(t).list(),
        None => TypeRef::named(s),
    }
}

/// A field read from the source by its own name.
pub fn plain(t: &str) -> FieldDef {
    FieldDef::new(ty(t), Resolver::Default)
}

pub fn field(t: &str, f: impl Fn(ResolveParams<'_>) -> Resolved + Send + Sync + 'static) -> FieldDef {
    FieldDef::new(ty(t), Resolver::new(f))
}

pub fn input(t: &str) -> InputValueDef {
    InputValueDef::new(ty(t))
}

pub fn fields(f: Vec<(&str, FieldDef)>) -> Fields {
    f.into_iter().map(|(n, f)| (n.into(), f)).collect()
}

pub fn object(name: &str, f: Vec<(&str, FieldDef)>) -> TypeDef {
    TypeDef::Object(ObjectDef { name: name.into(), fields: fields(f), ..Default::default() })
}

pub fn implementing(interface: &str, t: TypeDef) -> TypeDef {
    match t {
        TypeDef::Object(mut o) => {
            o.interfaces.push(interface.into());
            TypeDef::Object(o)
        }
        t => t,
    }
}

pub fn input_object(name: &str, f: Vec<(&str, InputValueDef)>) -> TypeDef {
    TypeDef::InputObject(InputObjectDef {
        name: name.into(),
        description: None,
        fields: f.into_iter().map(|(n, f)| (n.into(), f)).collect(),
        ..Default::default()
    })
}

pub fn enumeration(name: &str, values: Vec<(&str, Value)>) -> TypeDef {
    let value = |value| EnumValueDef { value, description: None, deprecation_reason: None };
    TypeDef::Enum(EnumDef {
        name: name.into(),
        description: None,
        values: values.into_iter().map(|(n, v)| (n.into(), value(v))).collect(),
    })
}

pub fn schema_def(types: Vec<TypeDef>) -> SchemaDef {
    let mut def = SchemaDef { query: "Query".into(), ..Default::default() };
    for t in types {
        match &**t.name() {
            "Mutation" => def.mutation = Some("Mutation".into()),
            "Subscription" => def.subscription = Some("Subscription".into()),
            _ => {}
        }
        def.add(t);
    }
    def
}

/// The roots are the types named Query, Mutation and Subscription.
pub fn schema(types: Vec<TypeDef>) -> Schema {
    Schema::new(schema_def(types)).unwrap()
}

pub fn json(s: &str) -> Value {
    parse_json(s.as_bytes()).unwrap()
}

pub fn vars(s: &str) -> Map {
    json(s).as_map().unwrap().clone()
}

pub fn doc(query: &str) -> Arc<Document> {
    Arc::new(crate::parse(query).unwrap())
}

pub fn params(schema: &Schema, query: &str) -> ExecParams {
    ExecParams {
        schema: schema.clone(),
        document: doc(query),
        operation_name: None,
        variables: Map::new(),
        context: ExecContext::builder().parallelism(4).build(),
    }
}

/// Executes without validating first, like most of graphql-go's tests.
pub async fn run(schema: &Schema, query: &str) -> Response {
    execute(params(schema, query)).await
}

pub fn body(r: &Response) -> String {
    String::from_utf8(r.to_json()).unwrap()
}

pub async fn run_json(schema: &Schema, query: &str) -> String {
    body(&run(schema, query).await)
}

/// `message @line:column /path` per error.
pub fn errors(r: &Response) -> Vec<String> {
    r.errors.iter().map(error).collect()
}

pub fn error(e: &GqlError) -> String {
    let mut s = e.message.clone();
    for l in &e.locations {
        s += &format!(" @{}:{}", l.line, l.column);
    }
    for p in e.path.iter().flatten() {
        s += &match p {
            crate::PathSegment::Key(k) => format!("/{k}"),
            crate::PathSegment::Index(i) => format!("/{i}"),
        };
    }
    s
}

/// Go's `%v` of a value, to show coerced arguments with their types intact.
pub fn show(m: &Map) -> String {
    gofmt::format_value(&Value::map(m.clone()))
}
