use super::*;
use crate::testutil::*;

fn fails(types: Vec<TypeDef>) -> String {
    match Schema::new(schema_def(types)) {
        Ok(_) => "ok".into(),
        Err(e) => e,
    }
}

fn query(f: Vec<(&str, FieldDef)>) -> TypeDef {
    object("Query", f)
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

#[test]
fn keeps_what_the_roots_reach() {
    let s = schema(vec![
        query(vec![("a", plain("A").arg("i", input("In")))]),
        object("Mutation", vec![("m", plain("Int"))]),
        object("Subscription", vec![("s", plain("Int"))]),
        object("A", vec![("b", plain("[U!]")), ("self", plain("A"))]),
        union("U", &["Z", "B"]),
        object("Z", vec![("x", plain("Float"))]),
        implementing("I", object("B", vec![("x", plain("E"))])),
        interface("I", vec![("x", plain("E"))]),
        implementing("I", object("OnlyByInterface", vec![("x", plain("E"))])),
        enumeration("E", vec![("V", Value::Null)]),
        input_object("In", vec![("n", input("[In!]"))]),
        // Unreachable, so not even checked.
        object("Dropped", vec![("bad-name", plain("Missing"))]),
    ]);
    let names: Vec<&str> = s.type_names().map(|n| &**n).filter(|n| !n.starts_with("__")).collect();
    assert_eq!(
        names,
        [
            "A",
            "B",
            "Boolean",
            "E",
            "Float",
            "I",
            "In",
            "Int",
            "Mutation",
            "OnlyByInterface",
            "Query",
            "String",
            "Subscription",
            "U",
            "Z"
        ]
    );
    assert_eq!(&*s.query_type().name, "Query");
    assert_eq!(s.mutation_type().map(|t| &*t.name), Some("Mutation"));
    assert_eq!(s.subscription_type().map(|t| &*t.name), Some("Subscription"));
    assert_eq!(s.possible_types("U"), ["Z".into(), "B".into()]);
    assert_eq!(s.possible_types("I"), ["B".into(), "OnlyByInterface".into()]);
    assert!(s.possible_types("A").is_empty());
    assert!(s.is_possible_type("U", "B") && !s.is_possible_type("U", "A") && !s.is_possible_type("A", "A"));
    match s.get_type("E") {
        Some(TypeDef::Enum(e)) => assert_eq!(e.values["V"].value, Value::str("V")),
        _ => panic!(),
    }
    assert!(s.get_type("Dropped").is_none());
    let directives: Vec<&str> = s.directives().iter().map(|d| &*d.name).collect();
    assert_eq!(directives, ["include", "skip", "deprecated"]);
    assert!(s.directive("skip").is_some() && s.directive("nope").is_none());
}

#[test]
fn finds_fields_and_meta_fields() {
    let s = schema(vec![query(vec![("a", plain("U"))]), union("U", &["A"]), object("A", vec![("x", plain("Int"))])]);
    assert!(s.field_def("A", "x").is_some());
    assert!(s.field_def("A", "y").is_none());
    for t in ["Query", "A", "U", "__Type"] {
        assert!(s.field_def(t, "__typename").is_some(), "{t}");
    }
    assert!(s.field_def("Int", "__typename").is_none());
    for f in ["__schema", "__type"] {
        assert!(s.field_def("Query", f).is_some());
        assert!(s.field_def("A", f).is_none());
    }
}

#[test]
fn type_predicates() {
    let s = schema(vec![
        query(vec![("a", plain("A").arg("i", input("In"))), ("e", plain("E"))]),
        implementing("I", object("A", vec![("x", plain("Int"))])),
        interface("I", vec![("x", plain("Int"))]),
        enumeration("E", vec![("V", Value::Null)]),
        input_object("In", vec![("n", input("Int"))]),
    ]);
    for (t, input, output, leaf) in [
        ("Int", true, true, true),
        ("[E!]!", true, true, true),
        ("In", true, false, false),
        ("[A]", false, true, false),
        ("I", false, true, false),
        ("Missing", false, false, false),
    ] {
        let t = ty(t);
        assert_eq!((s.is_input_type(&t), s.is_output_type(&t), s.is_leaf_type(&t)), (input, output, leaf), "{t}");
    }
    assert!(s.is_composite_type("A") && s.is_composite_type("I") && !s.is_composite_type("In"));
    assert!(!s.is_abstract_type("A") && s.is_abstract_type("I"));
    for (sub, sup, want) in [
        ("Int", "Int", true),
        ("Int!", "Int", true),
        ("Int", "Int!", false),
        ("A", "I", true),
        ("I", "A", false),
        ("[A!]!", "[I]", true),
        ("[A]", "[I!]", false),
        ("A", "[A]", false),
        ("[A]", "A", false),
        ("Int", "Float", false),
    ] {
        assert_eq!(s.is_subtype(&ty(sub), &ty(sup)), want, "{sub} <: {sup}");
    }
}

#[test]
fn rejects_bad_definitions() {
    let ok = || vec![("a", plain("Int"))];
    let bad_name = "Names must match /^[_a-zA-Z][_a-zA-Z0-9]*$/ but";
    let nested = TypeRef::NonNull(Box::new(ty("Int!")));
    let cases: Vec<(Vec<TypeDef>, String)> = vec![
        (vec![], "Schema query must be Object Type but got: Query.".into()),
        (vec![union("Query", &["Query"])], "Schema query must be Object Type but got: Query.".into()),
        (vec![query(vec![])], no_fields("Query")),
        (vec![query(vec![("a-b", plain("Int"))])], format!("{bad_name} \"a-b\" does not.")),
        (vec![query(vec![("a", plain("Int").arg("1", input("Int")))])], format!("{bad_name} \"1\" does not.")),
        (vec![query(vec![("a", plain("A b"))]), object("A b", ok())], format!("{bad_name} \"A b\" does not.")),
        (vec![query(vec![("a", plain("[Nope!]"))])], "Query.a field type must be Output Type but got: [Nope!].".into()),
        (
            vec![query(vec![("a", plain("In"))]), input_object("In", vec![("n", input("Int"))])],
            "Query.a field type must be Output Type but got: In.".into(),
        ),
        (
            vec![query(vec![("a", plain("Int").arg("x", input("Query")))])],
            "Query.a(x:) argument type must be Input Type but got: Query.".into(),
        ),
        (
            vec![
                query(vec![("a", plain("Int").arg("x", input("In")))]),
                input_object("In", vec![("n", input("Query!"))]),
            ],
            "In.n field type must be Input Type but got: Query!.".into(),
        ),
        (vec![query(vec![("a", plain("Int").arg("x", input("In")))]), input_object("In", vec![])], no_fields("In")),
        (
            vec![query(vec![("a", FieldDef::new(nested, Resolver::Default))])],
            "Can only create NonNull of a Nullable Type but got: Int!.".into(),
        ),
        (vec![query(vec![("a", plain("U"))]), union("U", &[])], "Must provide Array of types for Union U.".into()),
        (
            vec![query(vec![("a", plain("U"))]), union("U", &["Int"])],
            "U may only contain Object types, it cannot contain: Int.".into(),
        ),
        (
            vec![implementing("Int", query(ok()))],
            "Query may only implement Interface types, it cannot implement: Int.".into(),
        ),
        (
            vec![query(vec![("a", plain("E"))]), enumeration("E", vec![])],
            "E values must be an object with value names as keys.".into(),
        ),
        (
            vec![query(vec![("a", plain("E"))]), enumeration("E", vec![("a b", Value::Null)])],
            format!("{bad_name} \"a b\" does not."),
        ),
        (
            vec![query(vec![("a", plain("String"))]), object("String", ok())],
            "Schema must contain unique named types but contains multiple types named \"String\".".into(),
        ),
    ];
    for (types, want) in cases {
        assert_eq!(fails(types), want);
    }
    let mut no_mutation = schema_def(vec![query(ok())]);
    no_mutation.mutation = Some("Int".into());
    assert_eq!(Schema::new(no_mutation).unwrap_err(), "Schema mutation must be Object Type but got: Int.");
    let unnamed = SchemaDef::default();
    assert_eq!(Schema::new(unnamed).unwrap_err(), "Schema query must be Object Type but got: nil.");
}

use crate::exec::Resolver;

#[test]
fn a_union_needs_a_type_resolver() {
    let u = TypeDef::Union(UnionDef {
        name: "U".into(),
        description: None,
        types: vec!["Query".into()],
        resolve_type: None,
    });
    assert_eq!(
        fails(vec![query(vec![("a", plain("U"))]), u]),
        "Union Type U does not provide a \"resolveType\" function and possible Type Query does not provide a \
         \"isTypeOf\" function. There is no way to resolve this possible type during execution."
    );
}

#[test]
fn builtin_scalars_may_be_added_explicitly() {
    let s = schema(vec![query(vec![("a", plain("ID"))]), TypeDef::Scalar(scalars::id())]);
    assert!(s.get_type("ID").is_some());
}

#[test]
fn input_fields_with_invalid_names_are_dropped() {
    let s = schema(vec![
        query(vec![("a", plain("Int").arg("x", input("In")))]),
        input_object("In", vec![("ok", input("Int")), ("not ok", input("Int"))]),
    ]);
    match s.get_type("In") {
        Some(TypeDef::InputObject(i)) => assert_eq!(i.fields.len(), 1),
        _ => panic!(),
    }
}

#[test]
fn interfaces_must_be_implemented() {
    let i = || interface("I", vec![("f", plain("I").arg("a", input("Int")))]);
    let check = |f: Vec<(&str, FieldDef)>| fails(vec![implementing("I", query(f)), i()]);
    assert_eq!(check(vec![("f", plain("Query!").arg("a", input("Int")).arg("b", input("Int")))]), "ok");
    assert_eq!(check(vec![("g", plain("Int"))]), "\"I\" expects field \"f\" but \"Query\" does not provide it.");
    assert_eq!(
        check(vec![("f", plain("Int").arg("a", input("Int")))]),
        "I.f expects type \"I\" but Query.f provides type \"Int\"."
    );
    assert_eq!(check(vec![("f", plain("I"))]), "I.f expects argument \"a\" but Query.f does not provide it.");
    assert_eq!(
        check(vec![("f", plain("I").arg("a", input("Int!")))]),
        "I.f(a:) expects type \"Int\" but Query.f(a:) provides type \"Int!\"."
    );
    assert_eq!(
        check(vec![("f", plain("I").arg("a", input("Int")).arg("b", input("Int!")))]),
        "Query.f(b:) is of required type \"Int!\" but is not also provided by the interface I.f."
    );
}
