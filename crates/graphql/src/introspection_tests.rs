use std::sync::Arc;

use crate::Schema;
use crate::testutil::*;
use crate::types::*;
use crate::value::Value;
use crate::values::type_from_ast;

fn full_schema() -> Schema {
    let named = || vec![("name", plain("String"))];
    let resolve_type = || -> Option<ResolveTypeFn> { Some(Arc::new(|_| None)) };
    let described = |t: TypeDef, d: &str| match t {
        TypeDef::Object(o) => TypeDef::Object(ObjectDef { description: Some(d.into()), ..o }),
        TypeDef::InputObject(i) => TypeDef::InputObject(InputObjectDef { description: Some(d.into()), ..i }),
        t => t,
    };
    let any: fn(&Value) -> Option<Value> = |v| Some(v.clone());
    let color = |value: Value, description: &str, reason: &str| EnumValueDef {
        value,
        description: Some(description.into()).filter(|d: &String| !d.is_empty()),
        deprecation_reason: Some(reason.into()).filter(|d: &String| !d.is_empty()),
    };
    schema(vec![
        object(
            "Query",
            vec![
                (
                    "things",
                    plain("[Both!]!")
                        .describe("All.")
                        .arg("limit", input("Int").default(10).describe("max"))
                        .arg("flag", input("Boolean!").default(true))
                        .arg("color", input("Color").default("BLUE"))
                        .arg("colors", input("[Color]").default(json(r#"["BLUE","RED"]"#)))
                        .arg("ratio", input("Float").default(0.5))
                        .arg("whole", input("Float").default(2.0))
                        .arg("tiny", input("Float").default(1e-9))
                        .arg("where", input("In")),
                ),
                ("named", plain("Named")),
            ],
        ),
        object("Mutation", vec![("m", plain("Int"))]),
        TypeDef::Union(UnionDef {
            name: "Both".into(),
            description: None,
            types: vec!["Thing".into(), "Other".into()],
            resolve_type: resolve_type(),
        }),
        TypeDef::Interface(InterfaceDef {
            name: "Named".into(),
            description: Some("Has a name.".into()),
            fields: fields(named()),
            resolve_type: resolve_type(),
        }),
        implementing(
            "Named",
            object(
                "Thing",
                vec![("name", plain("String!").describe("The name.")), ("old", plain("[ID!]").deprecate("gone"))],
            ),
        ),
        described(implementing("Named", object("Other", named())), "Other."),
        described(
            input_object(
                "In",
                vec![
                    ("s", input("String").default("a \"b\"\n<c>").describe("text")),
                    ("self", input("[In!]")),
                    ("float", input("Float").default(1234567.0)),
                    ("map", input("Any").default(json(r#"{"a":1,"b":"x"}"#))),
                ],
            ),
            "Input.",
        ),
        TypeDef::Enum(EnumDef {
            name: "Color".into(),
            description: Some("A color.".into()),
            values: [
                ("RED", color(0.into(), "red", "")),
                ("GREEN", color("g".into(), "", "use RED")),
                ("BLUE", color(Value::Null, "", "")),
            ]
            .into_iter()
            .map(|(n, v)| (n.into(), v))
            .collect(),
        }),
        TypeDef::Scalar(Arc::new(ScalarDef {
            name: "Any".into(),
            description: None,
            serialize: any,
            parse_value: any,
            parse_literal: |_| None,
        })),
    ])
}

const QUERY: &str = r#"{
  __schema {
    queryType { name } mutationType { name } subscriptionType { name }
    types { ...T }
    directives { name description locations args { ...V } onOperation onFragment onField }
  }
  none: __type(name: "Nope") { name }
  one: __type(name: "Color") { kind name enumValues { name } }
  thing: __type(name: "Thing") { fields { name } }
}
fragment T on __Type {
  kind name description
  fields(includeDeprecated: true) { name description args { ...V } type { ...R } isDeprecated deprecationReason }
  inputFields { ...V }
  interfaces { ...R }
  enumValues(includeDeprecated: true) { name description isDeprecated deprecationReason }
  possibleTypes { ...R }
}
fragment V on __InputValue { name description type { ...R } defaultValue }
fragment R on __Type { kind name description ofType { kind name description ofType { kind name ofType { kind name ofType { name } } } } }"#;

/// testdata/introspection.json is what graphql-go v0.8.1 answers for the
/// same schema, with its lists (random there) sorted by name.
#[tokio::test]
async fn answers_what_graphql_go_answers() {
    let s = full_schema();
    let r = run(&s, QUERY).await;
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    let want = json(include_str!("testdata/introspection.json"));
    let got = r.data_value();
    if got == want {
        return;
    }
    let types = |v: &Value| v.key("__schema").key("types").as_list().unwrap().to_vec();
    for (got, want) in types(&got).iter().zip(&types(&want)) {
        assert_eq!(crate::exec::to_json_string(got), crate::exec::to_json_string(want));
    }
    assert_eq!(crate::exec::to_json_string(&got), crate::exec::to_json_string(&want));
}

#[tokio::test]
async fn typename_works_everywhere() {
    let s = full_schema();
    assert_eq!(
        run_json(&s, "{ __typename q: __schema { __typename queryType { __typename } } }").await,
        r#"{"data":{"__typename":"Query","q":{"__typename":"__Schema","queryType":{"__typename":"__Type"}}}}"#
    );
}

#[tokio::test]
async fn deprecated_members_are_hidden_by_default() {
    let s = full_schema();
    let q = r#"{ e: __type(name: "Color") { a: enumValues { name } b: enumValues(includeDeprecated: true) { name } }
                 t: __type(name: "Thing") { a: fields { name } b: fields(includeDeprecated: true) { name } } }"#;
    assert_eq!(
        run_json(&s, q).await,
        concat!(
            r#"{"data":{"e":{"a":[{"name":"BLUE"},{"name":"RED"}],"b":[{"name":"BLUE"},{"name":"GREEN"},{"name":"RED"}]},"#,
            r#""t":{"a":[{"name":"name"}],"b":[{"name":"name"},{"name":"old"}]}}}"#
        )
    );
}

#[test]
fn document_types_resolve_against_the_schema() {
    let s = full_schema();
    let t = |v: &str| {
        let doc = doc(&format!("query($v: {v}) {{ __typename }}"));
        let crate::ast::Definition::Operation(op) = &doc.definitions[0] else { panic!() };
        type_from_ast(&s, &op.variable_definitions[0].ty).map(|t| t.to_string())
    };
    assert_eq!(t("[[In!]]!").as_deref(), Some("[[In!]]!"));
    assert_eq!(t("[Missing]"), None);
}
