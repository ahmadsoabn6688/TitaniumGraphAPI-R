use std::fmt::Write;
use std::sync::Arc;

use super::run;
use super::*;
use crate::testutil::*;
use crate::types::*;

mod cases;

fn def(name: &str, interfaces: &[&str], fields: Vec<(&str, FieldDef)>) -> TypeDef {
    interfaces.iter().fold(object(name, fields), |t, i| implementing(i, t))
}

fn interface(name: &str, f: Vec<(&str, FieldDef)>) -> TypeDef {
    TypeDef::Interface(InterfaceDef {
        name: name.into(),
        description: None,
        fields: fields(f),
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

fn build(query: &str, types: Vec<TypeDef>) -> Schema {
    let mut def = schema_def(types);
    def.query = query.into();
    Schema::new(def).unwrap()
}

/// testutil/rules_test_harness.go. (Its directives are left out, as a schema
/// cannot define any.)
pub(super) fn harness() -> Schema {
    let name = || ("name", plain("String").arg("surname", input("Boolean")));
    let arg = |a: &str, t: &str| plain("String").arg(a, input(t));
    build(
        "QueryRoot",
        vec![
            interface("Being", vec![name()]),
            interface("Pet", vec![name()]),
            interface("Canine", vec![name()]),
            interface("Intelligent", vec![("iq", plain("Int"))]),
            enumeration("DogCommand", vec![("SIT", 0.into()), ("HEEL", 1.into()), ("DOWN", 2.into())]),
            enumeration(
                "FurColor",
                vec![("BROWN", 0.into()), ("BLACK", 1.into()), ("TAN", 2.into()), ("SPOTTED", 3.into())],
            ),
            def(
                "Dog",
                &["Being", "Pet", "Canine"],
                vec![
                    name(),
                    ("nickname", plain("String")),
                    ("barkVolume", plain("Int")),
                    ("barks", plain("Boolean")),
                    (
                        "doesKnowCommand",
                        plain("Boolean")
                            .arg("dogCommand", input("DogCommand"))
                            .arg("nextDogCommand", input("DogCommand")),
                    ),
                    ("isHousetrained", plain("Boolean").arg("atOtherHomes", input("Boolean").default(true))),
                    ("isAtLocation", plain("Boolean").arg("x", input("Int")).arg("y", input("Int"))),
                ],
            ),
            def(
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
            def(
                "Human",
                &["Being", "Intelligent"],
                vec![name(), ("pets", plain("[Pet]")), ("iq", plain("Int")), ("relatives", plain("[Human]"))],
            ),
            def("Alien", &["Being", "Intelligent"], vec![name(), ("iq", plain("Int")), ("numEyes", plain("Int"))]),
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
                        arg("req1", "Int!")
                            .arg("req2", input("Int!"))
                            .arg("opt1", input("Int"))
                            .arg("opt2", input("Int")),
                    ),
                ],
            ),
            object(
                "QueryRoot",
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
        ],
    )
}

/// The schema of rules_overlapping_fields_can_be_merged_test.go.
fn boxes() -> Schema {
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
    build(
        "QueryRoot",
        vec![
            interface("SomeBox", vec![("unrelatedField", plain("String")), ("deepBox", plain("SomeBox"))]),
            interface("NonNullStringBox1", vec![("scalar", plain("String!"))]),
            interface("NonNullStringBox2", vec![("scalar", plain("String!"))]),
            def("StringBox", &["SomeBox"], with("String", "StringBox")),
            def("IntBox", &["SomeBox"], with("Int", "SomeBox")),
            def("NonNullStringBox1Impl", &["SomeBox", "NonNullStringBox1"], common("String!")),
            def("NonNullStringBox2Impl", &["SomeBox", "NonNullStringBox2"], common("String!")),
            object("Connection", vec![("edges", plain("[Edge]"))]),
            object("Edge", vec![("node", plain("Node"))]),
            object("Node", vec![("id", plain("ID")), ("name", plain("String"))]),
            object("QueryRoot", vec![("someBox", plain("SomeBox")), ("connection", plain("Connection"))]),
        ],
    )
}

fn show_errors<'e>(errors: impl IntoIterator<Item = &'e GqlError>) -> String {
    errors.into_iter().map(|e| error(e) + "\n").collect()
}

#[test]
fn rule_cases() {
    let (harness, boxes) = (harness(), boxes());
    let mut failures = String::new();
    for (rule, name, custom, query, expected) in cases::CASES {
        let doc = doc(query);
        let found = run(if *custom { &boxes } else { &harness }, &doc, true);
        let mut found: Vec<&GqlError> = found.iter().filter(|(r, _)| r == rule).map(|(_, e)| e).collect();
        let mut wanted: Vec<GqlError> = expected
            .iter()
            .map(|(m, at)| {
                GqlError::at(*m, at.iter().map(|(line, column)| Location { line: *line, column: *column }).collect())
            })
            .collect();
        // graphql-go compares them in any order.
        found.sort_by_key(|e| error(e));
        wanted.sort_by_key(error);
        let (found, wanted) = (show_errors(found), show_errors(&wanted));
        if found != wanted {
            let _ = write!(failures, "{rule:?} {name}\n--- expected\n{wanted}--- found\n{found}\n");
        }
    }
    assert!(failures.is_empty(), "{failures}");
}

fn check(schema: &Schema, query: &str) -> String {
    show_errors(&validate(schema, &doc(query)))
}

/// Queries and all their errors, in order.
#[track_caller]
fn assert_errors(cases: &[(&str, &[&str])]) {
    let h = harness();
    for (query, expected) in cases {
        let wanted: String = expected.iter().map(|e| format!("{e}\n")).collect();
        assert_eq!(check(&h, query), wanted, "{query}");
    }
}

#[test]
fn full_validation() {
    let query = "
      query {
        catOrDog {
          ... on Cat {
            furColor
          }
          ... on Dog {
            isHousetrained
          }
        }
      }
    ";
    assert_errors(&[(query, &[])]);
}

/// The errors of different rules appear in the order of the document, and at
/// one node in the order of the rules.
#[test]
fn order_of_errors() {
    let query = r#"query A($x: Nope, $x: Int = "a", $y: Dog) {
  dog { nam(a: $x, a: 1) @skip @foo ...F ...G }
  cat { ...F name { a } }
  human
}
query A { alien { __typename iq: name iq } }
{ dog { doesKnowCommand(dogCommand: SITT) name(surname: $q) } }
fragment F on Dog { ...F name(surnam: 1) }
fragment F on Int { a }
fragment H on Catt { name }"#;
    assert_errors(&[(
        query,
        &[
            "Unknown type \"Nope\". @1:13",
            "Variable \"$x\" has invalid default value: \"a\".\nExpected type \"Int\", found \"a\". @1:29",
            "There can only be one variable named \"x\". @1:10 @1:20",
            "Variable \"$y\" cannot be non-input type \"Dog\". @1:38",
            "Cannot query field \"nam\" on type \"Dog\". Did you mean \"name\"? @2:9",
            "There can be only one argument named \"a\". @2:13 @2:20",
            "Directive \"@skip\" argument \"if\" of type \"Boolean!\" is required but not provided. @2:26",
            "Unknown directive \"foo\". @2:32",
            "Fragment \"F\" cannot be spread here as objects of type \"Dog\" can never be of type \"Int\". @2:37",
            "Unknown fragment \"G\". @2:45",
            "Fragment \"F\" cannot be spread here as objects of type \"Cat\" can never be of type \"Int\". @3:9",
            "Field \"name\" of type \"String\" must not have a sub selection. @3:19",
            "Field \"human\" of type \"Human\" must have a sub selection. @4:3",
            "Variable \"$y\" is never used in operation \"A\". @1:34",
            "There can only be one operation named \"A\". @1:7 @6:7",
            "Fields \"iq\" conflict because name and iq are different fields. Use different aliases on the fields to \
             fetch both if this was intentional. @6:30 @6:39",
            "This anonymous operation must be the only defined operation. @7:1",
            "Argument \"dogCommand\" has invalid value SITT.\nExpected type \"DogCommand\", found SITT. @7:37",
            "Variable \"$q\" is not defined. @7:57 @7:1",
            "Cannot spread fragment \"F\" within itself. @8:21",
            "Fragment \"F\" cannot be spread here as objects of type \"Dog\" can never be of type \"Int\". @8:21",
            "Unknown argument \"surnam\" on field \"name\" of type \"Dog\". Did you mean \"surname\"? @8:31",
            "Fragment \"F\" cannot condition on non composite type \"Int\". @9:15",
            "There can only be one fragment named \"F\". @8:10 @9:10",
            "Unknown type \"Catt\". Did you mean \"Cat\"? @10:15",
            "Fragment \"H\" is never used. @10:1",
        ],
    )]);
}

