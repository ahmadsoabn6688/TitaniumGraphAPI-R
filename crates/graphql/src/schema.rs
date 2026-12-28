//! The frozen schema: built from a [`SchemaDef`] with graphql-go's checks.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::sync::Arc;

use crate::introspection;
use crate::scalars;
use crate::types::*;
use crate::value::Value;

/// A checked, immutable schema. Cloning is cheap.
#[derive(Clone)]
pub struct Schema(Arc<Inner>);

struct Inner {
    /// Sorted by name.
    types: Vec<TypeDef>,
    index: HashMap<Arc<str>, usize>,
    query: usize,
    mutation: Option<usize>,
    subscription: Option<usize>,
    possible: HashMap<Arc<str>, Possible>,
    directives: Vec<DirectiveDef>,
    typename_field: FieldDef,
    schema_field: FieldDef,
    type_field: FieldDef,
}

/// The object types of one interface or union.
struct Possible {
    list: Vec<Arc<str>>,
    set: HashSet<Arc<str>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DirectiveLocation {
    Query,
    Mutation,
    Subscription,
    Field,
    FragmentDefinition,
    FragmentSpread,
    InlineFragment,
    Schema,
    Scalar,
    Object,
    FieldDefinition,
    ArgumentDefinition,
    Interface,
    Union,
    Enum,
    EnumValue,
    InputObject,
    InputFieldDefinition,
}

impl DirectiveLocation {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Query => "QUERY",
            Self::Mutation => "MUTATION",
            Self::Subscription => "SUBSCRIPTION",
            Self::Field => "FIELD",
            Self::FragmentDefinition => "FRAGMENT_DEFINITION",
            Self::FragmentSpread => "FRAGMENT_SPREAD",
            Self::InlineFragment => "INLINE_FRAGMENT",
            Self::Schema => "SCHEMA",
            Self::Scalar => "SCALAR",
            Self::Object => "OBJECT",
            Self::FieldDefinition => "FIELD_DEFINITION",
            Self::ArgumentDefinition => "ARGUMENT_DEFINITION",
            Self::Interface => "INTERFACE",
            Self::Union => "UNION",
            Self::Enum => "ENUM",
            Self::EnumValue => "ENUM_VALUE",
            Self::InputObject => "INPUT_OBJECT",
            Self::InputFieldDefinition => "INPUT_FIELD_DEFINITION",
        }
    }
}

impl fmt::Display for DirectiveLocation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Debug)]
pub struct DirectiveDef {
    pub name: Arc<str>,
    pub description: Option<String>,
    pub locations: Vec<DirectiveLocation>,
    pub args: Args,
}

/// The reason of a deprecation that gives none.
pub const DEFAULT_DEPRECATION_REASON: &str = "No longer supported";

fn specified_directives() -> Vec<DirectiveDef> {
    use DirectiveLocation as L;
    let boolean = || TypeRef::named("Boolean").non_null();
    let directive = |name: &str, description: &str, locations, arg: &str, def| DirectiveDef {
        name: name.into(),
        description: Some(description.into()),
        locations,
        args: Args::from_iter([(Arc::from(arg), def)]),
    };
    vec![
        directive(
            "include",
            "Directs the executor to include this field or fragment only when the `if` argument is true.",
            vec![L::Field, L::FragmentSpread, L::InlineFragment],
            "if",
            InputValueDef::new(boolean()).describe("Included when true."),
        ),
        directive(
            "skip",
            "Directs the executor to skip this field or fragment when the `if` argument is true.",
            vec![L::Field, L::FragmentSpread, L::InlineFragment],
            "if",
            InputValueDef::new(boolean()).describe("Skipped when true."),
        ),
        directive(
            "deprecated",
            "Marks an element of a GraphQL schema as no longer supported.",
            vec![L::FieldDefinition, L::EnumValue],
            "reason",
            InputValueDef::new(TypeRef::named("String"))
                .describe(
                    "Explains why this element was deprecated, usually also including a \
                     suggestion for how to access supported similar data. Formatted\
                     in [Markdown](https://daringfireball.net/projects/markdown/).",
                )
                .default(DEFAULT_DEPRECATION_REASON),
        ),
    ]
}

