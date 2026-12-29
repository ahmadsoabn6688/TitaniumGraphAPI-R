use super::*;
use crate::ast::Definition;
use crate::testutil::*;
use crate::types::{InputValueDef, ScalarDef};

// The types of graphql-go's variables_test.go.
fn test_schema() -> Schema {
    let complex: fn(&Value) -> Option<Value> =
        |v| (v.as_str() == Some("SerializedValue")).then(|| "DeserializedValue".into());
    let echo = |t: &str| echo_def(input(t));
    schema(vec![
        object(
            "Query",
            vec![
                ("object", echo("TestInputObject")),
                ("nullable", echo("String")),
                ("nonNull", echo("String!")),
                ("default", echo_def(input("String").default("Hello World"))),
                ("nested", echo("TestNestedInputObject")),
                ("list", echo("[String]")),
                ("int", echo("Int")),
                ("ints", echo("[[Int]]")),
                ("float", echo("Float")),
                ("bool", echo("Boolean")),
                ("id", echo("ID")),
                ("color", echo("Color")),
                ("defaults", echo("Defaults")),
            ],
        ),
        input_object(
            "TestInputObject",
            vec![
                ("a", input("String")),
                ("b", input("[String]")),
                ("c", input("String!")),
                ("d", input("ComplexScalar")),
            ],
        ),
        input_object("TestNestedInputObject", vec![("na", input("TestInputObject!")), ("nb", input("String!"))]),
        input_object("Defaults", vec![("x", input("Int").default(7)), ("y", input("Int"))]),
        enumeration("Color", vec![("RED", 0.into()), ("GREEN", 1.into())]),
        TypeDef::Scalar(Arc::new(ScalarDef {
            name: "ComplexScalar".into(),
            description: None,
            serialize: complex,
            parse_value: complex,
            parse_literal: |n| match &n.kind {
                ValueKind::String(s) if &**s == "SerializedValue" => Some("DeserializedValue".into()),
                _ => None,
            },
        })),
    ])
}

fn echo_def(arg: InputValueDef) -> crate::types::FieldDef {
    field("String", |p| crate::exec::Resolved::ok(p.args.get("input").map(to_json_string))).arg("input", arg)
}

/// The coerced `$v` of the given type, or the error message.
fn variable(ty: &str, json: &str) -> String {
    let s = test_schema();
    let doc = doc(&format!("query q($v: {ty}) {{ nullable }}"));
    let Definition::Operation(op) = &doc.definitions[0] else { panic!() };
    match get_variable_values(&s, &op.variable_definitions, &vars(json)) {
        Ok(m) => m.get("v").map_or_else(|| "<not sent>".to_owned(), to_json_string),
        Err(e) => {
            assert_eq!(e.locations, [Location { line: 1, column: 9 }]);
            assert!(e.path.is_none());
            e.message
        }
    }
}

fn check(cases: &[(&str, &str, &str)]) {
    for (ty, json, want) in cases {
        assert_eq!(variable(ty, json), *want, "{ty} {json}");
    }
}