/// Replaces the cases of graphql-go with directives of its test schema.
#[test]
fn directive_locations() {
    assert_errors(&[
        (
            "query Q @include(if: true) { dog { name @deprecated ...F @deprecated ... @deprecated { name } } }
             fragment F on Dog @skip(if: true) { name }",
            &[
                "Directive \"include\" may not be used on QUERY. @1:9",
                "Directive \"deprecated\" may not be used on FIELD. @1:41",
                "Directive \"deprecated\" may not be used on FRAGMENT_SPREAD. @1:58",
                "Directive \"deprecated\" may not be used on INLINE_FRAGMENT. @1:74",
                "Directive \"skip\" may not be used on FRAGMENT_DEFINITION. @2:32",
            ],
        ),
        ("mutation @skip(if: true) { a }", &["Directive \"skip\" may not be used on MUTATION. @1:10"]),
        ("subscription @skip(if: true) { a }", &["Directive \"skip\" may not be used on SUBSCRIPTION. @1:14"]),
        // The arguments are checked against those of the field.
        (
            "{ dog { isAtLocation(x: 1) @unknown(x: \"a\", z: 2) } }",
            &[
                "Unknown directive \"unknown\". @1:28",
                "Argument \"x\" has invalid value \"a\".\nExpected type \"Int\", found \"a\". @1:40",
            ],
        ),
    ]);
}