/// Whether `name` matches `/^[_a-zA-Z][_a-zA-Z0-9]*$/`.
pub fn is_valid_name(name: &str) -> bool {
    let mut b = name.bytes();
    b.next().is_some_and(|c| c == b'_' || c.is_ascii_alphabetic()) && b.all(|c| c == b'_' || c.is_ascii_alphanumeric())
}

fn assert_valid_name(name: &str) -> Result<(), String> {
    if is_valid_name(name) {
        return Ok(());
    }
    Err(format!("Names must match /^[_a-zA-Z][_a-zA-Z0-9]*$/ but \"{name}\" does not."))
}

fn assert_type_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("Type must be named.".into());
    }
    assert_valid_name(name)
}

impl Schema {
    /// Checks and freezes the definitions. Definitions no root type reaches
    /// are dropped unchecked, except that the object types implementing a
    /// reached interface count as reached.
    pub fn new(def: SchemaDef) -> Result<Schema, String> {
        let SchemaDef { query, mutation, subscription, types } = def;
        let mut defs: HashMap<Arc<str>, TypeDef> = HashMap::with_capacity(types.len() + 16);
        // In definition order, so errors do not depend on the hash order.
        let mut order: Vec<Arc<str>> = Vec::with_capacity(types.len());
        for t in scalars::builtin().into_iter().map(TypeDef::Scalar).chain(introspection::type_defs()) {
            defs.insert(t.name().clone(), t);
        }
        for (_, t) in types {
            let name = t.name().clone();
            if let Some(known) = defs.get(&name) {
                if matches!((known, &t), (TypeDef::Scalar(a), TypeDef::Scalar(b)) if Arc::ptr_eq(a, b)) {
                    continue;
                }
                return Err(format!(
                    "Schema must contain unique named types but contains multiple types named \"{name}\"."
                ));
            }
            order.push(name.clone());
            defs.insert(name, t);
        }

        let root = |name: &Arc<str>, what: &str| match defs.get(name) {
            Some(TypeDef::Object(_)) => Ok(()),
            _ => {
                let got = if name.is_empty() { "nil" } else { name };
                Err(format!("Schema {what} must be Object Type but got: {got}."))
            }
        };
        root(&query, "query")?;
        if let Some(m) = &mutation {
            root(m, "mutation")?;
        }
        if let Some(s) = &subscription {
            root(s, "subscription")?;
        }

        let mut reached: HashSet<Arc<str>> = HashSet::with_capacity(defs.len());
        let mut queue: VecDeque<Arc<str>> = VecDeque::new();
        queue.push_back(query.clone());
        queue.extend(mutation.iter().chain(&subscription).cloned());
        queue.push_back("__Schema".into());
        loop {
            while let Some(name) = queue.pop_front() {
                if reached.contains(&name) {
                    continue;
                }
                if let Some(t) = defs.get(&name) {
                    check_type(&defs, t, &mut |n| queue.push_back(n.clone()))?;
                }
                reached.insert(name);
            }
            queue.extend(
                order
                    .iter()
                    .filter(|n| !reached.contains(*n))
                    .filter(|n| match defs.get(*n) {
                        Some(TypeDef::Object(o)) => o.interfaces.iter().any(|i| reached.contains(i)),
                        _ => false,
                    })
                    .cloned(),
            );
            if queue.is_empty() {
                break;
            }
        }

        let mut types: Vec<TypeDef> = defs.into_values().filter(|t| reached.contains(t.name())).collect();
        types.sort_unstable_by(|a, b| a.name().cmp(b.name()));
        for t in &mut types {
            normalize(t);
        }
        let index: HashMap<Arc<str>, usize> = types.iter().enumerate().map(|(i, t)| (t.name().clone(), i)).collect();

        let mut possible: HashMap<Arc<str>, Possible> = HashMap::new();
        let mut add = |of: &Arc<str>, member: Option<&Arc<str>>| {
            let p = possible.entry(of.clone()).or_insert_with(|| Possible { list: Vec::new(), set: HashSet::new() });
            if let Some(m) = member
                && p.set.insert(m.clone())
            {
                p.list.push(m.clone());
            }
        };
        for t in &types {
            match t {
                TypeDef::Object(o) => o.interfaces.iter().for_each(|i| add(i, Some(&o.name))),
                TypeDef::Union(u) => u.types.iter().for_each(|m| add(&u.name, Some(m))),
                TypeDef::Interface(i) => add(&i.name, None),
                _ => {}
            }
        }

        let root = |name: &Arc<str>| index.get(name).copied().ok_or_else(|| format!("unknown type {name}"));
        let schema = Schema(Arc::new(Inner {
            query: root(&query)?,
            mutation: mutation.as_ref().map(root).transpose()?,
            subscription: subscription.as_ref().map(root).transpose()?,
            types,
            index,
            possible,
            directives: specified_directives(),
            typename_field: introspection::typename_field(),
            schema_field: introspection::schema_field(),
            type_field: introspection::type_field(),
        }));
        for t in &schema.0.types {
            if let TypeDef::Object(o) = t {
                for i in &o.interfaces {
                    if let Some(TypeDef::Interface(i)) = schema.get_type(i) {
                        schema.check_implements(o, i)?;
                    }
                }
            }
        }
        Ok(schema)
    }

