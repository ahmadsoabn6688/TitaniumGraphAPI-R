//! Validation of a document against a schema: graphql-go's rules, with its
//! messages, locations and order of errors. All rules run in one walk over
//! the document; [`Rule`] lists them in the order in which they look at a
//! node.
//!
//! Every query of every client passes through here, before anything limits
//! what it may cost. So no step takes more than roughly linear time, and
//! what cannot be bounded that way is counted by [`Work`].

mod fragments;
mod overlap;
mod suggest;
#[cfg(test)]
mod tests;

use std::collections::HashMap;

use self::fragments::{CycleSearch, Fragments};
use self::overlap::{Merger, PairwiseCheck};
use self::suggest::{Suggester, did_you_mean};
use crate::ast::*;
use crate::error::{CODE_VALIDATION_FAILED, GqlError, Location};
use crate::parser::MAX_DEPTH;
use crate::schema::{DirectiveLocation, Schema, fields_of, is_composite, is_input, is_leaf};
use crate::types::{Args, FieldDef, InputObjectDef, ObjectDef, TypeDef, TypeRef};
use crate::values::{is_valid_literal_value, print_type, print_value};

/// Errors beyond these limits are cut off, as each may cost far more than the
/// part of the document it is about.
pub(crate) const MAX_ERRORS: usize = 1000;
pub(crate) const MAX_ERROR_BYTES: usize = 4 << 20;

/// How many steps may be spent on work that can exceed the size of the
/// document, e.g. on every operation times every fragment it uses. A
/// document of 1 MiB normally stays below a tenth of it; the whole amount
/// takes in the order of a second.
const MAX_WORK: usize = 10_000_000;

/// The same for [`PairwiseCheck`]. Less, as its steps are costlier and a
/// document of a few hundred bytes can use up any amount.
const MAX_PAIRWISE_WORK: usize = 1_000_000;

/// How many bytes may be copied to say what is wrong with the literals of a
/// document. Every level of nesting repeats the messages from below with a
/// prefix, so 10 KB can turn into 20 MB of messages, and 1 MiB into GBs.
const MAX_MESSAGE_WORK: usize = 256 << 20;

/// The document needs more than its allowance of [`Work`].
#[derive(Debug)]
struct TooComplex;

struct Work {
    left: usize,
}

impl Work {
    fn spend(&mut self, steps: usize) -> Result<(), TooComplex> {
        self.left = self.left.checked_sub(steps).ok_or(TooComplex)?;
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Rule {
    ArgumentsOfCorrectType,
    DefaultValuesOfCorrectType,
    FieldsOnCorrectType,
    FragmentsOnCompositeTypes,
    KnownArgumentNames,
    KnownDirectives,
    KnownFragmentNames,
    KnownTypeNames,
    LoneAnonymousOperation,
    NoFragmentCycles,
    NoUndefinedVariables,
    NoUnusedFragments,
    NoUnusedVariables,
    OverlappingFieldsCanBeMerged,
    PossibleFragmentSpreads,
    ProvidedNonNullArguments,
    ScalarLeafs,
    UniqueArgumentNames,
    UniqueFragmentNames,
    UniqueInputFieldNames,
    UniqueOperationNames,
    UniqueVariableNames,
    VariablesAreInputTypes,
    VariablesInAllowedPosition,
    /// Not a rule of GraphQL: the document exceeds a limit.
    Limits,
}

/// Validates a document. An empty result means that it can be executed.
pub fn validate(schema: &Schema, doc: &Document) -> Vec<GqlError> {
    validate_with(schema, doc, true)
}

/// [`validate`], with "Did you mean ...?" suggestions in the messages only
/// when `suggest` is true.
pub fn validate_with(schema: &Schema, doc: &Document, suggest: bool) -> Vec<GqlError> {
    run(schema, doc, suggest).into_iter().map(|(_, e)| e.or_code(CODE_VALIDATION_FAILED)).collect()
}

fn run(schema: &Schema, doc: &Document, suggest: bool) -> Vec<(Rule, GqlError)> {
    let fragments = Fragments::new(doc);
    let mut errors = Errors::default();
    if fragments.too_deep() {
        errors.add(Rule::Limits, too_deep);
        return errors.list;
    }
    // Stands for the root type of an operation the schema does not support.
    // It has no name in graphql-go either.
    let missing = TypeDef::Object(ObjectDef { name: "<nil>".into(), ..Default::default() });
    let mut walker = Walker {
        schema,
        missing: &missing,
        cycles: CycleSearch::new(&fragments),
        fragments: &fragments,
        errors,
        marks: Vec::new(),
        suggester: if suggest { Suggester::default() } else { Suggester::off() },
        merger: Merger::default(),
        usages: Vec::new(),
        overlaps: HashMap::new(),
        work: Work { left: MAX_WORK },
        message_work: Work { left: MAX_MESSAGE_WORK },
        required_fields: HashMap::new(),
        complete: Ok(()),
    };
    walker.document(doc);
    walker.finish()
}

fn too_deep() -> (String, Vec<Loc>) {
    let message =
        format!("The document is nested too deeply (more than {MAX_DEPTH} levels, including the fragments spread).");
    (message, Vec::new())
}

#[derive(Default)]
struct Errors {
    list: Vec<(Rule, GqlError)>,
    bytes: usize,
}

impl Errors {
    fn full(&self) -> bool {
        self.list.len() >= MAX_ERRORS || self.bytes >= MAX_ERROR_BYTES
    }

    /// Adds an error unless there are too many already, in which case the
    /// message is not even built.
    fn add(&mut self, rule: Rule, error: impl FnOnce() -> (String, Vec<Loc>)) {
        if self.full() {
            return;
        }
        let (message, nodes) = error();
        let locations = nodes.into_iter().map(|l| Location { line: l.line, column: l.column }).collect();
        self.push(rule, GqlError::at(message, locations));
    }

    fn push(&mut self, rule: Rule, error: GqlError) {
        self.bytes += error.message.len();
        self.list.push((rule, error));
    }
}

/// A place in the list of errors whose own errors can only be determined
/// after the walk.
enum Mark<'a> {
    /// The end of an operation: the rules on the use of variables.
    Operation { op: &'a OperationDefinition, index: usize, usages: Usages<'a> },
    /// The start of a selection set: OverlappingFieldsCanBeMerged.
    Selection { set: &'a SelectionSet, parent: Option<&'a TypeDef> },
}

/// A variable used in an argument, with the type expected there.
struct Usage<'a> {
    name: &'a str,
    loc: Loc,
    ty: Option<&'a TypeRef>,
}
type Usages<'a> = Vec<Usage<'a>>;

