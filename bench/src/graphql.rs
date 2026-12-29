//! GraphQL documents, and graphql-go's two validation test schemas built
//! twice: as SDL for apollo-compiler and with the engine's own API.

use std::sync::Arc;

use apollo_compiler::validation::Valid;
use gqlgate_graphql::{
    EnumDef, EnumValueDef, FieldDef, InputObjectDef, InputValueDef, InterfaceDef, ObjectDef, Resolver, Schema,
    SchemaDef, TypeDef, TypeRef, UnionDef, Value,
};

/// A typical small client query (valid against [`HARNESS_SDL`]).
pub const SMALL: &str = "query Pets($id: ID) {
  human(id: $id) { name pets { name ... on Dog { barkVolume } } }
  dog { name isHousetrained(atOtherHomes: false) }
}";

/// The demo queries of README.md (Quickstart), one document. They are named
/// here: as four anonymous operations they are one document only to the
/// parsers that leave LoneAnonymousOperation to validation.
pub const README_DEMO: &str = r#"# any role: a cursor page with a relationship filter, a declared
# relationship (stats, from a view) and a nested aggregate
query Posts { posts_connection(first: 5, where: {author: {name: {_ilike: "%ada%"}}}) {
    nodes { id title stats { commentCount } tags { tag } comments_aggregate { count } }
    page_info { has_next_page end_cursor } } }

# admin (token 4): a native query with a window function, typed JSON, unique-key lookup
query Activity { author_activity(args: {since: "2026-01-01"}) { name posts view_rank author { email } }
  users_by_email(email: "ada@example.com") { name metadata { tier tags } } }

# author (token 1): comments on the caller's own posts
query Inbox { _role comment_inbox_connection(first: 2) { nodes { post_title body } } }

# author (token 1) or anonymous: a live query
subscription Live { posts_aggregate { count } }
"#;

/// graphql-js's `getIntrospectionQuery()` with its default options (what
/// GraphiQL and most client tooling send).
pub const INTROSPECTION: &str = "query IntrospectionQuery {
  __schema {
    queryType { name }
    mutationType { name }
    subscriptionType { name }
    types {
      ...FullType
    }
    directives {
      name
      description
      locations
      args {
        ...InputValue
      }
    }
  }
}

fragment FullType on __Type {
  kind
  name
  description
  fields(includeDeprecated: true) {
    name
    description
    args {
      ...InputValue
    }
    type {
      ...TypeRef
    }
    isDeprecated
    deprecationReason
  }
  inputFields {
    ...InputValue
  }
  interfaces {
    ...TypeRef
  }
  enumValues(includeDeprecated: true) {
    name
    description
    isDeprecated
    deprecationReason
  }
  possibleTypes {
    ...TypeRef
  }
}

fragment InputValue on __InputValue {
  name
  description
  type { ...TypeRef }
  defaultValue
}

fragment TypeRef on __Type {
  kind
  name
  ofType {
    kind
    name
    ofType {
      kind
      name
      ofType {
        kind
        name
        ofType {
          kind
          name
          ofType {
            kind
            name
            ofType {
              kind
              name
              ofType {
                kind
                name
              }
            }
          }
        }
      }
    }
  }
}
";

/// A generated document of about `bytes` bytes, valid against
/// [`HARNESS_SDL`]: named operations with variables, aliases, directives,
/// inline fragments, fragment spreads and nested input objects.
pub fn large(bytes: usize) -> String {
    let mut doc = String::with_capacity(bytes + 2048);
    let mut i = 0;
    while doc.len() < bytes {
        doc.push_str(&format!(
            r#"query Q{i}($id: ID, $x: Int, $flag: Boolean!) {{
  h{i}: human(id: $id) {{
    name
    iq
    pets {{ ...PetFields{i} }}
    relatives {{ name relatives {{ name iq }} }}
  }}
  d{i}: dog @include(if: $flag) {{ ...DogFields{i} isAtLocation(x: $x, y: {i}) }}
  c{i}: catOrDog {{ ... on Cat {{ ...CatFields{i} }} ... on Dog {{ barks }} }}
  a{i}: humanOrAlien {{ ... on Alien {{ numEyes iq }} ... on Human {{ name }} }}
  ca{i}: complicatedArgs {{
    first: intArgField(intArg: $x)
    second: intArgField(intArg: {i})
    stringArgField(stringArg: "text {i} é \"quoted\"")
    complexArgField(complexArg: {{requiredField: true, intField: {i}, stringListField: ["a", "b", "c"]}})
    multipleOptAndReq(req1: 1, req2: 2, opt1: 3)
    enumArgField(enumArg: BROWN)
    floatArgField(floatArg: 1.5e3)
  }}
}}

fragment PetFields{i} on Pet {{ name ... on Dog {{ ...DogFields{i} }} ... on Cat {{ ...CatFields{i} }} }}
fragment DogFields{i} on Dog {{
  name
  nickname
  barkVolume
  sit: doesKnowCommand(dogCommand: SIT)
  heel: doesKnowCommand(dogCommand: HEEL)
  isHousetrained(atOtherHomes: true)
}}
fragment CatFields{i} on Cat {{ name nickname meowVolume furColor }}

"#
        ));
        i += 1;
    }
    doc
}