#[test]
fn incomplete_types() {
    assert_errors(&[
        // The schema has no mutations.
        (
            "mutation { a { b } ...F } fragment F on Dog { name }",
            &["Fragment \"F\" cannot be spread here as objects of type \"<nil>\" can never be of type \"Dog\". @1:20"],
        ),
        (
            "query($a: [Unknown] = 1, $b: Unknown! = 1, $c: Unknown = 1) { complicatedArgs {
               stringArgField(stringArg: $a) stringListArgField(stringListArg: $b) intArgField(intArg: $c) } }",
            &[
                "Variable \"$a\" cannot be non-input type \"[Unknown]\". @1:11",
                "Unknown type \"Unknown\". @1:12",
                "Variable \"$b\" of type \"\" is required and will not use the default value. \
                 Perhaps you meant to use type \"<nil>\". @1:41",
                "Variable \"$b\" has invalid default value: 1.\n\
                 Can only create NonNull of a Nullable Type but got: <nil>. @1:41",
                "Variable \"$b\" cannot be non-input type \"Unknown!\". @1:30",
                "Unknown type \"Unknown\". @1:30",
                "Unknown type \"Unknown\". @1:48",
                "Variable \"$a\" of type \"\" used in position expecting type \"String\". @1:7 @2:42",
                "Variable \"$b\" of type \"\" used in position expecting type \"[String]\". @1:26 @2:80",
            ],
        ),
        // Type system definitions are never executed, so nothing is wrong with them.
        ("type T { a: Unknown @what } { dog { name } }", &[]),
    ]);
}

#[test]
fn fragments_without_type_condition() {
    assert_errors(&[("{ human { pets { ... { name } ... @include(if: true) { name } } } }", &[])]);
}

/// What graphql-go overlooks stays valid: a field against the fields of a
/// fragment within a fragment.
#[test]
fn overlooked_conflicts() {
    assert_errors(&[
        ("{ dog { ...A name } } fragment A on Dog { ...B } fragment B on Dog { name: nickname }", &[]),
        (
            "{ dog { ...A name } } fragment A on Dog { name: nickname }",
            &["Fields \"name\" conflict because name and nickname are different fields. Use different aliases on the \
               fields to fetch both if this was intentional. @1:14 @1:43"],
        ),
    ]);
}