struct Walker<'w, 'a> {
    schema: &'a Schema,
    missing: &'a TypeDef,
    fragments: &'w Fragments<'a>,
    errors: Errors,
    /// With the number of errors found before them.
    marks: Vec<(usize, Mark<'a>)>,
    suggester: Suggester,
    cycles: CycleSearch<'a>,
    merger: Merger<'a>,
    /// The variables used in each fragment, and then in the definition being
    /// visited.
    usages: Vec<Usages<'a>>,
    /// Whether two types overlap.
    overlaps: HashMap<(*const TypeDef, *const TypeDef), bool>,
    work: Work,
    message_work: Work,
    /// The number of required fields of input types.
    required_fields: HashMap<*const InputObjectDef, usize>,
    /// Whether everything could be checked.
    complete: Result<(), TooComplex>,
}

/// The selection being visited.
#[derive(Clone, Copy)]
struct Scope<'a> {
    /// The composite type selected on, if it is known.
    parent: Option<&'a TypeDef>,
    /// The field whose selection set this is.
    field: Option<&'a FieldDef>,
    /// Where [`Merger`] collects the fields.
    merge_set: u32,
}

/// Up to this many names are compared to each other rather than hashed.
const FEW: usize = 16;

/// Finds repeated names in a list.
struct Repeats<'a>(Option<HashMap<&'a str, usize>>);

impl<'a> Repeats<'a> {
    fn new<T>(items: &'a [T], name: impl Fn(&'a T) -> &'a Name) -> Self {
        if items.len() <= FEW {
            return Self(None);
        }
        let mut first = HashMap::with_capacity(items.len());
        for (i, item) in items.iter().enumerate() {
            first.entry(&*name(item).value).or_insert(i);
        }
        Self(Some(first))
    }

    /// The first item of the same name as item `i`, if that is another one.
    fn first<T>(&self, items: &'a [T], name: impl Fn(&'a T) -> &'a Name, i: usize) -> Option<&'a Name> {
        let wanted = &name(&items[i]).value;
        match &self.0 {
            None => items[..i].iter().map(name).find(|n| n.value == *wanted),
            Some(first) => first.get(&**wanted).filter(|f| **f < i).map(|f| name(&items[*f])),
        }
    }
}