/// The parse benchmarks' documents: name and text.
pub fn parse_documents() -> Vec<(&'static str, String)> {
    vec![
        ("small", SMALL.to_owned()),
        ("readme_demo", README_DEMO.to_owned()),
        ("introspection", INTROSPECTION.to_owned()),
        ("large_100k", large(100_000)),
    ]
}

/// The validation benchmarks' documents, all valid against the harness.
pub fn validate_documents() -> Vec<(&'static str, String)> {
    parse_documents().into_iter().filter(|(name, _)| *name != "readme_demo").collect()
}

/// testutil/rules_test_harness.go of graphql-go v0.8.1 without its custom
/// directives, as `crates/graphql/src/validation/tests/mod.rs` builds it.
pub const HARNESS_SDL: &str = "schema { query: QueryRoot }

interface Being { name(surname: Boolean): String }
interface Pet { name(surname: Boolean): String }
interface Canine { name(surname: Boolean): String }
interface Intelligent { iq: Int }

enum DogCommand { SIT HEEL DOWN }
enum FurColor { BROWN BLACK TAN SPOTTED }

type Dog implements Being & Pet & Canine {
  name(surname: Boolean): String
  nickname: String
  barkVolume: Int
  barks: Boolean
  doesKnowCommand(dogCommand: DogCommand, nextDogCommand: DogCommand): Boolean
  isHousetrained(atOtherHomes: Boolean = true): Boolean
  isAtLocation(x: Int, y: Int): Boolean
}

type Cat implements Being & Pet {
  name(surname: Boolean): String
  nickname: String
  meowVolume: Int
  meows: Boolean
  furColor: FurColor
}

union CatOrDog = Dog | Cat

type Human implements Being & Intelligent {
  name(surname: Boolean): String
  pets: [Pet]
  iq: Int
  relatives: [Human]
}

type Alien implements Being & Intelligent {
  name(surname: Boolean): String
  iq: Int
  numEyes: Int
}

union DogOrHuman = Dog | Human
union HumanOrAlien = Alien | Human

input ComplexInput {
  requiredField: Boolean!
  intField: Int
  stringField: String
  booleanField: Boolean
  stringListField: [String]
}

type ComplicatedArgs {
  intArgField(intArg: Int): String
  nonNullIntArgField(nonNullIntArg: Int!): String
  stringArgField(stringArg: String): String
  booleanArgField(booleanArg: Boolean): String
  enumArgField(enumArg: FurColor): String
  floatArgField(floatArg: Float): String
  idArgField(idArg: ID): String
  stringListArgField(stringListArg: [String]): String
  complexArgField(complexArg: ComplexInput): String
  multipleReqs(req1: Int!, req2: Int!): String
  multipleOpts(opt1: Int, opt2: Int): String
  multipleOptAndReq(req1: Int!, req2: Int!, opt1: Int, opt2: Int): String
}

type QueryRoot {
  human(id: ID): Human
  alien: Alien
  dog: Dog
  cat: Cat
  pet: Pet
  catOrDog: CatOrDog
  dogOrHuman: DogOrHuman
  humanOrAlien: HumanOrAlien
  complicatedArgs: ComplicatedArgs
}
";

/// The schema of graphql-go's rules_overlapping_fields_can_be_merged_test.go.
pub const BOXES_SDL: &str = "schema { query: QueryRoot }

interface SomeBox { unrelatedField: String deepBox: SomeBox }
interface NonNullStringBox1 { scalar: String! }
interface NonNullStringBox2 { scalar: String! }

type StringBox implements SomeBox {
  scalar: String
  deepBox: StringBox
  unrelatedField: String
  listStringBox: [StringBox]
  stringBox: StringBox
  intBox: IntBox
}

