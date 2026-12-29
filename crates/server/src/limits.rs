//! What one document may ask for, checked before it runs:
//! server.max_query_depth, max_operations, max_aliases and max_query_cost.
//!
//! The cost of an operation estimates the database work it causes. Every
//! field that reads the database costs 1 for every object it is resolved on,
//! and a field that reads a page of rows makes each of its selections count
//! once per row of the page. So a field costs the product of the page sizes
//! of the lists above it. A page size is the field's `first` or `limit`
//! argument (a literal or a variable), else schema_gen.default_page_size,
//! at most max_page_size, as the resolvers use them. Which fields read the
//! database, and how, the schema says ([`gqlgate_graphql::Cost`]).
//! `@skip`/`@include` are not looked at: the estimate is an upper bound.

use std::collections::HashMap;

use gqlgate_config::Config;
use gqlgate_graphql::ast::{
    Definition, Document, Field, FragmentDefinition, NamedType, OperationDefinition, OperationType, Selection,
    ValueKind, VariableDefinition,
};
use gqlgate_graphql::{Cost, FieldDef, Map, Schema};

/// Rejects a document with more operations than server.max_operations, or
/// one whose selections nest deeper than server.max_query_depth in any of
/// its operations. Neither depends on the schema, so this also runs on
/// documents that fail validation.
pub(crate) fn check_document(doc: &Document, server: &gqlgate_config::Server) -> Result<(), String> {
    if let Ok(max) = usize::try_from(server.max_operations) {
        let operations = doc.definitions.iter().filter(|d| matches!(d, Definition::Operation(_))).count();
        if operations > max {
            return Err(format!("document has {operations} operations, more than server.max_operations ({max})"));
        }
    }
    check_depth(doc, server.max_query_depth)
}

/// Rejects the document when any operation's selection nesting exceeds
/// `max_depth` (below 0 = no limit).
///
/// Cheap enough to run on every request: a document without fragment spreads
/// is walked once, with no more than one small allocation.
pub(crate) fn check_depth(doc: &Document, max_depth: i64) -> Result<(), String> {
    let Ok(max_depth) = usize::try_from(max_depth) else { return Ok(()) };
    let mut fragments = Fragments::new(doc);
    for def in &doc.definitions {
        let Definition::Operation(op) = def else { continue };
        let depth = measure(&Depth, &op.selection_set.selections, (), &mut fragments);
        if depth > max_depth {
            return Err(format!("query depth {depth} exceeds the configured maximum of {max_depth}"));
        }
    }
    Ok(())
}

/// Rejects the operation that is to run (validated against `schema`) when
/// it has more aliased fields than server.max_aliases or costs more than
/// server.max_query_cost, fragments expanded.
pub(crate) fn check_operation(
    schema: &Schema,
    doc: &Document,
    op: &OperationDefinition,
    variables: &Map,
    cfg: &Config,
) -> Result<(), String> {
    let (server, sg) = (&cfg.server, &cfg.schema_gen);
    let (max_aliases, max_cost) = (u64::try_from(server.max_aliases), u64::try_from(server.max_query_cost));
    if max_aliases.is_err() && max_cost.is_err() {
        return Ok(());
    }
    let root = match op.operation {
        OperationType::Query => Some(schema.query_type()),
        OperationType::Mutation => schema.mutation_type(),
        OperationType::Subscription => schema.subscription_type(),
    };
    let costs = Costs {
        schema,
        variables,
        definitions: &op.variable_definitions,
        default_page: sg.default_page_size,
        max_page: sg.max_page_size,
    };
    let load = measure(&costs, &op.selection_set.selections, root.map(|r| &*r.name), &mut Fragments::new(doc));
    if let Ok(max) = max_aliases
        && load.aliases > max
    {
        return Err(format!("query has {} aliased fields, more than server.max_aliases ({max})", load.aliases));
    }
    if let Ok(max) = max_cost
        && load.cost > max
    {
        return Err(format!(
            "query cost {} exceeds server.max_query_cost ({max}); ask for smaller pages (first, limit) or nest \
             fewer lists",
            load.cost
        ));
    }
    Ok(())
}