    fn object_at(&self, i: usize) -> &ObjectDef {
        match &self.0.types[i] {
            TypeDef::Object(o) => o,
            _ => unreachable!("Schema::new only accepts object types as roots"),
        }
    }
    pub fn query_type(&self) -> &ObjectDef {
        self.object_at(self.0.query)
    }
    pub fn mutation_type(&self) -> Option<&ObjectDef> {
        self.0.mutation.map(|i| self.object_at(i))
    }
    pub fn subscription_type(&self) -> Option<&ObjectDef> {
        self.0.subscription.map(|i| self.object_at(i))
    }

    pub fn get_type(&self, name: &str) -> Option<&TypeDef> {
        self.0.types.get(self.type_index(name)?)
    }
    /// The position of a type in the alphabetical type list.
    pub(crate) fn type_index(&self, name: &str) -> Option<usize> {
        self.0.index.get(name).copied()
    }
    pub(crate) fn type_at(&self, i: usize) -> Option<&TypeDef> {
        self.0.types.get(i)
    }
    /// Every type, sorted by name (introspection types included).
    pub fn types(&self) -> &[TypeDef] {
        &self.0.types
    }
    /// The names of every type, sorted.
    pub fn type_names(&self) -> impl ExactSizeIterator<Item = &Arc<str>> {
        self.0.types.iter().map(TypeDef::name)
    }

    /// The object types of an interface (sorted) or union (as declared);
    /// empty for any other type.
    pub fn possible_types(&self, abstract_type: &str) -> &[Arc<str>] {
        self.0.possible.get(abstract_type).map(|p| p.list.as_slice()).unwrap_or_default()
    }
    pub fn is_possible_type(&self, abstract_type: &str, object: &str) -> bool {
        self.0.possible.get(abstract_type).is_some_and(|p| p.set.contains(object))
    }

    pub fn directives(&self) -> &[DirectiveDef] {
        &self.0.directives
    }
    pub fn directive(&self, name: &str) -> Option<&DirectiveDef> {
        self.0.directives.iter().find(|d| &*d.name == name)
    }

    /// The field definition, including the meta fields: `__typename` on every
    /// composite type, `__schema` and `__type` on the query type.
    pub fn field_def(&self, parent: &str, field: &str) -> Option<&FieldDef> {
        let parent = self.type_index(parent)?;
        let def = self.type_at(parent)?;
        if field.starts_with("__") {
            match field {
                "__schema" if parent == self.0.query => return Some(&self.0.schema_field),
                "__type" if parent == self.0.query => return Some(&self.0.type_field),
                "__typename" if is_composite(def) => return Some(&self.0.typename_field),
                _ => {}
            }
        }
        fields_of(def)?.get(field)
    }

    /// Whether the reference may be used for arguments and input fields.
    pub fn is_input_type(&self, t: &TypeRef) -> bool {
        self.get_type(t.base()).is_some_and(is_input)
    }
    /// Whether the reference may be used as the type of an output field.
    pub fn is_output_type(&self, t: &TypeRef) -> bool {
        self.get_type(t.base()).is_some_and(is_output)
    }
    /// Whether the innermost type is a scalar or enum.
    pub fn is_leaf_type(&self, t: &TypeRef) -> bool {
        self.get_type(t.base()).is_some_and(is_leaf)
    }
    /// Whether the named type is an object, interface or union.
    pub fn is_composite_type(&self, name: &str) -> bool {
        self.get_type(name).is_some_and(is_composite)
    }
    /// Whether the named type is an interface or union.
    pub fn is_abstract_type(&self, name: &str) -> bool {
        matches!(self.get_type(name), Some(TypeDef::Interface(_) | TypeDef::Union(_)))
    }