#[test]
fn coerces_objects() {
    check(&[
        ("TestInputObject", r#"{"v":{"a":"foo","b":["bar"],"c":"baz"}}"#, r#"{"a":"foo","b":["bar"],"c":"baz"}"#),
        ("TestInputObject", r#"{"v":{"a":"foo","b":"bar","c":"baz"}}"#, r#"{"a":"foo","b":["bar"],"c":"baz"}"#),
        ("TestInputObject", r#"{"v":{"c":"foo","d":"SerializedValue"}}"#, r#"{"c":"foo","d":"DeserializedValue"}"#),
        ("Defaults", r#"{"v":{}}"#, r#"{"x":7}"#),
        // Sent as null: null, not the default.
        ("Defaults", r#"{"v":{"x":null,"y":2}}"#, r#"{"x":null,"y":2}"#),
        ("TestInputObject = {a: \"foo\", b: [\"bar\"], c: \"baz\"}", "{}", r#"{"a":"foo","b":["bar"],"c":"baz"}"#),
        (
            "TestInputObject",
            r#"{"v":{"a":"foo","b":"bar","c":null}}"#,
            "Variable \"$v\" got invalid value {\"a\":\"foo\",\"b\":\"bar\",\"c\":null}.\n\
             In field \"c\": Expected \"String!\", found null.",
        ),
        (
            "TestInputObject",
            r#"{"v":"foo bar"}"#,
            "Variable \"$v\" got invalid value \"foo bar\".\nExpected \"TestInputObject\", found not an object.",
        ),
        (
            "TestInputObject",
            r#"{"v":{"a":"foo","b":"bar"}}"#,
            "Variable \"$v\" got invalid value {\"a\":\"foo\",\"b\":\"bar\"}.\n\
             In field \"c\": Expected \"String!\", found null.",
        ),
        (
            "TestNestedInputObject",
            r#"{"v":{"na":{"a":"foo"}}}"#,
            "Variable \"$v\" got invalid value {\"na\":{\"a\":\"foo\"}}.\n\
             In field \"na\": In field \"c\": Expected \"String!\", found null.\n\
             In field \"nb\": Expected \"String!\", found null.",
        ),
        (
            "TestInputObject",
            r#"{"v":{"a":"foo","b":"bar","c":"baz","extra":"dog"}}"#,
            "Variable \"$v\" got invalid value {\"a\":\"foo\",\"b\":\"bar\",\"c\":\"baz\",\"extra\":\"dog\"}.\n\
             In field \"extra\": Unknown field.",
        ),
        (
            "TestInputObject",
            r#"{"v":"<a&b>"}"#,
            "Variable \"$v\" got invalid value \"\\u003ca\\u0026b\\u003e\".\n\
             Expected \"TestInputObject\", found not an object.",
        ),
    ]);
}

#[test]
fn coerces_scalars_and_nulls() {
    check(&[
        // Not sent and sent as null are different (graphql-go made both null).
        ("String", "{}", "<not sent>"),
        ("String", r#"{"v":null}"#, "null"),
        ("String", r#"{"v":"a"}"#, "\"a\""),
        ("String = \"d\"", "{}", "\"d\""),
        ("String = \"d\"", r#"{"v":null}"#, "null"),
        ("String = null", "{}", "null"),
        ("String!", "{}", "Variable \"$v\" of required type \"String!\" was not provided."),
        ("String!", r#"{"v":null}"#, "Variable \"$v\" of non-null type \"String!\" must not be null."),
        // Integers and whole floats are interchangeable.
        ("Int", r#"{"v":5}"#, "5"),
        ("Int", r#"{"v":5.0}"#, "5"),
        ("Int", r#"{"v":5.7}"#, "5"),
        ("Int", r#"{"v":"12"}"#, "12"),
        ("Int", r#"{"v":true}"#, "1"),
        ("Float", r#"{"v":5}"#, "5"),
        ("ID", r#"{"v":5}"#, "\"5\""),
        ("String", r#"{"v":5.0}"#, "\"5\""),
        ("Boolean", r#"{"v":0}"#, "false"),
        ("Color", r#"{"v":"GREEN"}"#, "1"),
        (
            "Int",
            r#"{"v":3000000000}"#,
            "Variable \"$v\" got invalid value 3000000000.\nExpected type \"Int\", found \"3e+09\".",
        ),
        (
            "Int",
            r#"{"v":{"a":[1,null]}}"#,
            "Variable \"$v\" got invalid value {\"a\":[1,null]}.\nExpected type \"Int\", found \"map[a:[1 <nil>]]\".",
        ),
        (
            "Color",
            r#"{"v":"BLUE"}"#,
            "Variable \"$v\" got invalid value \"BLUE\".\nExpected type \"Color\", found \"BLUE\".",
        ),
        ("Color", r#"{"v":1}"#, "Variable \"$v\" got invalid value 1.\nExpected type \"Color\", found \"1\"."),
    ]);
}

#[test]
fn coerces_lists() {
    check(&[
        ("[String]", r#"{"v":null}"#, "null"),
        ("[String]", r#"{"v":["A"]}"#, r#"["A"]"#),
        ("[String]", r#"{"v":"A"}"#, r#"["A"]"#),
        ("[String]", r#"{"v":["A",null,"B"]}"#, r#"["A",null,"B"]"#),
        ("[String]!", r#"{"v":["A",null,"B"]}"#, r#"["A",null,"B"]"#),
        ("[[Int]]", r#"{"v":[1,[2]]}"#, "[[1],[2]]"),
        ("[String]!", "{}", "Variable \"$v\" of required type \"[String]!\" was not provided."),
        ("[String!]!", r#"{"v":null}"#, "Variable \"$v\" of non-null type \"[String!]!\" must not be null."),
        (
            "[String!]",
            r#"{"v":["A",null,"B"]}"#,
            "Variable \"$v\" got invalid value [\"A\",null,\"B\"].\n\
             In element #1: Expected \"String!\", found null.",
        ),
        (
            "[[Int]!]",
            r#"{"v":[null]}"#,
            "Variable \"$v\" got invalid value [null].\nIn element #1: Expected \"[Int]!\", found null.",
        ),
    ]);
}

#[test]
fn variables_need_an_input_type() {
    check(&[
        (
            "Query!",
            r#"{"v":["A","B"]}"#,
            "Variable \"$v\" expected value of type \"Query!\" which cannot be used as an input type.",
        ),
        (
            "[UnknownType]!",
            r#"{"v":"whoknows"}"#,
            "Variable \"$v\" expected value of type \"[UnknownType]!\" which cannot be used as an input type.",
        ),
    ]);
}

#[tokio::test]
async fn arguments_from_literals_and_variables() {
    let s = test_schema();
    for (field, want) in [
        (r#"object(input: {a: "foo", b: ["bar"], c: "baz"})"#, Some(r#"{"a":"foo","b":["bar"],"c":"baz"}"#)),
        (r#"object(input: {a: "foo", b: "bar", c: "baz"})"#, Some(r#"{"a":"foo","b":["bar"],"c":"baz"}"#)),
        (r#"object(input: ["foo", "bar", "baz"])"#, None),
        (r#"object(input: {a: "foo", d: "SerializedValue"})"#, Some(r#"{"a":"foo","d":"DeserializedValue"}"#)),
        (r#"object(input: {a: $set, b: [$set, $null], c: $missing})"#, Some(r#"{"a":"x","b":["x",null]}"#)),
        ("nullable", None),
        ("nullable(input: $null)", None),
        ("nullable(input: $undeclared)", None),
        (r#"nullable(input: "a")"#, Some("\"a\"")),
        ("nonNull", None),
        ("default", Some("\"Hello World\"")),
        ("default(input: $null)", Some("\"Hello World\"")),
        ("default(input: WRONG_TYPE)", Some("\"Hello World\"")),
        ("int(input: 3000000000)", Some("3000000000")),
        ("ints(input: [1, [2, 3]])", Some("[[1],[2,3]]")),
        ("float(input: 1)", Some("1")),
        ("id(input: 7)", Some("\"7\"")),
        ("bool(input: false)", Some("false")),
        ("color(input: GREEN)", Some("1")),
        ("color(input: \"GREEN\")", None),
        ("defaults(input: {})", Some(r#"{"x":7}"#)),
        // A variable that was not sent leaves the field to its default.
        ("defaults(input: {x: $null, y: 1})", Some(r#"{"x":7,"y":1}"#)),
        // A null literal is null: in an input object, not the default; as an
        // argument, not supplied.
        ("defaults(input: {x: null, y: 1})", Some(r#"{"x":null,"y":1}"#)),
        (r#"object(input: {a: null, c: "x"})"#, Some(r#"{"a":null,"c":"x"}"#)),
        (r#"list(input: ["a", null])"#, Some(r#"["a",null]"#)),
        ("nullable(input: null)", None),
    ] {
        let q = format!("query q($null: String, $set: String = \"x\") {{ f: {field} }}");
        let r = run(&s, &q).await;
        assert!(r.errors.is_empty(), "{q}: {:?}", r.errors);
        assert_eq!(r.data_value().key("f"), &Value::from(want), "{q}");
    }
}

#[test]
fn validates_literals() {
    let s = test_schema();
    let valid = |ty: &str, literal: &str| {
        let doc = doc(&format!("{{ f(x: {literal}) }}"));
        let Definition::Operation(op) = &doc.definitions[0] else { panic!() };
        let crate::ast::Selection::Field(f) = &op.selection_set.selections[0] else { panic!() };
        let (ok, messages) = is_valid_literal_value(&s, &crate::testutil::ty(ty), Some(&f.arguments[0].value));
        assert_eq!(ok, messages.is_empty());
        messages.join("|")
    };
    for (ty, literal, want) in [
        ("Int", "1", ""),
        ("Int!", "$v", ""),
        ("Int", "null", ""),
        ("Int!", "null", "Expected \"Int!\", found null."),
        ("[Int!]", "[1, null]", "In element #1: Expected \"Int!\", found null."),
        ("TestInputObject", "{c: null}", "In field \"c\": Expected \"String!\", found null."),
        ("Int", "\"a\\n\"", "Expected type \"Int\", found \"a\\n\"."),
        ("Int", "1.0", "Expected type \"Int\", found 1.0."),
        ("Color", "RED", ""),
        ("Color", "BLUE", "Expected type \"Color\", found BLUE."),
        ("Color", "\"RED\"", "Expected type \"Color\", found \"RED\"."),
        ("[Int]", "[1, $v, true]", "In element #1: Expected type \"Int\", found true."),
        ("[Int]", "false", "Expected type \"Int\", found false."),
        ("String", "[1, {a: $b, c: [D]}]", "Expected type \"String\", found [1, {a: $b, c: [D]}]."),
        ("TestInputObject", "1", "Expected \"TestInputObject\", found not an object."),
        (
            "TestInputObject",
            "{z: 1, b: 2}",
            "In field \"z\": Unknown field.|In field \"b\": Expected type \"String\", found 2.\
             |In field \"c\": Expected \"String!\", found null.",
        ),
    ] {
        assert_eq!(valid(ty, literal), want, "{ty} {literal}");
    }
    assert_eq!(is_valid_literal_value(&s, &ty("Int"), None), (true, vec![]));
    assert_eq!(
        is_valid_literal_value(&s, &ty("[Int]!"), None),
        (false, vec!["Expected \"[Int]!\", found null.".to_string()])
    );
}

/// Types that nest like a filter: `_and: [Filter!]`.
fn filter_schema() -> Schema {
    schema(vec![
        object("Query", vec![("rows", echo_def(input("Filter")))]),
        input_object("Filter", vec![("_and", input("[Filter!]")), ("n", input("Int")), ("on", input("[[Int!]!]"))]),
    ])
}

#[test]
fn reasons_name_their_place() {
    let s = filter_schema();
    let reasons = |v: &str| is_valid_input_value(&s, &json(v), &ty("Filter!")).1.join("|");
    let null = "Expected \"Int!\", found null.";
    for (v, want) in [
        (r#"{"_and":[{},{"n":1},{"_and":{"n":null}}],"on":[]}"#, String::new()),
        (
            // Numbered are the reasons within one element.
            r#"{"on":[[null,1,null],[null]]}"#,
            format!(
                "In field \"on\": In element #1: In element #1: {null}|In field \"on\": In element #2: In element #1: \
                 {null}|In field \"on\": In element #1: In element #1: {null}"
            ),
        ),
        (
            r#"{"z":1,"n":"x","_and":[null,{"b":2,"a":1}]}"#,
            "In field \"z\": Unknown field.|In field \"_and\": In element #1: Expected \"Filter!\", found null.\
             |In field \"_and\": In element #1: In field \"a\": Unknown field.\
             |In field \"_and\": In element #2: In field \"b\": Unknown field.\
             |In field \"n\": Expected type \"Int\", found \"x\"."
                .to_string(),
        ),
    ] {
        assert_eq!(reasons(v), want, "{v}");
    }
}

#[test]
fn reasons_are_limited() {
    let s = filter_schema();
    let nested =
        |depth: usize, inner: &str| json(&format!("{}{inner}{}", r#"{"_and":["#.repeat(depth), "]}".repeat(depth)));
    let filter = ty("Filter");
    // Few or small ones are all there.
    let (_, all) = is_valid_input_value(&s, &nested(2, &vec!["{\"x\":1}"; 1000].join(",")), &filter);
    assert_eq!(all.len(), 1000);
    assert!(all[999].ends_with("Unknown field."));

    // 1 MiB, whose reasons would take 2 GB when each level copies them.
    let started = std::time::Instant::now();
    let value = nested(250, &vec!["{\"x\":1}"; 120_000].join(","));
    let (valid, some) = is_valid_input_value(&s, &value, &filter);
    assert!(!valid);
    assert_eq!(some.last().map(String::as_str), Some("Too many errors, error limit reached."));
    assert!(some.len() <= crate::validation::MAX_ERRORS + 1);
    let bytes: usize = some.iter().map(String::len).sum();
    assert!(bytes < crate::validation::MAX_ERROR_BYTES + 100_000, "{bytes}");
    assert!(started.elapsed() < std::time::Duration::from_secs(10), "{:?}", started.elapsed());

    // Nothing wrong: the limit does not matter.
    assert_eq!(is_valid_input_value(&s, &nested(250, &vec!["{\"n\":1}"; 120_000].join(",")), &filter), (true, vec![]));
}

/// In a filter, a field given a variable that was not sent becomes an error
/// value (leaving it out would widen the filter); elsewhere it is left out.
#[test]
fn unsent_variables_in_filters_are_errors() {
    let TypeDef::InputObject(filter) =
        input_object("Filter", vec![("n", input("Int")), ("d", input("Int").default(3))])
    else {
        panic!()
    };
    let s = schema(vec![
        object("Query", vec![("rows", echo_def(input("Filter"))), ("object", echo_def(input("TestInputObject")))]),
        TypeDef::InputObject(crate::types::InputObjectDef { filter: true, ..filter }),
        input_object("TestInputObject", vec![("a", input("String"))]),
    ]);
    let coerce = |ty: &str, literal: &str, variables: &Map| {
        let doc = doc(&format!("{{ f(x: {literal}) }}"));
        let Definition::Operation(op) = &doc.definitions[0] else { panic!() };
        let crate::ast::Selection::Field(f) = &op.selection_set.selections[0] else { panic!() };
        value_from_ast(&s, Some(&f.arguments[0].value), &crate::testutil::ty(ty), Some(variables))
    };
    let none = Map::new();
    let got = coerce("Filter", "{n: $v, d: $v}", &none);
    let Value::Error(e) = got.key("n") else { panic!("{got:?}") };
    assert_eq!(e.message, "variable $v was not provided; send it or remove the condition");
    assert_eq!(got.key("d"), &Value::Int(3), "a field default still applies");
    let sent = Map::from([("v".into(), Value::Int(1))]);
    assert_eq!(coerce("Filter", "{n: $v}", &sent).key("n"), &Value::Int(1));
    assert_eq!(coerce("TestInputObject", "{a: $v}", &none), Value::map(Map::new()));
}