type IntBox implements SomeBox {
  scalar: Int
  deepBox: SomeBox
  unrelatedField: String
  listStringBox: [StringBox]
  stringBox: StringBox
  intBox: IntBox
}

type NonNullStringBox1Impl implements SomeBox & NonNullStringBox1 {
  scalar: String!
  unrelatedField: String
  deepBox: SomeBox
}

type NonNullStringBox2Impl implements SomeBox & NonNullStringBox2 {
  scalar: String!
  unrelatedField: String
  deepBox: SomeBox
}

type Connection { edges: [Edge] }
type Edge { node: Node }
type Node { id: ID name: String }

type QueryRoot { someBox: SomeBox connection: Connection }
";

/// Parses and validates SDL for apollo-compiler.
pub fn apollo_schema(sdl: &str) -> Valid<apollo_compiler::Schema> {
    apollo_compiler::Schema::parse_and_validate(sdl, "schema.graphql").expect("the SDL is a valid schema")
}

// The engine's schema API. Mirrors crates/graphql/src/testutil.rs and
// validation/tests/mod.rs, which are test-only and stay private.

/// `[Pet!]!` notation to a type reference.
fn ty(s: &str) -> TypeRef {
    if let Some(t) = s.strip_suffix('!') {
        return ty(t).non_null();
    }
    match s.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        Some(t) => ty(t).list(),
        None => TypeRef::named(s),
    }
}

fn plain(t: &str) -> FieldDef {
    FieldDef::new(ty(t), Resolver::Default)
}

fn input(t: &str) -> InputValueDef {
    InputValueDef::new(ty(t))
}

fn object(name: &str, interfaces: &[&str], fields: Vec<(&str, FieldDef)>) -> TypeDef {
    TypeDef::Object(ObjectDef {
        name: name.into(),
        interfaces: interfaces.iter().map(|i| Arc::from(*i)).collect(),
        fields: fields.into_iter().map(|(n, f)| (n.into(), f)).collect(),
        ..Default::default()
    })
}

fn interface(name: &str, fields: Vec<(&str, FieldDef)>) -> TypeDef {
    TypeDef::Interface(InterfaceDef {
        name: name.into(),
        description: None,
        fields: fields.into_iter().map(|(n, f)| (n.into(), f)).collect(),
        resolve_type: Some(Arc::new(|_| None)),
    })
}

fn union(name: &str, types: &[&str]) -> TypeDef {
    TypeDef::Union(UnionDef {
        name: name.into(),
        description: None,
        types: types.iter().map(|t| Arc::from(*t)).collect(),
        resolve_type: Some(Arc::new(|_| None)),
    })
}

fn enumeration(name: &str, values: &[&str]) -> TypeDef {
    TypeDef::Enum(EnumDef {
        name: name.into(),
        description: None,
        values: values
            .iter()
            .enumerate()
            .map(|(i, n)| {
                let value = Value::from(i as i32);
                (Arc::from(*n), EnumValueDef { value, description: None, deprecation_reason: None })
            })
            .collect(),
    })
}

fn input_object(name: &str, fields: Vec<(&str, InputValueDef)>) -> TypeDef {
    TypeDef::InputObject(InputObjectDef {
        name: name.into(),
        description: None,
        fields: fields.into_iter().map(|(n, f)| (n.into(), f)).collect(),
        ..Default::default()
    })
}

fn build(types: Vec<TypeDef>) -> Schema {
    let mut def = SchemaDef { query: "QueryRoot".into(), ..Default::default() };
    for t in types {
        def.add(t);
    }
    Schema::new(def).expect("a valid schema")
}

