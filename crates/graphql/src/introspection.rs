//! The introspection types and meta fields: graphql-go's content, but every
//! list in a stable (alphabetical) order.

use std::sync::Arc;

use indexmap::IndexMap;

use crate::error::FieldError;
use crate::exec::{ResolveParams, Resolved, Resolver};
use crate::gofmt::{format_float, format_value, quote};
use crate::schema::{DirectiveDef, DirectiveLocation as L, Schema, fields_of};
use crate::types::*;
use crate::value::Value;
use crate::values::is_nullish;

/// The source value of an introspection resolver: positions in the schema's
/// (immutable) definitions, so nothing is copied out of it.
enum Src {
    Type(usize),
    /// A list or non-null wrapper.
    Wrapped(TypeRef),
    Field {
        ty: usize,
        field: usize,
    },
    Arg {
        ty: usize,
        field: usize,
        arg: usize,
    },
    InputField {
        ty: usize,
        field: usize,
    },
    EnumValue {
        ty: usize,
        value: usize,
    },
    Directive(usize),
    DirectiveArg {
        directive: usize,
        arg: usize,
    },
}

impl From<Src> for Value {
    fn from(s: Src) -> Self {
        Value::any(s)
    }
}

impl Src {
    fn of(schema: &Schema, t: &TypeRef) -> Value {
        match t {
            TypeRef::Named(n) => named(schema, n),
            _ => Src::Wrapped(t.clone()).into(),
        }
    }
    fn type_def<'s>(&self, schema: &'s Schema) -> Option<&'s TypeDef> {
        match self {
            Src::Type(i) => schema.type_at(*i),
            _ => None,
        }
    }
    fn field<'s>(&self, schema: &'s Schema) -> Option<(&'s Arc<str>, &'s FieldDef)> {
        match self {
            Src::Field { ty, field } => fields_of(schema.type_at(*ty)?)?.get_index(*field),
            _ => None,
        }
    }
    fn enum_value<'s>(&self, schema: &'s Schema) -> Option<(&'s Arc<str>, &'s EnumValueDef)> {
        match self {
            Src::EnumValue { ty, value } => match schema.type_at(*ty)? {
                TypeDef::Enum(e) => e.values.get_index(*value),
                _ => None,
            },
            _ => None,
        }
    }
    fn directive<'s>(&self, schema: &'s Schema) -> Option<&'s DirectiveDef> {
        match self {
            Src::Directive(i) => schema.directives().get(*i),
            _ => None,
        }
    }
    fn input_value<'s>(&self, schema: &'s Schema) -> Option<(&'s Arc<str>, &'s InputValueDef)> {
        match self {
            Src::Arg { ty, field, arg } => fields_of(schema.type_at(*ty)?)?.get_index(*field)?.1.args.get_index(*arg),
            Src::InputField { ty, field } => match schema.type_at(*ty)? {
                TypeDef::InputObject(i) => i.fields.get_index(*field),
                _ => None,
            },
            Src::DirectiveArg { directive, arg } => schema.directives().get(*directive)?.args.get_index(*arg),
            _ => None,
        }
    }
}

fn named(schema: &Schema, name: &str) -> Value {
    schema.type_index(name).map(|i| Src::Type(i).into()).unwrap_or_default()
}

/// The positions of a map's entries that pass `keep`, sorted by name.
fn sorted<V>(m: &IndexMap<Arc<str>, V>, keep: impl Fn(&V) -> bool, src: impl Fn(usize) -> Src) -> Value {
    let mut entries: Vec<(usize, &Arc<str>)> =
        m.iter().enumerate().filter(|(_, (_, v))| keep(v)).map(|(i, (n, _))| (i, n)).collect();
    entries.sort_unstable_by_key(|(_, n)| *n);
    Value::list(entries.into_iter().map(|(i, _)| src(i).into()).collect())
}

/// A missing description is an empty string, not null.
fn description(d: &Option<String>) -> Value {
    d.as_deref().unwrap_or_default().into()
}

fn include_deprecated(p: &ResolveParams<'_>) -> bool {
    p.args.get("includeDeprecated").and_then(Value::as_bool).unwrap_or(false)
}