/// Something measured over selection sets by [`measure`].
trait Measure<'d> {
    /// The measure of a selection set; the default is that of an empty one.
    type Value: Copy + Default;
    /// What a selection set's fields are looked up on.
    type Scope: Copy;
    /// Adds the measure of a selection to that of its set.
    fn add(set: Self::Value, selection: Self::Value) -> Self::Value;
    /// The scope of a fragment's selections. For a named fragment it must
    /// depend on the type condition alone: its measure is taken once.
    fn fragment(&self, scope: Self::Scope, on: Option<&'d NamedType>) -> Self::Scope;
    /// The scope of a field's selections.
    fn selections(&self, scope: Self::Scope, field: &'d Field) -> Self::Scope;
    /// The measure of a field from that of its selections (`None`: a leaf).
    fn field(&self, scope: Self::Scope, field: &'d Field, selections: Option<Self::Value>) -> Self::Value;
}

/// The nesting depth: a leaf field is 1 deep.
struct Depth;

impl<'d> Measure<'d> for Depth {
    type Value = usize;
    type Scope = ();
    fn add(set: usize, selection: usize) -> usize {
        set.max(selection)
    }
    fn fragment(&self, (): (), _: Option<&'d NamedType>) {}
    fn selections(&self, (): (), _: &'d Field) {}
    fn field(&self, (): (), _: &'d Field, selections: Option<usize>) -> usize {
        selections.map_or(1, |depth| depth + 1)
    }
}

/// What an operation asks of the server.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Load {
    aliases: u64,
    cost: u64,
}

/// Measures [`Load`] in the scope of a type of the schema (`None` below a
/// field the schema does not know, which validation has ruled out).
struct Costs<'d> {
    schema: &'d Schema,
    variables: &'d Map,
    definitions: &'d [VariableDefinition],
    default_page: i64,
    max_page: i64,
}

impl<'d> Costs<'d> {
    fn def(&self, scope: Option<&'d str>, field: &Field) -> Option<&'d FieldDef> {
        self.schema.field_def(scope?, &field.name.value)
    }

    /// The rows a page of `field` reads at most, as its resolver works it out.
    fn page_size(&self, field: &Field, arg: &str) -> u64 {
        let given = field.arguments.iter().find(|a| &*a.name.value == arg).and_then(|a| match &a.value.kind {
            ValueKind::Int(n) => n.parse().ok(),
            ValueKind::Variable(name) => self.variable(&name.value),
            _ => None,
        });
        let size = given.unwrap_or(self.default_page).min(self.max_page);
        u64::try_from(size).unwrap_or(0)
    }

    /// An integer variable's value, or its default; null counts as not set.
    fn variable(&self, name: &str) -> Option<i64> {
        if let Some(value) = self.variables.get(name) {
            return value.as_i64();
        }
        let def = self.definitions.iter().find(|d| &*d.variable.value == name)?;
        match &def.default_value.as_ref()?.kind {
            ValueKind::Int(n) => n.parse().ok(),
            _ => None,
        }
    }
}

impl<'d> Measure<'d> for Costs<'d> {
    type Value = Load;
    type Scope = Option<&'d str>;
    fn add(set: Load, selection: Load) -> Load {
        Load { aliases: set.aliases.saturating_add(selection.aliases), cost: set.cost.saturating_add(selection.cost) }
    }
    fn fragment(&self, scope: Self::Scope, on: Option<&'d NamedType>) -> Self::Scope {
        on.map_or(scope, |t| Some(&t.name.value))
    }
    fn selections(&self, scope: Self::Scope, field: &'d Field) -> Self::Scope {
        self.def(scope, field).map(|d| &**d.ty.base())
    }
    fn field(&self, scope: Self::Scope, field: &'d Field, selections: Option<Load>) -> Load {
        let below = selections.unwrap_or_default();
        let (own, rows) = match self.def(scope, field).map(|d| d.cost) {
            Some(Cost::Read) => (1, 1),
            Some(Cost::Page(arg)) => (1, self.page_size(field, arg)),
            Some(Cost::Free) | None => (0, 1),
        };
        Load {
            aliases: below.aliases.saturating_add(field.alias.is_some().into()),
            cost: rows.saturating_mul(below.cost).saturating_add(own),
        }
    }
}

/// The document's fragments, indexed at the first spread.
///
/// A fragment measures the same wherever it is spread, so it is measured
/// once: this makes a whole walk linear in the document size. Without it a
/// document whose fragments each spread the next one twice (a legal,
/// non-cyclic fan-out) forces ~2^N visits, a tiny request that would peg a
/// CPU.
struct Fragments<'d, V> {
    doc: &'d Document,
    by_name: Option<HashMap<&'d str, Fragment<'d, V>>>,
}

struct Fragment<'d, V> {
    def: &'d FragmentDefinition,
    state: State<V>,
}

#[derive(Clone, Copy)]
enum State<V> {
    New,
    /// Being measured: spreading it again is a cycle (which validation
    /// rejects), measured as empty.
    Open,
    Done(V),
}