const TOO_COMPLEX: &str = "The document is too complex to be validated.\n";
const TOO_DEEP: &str = "The document is nested too deeply (more than 500 levels, including the fragments spread).\n";

/// Validates in reasonable time (this is an unoptimized build).
#[track_caller]
fn quickly(query: &str) -> String {
    let doc = doc(query);
    let start = std::time::Instant::now();
    let found = validate(&harness(), &doc);
    let took = start.elapsed();
    assert!(took.as_secs() < 20, "took {took:?}");
    show_errors(&found)
}

fn many(n: usize, item: impl Fn(usize) -> String) -> String {
    (0..n).map(item).collect()
}

/// `relatives { relatives { ... inner } }`
fn relatives(levels: usize, inner: &str) -> String {
    format!("{}{inner}{}", "relatives { ".repeat(levels), " }".repeat(levels))
}

#[test]
fn repeated_fields() {
    // Each level doubles the selections below it.
    let twice = (0..14).fold("name".to_owned(), |q, _| format!("relatives {{ {q} }} relatives {{ {q} }}"));
    assert_eq!(quickly(&format!("{{ human {{ {twice} }} }}")), "");
    let conflicting = relatives(14, "name: iq");
    assert_eq!(quickly(&format!("{{ human {{ {twice} {conflicting} }} }}")), TOO_COMPLEX);

    assert_eq!(quickly(&format!("{{ dog {{ {} }} }}", "name(surname: true) ".repeat(50_000))), "");
    assert_eq!(quickly(&format!("{{ dog {{ {} name: nickname }} }}", "name ".repeat(200_000))), TOO_COMPLEX);
    assert_eq!(quickly(&format!("{{ dog {{ {} }} }}", "a: name a: nickname ".repeat(50_000))), TOO_COMPLEX);
}

/// The large but harmless documents a client may generate.
#[test]
fn large_documents() {
    let aliases = many(60_000, |i| format!("a{i}: name "));
    assert_eq!(quickly(&format!("{{ dog {{ {aliases} }} }}")), "");
    let definitions = many(20_000, |i| format!("$v{i}: Int "));
    let uses = many(20_000, |i| format!("a{i}: intArgField(intArg: $v{i}) "));
    assert_eq!(quickly(&format!("query({definitions}) {{ complicatedArgs {{ {uses} }} }}")), "");
    assert_eq!(quickly(&format!("{{ dog {{ {} }} }}", "... on Dog { name } ".repeat(50_000))), "");
    // One invalid field does not make them too complex.
    let types = many(300, |i| format!("a{i}: human {{ name iq pets {{ name }} relatives {{ name iq }} ...F }} "));
    let query = format!("{{ {types} dog {{ name name: nickname }} }} fragment F on Human {{ name pets {{ name }} }}");
    assert!(quickly(&query).starts_with("Fields \"name\" conflict"));
}

#[test]
fn repeated_fragments() {
    // Every fragment spreads the next one twice.
    let fan = many(24, |i| format!("fragment F{i} on Human {{ ...F{} relatives {{ ...F{} }} }} ", i + 1, i + 1));
    let last = "fragment F24 on Human { name }";
    assert_eq!(quickly(&format!("{{ human {{ ...F0 }} }} {fan} {last}")), "");
    assert_eq!(quickly(&format!("{{ human {{ ...F0 name: iq }} }} {fan} {last}")), TOO_COMPLEX);

    let dense = many(300, |i| {
        format!("fragment F{i} on Human {{ name {} }} ", many(299 - i, |j| format!("...F{} ", i + j + 1)))
    });
    assert_eq!(quickly(&format!("{{ human {{ ...F0 }} }} {dense}")), "");

    let spreads = many(5000, |i| format!("...F{i} "));
    let fragments = many(5000, |i| format!("fragment F{i} on Human {{ name(surname: $a) }} "));
    let operations = many(5000, |i| format!("query Q{i}($a: Boolean) {{ human {{ ...A }} }} "));
    assert_eq!(quickly(&format!("{operations} fragment A on Human {{ {spreads} }} {fragments}")), TOO_COMPLEX);
}