    /// Whether `sub` is equal to, or a (covariant) subtype of, `sup`.
    pub fn is_subtype(&self, sub: &TypeRef, sup: &TypeRef) -> bool {
        match (sub, sup) {
            (TypeRef::NonNull(a), TypeRef::NonNull(b)) => self.is_subtype(a, b),
            (_, TypeRef::NonNull(_)) => false,
            (TypeRef::NonNull(a), b) => self.is_subtype(a, b),
            (TypeRef::List(a), TypeRef::List(b)) => self.is_subtype(a, b),
            (TypeRef::List(_), _) | (_, TypeRef::List(_)) => false,
            (TypeRef::Named(a), TypeRef::Named(b)) => a == b || self.is_possible_type(b, a),
        }
    }

    fn check_implements(&self, object: &ObjectDef, iface: &InterfaceDef) -> Result<(), String> {
        let (o, i) = (&object.name, &iface.name);
        for (name, ifield) in &iface.fields {
            let Some(ofield) = object.fields.get(name) else {
                return Err(format!("\"{i}\" expects field \"{name}\" but \"{o}\" does not provide it."));
            };
            if !self.is_subtype(&ofield.ty, &ifield.ty) {
                return Err(format!(
                    "{i}.{name} expects type \"{}\" but {o}.{name} provides type \"{}\".",
                    ifield.ty, ofield.ty
                ));
            }
            for (arg, iarg) in &ifield.args {
                let Some(oarg) = ofield.args.get(arg) else {
                    return Err(format!("{i}.{name} expects argument \"{arg}\" but {o}.{name} does not provide it."));
                };
                if iarg.ty != oarg.ty {
                    return Err(format!(
                        "{i}.{name}({arg}:) expects type \"{}\" but {o}.{name}({arg}:) provides type \"{}\".",
                        iarg.ty, oarg.ty
                    ));
                }
            }
            for (arg, oarg) in &ofield.args {
                if !ifield.args.contains_key(arg) && oarg.ty.is_non_null() {
                    return Err(format!(
                        "{o}.{name}({arg}:) is of required type \"{}\" but is not also provided by the interface {i}.{name}.",
                        oarg.ty
                    ));
                }
            }
        }
        Ok(())
    }
}

impl fmt::Debug for Schema {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Schema({} types)", self.0.types.len())
    }
}

pub(crate) fn is_input(t: &TypeDef) -> bool {
    matches!(t, TypeDef::Scalar(_) | TypeDef::Enum(_) | TypeDef::InputObject(_))
}
pub(crate) fn is_output(t: &TypeDef) -> bool {
    !matches!(t, TypeDef::InputObject(_))
}
pub(crate) fn is_leaf(t: &TypeDef) -> bool {
    matches!(t, TypeDef::Scalar(_) | TypeDef::Enum(_))
}
pub(crate) fn is_composite(t: &TypeDef) -> bool {
    matches!(t, TypeDef::Object(_) | TypeDef::Interface(_) | TypeDef::Union(_))
}

/// The fields of an object or interface type.
pub fn fields_of(t: &TypeDef) -> Option<&Fields> {
    match t {
        TypeDef::Object(t) => Some(&t.fields),
        TypeDef::Interface(t) => Some(&t.fields),
        _ => None,
    }
}