impl<'d, V> Fragments<'d, V> {
    fn new(doc: &'d Document) -> Self {
        Self { doc, by_name: None }
    }

    fn get(&mut self, name: &str) -> Option<&mut Fragment<'d, V>> {
        let index = self.by_name.get_or_insert_with(|| {
            let fragments = self.doc.definitions.iter().filter_map(|d| match d {
                Definition::Fragment(f) => Some((&*f.name.value, Fragment { def: f, state: State::New })),
                _ => None,
            });
            fragments.collect()
        });
        index.get_mut(name)
    }
}

/// A selection set being measured.
struct Frame<'d, V, S> {
    selections: std::slice::Iter<'d, Selection>,
    scope: S,
    /// The measure of the selections so far.
    value: V,
    /// What the set belongs to.
    of: Owner<'d, S>,
}

enum Owner<'d, S> {
    Operation,
    /// The field, and the scope it is in.
    Field(&'d Field, S),
    InlineFragment,
    Fragment(&'d str),
}

/// Iterative: a document may chain any number of fragments.
fn measure<'d, M: Measure<'d>>(
    m: &M,
    selections: &'d [Selection],
    scope: M::Scope,
    fragments: &mut Fragments<'d, M::Value>,
) -> M::Value {
    let frame = |selections: &'d [Selection], scope, of| Frame {
        selections: selections.iter(),
        scope,
        value: M::Value::default(),
        of,
    };
    let mut stack = vec![frame(selections, scope, Owner::Operation)];
    while let Some(top) = stack.last_mut() {
        let scope = top.scope;
        let value = match top.selections.next() {
            Some(Selection::Field(f)) => match &f.selection_set {
                Some(set) => {
                    stack.push(frame(&set.selections, m.selections(scope, f), Owner::Field(f, scope)));
                    continue;
                }
                None => m.field(scope, f, None),
            },
            Some(Selection::InlineFragment(f)) => {
                let inner = m.fragment(scope, f.type_condition.as_ref());
                stack.push(frame(&f.selection_set.selections, inner, Owner::InlineFragment));
                continue;
            }
            Some(Selection::FragmentSpread(s)) => match fragments.get(&s.name.value) {
                Some(f) => match f.state {
                    State::Done(value) => value,
                    State::Open => M::Value::default(),
                    State::New => {
                        f.state = State::Open;
                        let inner = m.fragment(scope, Some(&f.def.type_condition));
                        stack.push(frame(&f.def.selection_set.selections, inner, Owner::Fragment(&s.name.value)));
                        continue;
                    }
                },
                None => M::Value::default(),
            },
            None => {
                let Some(done) = stack.pop() else { break };
                match done.of {
                    Owner::Operation => return done.value,
                    Owner::Field(f, scope) => m.field(scope, f, Some(done.value)),
                    Owner::InlineFragment => done.value,
                    Owner::Fragment(name) => {
                        if let Some(f) = fragments.get(name) {
                            f.state = State::Done(done.value);
                        }
                        done.value
                    }
                }
            }
        };
        if let Some(top) = stack.last_mut() {
            top.value = M::add(top.value, value);
        }
    }
    M::Value::default()
}

#[cfg(test)]
mod tests {
    use std::fmt::Write;
    use std::time::{Duration, Instant};

    use super::*;

    fn check(query: &str, max: i64) -> Result<(), String> {
        check_depth(&gqlgate_graphql::parse(query).unwrap(), max)
    }