fn resolver(f: impl Fn(&Src, &ResolveParams<'_>) -> Option<Value> + Send + Sync + 'static) -> Resolver {
    Resolver::new(move |p| Resolved::ok(p.source.downcast_ref::<Src>().and_then(|s| f(s, &p)).unwrap_or_default()))
}

fn string() -> TypeRef {
    TypeRef::named("String")
}
fn boolean() -> TypeRef {
    TypeRef::named("Boolean")
}
/// `[name!]`
fn list_of(name: &str) -> TypeRef {
    TypeRef::named(name).non_null().list()
}

fn object(name: &str, description: &str, fields: Vec<(&str, FieldDef)>) -> TypeDef {
    TypeDef::Object(ObjectDef {
        name: name.into(),
        description: Some(description.into()),
        interfaces: Vec::new(),
        fields: fields.into_iter().map(|(n, f)| (n.into(), f)).collect(),
        is_type_of: None,
    })
}

fn enumeration(name: &str, description: &str, values: &[(&str, &str)]) -> TypeDef {
    TypeDef::Enum(EnumDef {
        name: name.into(),
        description: Some(description.into()),
        values: values
            .iter()
            .map(|(n, d)| {
                let def = EnumValueDef { value: (*n).into(), description: Some((*d).into()), deprecation_reason: None };
                (Arc::from(*n), def)
            })
            .collect(),
    })
}

/// The `__*` types.
pub(crate) fn type_defs() -> Vec<TypeDef> {
    let include_deprecated_arg = || InputValueDef::new(boolean()).default(false);
    let on = |locations: &'static [L]| {
        FieldDef::new(
            boolean().non_null(),
            resolver(move |s, p| {
                Some(s.directive(p.info.schema)?.locations.iter().any(|l| locations.contains(l)).into())
            }),
        )
        .deprecate("Use `locations`.")
    };
    vec![
        enumeration(
            "__TypeKind",
            "An enum describing what kind of type a given `__Type` is",
            &[
                ("SCALAR", "Indicates this type is a scalar."),
                ("OBJECT", "Indicates this type is an object. `fields` and `interfaces` are valid fields."),
                ("INTERFACE", "Indicates this type is an interface. `fields` and `possibleTypes` are valid fields."),
                ("UNION", "Indicates this type is a union. `possibleTypes` is a valid field."),
                ("ENUM", "Indicates this type is an enum. `enumValues` is a valid field."),
                ("INPUT_OBJECT", "Indicates this type is an input object. `inputFields` is a valid field."),
                ("LIST", "Indicates this type is a list. `ofType` is a valid field."),
                ("NON_NULL", "Indicates this type is a non-null. `ofType` is a valid field."),
            ],
        ),
        enumeration(
            "__DirectiveLocation",
            "A Directive can be adjacent to many parts of the GraphQL language, a __DirectiveLocation describes one \
             such possible adjacencies.",
            &[
                ("QUERY", "Location adjacent to a query operation."),
                ("MUTATION", "Location adjacent to a mutation operation."),
                ("SUBSCRIPTION", "Location adjacent to a subscription operation."),
                ("FIELD", "Location adjacent to a field."),
                ("FRAGMENT_DEFINITION", "Location adjacent to a fragment definition."),
                ("FRAGMENT_SPREAD", "Location adjacent to a fragment spread."),
                ("INLINE_FRAGMENT", "Location adjacent to an inline fragment."),
                ("SCHEMA", "Location adjacent to a schema definition."),
                ("SCALAR", "Location adjacent to a scalar definition."),
                ("OBJECT", "Location adjacent to a object definition."),
                ("FIELD_DEFINITION", "Location adjacent to a field definition."),
                ("ARGUMENT_DEFINITION", "Location adjacent to an argument definition."),
                ("INTERFACE", "Location adjacent to an interface definition."),
                ("UNION", "Location adjacent to a union definition."),
                ("ENUM", "Location adjacent to an enum definition."),
                ("ENUM_VALUE", "Location adjacent to an enum value definition."),
                ("INPUT_OBJECT", "Location adjacent to an input object type definition."),
                ("INPUT_FIELD_DEFINITION", "Location adjacent to an input object field definition."),
            ],
        ),
        object(
            "__Type",
            "The fundamental unit of any GraphQL Schema is the type. There are many kinds of types in GraphQL as \
             represented by the `__TypeKind` enum.\n\nDepending on the kind of a type, certain fields describe \
             information about that type. Scalar types provide no information beyond a name and description, while \
             Enum types provide their values. Object and Interface types provide the fields they describe. Abstract \
             types, Union and Interface, provide the Object types possible at runtime. List and NonNull types compose \
             other types.",
            vec![
                (
                    "kind",
                    FieldDef::new(
                        TypeRef::named("__TypeKind").non_null(),
                        resolver(|s, p| {
                            if let Src::Wrapped(t) = s {
                                return Some(if t.is_non_null() { "NON_NULL" } else { "LIST" }.into());
                            }
                            let kind = match s.type_def(p.info.schema)? {
                                TypeDef::Scalar(_) => "SCALAR",
                                TypeDef::Object(_) => "OBJECT",
                                TypeDef::Interface(_) => "INTERFACE",
                                TypeDef::Union(_) => "UNION",
                                TypeDef::Enum(_) => "ENUM",
                                TypeDef::InputObject(_) => "INPUT_OBJECT",
                            };
                            Some(kind.into())
                        }),
                    ),
                ),
                (
                    "name",
                    FieldDef::new(string(), resolver(|s, p| Some(s.type_def(p.info.schema)?.name().clone().into()))),
                ),
                (
                    "description",
                    FieldDef::new(
                        string(),
                        resolver(|s, p| {
                            Some(description(match s.type_def(p.info.schema)? {
                                TypeDef::Scalar(t) => &t.description,
                                TypeDef::Object(t) => &t.description,
                                TypeDef::Interface(t) => &t.description,
                                TypeDef::Union(t) => &t.description,
                                TypeDef::Enum(t) => &t.description,
                                TypeDef::InputObject(t) => &t.description,
                            }))
                        }),
                    ),
                ),
                (
                    "fields",
                    FieldDef::new(
                        list_of("__Field"),
                        resolver(|s, p| {
                            let Src::Type(ty) = *s else { return None };
                            let all = include_deprecated(p);
                            Some(sorted(
                                fields_of(s.type_def(p.info.schema)?)?,
                                |f| all || f.deprecation_reason.is_none(),
                                |field| Src::Field { ty, field },
                            ))
                        }),
                    )
                    .arg("includeDeprecated", include_deprecated_arg()),
                ),
                (
                    "interfaces",
                    FieldDef::new(
                        list_of("__Type"),
                        resolver(|s, p| match s.type_def(p.info.schema)? {
                            TypeDef::Object(o) => Some(type_list(p.info.schema, &o.interfaces)),
                            _ => None,
                        }),
                    ),
                ),
                (
                    "possibleTypes",
                    FieldDef::new(
                        list_of("__Type"),
                        resolver(|s, p| match s.type_def(p.info.schema)? {
                            t @ (TypeDef::Interface(_) | TypeDef::Union(_)) => {
                                Some(type_list(p.info.schema, p.info.schema.possible_types(t.name())))
                            }
                            _ => None,
                        }),
                    ),
                ),
                (
                    "enumValues",
                    FieldDef::new(
                        list_of("__EnumValue"),
                        resolver(|s, p| match (s, s.type_def(p.info.schema)?) {
                            (Src::Type(ty), TypeDef::Enum(e)) => {
                                let all = include_deprecated(p);
                                Some(sorted(
                                    &e.values,
                                    |v| all || v.deprecation_reason.is_none(),
                                    |value| Src::EnumValue { ty: *ty, value },
                                ))
                            }
                            _ => None,
                        }),
                    )
                    .arg("includeDeprecated", include_deprecated_arg()),
                ),
                (
                    "inputFields",
                    FieldDef::new(
                        list_of("__InputValue"),
                        resolver(|s, p| match (s, s.type_def(p.info.schema)?) {
                            (Src::Type(ty), TypeDef::InputObject(i)) => {
                                Some(sorted(&i.fields, |_| true, |field| Src::InputField { ty: *ty, field }))
                            }
                            _ => None,
                        }),
                    ),
                ),
                (
                    "ofType",
                    FieldDef::new(
                        TypeRef::named("__Type"),
                        resolver(|s, p| match s {
                            Src::Wrapped(TypeRef::List(t) | TypeRef::NonNull(t)) => Some(Src::of(p.info.schema, t)),
                            _ => None,
                        }),
                    ),
                ),
            ],
        ),
        object(
            "__InputValue",
            "Arguments provided to Fields or Directives and the input fields of an InputObject are represented as \
             Input Values which describe their type and optionally a default value.",
            vec![
                (
                    "name",
                    FieldDef::new(
                        string().non_null(),
                        resolver(|s, p| Some(s.input_value(p.info.schema)?.0.clone().into())),
                    ),
                ),
                (
                    "description",
                    FieldDef::new(
                        string(),
                        resolver(|s, p| Some(description(&s.input_value(p.info.schema)?.1.description))),
                    ),
                ),
                (
                    "type",
                    FieldDef::new(
                        TypeRef::named("__Type").non_null(),
                        resolver(|s, p| Some(Src::of(p.info.schema, &s.input_value(p.info.schema)?.1.ty))),
                    ),
                ),
                (
                    "defaultValue",
                    FieldDef::new(
                        string(),
                        resolver(|s, p| {
                            print_default(s.input_value(p.info.schema)?.1.default_value.as_ref()?).map(Value::from)
                        }),
                    )
                    .describe("A GraphQL-formatted string representing the default value for this input value."),
                ),
            ],
        ),
        object(
            "__Field",
            "Object and Interface types are described by a list of Fields, each of which has a name, potentially a \
             list of arguments, and a return type.",
            vec![
                (
                    "name",
                    FieldDef::new(
                        string().non_null(),
                        resolver(|s, p| Some(s.field(p.info.schema)?.0.clone().into())),
                    ),
                ),
                (
                    "description",
                    FieldDef::new(
                        string(),
                        resolver(|s, p| Some(description(&s.field(p.info.schema)?.1.description))),
                    ),
                ),
                (
                    "args",
                    FieldDef::new(
                        list_of("__InputValue").non_null(),
                        resolver(|s, p| {
                            let Src::Field { ty, field } = *s else { return None };
                            let args = &s.field(p.info.schema)?.1.args;
                            Some(sorted(args, |_| true, |arg| Src::Arg { ty, field, arg }))
                        }),
                    ),
                ),
                (
                    "type",
                    FieldDef::new(
                        TypeRef::named("__Type").non_null(),
                        resolver(|s, p| Some(Src::of(p.info.schema, &s.field(p.info.schema)?.1.ty))),
                    ),
                ),
                (
                    "isDeprecated",
                    FieldDef::new(
                        boolean().non_null(),
                        resolver(|s, p| Some(s.field(p.info.schema)?.1.deprecation_reason.is_some().into())),
                    ),
                ),
                (
                    "deprecationReason",
                    FieldDef::new(
                        string(),
                        resolver(|s, p| Some(s.field(p.info.schema)?.1.deprecation_reason.clone()?.into())),
                    ),
                ),
            ],
        ),
        object(
            "__Directive",
            "A Directive provides a way to describe alternate runtime execution and type validation behavior in a \
             GraphQL document. \n\nIn some cases, you need to provide options to alter GraphQL's execution behavior \
             in ways field arguments will not suffice, such as conditionally including or skipping a field. \
             Directives provide this by describing additional information to the executor.",
            vec![
                (
                    "name",
                    FieldDef::new(
                        string().non_null(),
                        resolver(|s, p| Some(s.directive(p.info.schema)?.name.clone().into())),
                    ),
                ),
                (
                    "description",
                    FieldDef::new(
                        string(),
                        resolver(|s, p| Some(description(&s.directive(p.info.schema)?.description))),
                    ),
                ),
                (
                    "locations",
                    FieldDef::new(
                        list_of("__DirectiveLocation").non_null(),
                        resolver(|s, p| {
                            let d = s.directive(p.info.schema)?;
                            Some(Value::list(d.locations.iter().map(|l| l.as_str().into()).collect()))
                        }),
                    ),
                ),
                (
                    "args",
                    FieldDef::new(
                        list_of("__InputValue").non_null(),
                        resolver(|s, p| {
                            let Src::Directive(directive) = *s else { return None };
                            let args = &s.directive(p.info.schema)?.args;
                            Some(sorted(args, |_| true, |arg| Src::DirectiveArg { directive, arg }))
                        }),
                    ),
                ),
                // These three are no longer part of the GraphQL specification.
                ("onOperation", on(&[L::Query, L::Mutation, L::Subscription])),
                ("onFragment", on(&[L::FragmentSpread, L::InlineFragment, L::FragmentDefinition])),
                ("onField", on(&[L::Field])),
            ],
        ),
        object(
            "__Schema",
            "A GraphQL Schema defines the capabilities of a GraphQL server. It exposes all available types and \
             directives on the server, as well as the entry points for query, mutation, and subscription operations.",
            vec![
                (
                    "types",
                    FieldDef::new(
                        list_of("__Type").non_null(),
                        Resolver::new(|p| {
                            Resolved::ok(Value::list(
                                (0..p.info.schema.types().len()).map(|i| Src::Type(i).into()).collect(),
                            ))
                        }),
                    )
                    .describe("A list of all types supported by this server."),
                ),
                (
                    "queryType",
                    FieldDef::new(
                        TypeRef::named("__Type").non_null(),
                        Resolver::new(|p| Resolved::ok(named(p.info.schema, &p.info.schema.query_type().name))),
                    )
                    .describe("The type that query operations will be rooted at."),
                ),
                (
                    "mutationType",
                    FieldDef::new(
                        TypeRef::named("__Type"),
                        Resolver::new(|p| {
                            Resolved::ok(p.info.schema.mutation_type().map(|t| named(p.info.schema, &t.name)))
                        }),
                    )
                    .describe(
                        "If this server supports mutation, the type that mutation operations will be rooted at.",
                    ),
                ),
                (
                    "subscriptionType",
                    FieldDef::new(
                        TypeRef::named("__Type"),
                        Resolver::new(|p| {
                            Resolved::ok(p.info.schema.subscription_type().map(|t| named(p.info.schema, &t.name)))
                        }),
                    )
                    .describe(
                        "If this server supports subscription, the type that subscription operations will be rooted at.",
                    ),
                ),
                (
                    "directives",
                    FieldDef::new(
                        list_of("__Directive").non_null(),
                        Resolver::new(|p| {
                            Resolved::ok(Value::list(
                                (0..p.info.schema.directives().len()).map(|i| Src::Directive(i).into()).collect(),
                            ))
                        }),
                    )
                    .describe("A list of all directives supported by this server."),
                ),
            ],
        ),
        object(
            "__EnumValue",
            "One possible value for a given Enum. Enum values are unique values, not a placeholder for a string or \
             numeric value. However an Enum value is returned in a JSON response as a string.",
            vec![
                (
                    "name",
                    FieldDef::new(
                        string().non_null(),
                        resolver(|s, p| Some(s.enum_value(p.info.schema)?.0.clone().into())),
                    ),
                ),
                (
                    "description",
                    FieldDef::new(
                        string(),
                        resolver(|s, p| Some(description(&s.enum_value(p.info.schema)?.1.description))),
                    ),
                ),
                (
                    "isDeprecated",
                    FieldDef::new(
                        boolean().non_null(),
                        resolver(|s, p| Some(s.enum_value(p.info.schema)?.1.deprecation_reason.is_some().into())),
                    ),
                ),
                (
                    "deprecationReason",
                    FieldDef::new(
                        string(),
                        resolver(|s, p| Some(s.enum_value(p.info.schema)?.1.deprecation_reason.clone()?.into())),
                    ),
                ),
            ],
        ),
    ]
}