/// [`HARNESS_SDL`] for the engine.
pub fn harness() -> Schema {
    let name = || ("name", plain("String").arg("surname", input("Boolean")));
    let arg = |a: &str, t: &str| plain("String").arg(a, input(t));
    build(vec![
        interface("Being", vec![name()]),
        interface("Pet", vec![name()]),
        interface("Canine", vec![name()]),
        interface("Intelligent", vec![("iq", plain("Int"))]),
        enumeration("DogCommand", &["SIT", "HEEL", "DOWN"]),
        enumeration("FurColor", &["BROWN", "BLACK", "TAN", "SPOTTED"]),
        object(
            "Dog",
            &["Being", "Pet", "Canine"],
            vec![
                name(),
                ("nickname", plain("String")),
                ("barkVolume", plain("Int")),
                ("barks", plain("Boolean")),
                (
                    "doesKnowCommand",
                    plain("Boolean").arg("dogCommand", input("DogCommand")).arg("nextDogCommand", input("DogCommand")),
                ),
                ("isHousetrained", plain("Boolean").arg("atOtherHomes", input("Boolean").default(true))),
                ("isAtLocation", plain("Boolean").arg("x", input("Int")).arg("y", input("Int"))),
            ],
        ),
        object(
            "Cat",
            &["Being", "Pet"],
            vec![
                name(),
                ("nickname", plain("String")),
                ("meowVolume", plain("Int")),
                ("meows", plain("Boolean")),
                ("furColor", plain("FurColor")),
            ],
        ),
        union("CatOrDog", &["Dog", "Cat"]),
        object(
            "Human",
            &["Being", "Intelligent"],
            vec![name(), ("pets", plain("[Pet]")), ("iq", plain("Int")), ("relatives", plain("[Human]"))],
        ),
        object("Alien", &["Being", "Intelligent"], vec![name(), ("iq", plain("Int")), ("numEyes", plain("Int"))]),
        union("DogOrHuman", &["Dog", "Human"]),
        union("HumanOrAlien", &["Alien", "Human"]),
        input_object(
            "ComplexInput",
            vec![
                ("requiredField", input("Boolean!")),
                ("intField", input("Int")),
                ("stringField", input("String")),
                ("booleanField", input("Boolean")),
                ("stringListField", input("[String]")),
            ],
        ),
        object(
            "ComplicatedArgs",
            &[],
            vec![
                ("intArgField", arg("intArg", "Int")),
                ("nonNullIntArgField", arg("nonNullIntArg", "Int!")),
                ("stringArgField", arg("stringArg", "String")),
                ("booleanArgField", arg("booleanArg", "Boolean")),
                ("enumArgField", arg("enumArg", "FurColor")),
                ("floatArgField", arg("floatArg", "Float")),
                ("idArgField", arg("idArg", "ID")),
                ("stringListArgField", arg("stringListArg", "[String]")),
                ("complexArgField", arg("complexArg", "ComplexInput")),
                ("multipleReqs", arg("req1", "Int!").arg("req2", input("Int!"))),
                ("multipleOpts", arg("opt1", "Int").arg("opt2", input("Int"))),
                (
                    "multipleOptAndReq",
                    arg("req1", "Int!").arg("req2", input("Int!")).arg("opt1", input("Int")).arg("opt2", input("Int")),
                ),
            ],
        ),
        object(
            "QueryRoot",
            &[],
            vec![
                ("human", plain("Human").arg("id", input("ID"))),
                ("alien", plain("Alien")),
                ("dog", plain("Dog")),
                ("cat", plain("Cat")),
                ("pet", plain("Pet")),
                ("catOrDog", plain("CatOrDog")),
                ("dogOrHuman", plain("DogOrHuman")),
                ("humanOrAlien", plain("HumanOrAlien")),
                ("complicatedArgs", plain("ComplicatedArgs")),
            ],
        ),
    ])
}

/// [`BOXES_SDL`] for the engine.
pub fn boxes() -> Schema {
    let common = |scalar: &str| {
        vec![("scalar", plain(scalar)), ("unrelatedField", plain("String")), ("deepBox", plain("SomeBox"))]
    };
    let with = |scalar: &str, deep: &str| {
        vec![
            ("scalar", plain(scalar)),
            ("deepBox", plain(deep)),
            ("unrelatedField", plain("String")),
            ("listStringBox", plain("[StringBox]")),
            ("stringBox", plain("StringBox")),
            ("intBox", plain("IntBox")),
        ]
    };
    build(vec![
        interface("SomeBox", vec![("unrelatedField", plain("String")), ("deepBox", plain("SomeBox"))]),
        interface("NonNullStringBox1", vec![("scalar", plain("String!"))]),
        interface("NonNullStringBox2", vec![("scalar", plain("String!"))]),
        object("StringBox", &["SomeBox"], with("String", "StringBox")),
        object("IntBox", &["SomeBox"], with("Int", "SomeBox")),
        object("NonNullStringBox1Impl", &["SomeBox", "NonNullStringBox1"], common("String!")),
        object("NonNullStringBox2Impl", &["SomeBox", "NonNullStringBox2"], common("String!")),
        object("Connection", &[], vec![("edges", plain("[Edge]"))]),
        object("Edge", &[], vec![("node", plain("Node"))]),
        object("Node", &[], vec![("id", plain("ID")), ("name", plain("String"))]),
        object("QueryRoot", &[], vec![("someBox", plain("SomeBox")), ("connection", plain("Connection"))]),
    ])
}