#[test]
fn fragment_cycles() {
    assert_errors(&[(
        "{ dog { ...A } } fragment A on Dog { name ...B } fragment B on Dog { name: nickname ...A }",
        &["Cannot spread fragment \"A\" within itself via B. @1:43 @1:85"],
    )]);
    let all = many(300, |j| format!("...F{j} "));
    let fragments = many(300, |i| format!("fragment F{i} on Human {{ {all} }} "));
    let errors = quickly(&format!("{{ human {{ ...F0 }} }} {fragments}"));
    assert!(errors.starts_with("Cannot spread fragment \"F0\" within itself. "), "{errors:.200}");
    assert_eq!(errors.lines().count(), 1001);
}

/// These run in the 2 MiB stack of a test's thread, like in a server's.
#[test]
fn deep_nesting() {
    let deepest = relatives(MAX_DEPTH - 2, "name");
    assert_eq!(quickly(&format!("{{ human {{ {deepest} }} }}")), "");
    let conflicting = relatives(MAX_DEPTH - 2, "name: iq");
    let errors = quickly(&format!("{{ human {{ {deepest} {conflicting} }} }}"));
    assert!(errors.starts_with("Fields \"relatives\" conflict because subfields \"relatives\" "), "{errors:.200}");
    assert_eq!(errors.matches(" @").count(), 2 * (MAX_DEPTH - 1));

    let chain = |n: usize| {
        let fragments = many(n, |i| format!("fragment F{i} on Human {{ ...F{} }} ", i + 1));
        format!("{{ human {{ ...F0 }} }} {fragments} fragment F{n} on Human {{ name }}")
    };
    assert_eq!(quickly(&chain(400)), "");
    assert_eq!(quickly(&chain(20_000)), TOO_DEEP);
}

/// Values and types nested as deeply as the parser allows.
#[test]
fn deep_values() {
    let nested =
        |n: usize, open: &str, inner: &str, close: &str| format!("{}{inner}{}", open.repeat(n), close.repeat(n));
    let mut def = schema_def(vec![
        input_object("In", vec![("in", input("In")), ("list", input("[Int]"))]),
        object("Query", vec![("a", plain("Int").arg("b", input("In")).arg("c", input("[Int]")))]),
    ]);
    def.query = "Query".into();
    let schema = Schema::new(def).unwrap();
    let objects = nested(MAX_DEPTH - 2, "{in: ", "{}", "}");
    assert_eq!(check(&schema, &format!("{{ a(b: {objects}) }}")), "");
    let wrong = nested(MAX_DEPTH - 1, "{in: ", "1", "}");
    let errors = check(&schema, &format!("{{ a(b: {wrong}) x: a(b: {wrong}) }}"));
    assert!(errors.contains("In field \"in\": Expected \"In\", found not an object."), "{errors:.9000}");
    let lists = nested(MAX_DEPTH - 1, "[", "1", "]");
    assert!(check(&schema, &format!("{{ a(c: {lists}) x: a(c: {lists}) }}")).starts_with("Argument \"c\" has"));
    let ty = nested(MAX_DEPTH, "[", "Int", "]");
    let errors = check(&schema, &format!("query ($v: {ty} = {lists}) {{ a(c: $v) }}"));
    assert!(errors.starts_with("Variable \"$v\" of type \"[["), "{errors:.200}");
}

/// Repeated fields do not stand in for missing ones.
#[test]
fn repeated_input_fields() {
    let schema = schema(vec![
        input_object("In", vec![("r", input("Int!")), ("s", input("Int!"))]),
        object("Query", vec![("a", plain("Int").arg("b", input("[In]")))]),
    ]);
    let twice = |n: usize| "r: 1 ".repeat(n);
    for n in [2, 40] {
        let errors = check(&schema, &format!("{{ a(b: {{{}}}) }}", twice(n)));
        assert!(errors.contains("\nIn field \"s\": Expected \"Int!\", found null. @1:8\n"), "{errors}");
        let errors = check(&schema, &format!("{{ a(b: [{{r: A {} s: 1}}]) }}", twice(n)));
        assert!(!errors.contains("has invalid value"), "{errors}");
        assert_eq!(errors.lines().count(), n);
    }
}