impl<'a> Walker<'_, 'a> {
    fn document(&mut self, doc: &'a Document) {
        let operations = doc.definitions.iter().filter(|d| matches!(d, Definition::Operation(_))).count();
        let mut operation_names: HashMap<&'a str, Loc> = HashMap::new();
        let mut fragment_names: HashMap<&'a str, Loc> = HashMap::new();
        let (mut operation, mut fragment) = (0, 0);
        for d in &doc.definitions {
            match d {
                Definition::Operation(op) => {
                    if op.name.is_none() && operations > 1 {
                        self.errors.add(Rule::LoneAnonymousOperation, || {
                            ("This anonymous operation must be the only defined operation.".into(), vec![op.loc])
                        });
                    }
                    let (name, loc) = op.name.as_ref().map_or(("", op.loc), |n| (&*n.value, n.loc));
                    let first = *operation_names.entry(name).or_insert(loc);
                    if first != loc {
                        self.errors.add(Rule::UniqueOperationNames, || {
                            (format!("There can only be one operation named \"{name}\"."), vec![first, loc])
                        });
                    }
                    self.usages.push(Vec::new());
                    self.operation(op);
                    let usages = self.usages.pop().unwrap_or_default();
                    self.mark(Mark::Operation { op, index: operation, usages });
                    operation += 1;
                }
                Definition::Fragment(f) => {
                    let name = &*f.name.value;
                    let ty = self.schema.get_type(&f.type_condition.name.value);
                    if ty.is_some_and(|t| !is_composite(t)) {
                        self.errors.add(Rule::FragmentsOnCompositeTypes, || {
                            let on = &f.type_condition.name.value;
                            let message =
                                format!("Fragment \"{name}\" cannot condition on non composite type \"{on}\".");
                            (message, vec![f.type_condition.loc])
                        });
                    }
                    self.fragment_cycles(fragment);
                    let first = *fragment_names.entry(name).or_insert(f.name.loc);
                    if first != f.name.loc {
                        self.errors.add(Rule::UniqueFragmentNames, || {
                            (format!("There can only be one fragment named \"{name}\"."), vec![first, f.name.loc])
                        });
                    }
                    self.usages.push(Vec::new());
                    self.fragment(f, ty);
                    fragment += 1;
                }
                // Never executed, and not kept in any detail.
                Definition::TypeSystem { .. } => {}
            }
        }
        self.unused_fragments(operation);
    }

    fn operation(&mut self, op: &'a OperationDefinition) {
        let schema = self.schema;
        let (root, location) = match op.operation {
            OperationType::Query => (Some(schema.query_type()), DirectiveLocation::Query),
            OperationType::Mutation => (schema.mutation_type(), DirectiveLocation::Mutation),
            OperationType::Subscription => (schema.subscription_type(), DirectiveLocation::Subscription),
        };
        let root = root.and_then(|o| schema.get_type(&o.name)).unwrap_or(self.missing);
        self.variable_definitions(&op.variable_definitions);
        self.directives(&op.directives, location, None);
        let scope = Scope { parent: Some(root), field: None, merge_set: self.merger.operation() };
        self.selection_set(&op.selection_set, scope);
    }

    fn fragment(&mut self, f: &'a FragmentDefinition, ty: Option<&'a TypeDef>) {
        self.known_type(&f.type_condition);
        self.directives(&f.directives, DirectiveLocation::FragmentDefinition, None);
        let scope = Scope { parent: ty.filter(|t| is_composite(t)), field: None, merge_set: self.merger.fragment() };
        self.selection_set(&f.selection_set, scope);
    }

    // Variable definitions.

    fn variable_definitions(&mut self, defs: &'a [VariableDefinition]) {
        let name_of = |d: &'a VariableDefinition| &d.variable;
        let repeats = Repeats::new(defs, name_of);
        for (i, def) in defs.iter().enumerate() {
            let name = &def.variable.value;
            let ty = VariableType::new(self.schema, &def.ty);
            if let Some(default) = &def.default_value {
                self.default_value(name, &ty, default);
            }
            if let Some(first) = repeats.first(defs, name_of, i) {
                self.errors.add(Rule::UniqueVariableNames, || {
                    let nodes = vec![first.loc, def.variable.loc];
                    (format!("There can only be one variable named \"{name}\"."), nodes)
                });
            }
            if let Some(ty) = &ty.0
                && !self.schema.get_type(ty.base()).is_some_and(is_input)
            {
                self.errors.add(Rule::VariablesAreInputTypes, || {
                    let printed = print_type(&def.ty);
                    let message = format!("Variable \"${name}\" cannot be non-input type \"{printed}\".");
                    (message, vec![type_loc(&def.ty)])
                });
            }
            let mut named = &def.ty;
            loop {
                match named {
                    Type::List(of, _) | Type::NonNull(of, _) => named = of,
                    Type::Named(n) => break self.known_type(n),
                }
            }
            if let Some(default) = &def.default_value {
                self.value(default, None, true);
            }
        }
    }

    fn default_value(&mut self, name: &str, ty: &VariableType, value: &'a ValueNode) {
        let Some(ty_ref) = &ty.0 else { return };
        if let TypeRef::NonNull(of) = ty_ref {
            self.errors.add(Rule::DefaultValuesOfCorrectType, || {
                let (ty, of) = (show_type(self.schema, ty_ref), show_type(self.schema, of));
                let message = format!(
                    "Variable \"${name}\" of type \"{ty}\" is required and will not use the default value. \
                     Perhaps you meant to use type \"{of}\"."
                );
                (message, vec![value.loc])
            });
        }
        if self.errors.full() {
            return;
        }
        let (valid, messages) = if self.schema.get_type(ty_ref.base()).is_some() {
            self.check_literal(ty_ref, value)
        } else {
            let messages = unknown_type_messages(ty_ref, value);
            (messages.is_empty(), messages)
        };
        if !valid {
            self.errors.add(Rule::DefaultValuesOfCorrectType, || {
                let printed = print_value(value);
                let reasons = lines_after(&messages);
                (format!("Variable \"${name}\" has invalid default value: {printed}.{reasons}"), vec![value.loc])
            });
        }
    }

    fn known_type(&mut self, ty: &'a NamedType) {
        let name = &*ty.name.value;
        if self.schema.get_type(name).is_some() {
            return;
        }
        self.errors.add(Rule::KnownTypeNames, || {
            let similar = self.suggester.similar(name, self.schema.type_names());
            (did_you_mean(format!("Unknown type \"{name}\"."), &similar), vec![ty.loc])
        });
    }

    // Selections.

    fn mark(&mut self, mark: Mark<'a>) {
        self.marks.push((self.errors.list.len(), mark));
    }

    fn selection_set(&mut self, set: &'a SelectionSet, scope: Scope<'a>) {
        self.mark(Mark::Selection { set, parent: scope.parent });
        for s in &set.selections {
            match s {
                Selection::Field(f) => self.field(f, scope),
                Selection::FragmentSpread(s) => self.fragment_spread(s, scope),
                Selection::InlineFragment(f) => self.inline_fragment(f, scope),
            }
        }
    }

    fn field(&mut self, f: &'a Field, scope: Scope<'a>) {
        let def = scope.parent.and_then(|p| self.field_def(p, &f.name.value));
        let ty = def.and_then(|d| self.schema.get_type(d.ty.base()));
        match (def, ty) {
            (Some(def), Some(ty)) => self.check_leaf(f, def, ty),
            _ => self.check_unknown_field(f, scope.parent),
        }
        self.arguments(&f.arguments, ArgumentsOf::Field(&f.name.value, scope.parent), def);
        self.directives(&f.directives, DirectiveLocation::Field, def);
        let merge_set = self.merger.field(scope.merge_set, f, scope.parent, def);
        if let Some(set) = &f.selection_set {
            self.selection_set(set, Scope { parent: ty.filter(|t| is_composite(t)), field: def, merge_set });
        }
        // Last, so that errors further down come first.
        if let Some(def) = def {
            self.required_arguments(&def.args, &f.arguments, Rule::ProvidedNonNullArguments, || {
                (format!("Field \"{}\"", f.name.value), f.loc)
            });
        }
    }

    fn field_def(&self, parent: &'a TypeDef, name: &str) -> Option<&'a FieldDef> {
        if name.starts_with("__") {
            return if std::ptr::eq(parent, self.missing) { None } else { self.schema.field_def(parent.name(), name) };
        }
        fields_of(parent)?.get(name)
    }

    fn check_leaf(&mut self, f: &'a Field, def: &'a FieldDef, ty: &'a TypeDef) {
        let (must, loc) = match (&f.selection_set, is_leaf(ty)) {
            (Some(set), true) => ("must not", set.loc),
            (None, false) => ("must", f.loc),
            _ => return,
        };
        self.errors.add(Rule::ScalarLeafs, || {
            (format!("Field \"{}\" of type \"{}\" {must} have a sub selection.", f.name.value, def.ty), vec![loc])
        });
    }

    fn check_unknown_field(&mut self, f: &'a Field, parent: Option<&'a TypeDef>) {
        let Some(parent) = parent.filter(|p| !std::ptr::eq(*p, self.missing)) else { return };
        self.errors.add(Rule::FieldsOnCorrectType, || {
            let name = &*f.name.value;
            let message = format!("Cannot query field \"{name}\" on type \"{}\".", parent.name());
            let types = self.suggester.types_with_field(self.schema, parent, name);
            if !types.is_empty() {
                let list = suggest::quoted_or_list(&types);
                return (format!("{message} Did you mean to use an inline fragment on {list}?"), vec![f.loc]);
            }
            let similar = self.suggester.similar(name, fields_of(parent).into_iter().flat_map(|f| f.keys()));
            (did_you_mean(message, &similar), vec![f.loc])
        });
    }

    fn fragment_spread(&mut self, s: &'a FragmentSpread, scope: Scope<'a>) {
        let name = &*s.name.value;
        match self.fragments.find(name) {
            None => self
                .errors
                .add(Rule::KnownFragmentNames, || (format!("Unknown fragment \"{name}\"."), vec![s.name.loc])),
            Some(i) => {
                self.merger.spread(scope.merge_set, i);
                let on = &self.fragments.defs[i].type_condition.name.value;
                if let (Some(ty), Some(parent)) = (self.schema.get_type(on), scope.parent)
                    && !self.types_overlap(ty, parent)
                {
                    self.errors.add(Rule::PossibleFragmentSpreads, || {
                        let message = format!(
                            "Fragment \"{name}\" cannot be spread here as objects of type \"{}\" can never be of \
                             type \"{}\".",
                            parent.name(),
                            ty.name()
                        );
                        (message, vec![s.loc])
                    });
                }
            }
        }
        self.directives(&s.directives, DirectiveLocation::FragmentSpread, scope.field);
    }

    fn inline_fragment(&mut self, f: &'a InlineFragment, scope: Scope<'a>) {
        // Without a type condition the fragment always fits. (graphql-go
        // compares the unmodified type of the field to its named type then,
        // and rejects such fragments below lists and non-null fields.)
        let mut parent = scope.parent;
        if let Some(condition) = &f.type_condition {
            let ty = self.schema.get_type(&condition.name.value);
            if let Some(ty) = ty.filter(|t| !is_composite(t)) {
                self.errors.add(Rule::FragmentsOnCompositeTypes, || {
                    let message = format!("Fragment cannot condition on non composite type \"{}\".", ty.name());
                    (message, vec![condition.loc])
                });
            }
            if let (Some(ty), Some(parent)) = (ty, parent)
                && !self.types_overlap(ty, parent)
            {
                self.errors.add(Rule::PossibleFragmentSpreads, || {
                    let message = format!(
                        "Fragment cannot be spread here as objects of type \"{}\" can never be of type \"{}\".",
                        parent.name(),
                        ty.name()
                    );
                    (message, vec![f.loc])
                });
            }
            self.known_type(condition);
            parent = ty.filter(|t| is_composite(t));
        }
        self.directives(&f.directives, DirectiveLocation::InlineFragment, scope.field);
        self.selection_set(&f.selection_set, Scope { parent, ..scope });
    }

    /// Whether some object can be of both types.
    fn types_overlap(&mut self, a: &'a TypeDef, b: &'a TypeDef) -> bool {
        if std::ptr::eq(a, b) {
            return true;
        }
        let schema = self.schema;
        match (a, b) {
            (TypeDef::Object(_), TypeDef::Object(_)) => false,
            (TypeDef::Object(o), of) | (of, TypeDef::Object(o)) => schema.is_possible_type(of.name(), &o.name),
            _ => *self.overlaps.entry((a, b)).or_insert_with(|| {
                schema.possible_types(a.name()).iter().any(|o| schema.is_possible_type(b.name(), o))
            }),
        }
    }

    // Directives and arguments.

    /// `field` is the innermost field around the directives, or their own.
    fn directives(&mut self, directives: &'a [Directive], location: DirectiveLocation, field: Option<&'a FieldDef>) {
        for d in directives {
            let name = &*d.name.value;
            let def = self.schema.directive(name);
            match def {
                None => {
                    self.errors.add(Rule::KnownDirectives, || (format!("Unknown directive \"{name}\"."), vec![d.loc]));
                }
                Some(def) => {
                    if !def.locations.contains(&location) {
                        self.errors.add(Rule::KnownDirectives, || {
                            (format!("Directive \"{name}\" may not be used on {location}."), vec![d.loc])
                        });
                    }
                    self.required_arguments(&def.args, &d.arguments, Rule::ProvidedNonNullArguments, || {
                        (format!("Directive \"@{name}\""), d.loc)
                    });
                }
            }
            // The arguments of an unknown directive are checked like those of
            // the field around it, as in graphql-go.
            self.arguments(&d.arguments, ArgumentsOf::Directive(def.map(|def| (name, &def.args))), field);
        }
    }

    fn required_arguments(
        &mut self,
        defs: &'a Args,
        given: &'a [Argument],
        rule: Rule,
        owner: impl Fn() -> (String, Loc),
    ) {
        for (name, def) in defs {
            if def.ty.is_non_null() && !given.iter().any(|a| a.name.value == *name) {
                self.errors.add(rule, || {
                    let (owner, loc) = owner();
                    let ty = &def.ty;
                    (format!("{owner} argument \"{name}\" of type \"{ty}\" is required but not provided."), vec![loc])
                });
            }
        }
    }

    fn arguments(&mut self, args: &'a [Argument], of: ArgumentsOf<'a>, field: Option<&'a FieldDef>) {
        if args.is_empty() {
            return;
        }
        let name_of = |a: &'a Argument| &a.name;
        let repeats = Repeats::new(args, name_of);
        let known = match of {
            ArgumentsOf::Directive(Some((_, args))) => Some(args),
            _ => field.map(|f| &f.args),
        };
        for (i, arg) in args.iter().enumerate() {
            let name = &*arg.name.value;
            let def = known.and_then(|k| k.get(name));
            if let Some(def) = def
                && !self.errors.full()
            {
                let (valid, messages) = self.check_literal(&def.ty, &arg.value);
                if !valid {
                    self.errors.add(Rule::ArgumentsOfCorrectType, || {
                        let (printed, reasons) = (print_value(&arg.value), lines_after(&messages));
                        let message = format!("Argument \"{name}\" has invalid value {printed}.{reasons}");
                        (message, vec![arg.value.loc])
                    });
                }
            }
            if def.is_none()
                && let Some(known) = known
                && let Some(owner) = of.describe()
            {
                self.errors.add(Rule::KnownArgumentNames, || {
                    let similar = self.suggester.similar(name, known.keys());
                    (did_you_mean(format!("Unknown argument \"{name}\" on {owner}."), &similar), vec![arg.loc])
                });
            }
            if let Some(first) = repeats.first(args, name_of, i) {
                self.errors.add(Rule::UniqueArgumentNames, || {
                    let nodes = vec![first.loc, arg.name.loc];
                    (format!("There can be only one argument named \"{name}\"."), nodes)
                });
            }
            self.value(&arg.value, def.map(|d| &d.ty), true);
        }
    }

    /// Whether a literal is of a type, and if not, why.
    fn check_literal(&mut self, ty: &TypeRef, value: &ValueNode) -> (bool, Vec<String>) {
        if matches!(value.kind, ValueKind::List(_) | ValueKind::Object(_)) {
            match self.count_messages(ty, value, 0, 1) {
                Ok(0) => return (true, Vec::new()),
                Ok(_) => {}
                Err(e) => {
                    self.complete = Err(e);
                    return (true, Vec::new());
                }
            }
        }
        is_valid_literal_value(self.schema, ty, Some(value))
    }

    /// The number of messages [`is_valid_literal_value`] has about a value
    /// (or more, if fields are repeated: there only the last one counts),
    /// accounting for their creation. `prefix` is the length of what they
    /// start with at this place, `level` how often they get copied.
    fn count_messages(
        &mut self,
        ty: &TypeRef,
        value: &ValueNode,
        prefix: usize,
        level: usize,
    ) -> Result<usize, TooComplex> {
        const MESSAGE: usize = 50;
        let mut ty = ty;
        let named = loop {
            match (ty, &value.kind) {
                (TypeRef::List(of), ValueKind::List(items)) => {
                    let prefix = prefix + "In element #1: ".len();
                    let mut count = 0;
                    for v in items {
                        count += self.count_messages(of, v, prefix, level + 1)?;
                    }
                    return Ok(count);
                }
                (TypeRef::NonNull(_), ValueKind::Null) => {
                    self.message_work.spend((prefix + MESSAGE) * level)?;
                    return Ok(1);
                }
                (TypeRef::List(of) | TypeRef::NonNull(of), _) => ty = of,
                (TypeRef::Named(name), _) => break name,
            }
        };
        let (Some(TypeDef::InputObject(def)), ValueKind::Object(fields)) = (self.schema.get_type(named), &value.kind)
        else {
            if is_valid_literal_value(self.schema, ty, Some(value)).0 {
                return Ok(0);
            }
            // The message contains the value.
            let value = (value.loc.end - value.loc.start) as usize;
            self.message_work.spend((prefix + MESSAGE + value) * level)?;
            return Ok(1);
        };
        let required = || def.fields.values().filter(|f| f.ty.is_non_null()).count();
        let mut missing = *self.required_fields.entry(def).or_insert_with(required);
        let mut count = 0;
        let repeats = Repeats::new(fields, |f| &f.name);
        for (i, f) in fields.iter().enumerate() {
            let prefix = prefix + "In field \"\": ".len() + f.name.value.len();
            let Some(field) = def.fields.get(&f.name.value) else {
                self.message_work.spend((prefix + MESSAGE) * level)?;
                count += 1;
                continue;
            };
            if field.ty.is_non_null() && repeats.first(fields, |f| &f.name, i).is_none() {
                missing = missing.saturating_sub(1);
            }
            count += self.count_messages(&field.ty, &f.value, prefix, level + 1)?;
        }
        self.message_work.spend(missing.saturating_mul((prefix + MESSAGE) * level))?;
        Ok(count + missing)
    }

    /// Records the variables in a value, given the type expected there. With
    /// `unique`, checks the names of input fields; like in graphql-go only
    /// those of the outermost objects.
    fn value(&mut self, value: &'a ValueNode, ty: Option<&'a TypeRef>, unique: bool) {
        match &value.kind {
            ValueKind::Variable(name) => {
                if let Some(usages) = self.usages.last_mut() {
                    usages.push(Usage { name: &name.value, loc: value.loc, ty });
                }
            }
            ValueKind::List(items) => {
                let item = match ty {
                    Some(TypeRef::List(of)) => Some(&**of),
                    Some(TypeRef::NonNull(of)) => match &**of {
                        TypeRef::List(of) => Some(&**of),
                        _ => None,
                    },
                    _ => None,
                };
                for v in items {
                    self.value(v, item, unique);
                }
            }
            ValueKind::Object(fields) => {
                let def = match ty.and_then(|t| self.schema.get_type(t.base())) {
                    Some(TypeDef::InputObject(def)) => Some(def),
                    _ => None,
                };
                let name_of = |f: &'a ObjectField| &f.name;
                let repeats = if unique { Repeats::new(fields, name_of) } else { Repeats(None) };
                for (i, f) in fields.iter().enumerate() {
                    if unique && let Some(first) = repeats.first(fields, name_of, i) {
                        self.errors.add(Rule::UniqueInputFieldNames, || {
                            let nodes = vec![first.loc, f.name.loc];
                            (format!("There can be only one input field named \"{}\".", f.name.value), nodes)
                        });
                    }
                    let ty = def.and_then(|d| d.fields.get(&f.name.value)).map(|f| &f.ty);
                    self.value(&f.value, ty, false);
                }
            }
            _ => {}
        }
    }

    // Fragments as a whole.

    fn fragment_cycles(&mut self, fragment: usize) {
        let errors = &mut self.errors;
        let searched = self.cycles.search(self.fragments, fragment, |path, closing| {
            errors.add(Rule::NoFragmentCycles, || {
                let mut message = format!("Cannot spread fragment \"{}\" within itself", closing.name.value);
                for (i, s) in path.iter().enumerate() {
                    message.push_str(if i == 0 { " via " } else { ", " });
                    message.push_str(&s.name.value);
                }
                message.push('.');
                (message, path.iter().chain([&closing]).map(|s| s.loc).collect())
            });
        });
        if searched.is_err() {
            errors.add(Rule::Limits, too_deep);
        }
    }

    fn unused_fragments(&mut self, operations: usize) {
        let mut used = vec![false; self.fragments.defs.len()];
        for operation in 0..operations {
            // Linear, as every fragment is followed only once.
            self.fragments.reachable(operation, &mut used, |_| true);
        }
        for f in &self.fragments.defs {
            let name = &*f.name.value;
            if !self.fragments.find(name).is_some_and(|i| used[i]) {
                self.errors
                    .add(Rule::NoUnusedFragments, || (format!("Fragment \"{name}\" is never used."), vec![f.loc]));
            }
        }
    }

    // After the walk.

    /// Determines the errors at the marks and puts everything in order.
    fn finish(mut self) -> Vec<(Rule, GqlError)> {
        let mut out = Errors::default();
        let mut found = std::mem::take(&mut self.errors.list).into_iter();
        let mut taken = 0;
        let mut complete = std::mem::replace(&mut self.complete, Ok(()));
        let fragments_use_variables = self.usages.iter().any(|u| !u.is_empty());
        let fragments = self.fragments;
        let fragment = |name: &str| fragments.find(name).map(|i| fragments.defs[i]);
        // Only needed for documents that are (almost always) invalid.
        let mut pairwise_work = Work { left: MAX_PAIRWISE_WORK };
        let mut pairwise = match self.merger.may_conflict(self.schema, &mut self.work) {
            Ok(true) => Some(PairwiseCheck::new(self.schema, &fragment, &mut pairwise_work)),
            Ok(false) => None,
            Err(e) => {
                complete = Err(e);
                None
            }
        };
        for (position, mark) in std::mem::take(&mut self.marks) {
            for (rule, e) in found.by_ref().take(position - taken) {
                out.push(rule, e);
            }
            taken = position;
            match mark {
                Mark::Selection { set, parent } => {
                    let Some(check) = pairwise.as_mut().filter(|_| !out.full()) else { continue };
                    match check.within(parent, set, MAX_ERROR_BYTES) {
                        Ok(reports) => {
                            for r in reports {
                                out.add(Rule::OverlappingFieldsCanBeMerged, || (r.message, r.nodes));
                            }
                        }
                        Err(e) => {
                            complete = Err(e);
                            pairwise = None;
                        }
                    }
                }
                Mark::Operation { op, index, usages } => {
                    let uses = fragments_use_variables || !usages.is_empty();
                    if (uses || !op.variable_definitions.is_empty())
                        && let Err(e) = self.variables(&mut out, op, index, &usages)
                    {
                        complete = Err(e);
                    }
                }
            }
        }
        found.for_each(|(rule, e)| out.push(rule, e));
        // Comparing the fields of a fragment within itself does not end, but
        // then the cycle was reported.
        if complete.is_err() && !self.cycles.found {
            out.push(Rule::Limits, GqlError::new("The document is too complex to be validated."));
        }
        if out.full() {
            out.list.truncate(MAX_ERRORS);
            let message = "Too many validation errors, error limit reached. Validation aborted.";
            out.push(Rule::Limits, GqlError::new(message));
        }
        out.list
    }

    /// The rules that relate the variables an operation defines to those used
    /// in it and in all fragments it refers to.
    fn variables(
        &mut self,
        out: &mut Errors,
        op: &'a OperationDefinition,
        index: usize,
        usages: &Usages<'a>,
    ) -> Result<(), TooComplex> {
        let defs = &op.variable_definitions;
        if out.full() {
            return Ok(());
        }
        let n = self.fragments.defs.len();
        self.work.spend(1 + n / 16)?;
        let mut seen = vec![false; n];
        let reachable = self.fragments.reachable(index, &mut seen, |n| self.work.spend(n).is_ok());
        let lists = || std::iter::once(usages).chain(reachable.iter().filter_map(|i| self.usages.get(*i)));
        self.work.spend(1 + lists().map(Vec::len).sum::<usize>())?;

        struct Variable<'a> {
            /// The last definition of the name.
            def: &'a VariableDefinition,
            ty: VariableType,
            used: bool,
        }
        let mut variables: HashMap<&str, Variable<'a>> = HashMap::with_capacity(defs.len());
        for def in defs {
            let ty = VariableType::new(self.schema, &def.ty);
            variables.insert(&def.variable.value, Variable { def, ty, used: false });
        }
        let within = op.name.as_ref().map(|n| &*n.value);
        for usage in lists().flatten() {
            if let Some(v) = variables.get_mut(usage.name) {
                v.used = true;
                continue;
            }
            out.add(Rule::NoUndefinedVariables, || {
                let by = within.map(|n| format!(" by operation \"{n}\"")).unwrap_or_default();
                (format!("Variable \"${}\" is not defined{by}.", usage.name), vec![usage.loc, op.loc])
            });
        }
        for def in defs {
            let name = &*def.variable.value;
            if variables.get(name).is_some_and(|v| !v.used) {
                out.add(Rule::NoUnusedVariables, || {
                    let within = within.map(|n| format!(" in operation \"{n}\"")).unwrap_or_default();
                    (format!("Variable \"${name}\" is never used{within}."), vec![def.loc])
                });
            }
        }
        for usage in lists().flatten() {
            let Some(Variable { def, ty: VariableType(Some(ty)), .. }) = variables.get(usage.name) else { continue };
            let Some(expected) = usage.ty else { continue };
            // A variable with a default value is never null.
            let fits = match expected {
                TypeRef::NonNull(of) if def.default_value.is_some() && !ty.is_non_null() => {
                    self.schema.is_subtype(ty, of)
                }
                _ => self.schema.is_subtype(ty, expected),
            };
            if !fits {
                out.add(Rule::VariablesInAllowedPosition, || {
                    let shown = show_type(self.schema, ty);
                    let message = format!(
                        "Variable \"${}\" of type \"{shown}\" used in position expecting type \"{expected}\".",
                        usage.name
                    );
                    (message, vec![def.loc, usage.loc])
                });
            }
        }
        Ok(())
    }
}