/// Checks one definition and reports every type it refers to.
fn check_type(defs: &HashMap<Arc<str>, TypeDef>, t: &TypeDef, refer: &mut dyn FnMut(&Arc<str>)) -> Result<(), String> {
    match t {
        TypeDef::Scalar(s) => assert_type_name(&s.name),
        TypeDef::Object(o) => {
            assert_type_name(&o.name)?;
            for i in &o.interfaces {
                if !matches!(defs.get(i), Some(TypeDef::Interface(_))) {
                    return Err(format!("{} may only implement Interface types, it cannot implement: {i}.", o.name));
                }
                refer(i);
            }
            check_fields(defs, &o.name, &o.fields, refer)
        }
        TypeDef::Interface(i) => {
            assert_type_name(&i.name)?;
            check_fields(defs, &i.name, &i.fields, refer)
        }
        TypeDef::Union(u) => {
            assert_type_name(&u.name)?;
            if u.types.is_empty() {
                return Err(format!("Must provide Array of types for Union {}.", u.name));
            }
            for m in &u.types {
                let Some(TypeDef::Object(member)) = defs.get(m) else {
                    return Err(format!("{} may only contain Object types, it cannot contain: {m}.", u.name));
                };
                if u.resolve_type.is_none() && member.is_type_of.is_none() {
                    return Err(format!(
                        "Union Type {} does not provide a \"resolveType\" function and possible Type {m} does not \
                         provide a \"isTypeOf\" function. There is no way to resolve this possible type during \
                         execution.",
                        u.name
                    ));
                }
                refer(m);
            }
            Ok(())
        }
        TypeDef::Enum(e) => {
            assert_valid_name(&e.name)?;
            if e.values.is_empty() {
                return Err(format!("{} values must be an object with value names as keys.", e.name));
            }
            e.values.keys().try_for_each(|v| assert_valid_name(v))
        }
        TypeDef::InputObject(i) => {
            if i.name.is_empty() {
                return Err("Type must be named.".into());
            }
            if i.fields.is_empty() {
                return Err(no_fields(&i.name));
            }
            for (name, f) in &i.fields {
                // Fields with an invalid name are dropped (see normalize).
                if !is_valid_name(name) {
                    continue;
                }
                check_ref(defs, &f.ty, is_input, refer, &mut |got| {
                    format!("{}.{name} field type must be Input Type but got: {got}.", i.name)
                })?;
            }
            Ok(())
        }
    }
}

fn no_fields(name: &str) -> String {
    format!("{name} fields must be an object with field names as keys or a function which return such an object.")
}

fn check_fields(
    defs: &HashMap<Arc<str>, TypeDef>,
    owner: &str,
    fields: &Fields,
    refer: &mut dyn FnMut(&Arc<str>),
) -> Result<(), String> {
    if fields.is_empty() {
        return Err(no_fields(owner));
    }
    for (name, f) in fields {
        check_ref(defs, &f.ty, is_output, refer, &mut |got| {
            format!("{owner}.{name} field type must be Output Type but got: {got}.")
        })?;
        assert_valid_name(name)?;
        for (arg, a) in &f.args {
            assert_valid_name(arg)?;
            check_ref(defs, &a.ty, is_input, refer, &mut |got| {
                format!("{owner}.{name}({arg}:) argument type must be Input Type but got: {got}.")
            })?;
        }
    }
    Ok(())
}

fn check_ref(
    defs: &HashMap<Arc<str>, TypeDef>,
    t: &TypeRef,
    accepts: fn(&TypeDef) -> bool,
    refer: &mut dyn FnMut(&Arc<str>),
    message: &mut dyn FnMut(&TypeRef) -> String,
) -> Result<(), String> {
    let mut inner = t;
    loop {
        match inner {
            TypeRef::Named(name) => {
                if !defs.get(name).is_some_and(accepts) {
                    return Err(message(t));
                }
                refer(name);
                return Ok(());
            }
            TypeRef::NonNull(of) if of.is_non_null() => {
                return Err(format!("Can only create NonNull of a Nullable Type but got: {of}."));
            }
            TypeRef::NonNull(of) | TypeRef::List(of) => inner = of,
        }
    }
}

/// graphql-go's defaulting: an enum value without an internal value stands
/// for its name, and input fields with an invalid name do not exist.
fn normalize(t: &mut TypeDef) {
    match t {
        TypeDef::Enum(e) => {
            for (name, v) in &mut e.values {
                if v.value.is_null() {
                    v.value = Value::Str(name.clone());
                }
            }
        }
        TypeDef::InputObject(i) if !i.fields.keys().all(|n| is_valid_name(n)) => {
            let fields = std::mem::take(&mut i.fields);
            i.fields = fields.into_iter().filter(|(n, _)| is_valid_name(n)).collect();
        }
        _ => {}
    }
}

#[cfg(test)]
#[path = "schema_tests.rs"]
mod tests;