/// Messages about nested literals repeat at every level.
#[test]
fn long_messages() {
    let schema = schema(vec![
        input_object("In", vec![("in", input("In")), ("list", input("[Int]"))]),
        input_object("Wide", (0..26).map(|i| (&"abcdefghijklmnopqrstuvwxyz"[i..=i], input("Int!"))).collect()),
        object("Query", vec![("a", plain("Int").arg("b", input("In")).arg("wide", input("[Wide]")))]),
    ]);
    let nested = |depth: usize, items: usize, item: &str| {
        let list = item.repeat(items);
        format!("{{ a(b: {}{{list: [{list}]}}{}) }}", "{in: ".repeat(depth), "}".repeat(depth))
    };
    assert!(check(&schema, &nested(100, 1000, "A ")).starts_with("Argument \"b\" has invalid value {in: {in: "));
    assert_eq!(check(&schema, &nested(400, 1000, "1 ")), "");
    assert_eq!(check(&schema, &nested(450, 400_000, "A ")), TOO_COMPLEX);
    assert_eq!(check(&schema, &format!("{{ a(wide: [{}]) }}", "{} ".repeat(300_000))), TOO_COMPLEX);
    // Large inserts are fine.
    let row = many(26, |i| format!("{}: 1234567890 ", char::from(b'a' + i as u8)));
    assert_eq!(check(&schema, &format!("{{ a(wide: [{}]) }}", format!("{{{row}}} ").repeat(2500))), "");
    assert_eq!(check(&schema, &format!("{{ a(b: {{list: [{}]}}) }}", "1 ".repeat(500_000))), "");
}

#[test]
fn too_many_errors() {
    let aborted = "\nToo many validation errors, error limit reached. Validation aborted.\n";
    for (query, first) in [
        (format!("{{ dog {{ {} }} }}", many(100_000, |i| format!("nam{i} "))), "Cannot query field \"nam0\" on type"),
        (
            format!("{{ dog {{ name({}) }} }}", "surname: true ".repeat(70_000)),
            "There can be only one argument named \"surname\". @1:14 @1:28\n",
        ),
    ] {
        let errors = quickly(&query);
        assert!(errors.starts_with(first), "{errors:.200}");
        assert!(errors.ends_with(aborted));
        assert_eq!(errors.lines().count(), 1001);
    }
    // Long messages count more.
    let long = "n".repeat(500_000);
    let errors = quickly(&format!("{{ dog {{ {long} }} {long} }}"));
    assert!(errors.starts_with("Cannot query field \"nnn"));
    let list = "1 ".repeat(100_000);
    let errors = quickly(&format!("{{ complicatedArgs {{ stringListArgField(stringListArg: [{list}]) }} }}"));
    assert!(errors.starts_with("Argument \"stringListArg\" has invalid value [1, 1, "));
}

/// `null` (which graphql-go v0.8.1 cannot parse) fits where leaving the value
/// out does.
#[test]
fn null_literals() {
    assert_errors(&[
        ("{ complicatedArgs { intArgField(intArg: null) stringListArgField(stringListArg: [null]) } }", &[]),
        ("{ complicatedArgs { complexArgField(complexArg: {requiredField: true, intField: null}) } }", &[]),
        ("query($x: Int = null) { complicatedArgs { intArgField(intArg: $x) } }", &[]),
        (
            "{ complicatedArgs { nonNullIntArgField(nonNullIntArg: null) } }",
            &["Argument \"nonNullIntArg\" has invalid value null.\nExpected \"Int!\", found null. @1:55"],
        ),
        (
            "{ complicatedArgs { complexArgField(complexArg: {requiredField: null}) } }",
            &["Argument \"complexArg\" has invalid value {requiredField: null}.\n\
               In field \"requiredField\": Expected \"Boolean!\", found null. @1:49"],
        ),
        (
            "{ dog { name @include(if: null) } }",
            &["Argument \"if\" has invalid value null.\nExpected \"Boolean!\", found null. @1:27"],
        ),
    ]);
}