/// Whose arguments are being checked.
#[derive(Clone, Copy)]
enum ArgumentsOf<'a> {
    /// A field and the type it is selected on.
    Field(&'a str, Option<&'a TypeDef>),
    /// A directive's name and arguments, if it is known.
    Directive(Option<(&'a str, &'a Args)>),
}

impl ArgumentsOf<'_> {
    /// `None` for an unknown directive.
    fn describe(self) -> Option<String> {
        match self {
            Self::Field(name, parent) => {
                let parent = parent.map_or("", |p| p.name());
                Some(format!("field \"{name}\" of type \"{parent}\""))
            }
            Self::Directive(def) => def.map(|(name, _)| format!("directive \"@{name}\"")),
        }
    }
}

/// The type of a variable definition; `None` if there is no such type. A
/// list or non-null of an unknown type is kept: graphql-go treats it as a
/// type that is incomplete, not as unknown.
struct VariableType(Option<TypeRef>);

impl VariableType {
    fn new(schema: &Schema, ty: &Type) -> Self {
        fn convert(ty: &Type) -> TypeRef {
            match ty {
                Type::Named(n) => TypeRef::Named(n.name.value.clone()),
                Type::List(of, _) => convert(of).list(),
                Type::NonNull(of, _) => convert(of).non_null(),
            }
        }
        match ty {
            Type::Named(n) if schema.get_type(&n.name.value).is_none() => Self(None),
            ty => Self(Some(convert(ty))),
        }
    }
}