    /// posts (a page, `limit`), post (one row), connection (a page,
    /// `first`) with nodes, total and the aggregate; a post's author (one
    /// row), comments (a page) and comment count.
    fn blog() -> Schema {
        use gqlgate_graphql::{ObjectDef, Resolver, SchemaDef, TypeDef, TypeRef};
        let f = |ty: TypeRef, cost| FieldDef::new(ty, Resolver::Default).costs(cost);
        let named = |t: &str| TypeRef::named(t);
        let list = |t: &str| TypeRef::named(t).non_null().list().non_null();
        let types = [
            (
                "Query",
                vec![
                    ("posts", f(list("Post"), Cost::Page("limit"))),
                    ("post", f(named("Post"), Cost::Read)),
                    ("posts_connection", f(named("Connection").non_null(), Cost::Page("first"))),
                    ("posts_aggregate", f(named("Aggregate").non_null(), Cost::Read)),
                    ("n", f(named("Int"), Cost::Free)),
                ],
            ),
            (
                "Post",
                vec![
                    ("id", f(named("Int"), Cost::Free)),
                    ("author", f(named("User"), Cost::Read)),
                    ("comments", f(list("Comment"), Cost::Page("limit"))),
                    ("comments_aggregate", f(named("Aggregate").non_null(), Cost::Read)),
                ],
            ),
            ("User", vec![("name", f(named("String"), Cost::Free)), ("posts", f(list("Post"), Cost::Page("limit")))]),
            ("Comment", vec![("body", f(named("String"), Cost::Free))]),
            ("Connection", vec![("nodes", f(list("Post"), Cost::Free)), ("total_count", f(named("Int"), Cost::Free))]),
            ("Aggregate", vec![("count", f(named("Int"), Cost::Free))]),
        ];
        let mut def = SchemaDef { query: "Query".into(), ..Default::default() };
        for (name, fields) in types {
            let fields = fields.into_iter().map(|(n, f)| (n.into(), f)).collect();
            def.add(TypeDef::Object(ObjectDef { name: name.into(), fields, ..Default::default() }));
        }
        Schema::new(def).unwrap()
    }

    /// The (aliases, cost) of the first operation, with default page size
    /// 25 and maximum 200.
    fn load(query: &str, variables: &str) -> Load {
        let (schema, doc) = (blog(), gqlgate_graphql::parse(query).unwrap());
        let variables = gqlgate_graphql::exec::parse_json(variables.as_bytes()).unwrap();
        let Definition::Operation(op) = &doc.definitions[0] else { panic!("no operation first") };
        let costs = Costs {
            schema: &schema,
            variables: variables.as_map().unwrap(),
            definitions: &op.variable_definitions,
            default_page: 25,
            max_page: 200,
        };
        measure(&costs, &op.selection_set.selections, Some("Query"), &mut Fragments::new(&doc))
    }