fn type_list(schema: &Schema, names: &[Arc<str>]) -> Value {
    let mut names: Vec<&Arc<str>> = names.iter().collect();
    names.sort_unstable();
    Value::list(names.into_iter().map(|n| named(schema, n)).collect())
}

pub(crate) fn schema_field() -> FieldDef {
    // The __Schema resolvers read info.schema, so any non-null source does.
    FieldDef::new(TypeRef::named("__Schema").non_null(), Resolver::new(|_| Resolved::ok(true)))
        .describe("Access the current type schema of this server.")
}

pub(crate) fn type_field() -> FieldDef {
    FieldDef::new(
        TypeRef::named("__Type"),
        Resolver::new(|p| match p.args.get("name").and_then(Value::as_str) {
            Some(name) => Resolved::ok(named(p.info.schema, name)),
            None => Resolved::ok(Value::Null),
        }),
    )
    .describe("Request the type information of a single type.")
    .arg("name", InputValueDef::new(string().non_null()))
}

pub(crate) fn typename_field() -> FieldDef {
    FieldDef::new(
        string().non_null(),
        Resolver::new(|p| Resolved::Ready(Ok::<Value, FieldError>(p.info.parent_type.clone().into()))),
    )
    .describe("The name of the current Object type at runtime.")
}

/// graphql-go prints a default without looking at its type: enums and
/// composite values come out as (quoted) strings.
fn print_default(v: &Value) -> Option<String> {
    if is_nullish(v) {
        return None;
    }
    Some(match v {
        Value::Bool(b) => b.to_string(),
        Value::Int(n) => n.to_string(),
        Value::Float(f) => format_float(*f),
        v => quote(&format_value(v)),
    })
}

#[cfg(test)]
#[path = "introspection_tests.rs"]
mod tests;