/// How graphql-go shows (a part of) the type of a variable.
fn show_type(schema: &Schema, ty: &TypeRef) -> String {
    fn incomplete(ty: &TypeRef) -> String {
        match ty {
            TypeRef::Named(_) => "<nil>".into(),
            TypeRef::List(of) | TypeRef::NonNull(of) if matches!(**of, TypeRef::Named(_)) => String::new(),
            TypeRef::List(of) => format!("[{}]", incomplete(of)),
            TypeRef::NonNull(of) => format!("{}!", incomplete(of)),
        }
    }
    if schema.get_type(ty.base()).is_some() { ty.to_string() } else { incomplete(ty) }
}

/// What graphql-go finds wrong with a literal of an incomplete type.
fn unknown_type_messages(ty: &TypeRef, value: &ValueNode) -> Vec<String> {
    match ty {
        TypeRef::Named(_) => Vec::new(),
        TypeRef::NonNull(of) if matches!(**of, TypeRef::Named(_)) => {
            vec!["Can only create NonNull of a Nullable Type but got: <nil>.".into()]
        }
        TypeRef::NonNull(of) => unknown_type_messages(of, value),
        TypeRef::List(of) => match &value.kind {
            ValueKind::List(items) => items
                .iter()
                .flat_map(|v| unknown_type_messages(of, v).into_iter().enumerate())
                .map(|(i, m)| format!("In element #{}: {m}", i + 1))
                .collect(),
            _ => unknown_type_messages(of, value),
        },
    }
}

/// The reasons below a message, each on its own line.
fn lines_after(messages: &[String]) -> String {
    messages.iter().flat_map(|m| ["\n", m]).collect()
}

fn type_loc(ty: &Type) -> Loc {
    match ty {
        Type::Named(n) => n.loc,
        Type::List(_, loc) | Type::NonNull(_, loc) => *loc,
    }
}