    #[test]
    fn cost_model() {
        let cost = |query: &str| load(query, "{}").cost;
        assert_eq!(cost("{ n __typename }"), 0, "nothing is read");
        assert_eq!(cost("{ post { id } posts_aggregate { count } }"), 2);
        assert_eq!(cost("{ posts(limit: 10) { id } }"), 1, "a page costs one read");
        assert_eq!(cost("{ posts(limit: 10) { author { name } } }"), 1 + 10, "and multiplies what it selects");
        assert_eq!(cost("{ posts { author { name } } }"), 1 + 25, "the default page size");
        assert_eq!(cost("{ posts(limit: 100000) { author { name } } }"), 1 + 200, "at most the maximum");
        assert_eq!(cost("{ posts(limit: -3) { author { name } } }"), 1, "an error, reads nothing more");
        assert_eq!(
            cost(
                "{ posts_connection(first: 5) { nodes { id author { name } comments_aggregate { count } } total_count } }"
            ),
            1 + 5 * 2,
        );
        let nested = "{ posts(limit: 200) { comments(limit: 200) { body } author { posts(limit: 200) { id } } } }";
        assert_eq!(cost(nested), 1 + 200 * (1 + 1 + 1), "a page of leaves is one read");
        let deeper = "{ posts(limit: 200) { author { posts(limit: 200) { author { name } } } } }";
        assert_eq!(cost(deeper), 1 + 200 * (1 + 1 + 200));
        assert_eq!(
            cost(
                "{ ...P p: post { author { name } } } fragment P on Query { posts(limit: 2) { ...A } } fragment A on Post { author { name } }"
            ),
            1 + 2 + 2,
            "fragments and inline fragments count where they are spread"
        );
        assert_eq!(cost("{ ... on Query { posts(limit: 3) { ... { author { name } } } } }"), 1 + 3);
        // A page size from a variable, its default, or neither.
        let q = "query($n: Int = 4) { posts(limit: $n) { author { name } } }";
        assert_eq!(load(q, r#"{"n": 7}"#).cost, 1 + 7);
        assert_eq!(load(q, "{}").cost, 1 + 4);
        assert_eq!(load(q, r#"{"n": null}"#).cost, 1 + 25);
        assert_eq!(load("query($n: Int) { posts(limit: $n) { author { name } } }", "{}").cost, 1 + 25);
    }

    #[test]
    fn aliases_count_with_fragments_expanded() {
        let aliases = |query: &str| load(query, "{}").aliases;
        assert_eq!(aliases("{ a: n b: n n }"), 2);
        assert_eq!(aliases("{ ...F ...F x: post { y: id } } fragment F on Query { a: n b: n }"), 6);
        assert_eq!(aliases("{ posts(limit: 50) { a: id } }"), 1, "not multiplied by the page");
        let wide =
            format!("{{ {} }}", (0..20).map(|i| format!("a{i}: posts_aggregate {{ count }}")).collect::<String>());
        assert_eq!(load(&wide, "{}"), Load { aliases: 20, cost: 20 });
    }

    #[test]
    fn operation_limits_name_the_key() {
        let check = |query: &str, aliases: i64, cost: i64| {
            let (schema, doc) = (blog(), gqlgate_graphql::parse(query).unwrap());
            let mut cfg = Config::default();
            (cfg.server.max_aliases, cfg.server.max_query_cost) = (aliases, cost);
            (cfg.schema_gen.default_page_size, cfg.schema_gen.max_page_size) = (25, 200);
            let Definition::Operation(op) = &doc.definitions[0] else { panic!("no operation first") };
            check_operation(&schema, &doc, op, &Map::new(), &cfg)
        };
        let q = "{ a: posts(limit: 10) { author { name } } b: n }";
        assert_eq!(check(q, 2, 11), Ok(()));
        assert_eq!(check(q, 1, 11), Err("query has 2 aliased fields, more than server.max_aliases (1)".into()));
        assert_eq!(
            check(q, 2, 10),
            Err("query cost 11 exceeds server.max_query_cost (10); ask for smaller pages (first, limit) or nest \
                 fewer lists"
                .into())
        );
        assert_eq!(check(q, -1, -1), Ok(()), "-1 turns both off");
    }

    #[test]
    fn operations_are_counted() {
        let doc = |n: usize| {
            gqlgate_graphql::parse(&(0..n).map(|i| format!("query q{i} {{ n }}\n")).collect::<String>()).unwrap()
        };
        let mut server = gqlgate_config::Server { max_operations: 3, max_query_depth: 15, ..Default::default() };
        assert_eq!(check_document(&doc(3), &server), Ok(()));
        assert_eq!(
            check_document(&doc(4), &server),
            Err("document has 4 operations, more than server.max_operations (3)".into())
        );
        server.max_operations = -1;
        assert_eq!(check_document(&doc(3000), &server), Ok(()));
    }

    #[test]
    fn test_check_depth() {
        assert_eq!(check("query { posts { id title } }", 3), Ok(()));
        let deep = "query { posts { author { posts { author { posts { id } } } } } }";
        assert_eq!(check(deep, 3), Err("query depth 6 exceeds the configured maximum of 3".into()));
        assert!(check(deep, 5).is_err());
        assert_eq!(check(deep, 6), Ok(()));
        assert_eq!(check(deep, -1), Ok(()), "-1 must disable the check");
        assert_eq!(
            check("{ a ... on T { b { c } } }", 1),
            Err("query depth 2 exceeds the configured maximum of 1".into())
        );
        assert!(check("query A { a } query B { a { b { c } } }", 2).is_err(), "every operation counts");
    }

    #[test]
    fn test_check_depth_fragments() {
        let q = "query { posts { ...postFields } }
            fragment postFields on posts { author { posts { author { id } } } }";
        assert!(check(q, 3).is_err(), "fragment nesting must count toward depth");
        // Cyclic fragments must not hang the checker.
        let cyclic = "query { posts { ...a } }
            fragment a on posts { author { ...b } }
            fragment b on users { posts { ...a } }";
        assert_eq!(check(cyclic, 100), Ok(()));
        assert_eq!(check("{ a { ...missing } }", 1), Ok(()));
    }

    /// Guards against the exponential-blowup DoS: a document whose N
    /// fragments each spread the next one twice is legal and non-cyclic, but
    /// a naive traversal would visit ~2^N nodes. This must return quickly AND
    /// still measure the true depth through the fan-out.
    #[test]
    fn test_check_depth_fan_out() {
        let chain = |n: usize, body: &str| {
            let mut q = "query { ...f0 }\n".to_string();
            for i in 0..n {
                let spread = format!("...f{}", i + 1);
                writeln!(q, "fragment f{i} on T {{ {} }}", body.replace("$", &spread)).unwrap();
            }
            write!(q, "fragment f{n} on T {{ id }}").unwrap();
            q
        };
        let start = Instant::now();
        assert_eq!(
            check(&chain(60, "child { $ $ }"), 5),
            Err("query depth 61 exceeds the configured maximum of 5".into())
        );
        // A chain far longer than any stack could recurse.
        assert!(check(&chain(20_000, "child { $ }"), 5).is_err());
        assert!(start.elapsed() < Duration::from_secs(5));
    }
}
