use std::collections::BTreeSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use parking_lot::Mutex;
use tokio::sync::Notify;

use super::*;
use crate::testutil::*;
use crate::types::*;
use crate::value::Row;

fn is_send<T: Send>(t: T) -> T {
    t
}

/// The same result, right away or in a later wave.
fn hand_back(deferred: bool, r: FieldResult) -> Resolved {
    if deferred { Resolved::defer(async move { r }) } else { Resolved::Ready(r) }
}

// executor_test.go

fn data_types() -> Schema {
    let leaf = |v: &'static str| field("String", move |_| Resolved::ok(v));
    let pic = field("String", |p| match p.args.get("size") {
        Some(size) => Resolved::ok(format!("Pic of size: {}", format_value(size))),
        None => Resolved::ok(Value::Null),
    });
    schema(vec![
        object(
            "Query",
            vec![
                ("a", leaf("Apple")),
                ("b", leaf("Banana")),
                ("c", leaf("Cookie")),
                ("d", leaf("Donut")),
                ("e", leaf("Egg")),
                ("f", leaf("Fish")),
                ("pic", pic.arg("size", input("Int"))),
                ("deep", field("DeepDataType", |_| Resolved::ok(true))),
                ("promise", field("Query", |_| Resolved::defer(async { Ok(true.into()) }))),
            ],
        ),
        object(
            "DeepDataType",
            vec![
                ("a", leaf("Already Been Done")),
                ("b", leaf("Boring")),
                ("c", field("[String]", |_| Resolved::ok(json(r#"["Contrived","","Confusing"]"#)))),
                ("deeper", field("[Query]", |_| Resolved::ok(json("[1,null,2]")))),
            ],
        ),
    ])
}

#[tokio::test]
async fn executes_arbitrary_code_in_selection_order() {
    let q = "
      query Example($size: Int) {
        a, b, x: c
        ...c
        f
        ...on Query { pic(size: $size) promise { a } }
        deep { a b c deeper { a b } }
      }
      fragment c on Query { d e }";
    let mut p = params(&data_types(), q);
    p.operation_name = Some("Example".into());
    p.variables = vars(r#"{"size":100}"#);
    let r = is_send(execute(p)).await;
    assert_eq!(
        body(&r),
        concat!(
            r#"{"data":{"a":"Apple","b":"Banana","x":"Cookie","d":"Donut","e":"Egg","f":"Fish","#,
            r#""pic":"Pic of size: 100","promise":{"a":"Apple"},"deep":{"a":"Already Been Done","b":"Boring","#,
            r#""c":["Contrived","","Confusing"],"#,
            r#""deeper":[{"a":"Apple","b":"Banana"},null,{"a":"Apple","b":"Banana"}]}}}"#
        )
    );
    assert_eq!(to_json(&r.data_value()), {
        let v = json(&body(&r));
        to_json(v.key("data"))
    });
}

fn to_json(v: &Value) -> String {
    super::super::to_json_string(v)
}

#[tokio::test]
async fn merges_parallel_fragments() {
    let q = "
      { a, ...FragOne, ...FragTwo }
      fragment FragOne on Query { b promise { b, deeper: promise { b } } }
      fragment FragTwo on Query { c promise { c, deeper: promise { c } } }";
    assert_eq!(
        run_json(&data_types(), q).await,
        r#"{"data":{"a":"Apple","b":"Banana","promise":{"b":"Banana","deeper":{"b":"Banana","c":"Cookie"},"c":"Cookie"},"c":"Cookie"}}"#
    );
}

#[tokio::test]
async fn resolvers_see_source_args_context_and_info() {
    struct Tenant(&'static str);
    let s = schema(vec![
        object(
            "Query",
            vec![
                ("root", field("String", |p| Resolved::ok(format_value(p.source)))),
                ("t", field("T", |_| Resolved::ok(json(r#"{"name":"src"}"#)))),
                ("args", {
                    let f = field("String", |p| Resolved::ok(show(p.args)));
                    f.arg("numArg", input("Int")).arg("stringArg", input("String")).arg("unset", input("Int"))
                }),
            ],
        ),
        object(
            "T",
            vec![(
                "info",
                field("[String!]", |p| {
                    let i = p.info;
                    let line = format!(
                        "{} {} {} {} {} {} {:?} {:?}",
                        i.field_name,
                        i.parent_type,
                        i.return_type,
                        i.field_nodes.len(),
                        i.operation.operation.as_str(),
                        show(i.variables),
                        i.document.definitions.len(),
                        i.schema,
                    );
                    let selected: Vec<_> = i.selected().iter().map(|f| f.name.value.clone()).collect();
                    Resolved::ok(vec![
                        line.into(),
                        p.source.key("name").clone(),
                        p.ctx.data::<Tenant>().map(|t| t.0).unwrap_or_default().into(),
                        selected.len().into(),
                    ])
                }),
            )],
        ),
    ]);
    let mut p = params(
        &s,
        "query($v: Int = 3, $w: Int) { root t { x: info } t { x: info } args(numArg: $v, stringArg: \"s\") }",
    );
    p.context = ExecContext::builder().data(Arc::new(Tenant("acme"))).build();
    let r = execute(p).await;
    assert_eq!(errors(&r), [""; 0]);
    assert_eq!(
        body(&r),
        concat!(
            r#"{"data":{"root":"map[]","t":{"x":["info T [String!] 2 query map[v:3] 1 Schema("#,
            r#"13 types)","src","acme","0"]},"args":"map[numArg:3 stringArg:s]"}}"#
        )
    );
}

#[tokio::test]
async fn nulls_out_error_subtrees() {
    let err = |m: &'static str, deferred| field("String", move |_| hand_back(deferred, Err(m.into())));
    let s = schema(vec![object(
        "Query",
        vec![
            ("sync", field("String", |_| Resolved::ok("sync"))),
            ("syncError", err("Error getting syncError", false)),
            ("async", field("String", |_| Resolved::defer(async { Ok("async".into()) }))),
            ("asyncError", err("Error getting asyncError", true)),
            ("coded", field("String", |_| Resolved::err(FieldError::coded("conflict", "busy")))),
        ],
    )]);
    let r = run(&s, "{\n sync,\n syncError,\n async\n asyncError\n coded}").await;
    assert_eq!(
        body(&r),
        concat!(
            r#"{"data":{"sync":"sync","syncError":null,"async":"async","asyncError":null,"coded":null},"#,
            r#""errors":[{"message":"Error getting syncError","locations":[{"line":3,"column":2}],"path":["syncError"]},"#,
            r#"{"message":"busy","locations":[{"line":6,"column":2}],"path":["coded"],"extensions":{"code":"conflict"}},"#,
            r#"{"message":"Error getting asyncError","locations":[{"line":5,"column":2}],"path":["asyncError"]}]}"#
        )
    );
    assert_eq!(r.errors[1].code(), Some("conflict"));
}

#[tokio::test]
async fn picks_the_operation() {
    let s = schema(vec![
        object("Query", vec![("a", field("String", |_| Resolved::ok("q")))]),
        object("Mutation", vec![("c", field("String", |_| Resolved::ok("m")))]),
        object("Subscription", vec![("a", field("String", |_| Resolved::ok("s")))]),
    ]);
    let all = "query Q { a } mutation M { c } subscription S { a }";
    for (q, name, want) in [
        ("{ a }", None, r#"{"data":{"a":"q"}}"#),
        ("query Example { a }", None, r#"{"data":{"a":"q"}}"#),
        ("query Example { a }", Some(""), r#"{"data":{"a":"q"}}"#),
        (all, Some("Q"), r#"{"data":{"a":"q"}}"#),
        (all, Some("M"), r#"{"data":{"c":"m"}}"#),
        (all, Some("S"), r#"{"data":{"a":"s"}}"#),
        (
            all,
            None,
            r#"{"data":null,"errors":[{"message":"Must provide operation name if query contains multiple operations.","locations":[],"extensions":{"code":"validation_failed"}}]}"#,
        ),
        (
            all,
            Some("X"),
            r#"{"data":null,"errors":[{"message":"Unknown operation named \"X\".","locations":[],"extensions":{"code":"validation_failed"}}]}"#,
        ),
        (
            "fragment Example on Query { a }",
            None,
            r#"{"data":null,"errors":[{"message":"Must provide an operation.","locations":[],"extensions":{"code":"validation_failed"}}]}"#,
        ),
        (
            "{ a } type Query { a: String }",
            None,
            r#"{"data":null,"errors":[{"message":"GraphQL cannot execute a request containing a ObjectDefinition","locations":[],"extensions":{"code":"validation_failed"}}]}"#,
        ),
    ] {
        let mut p = params(&s, q);
        p.operation_name = name.map(String::from);
        assert_eq!(body(&execute(p).await), want, "{q} {name:?}");
    }
    let s = schema(vec![object("Query", vec![("a", plain("String"))])]);
    for (q, what) in [("mutation { a }", "mutations"), ("subscription { a }", "subscriptions")] {
        let r = run(&s, q).await;
        assert!(!r.has_data());
        assert_eq!(errors(&r), [format!("Schema is not configured for {what} @1:1")]);
    }
}

#[tokio::test]
async fn invalid_variables_stop_the_execution() {
    let s = schema(vec![object("Query", vec![("a", plain("String").arg("x", input("Int!")))])]);
    let r = run(&s, "query q($x: Int!) { a(x: $x) }").await;
    assert_eq!(
        body(&r),
        r#"{"data":null,"errors":[{"message":"Variable \"$x\" of required type \"Int!\" was not provided.","locations":[{"line":1,"column":9}],"extensions":{"code":"validation_failed"}}]}"#
    );
}

#[tokio::test]
async fn unvalidated_documents_do_not_trip_it_up() {
    let s = data_types();
    // Recursive fragments, unknown fields, fragments and types.
    assert_eq!(
        run_json(&s, "{ a ...F ...G nope ... on Nope { b } } fragment F on Query { a ...F }").await,
        r#"{"data":{"a":"Apple"}}"#
    );
    assert_eq!(run_json(&s, "{ nope }").await, r#"{"data":{}}"#);
    assert_eq!(run_json(&s, "{ deep { nope } }").await, r#"{"data":{"deep":{}}}"#);
}

#[tokio::test]
async fn long_and_fanning_fragment_chains_are_followed_once() {
    let selected = Arc::new(AtomicUsize::new(0));
    let s = {
        let selected = selected.clone();
        schema(vec![object(
            "Query",
            vec![
                ("a", field("Int", |_| Resolved::ok(1))),
                (
                    "q",
                    field("Query", move |p| {
                        selected.store(p.info.selected().len(), Ordering::Relaxed);
                        Resolved::ok(true)
                    }),
                ),
            ],
        )])
    };
    let n = 20_000;
    let mut q = String::from("{ ...F0 q { ...F0 } }");
    for i in 0..n {
        q += &format!(" fragment F{i} on Query {{ ...F{0} ...F{0} }}", i + 1);
    }
    q += &format!(" fragment F{n} on Query {{ a }}");
    assert_eq!(run_json(&s, &q).await, r#"{"data":{"a":1,"q":{"a":1}}}"#);
    assert_eq!(selected.load(Ordering::Relaxed), 1);
}

// directives_test.go

#[tokio::test]
async fn skip_and_include() {
    let s = data_types();
    let (a, ab) = (r#"{"data":{"a":"Apple"}}"#, r#"{"data":{"a":"Apple","b":"Banana"}}"#);
    for (directives, included) in [
        ("@include(if: true)", true),
        ("@include(if: false)", false),
        ("@skip(if: false)", true),
        ("@skip(if: true)", false),
        ("@include(if: true) @skip(if: false)", true),
        ("@include(if: true) @skip(if: true)", false),
        ("@include(if: false) @skip(if: true)", false),
        ("@include(if: false) @skip(if: false)", false),
        ("@include(if: $yes)", true),
        ("@skip(if: $yes)", false),
    ] {
        for q in [
            format!("b {directives}"),
            format!("...F {directives}"),
            format!("... on Query {directives} {{ b }}"),
            format!("... {directives} {{ b }}"),
        ] {
            let q = format!("query($yes: Boolean = true) {{ a {q} }} fragment F on Query {{ b }}");
            assert_eq!(run_json(&s, &q).await, if included { ab } else { a }, "{q}");
        }
    }
}

// executor_resolve_test.go

#[tokio::test]
async fn default_and_key_resolvers_read_maps_and_rows() {
    let shape = RowShape::new(["name", "n"]);
    let row = move |name: &str| Value::from(Row::new(shape.clone(), vec![name.into(), Value::Int(1)]));
    let other = Value::from(Row::new(RowShape::new(["n", "name"]), vec![Value::Int(2), "z".into()]));
    let rows = vec![row("x"), other, row("y"), json(r#"{"name":"map","n":"3"}"#), Value::Int(1), Value::any(1)];
    let s = schema(vec![
        object("Query", vec![("rows", field("[T]", move |_| Resolved::ok(rows.clone())))]),
        object(
            "T",
            vec![
                ("name", plain("String")),
                ("count", FieldDef::key(ty("Int"), "n")),
                ("missing", plain("String")),
                ("call", field("Boolean", |p| Resolved::ok(p.source.as_row().is_some()))),
            ],
        ),
    ]);
    assert_eq!(
        run_json(&s, "{ rows { name c: count call __typename } }").await,
        concat!(
            r#"{"data":{"rows":["#,
            r#"{"name":"x","c":1,"call":true,"__typename":"T"},"#,
            r#"{"name":"z","c":2,"call":true,"__typename":"T"},"#,
            r#"{"name":"y","c":1,"call":true,"__typename":"T"},"#,
            r#"{"name":"map","c":3,"call":false,"__typename":"T"},"#,
            r#"{"name":null,"c":null,"call":false,"__typename":"T"},"#,
            r#"{"name":null,"c":null,"call":false,"__typename":"T"}]}}"#
        )
    );
    // What a map lacks is null. A row has every column that was asked for,
    // or else the query that read it is wrong.
    let r = run(&s, "{ rows { missing } }").await;
    assert_eq!(body(&r).matches(r#"{"missing":null}"#).count(), 6);
    let want: Vec<_> = (0..3).map(|i| format!("field missing: internal error @1:10/rows/{i}/missing")).collect();
    assert_eq!(errors(&r), want);
}

// lists_test.go

#[tokio::test]
async fn completes_lists() {
    let null_item =
        |t: &str| format!("null|Cannot return null for non-nullable field DataType.test. @1:10/nest/test/1 {t}");
    let null_list = "null|Cannot return null for non-nullable field DataType.test. @1:10/nest/test";
    for (t, value, want) in [
        ("[Int]", "[1,2]", r#"{"test":[1,2]}|"#.to_string()),
        ("[Int]", "[1,null,2]", r#"{"test":[1,null,2]}|"#.into()),
        ("[Int]", "null", r#"{"test":null}|"#.into()),
        ("[Int]!", "[1,2]", r#"{"test":[1,2]}|"#.into()),
        ("[Int]!", "[1,null,2]", r#"{"test":[1,null,2]}|"#.into()),
        ("[Int]!", "null", null_list.into()),
        ("[Int!]", "[1,2]", r#"{"test":[1,2]}|"#.into()),
        (
            "[Int!]",
            "[1,null,2]",
            r#"{"test":null}|Cannot return null for non-nullable field DataType.test. @1:10/nest/test/1"#.into(),
        ),
        ("[Int!]", "null", r#"{"test":null}|"#.into()),
        ("[Int!]!", "[1,2]", r#"{"test":[1,2]}|"#.into()),
        ("[Int!]!", "[1,null,2]", null_item("").trim_end().into()),
        ("[Int!]!", "null", null_list.into()),
        ("[Int]", "[]", r#"{"test":[]}|"#.into()),
        // A leaf that cannot be represented is null too.
        ("[Int]", "[1,\"x\"]", r#"{"test":[1,null]}|"#.into()),
        ("[[Int!]]!", "[[1],[2,null],null,[]]", {
            r#"{"test":[[1],null,null,[]]}|Cannot return null for non-nullable field DataType.test. @1:10/nest/test/1/1"#
                .into()
        }),
        (
            "[Int]",
            "\"Not an array\"",
            r#"{"test":null}|User Error: expected iterable, but did not find one for field DataType.test. @1:10/nest/test"#
                .into(),
        ),
    ] {
        for deferred in [false, true] {
            let v = json(value);
            let s = schema(vec![
                object("Query", vec![("nest", field("DataType", |_| Resolved::ok(true)))]),
                object("DataType", vec![("test", field(t, move |_| hand_back(deferred, Ok(v.clone()))))]),
            ]);
            let r = run(&s, "{ nest { test } }").await;
            let got = format!("{}|{}", to_json(r.data_value().key("nest")), errors(&r).join(";"));
            assert_eq!(got, want, "{t} {value} {deferred}");
        }
    }
}

#[tokio::test]
async fn an_error_element_nulls_only_itself() {
    let list = || {
        let e = Value::from(FieldError::coded("bad", "no such row"));
        Resolved::ok(vec![json(r#"{"x":1}"#), e, json(r#"{"x":2}"#)])
    };
    let s = schema(vec![
        object("Query", vec![("nullable", field("[T]", move |_| list())), ("strict", field("[T!]", move |_| list()))]),
        object("T", vec![("x", plain("Int"))]),
    ]);
    let r = run(&s, "{ nullable { x } strict { x } }").await;
    assert_eq!(to_json(&r.data_value()), r#"{"nullable":[{"x":1},null,{"x":2}],"strict":null}"#);
    assert_eq!(errors(&r), ["no such row @1:3/nullable/1", "no such row @1:18/strict/1"]);
    assert_eq!(r.errors[0].code(), Some("bad"));
}

// nonnull_test.go

/// Leaves fail (or are null), nested objects are fine; the promise* fields
/// are deferred.
fn nullable_types(fail: bool) -> Schema {
    let mut f = Vec::new();
    for (name, non_null, deferred) in
        [("sync", false, false), ("nonNullSync", true, false), ("promise", false, true), ("nonNullPromise", true, true)]
    {
        let t = if non_null { "String!" } else { "String" };
        f.push((name, field(t, move |_| hand_back(deferred, if fail { Err(name.into()) } else { Ok(Value::Null) }))));
    }
    for (name, non_null, deferred) in [
        ("nest", false, false),
        ("nonNullNest", true, false),
        ("promiseNest", false, true),
        ("nonNullPromiseNest", true, true),
    ] {
        let t = if non_null { "Query!" } else { "Query" };
        f.push((name, field(t, move |_| hand_back(deferred, Ok(true.into())))));
    }
    schema(vec![object("Query", f)])
}

#[tokio::test]
async fn null_stops_at_the_nearest_nullable_field() {
    let chain = |leaf: &str| {
        format!("nonNullNest {{ nonNullPromiseNest {{ nonNullNest {{ nonNullPromiseNest {{ {leaf} }} }} }} }}")
    };
    let path = "nonNullNest/nonNullPromiseNest/nonNullNest/nonNullPromiseNest";
    for (q, want, failed) in [
        ("{ sync }".to_string(), r#"{"sync":null}"#, vec!["sync".to_string()]),
        ("{ promise }".into(), r#"{"promise":null}"#, vec!["promise".into()]),
        ("{ nest { nonNullSync } }".into(), r#"{"nest":null}"#, vec!["nest/nonNullSync".into()]),
        ("{ nest { nonNullPromise } }".into(), r#"{"nest":null}"#, vec!["nest/nonNullPromise".into()]),
        ("{ promiseNest { nonNullSync } }".into(), r#"{"promiseNest":null}"#, vec!["promiseNest/nonNullSync".into()]),
        (
            "{ promiseNest { nonNullPromise } }".into(),
            r#"{"promiseNest":null}"#,
            vec!["promiseNest/nonNullPromise".into()],
        ),
        (
            "{ nest { sync promise nest { sync promise } promiseNest { sync promise } } }".into(),
            r#"{"nest":{"nest":{"promise":null,"sync":null},"promise":null,"promiseNest":{"promise":null,"sync":null},"sync":null}}"#,
            ["nest/sync", "nest/nest/sync", "nest/promise", "nest/nest/promise", "nest/promiseNest/sync"]
                .into_iter()
                .chain(["nest/promiseNest/promise"])
                .map(String::from)
                .collect(),
        ),
        (
            format!("{{ nest {{ {} }} promiseNest {{ {} }} }}", chain("nonNullSync"), chain("nonNullPromise")),
            r#"{"nest":null,"promiseNest":null}"#,
            vec![format!("nest/{path}/nonNullSync"), format!("promiseNest/{path}/nonNullPromise")],
        ),
        ("{ nonNullSync }".into(), "null", vec!["nonNullSync".into()]),
        ("{ nonNullPromise }".into(), "null", vec!["nonNullPromise".into()]),
        ("{ nonNullNest { nonNullPromise } }".into(), "null", vec!["nonNullNest/nonNullPromise".into()]),
    ] {
        for fail in [true, false] {
            let r = run(&nullable_types(fail), &q).await;
            assert_eq!(to_json(&r.data_value()), want, "{q}");
            assert_eq!(r.has_data(), want != "null");
            let got: Vec<String> = errors(&r)
                .iter()
                .map(|e| {
                    let (message, path) = e.split_once('/').unwrap();
                    let name = path.rsplit('/').next().unwrap();
                    if fail {
                        assert!(message.starts_with(name));
                    } else {
                        assert!(
                            message.starts_with(&format!("Cannot return null for non-nullable field Query.{name}. @"))
                        );
                    }
                    path.to_string()
                })
                .collect();
            // Without failures, only the non-null fields complain.
            let want: Vec<&String> = failed.iter().filter(|p| fail || p.contains("nonNull")).collect();
            assert_eq!(got.iter().collect::<Vec<_>>(), want, "{q} {fail}");
        }
    }
}

#[tokio::test]
async fn a_nulled_subtree_stops_but_keeps_its_errors() {
    let calls = Arc::new(AtomicUsize::new(0));
    let count = |t: &str, deferred: bool, r: FieldResult| {
        let calls = calls.clone();
        field(t, move |_| {
            calls.fetch_add(1, Ordering::Relaxed);
            hand_back(deferred, r.clone())
        })
    };
    let s = schema(vec![
        object("Query", vec![("t", field("T", |_| Resolved::ok(true))), ("ok", field("Int", |_| Resolved::ok(1)))]),
        object(
            "T",
            vec![
                ("bad", count("Int", false, Err("reported".into()))),
                ("later", count("T", true, Ok(true.into()))),
                ("fatal", count("Int!", false, Err("fatal".into()))),
                ("fatalLater", count("Int!", true, Err("fatal later".into()))),
                ("never", count("Int", false, Ok(1.into()))),
            ],
        ),
    ]);
    // The error stops the siblings after it and drops the deferred one
    // before it.
    let r = run(&s, "{ t { bad later { never } fatal never } ok }").await;
    assert_eq!(to_json(&r.data_value()), r#"{"ok":1,"t":null}"#);
    assert_eq!(errors(&r), ["reported @1:7/t/bad", "fatal @1:27/t/fatal"]);
    assert_eq!(calls.swap(0, Ordering::Relaxed), 3);

    // Same wave: the first failure nulls the object, later results of it
    // are ignored, whether values or errors.
    let r = run(&s, "{ t { a: fatalLater later { never } b: fatalLater } ok }").await;
    assert_eq!(to_json(&r.data_value()), r#"{"ok":1,"t":null}"#);
    assert_eq!(errors(&r), ["fatal later @1:7/t/a"]);
    assert_eq!(calls.load(Ordering::Relaxed), 3, "`never` below `later` is not resolved");
}

#[tokio::test]
async fn a_failure_in_a_list_item_leaves_the_other_items_alone() {
    let s = schema(vec![
        object("Query", vec![("items", field("[T]", |_| Resolved::ok((0..4).map(Value::Int).collect::<Vec<_>>())))]),
        object(
            "T",
            vec![
                ("n", field("Int", |p| Resolved::ok(p.source.clone()))),
                (
                    "odd",
                    field("U!", |p| {
                        let n = p.source.clone();
                        Resolved::defer(async move { Ok(n) })
                    }),
                ),
            ],
        ),
        object(
            "U",
            vec![(
                "even",
                field("Int!", |p| {
                    let n = p.source.as_i64().unwrap();
                    Resolved::defer(async move { if n % 2 == 1 { Err("odd".into()) } else { Ok(n.into()) } })
                }),
            )],
        ),
    ]);
    let r = run(&s, "{ items { odd { even } n } }").await;
    assert_eq!(to_json(&r.data_value()), r#"{"items":[{"n":0,"odd":{"even":0}},null,{"n":2,"odd":{"even":2}},null]}"#);
    assert_eq!(errors(&r), ["odd @1:17/items/1/odd/even", "odd @1:17/items/3/odd/even"]);
}

// mutations_test.go

#[tokio::test]
async fn mutations_run_serially_in_fresh_scopes() {
    #[derive(Default)]
    struct Loader(Mutex<Vec<i64>>);
    let log: Arc<Mutex<Vec<String>>> = Default::default();
    let set = {
        let log = log.clone();
        field("Holder", move |p| {
            let (log, n) = (log.clone(), p.args.get("n").and_then(Value::as_i64).unwrap_or_default());
            log.lock().push(format!("call {n}"));
            let scope = p.ctx.scoped::<Loader>();
            scope.0.lock().push(n);
            Resolved::defer(async move {
                tokio::time::sleep(Duration::from_millis(5)).await;
                log.lock().push(format!("done {n}"));
                match n {
                    3 => Err("Cannot change the number".into()),
                    6 => panic!("Cannot change the number"),
                    _ => Ok(n.into()),
                }
            })
        })
        .arg("n", input("Int"))
    };
    let s = schema(vec![
        object("Query", vec![("a", plain("Int"))]),
        object("Mutation", vec![("set", set)]),
        object(
            "Holder",
            vec![(
                "seen",
                field("String", {
                    let log = log.clone();
                    move |p| {
                        let (log, n) = (log.clone(), p.source.as_i64().unwrap());
                        let scope = p.ctx.scoped::<Loader>();
                        Resolved::defer(async move {
                            tokio::task::yield_now().await;
                            log.lock().push(format!("child {n}"));
                            Ok(format!("{:?}", scope.0.lock()).into())
                        })
                    }
                }),
            )],
        ),
    ]);
    let r = run(
        &s,
        "mutation M {
      first: set(n: 1) { seen }
      second: set(n: 2) { seen }
      third: set(n: 3) { seen }
      fourth: set(n: 4) { seen }
      sixth: set(n: 6) { seen }
    }",
    )
    .await;
    assert_eq!(
        body(&r).split_once(",\"errors\"").unwrap().0,
        r#"{"data":{"first":{"seen":"[1]"},"second":{"seen":"[2]"},"third":null,"fourth":{"seen":"[4]"},"sixth":null}"#
    );
    assert_eq!(errors(&r), ["Cannot change the number @4:7/third", "field set: internal error @6:7/sixth"]);
    let want = "call 1,done 1,child 1,call 2,done 2,child 2,call 3,done 3,call 4,done 4,child 4,call 6,done 6";
    assert_eq!(log.lock().join(","), want);
}

#[tokio::test]
async fn a_nulled_mutation_result_stops_the_rest() {
    let calls = Arc::new(AtomicUsize::new(0));
    let s = {
        let calls = calls.clone();
        schema(vec![
            object("Query", vec![("a", plain("Int"))]),
            object(
                "Mutation",
                vec![(
                    "m",
                    field("Int!", move |_| {
                        let n = calls.fetch_add(1, Ordering::Relaxed);
                        Resolved::defer(async move { if n == 1 { Err("no".into()) } else { Ok(1.into()) } })
                    }),
                )],
            ),
        ])
    };
    let r = run(&s, "mutation { a: m b: m c: m }").await;
    assert_eq!(body(&r).split_once(",\"errors\"").unwrap().0, r#"{"data":null"#);
    assert_eq!(errors(&r), ["no @1:17/b"]);
    assert_eq!(calls.load(Ordering::Relaxed), 2);
}

// union_interface_test.go, abstract_test.go

fn pets() -> Schema {
    let by_kind = || -> Option<ResolveTypeFn> {
        Some(Arc::new(|v: &Value| match v.key("kind").as_str() {
            Some("panic") => panic!("boom"),
            k => k.map(Arc::from),
        }))
    };
    let named = || fields(vec![("name", plain("String"))]);
    let interface = |name: &str, resolve_type| {
        TypeDef::Interface(InterfaceDef { name: name.into(), description: None, fields: named(), resolve_type })
    };
    schema(vec![
        object(
            "Query",
            vec![
                (
                    "pets",
                    field("[Pet]", |_| {
                        Resolved::ok(json(
                            r#"[{"kind":"Cat","name":"Garfield","meows":false},{"kind":"Dog","name":"Odie","barks":true}]"#,
                        ))
                    }),
                ),
                ("friends", field("[Named]", |_| Resolved::ok(json(r#"[{"kind":"Dog","name":"Odie","barks":true}]"#)))),
                ("unresolvable", field("Pet", |_| Resolved::ok(json(r#"{"a":1}"#)))),
                ("wrong", field("Pet", |_| Resolved::ok(json(r#"{"kind":"Person"}"#)))),
                ("unknown", field("Pet", |_| Resolved::ok(json(r#"{"kind":"Ghost"}"#)))),
                ("panics", field("Pet", |_| Resolved::ok(json(r#"{"kind":"panic"}"#)))),
                ("untyped", field("Untyped", |_| Resolved::ok(json(r#"{"kind":"Person"}"#)))),
            ],
        ),
        TypeDef::Union(UnionDef {
            name: "Pet".into(),
            description: None,
            types: vec!["Dog".into(), "Cat".into()],
            resolve_type: by_kind(),
        }),
        interface("Named", by_kind()),
        interface("Untyped", None),
        implementing("Named", object("Dog", vec![("name", plain("String")), ("barks", plain("Boolean"))])),
        implementing("Named", object("Cat", vec![("name", plain("String")), ("meows", plain("Boolean"))])),
        implementing("Untyped", object("Person", vec![("name", plain("String"))])),
    ])
}

#[tokio::test]
async fn abstract_types_resolve_per_value() {
    let s = pets();
    let r = run(
        &s,
        "{ pets { __typename ... on Dog { name barks } ...C ... on Named { n: name } }
           friends { __typename name ... on Dog { barks } ... on Cat { meows } ... on Pet { ... on Dog { b: barks } } } }
         fragment C on Cat { name meows }",
    )
    .await;
    assert_eq!(
        body(&r),
        concat!(
            r#"{"data":{"pets":[{"__typename":"Cat","name":"Garfield","meows":false,"n":"Garfield"},"#,
            r#"{"__typename":"Dog","name":"Odie","barks":true,"n":"Odie"}],"#,
            r#""friends":[{"__typename":"Dog","name":"Odie","barks":true,"b":true}]}}"#
        )
    );
    let r = run(&s, "{ unresolvable { __typename } wrong { __typename } unknown { __typename } }").await;
    assert_eq!(
        errors(&r),
        [
            "Abstract type Pet must resolve to an Object type at runtime for field Query.unresolvable with value \
             \"map[a:1]\", received \"<nil>\". @1:3/unresolvable",
            "Runtime Object type \"Person\" is not a possible type for \"Pet\". @1:31/wrong",
            "Runtime Object type \"Ghost\" is not a possible type for \"Pet\". @1:52/unknown",
        ]
    );
    let r = run(&s, "{ panics { __typename } untyped { __typename } }").await;
    assert_eq!(
        errors(&r),
        [
            "field panics: internal error @1:3/panics",
            "Abstract type Untyped must resolve to an Object type at runtime for field Query.untyped with value \
             \"map[kind:Person]\", received \"<nil>\". @1:25/untyped",
        ]
    );
}

#[tokio::test]
async fn enums_serialize_to_names() {
    let s = schema(vec![
        object("Query", vec![("c", field("[Color]", |_| Resolved::ok(json("[0,1,2,\"RED\"]"))))]),
        enumeration("Color", vec![("RED", 0.into()), ("GREEN", 1.into())]),
    ]);
    assert_eq!(run_json(&s, "{ c }").await, r#"{"data":{"c":["RED","GREEN",null,null]}}"#);
}

// Waves.

/// Collects keys while a wave's resolvers run; the first future of the wave
/// to be polled takes the batch.
#[derive(Default)]
struct Batches {
    pending: Mutex<BTreeSet<i64>>,
    log: Mutex<Vec<Vec<i64>>>,
}

fn load(b: &Arc<Batches>, key: i64, v: impl Into<Value>) -> Resolved {
    b.pending.lock().insert(key);
    let (b, v) = (b.clone(), v.into());
    Resolved::defer(async move {
        let batch: Vec<i64> = std::mem::take(&mut *b.pending.lock()).into_iter().collect();
        if !batch.is_empty() {
            b.log.lock().push(batch);
        }
        tokio::task::yield_now().await;
        Ok(v)
    })
}

#[tokio::test]
async fn siblings_of_all_root_fields_share_one_batch() {
    let b: Arc<Batches> = Default::default();
    let list = |keys: std::ops::Range<i64>, delay: u64| {
        field("[T]", move |_| {
            let keys = keys.clone();
            Resolved::defer(async move {
                tokio::time::sleep(Duration::from_millis(delay)).await;
                Ok(keys.map(Value::Int).collect::<Vec<_>>().into())
            })
        })
    };
    let (b1, b2) = (b.clone(), b.clone());
    let s = schema(vec![
        object(
            "Query",
            vec![
                ("slow", list(0..3, 20)),
                ("fast", list(3..5, 0)),
                ("ready", { field("[T]", |_| Resolved::ok(vec![Value::Int(9)])) }),
            ],
        ),
        object(
            "T",
            vec![
                (
                    "rel",
                    field("T", move |p| {
                        let n = p.source.as_i64().unwrap();
                        load(&b1, n, n + 10)
                    }),
                ),
                (
                    "other",
                    field("T", move |p| {
                        let n = p.source.as_i64().unwrap();
                        load(&b2, n + 100, n + 20)
                    }),
                ),
                ("n", field("Int", |p| Resolved::ok(p.source.clone()))),
            ],
        ),
    ]);
    let r = run(&s, "{ slow { rel { rel { n } } } fast { rel { n rel { n } } other { rel { n } } } }").await;
    assert!(r.errors.is_empty());
    assert_eq!(*b.log.lock(), [vec![0, 1, 2, 3, 4, 103, 104], vec![10, 11, 12, 13, 14, 23, 24]]);
    b.log.lock().clear();
    // What is ready already joins the first wave.
    run(&s, "{ fast { rel { n } } ready { rel { n } } }").await;
    assert_eq!(*b.log.lock(), [vec![9], vec![3, 4]]);
}

/// Counts how many of its futures run at once.
#[derive(Default)]
struct Gauge {
    now: AtomicUsize,
    max: AtomicUsize,
}

impl Gauge {
    fn enter(&self) {
        self.max.fetch_max(self.now.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
    }
    fn leave(&self) {
        self.now.fetch_sub(1, Ordering::SeqCst);
    }
}

#[tokio::test]
async fn root_fields_are_bounded_and_start_in_order() {
    for (parallelism, want) in [(1, 1), (3, 3), (100, 40)] {
        let gauge: Arc<Gauge> = Default::default();
        let order: Arc<Mutex<Vec<i64>>> = Default::default();
        let s = {
            let (gauge, order) = (gauge.clone(), order.clone());
            let f = field("Int", move |p| {
                let (gauge, order) = (gauge.clone(), order.clone());
                let n = p.args.get("n").and_then(Value::as_i64).unwrap();
                Resolved::defer(async move {
                    order.lock().push(n);
                    gauge.enter();
                    tokio::time::sleep(Duration::from_millis(1)).await;
                    gauge.leave();
                    Ok(n.into())
                })
            });
            schema(vec![object("Query", vec![("f", f.arg("n", input("Int")))])])
        };
        let q: String = (0..40).map(|i| format!("f{i}: f(n: {i}) ")).collect();
        let mut p = params(&s, &format!("{{ {q} }}"));
        p.context = ExecContext::builder().parallelism(parallelism).build();
        let r = execute(p).await;
        assert!(r.errors.is_empty());
        assert_eq!(*order.lock(), (0..40).collect::<Vec<_>>());
        assert_eq!(gauge.max.load(Ordering::SeqCst), want);
    }
}

#[tokio::test]
async fn deeper_waves_run_concurrently() {
    // Each of the two waits for the other: only concurrent polling ends this.
    let (a, b) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let meet = |mine: &Arc<Notify>, theirs: &Arc<Notify>| {
        let (mine, theirs) = (mine.clone(), theirs.clone());
        field("Int", move |p| {
            let (mine, theirs, ctx) = (mine.clone(), theirs.clone(), p.ctx.clone());
            Resolved::defer(async move {
                mine.notify_one();
                theirs.notified().await;
                // Root permits are free again, even with a parallelism of 1.
                let _permit = ctx.io_permit().await;
                Ok(1.into())
            })
        })
    };
    let s = schema(vec![
        object("Query", vec![("t", field("T", |_| Resolved::defer(async { Ok(true.into()) })))]),
        object("T", vec![("a", meet(&a, &b)), ("b", meet(&b, &a))]),
    ]);
    let mut p = params(&s, "{ t { a b } }");
    p.context = ExecContext::builder().build();
    let r = tokio::time::timeout(Duration::from_secs(5), execute(p)).await.unwrap();
    assert_eq!(body(&r), r#"{"data":{"t":{"a":1,"b":1}}}"#);
}

#[tokio::test]
async fn panics_become_field_errors() {
    fn panicking(_: &Value) -> Option<Value> {
        panic!("cannot serialize")
    }
    let scalar = ScalarDef {
        name: "Odd".into(),
        description: None,
        serialize: panicking,
        parse_value: panicking,
        parse_literal: |_| None,
    };
    let s = schema(vec![
        object(
            "Query",
            vec![
                ("sync", field("Int", |_| panic!("static"))),
                ("future", field("Int", |_| Resolved::defer(async { panic!("formatted {}", 1) }))),
                ("other", field("Int", |_| std::panic::panic_any(5))),
                ("odd", field("Odd", |_| Resolved::ok(1))),
                ("strict", field("T", |_| Resolved::ok(1))),
                ("fine", field("Int", |_| Resolved::ok(1))),
            ],
        ),
        object("T", vec![("sync", field("Int!", |_| panic!("strict")))]),
        TypeDef::Scalar(Arc::new(scalar)),
    ]);
    let log = Log::default();
    let r = {
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt().with_ansi(false).with_writer(move || writer.clone()).finish();
        let _logging = tracing::subscriber::set_default(subscriber);
        run(&s, "{ sync future other odd strict { sync } fine }").await
    };
    assert_eq!(
        to_json(&r.data_value()),
        r#"{"fine":1,"future":null,"odd":null,"other":null,"strict":null,"sync":null}"#
    );
    assert_eq!(
        errors(&r),
        [
            "field sync: internal error @1:3/sync",
            "field other: internal error @1:15/other",
            "field odd: internal error @1:21/odd",
            "field sync: internal error @1:34/strict/sync",
            "field future: internal error @1:8/future",
        ]
    );
    // What happened is for the log only.
    let log = String::from_utf8(log.0.lock().clone()).unwrap();
    for what in ["static", "formatted 1", "An unknown error occurred.", "cannot serialize", "strict"] {
        assert!(log.contains(&format!("panic=\"{what}\"")), "{what}: {log}");
    }
    assert_eq!(log.matches("resolver panicked").count(), 5);
}

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Log {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// `next` leads to a countdown; the recursive fragment (which validation
/// would reject) follows it for as long as there is data.
async fn countdown(depth: i64, deferred: bool) -> Response {
    let next = move |t: &str| {
        field(t, move |p| {
            let v = match p.source.as_i64() {
                None => Value::Int(depth),
                Some(0) => Value::Null,
                Some(n) => Value::Int(n - 1),
            };
            hand_back(deferred, Ok(v))
        })
    };
    let s = schema(vec![
        object("Query", vec![("next", next("T"))]),
        object("T", vec![("next", next("T")), ("strict", next("T!"))]),
    ]);
    let field = if depth % 2 == 0 { "next" } else { "strict" };
    run(&s, &format!("{{ next {{ ...F }} }} fragment F on T {{ {field} {{ ...F }} }}")).await
}

#[tokio::test]
async fn very_deep_results_do_not_overflow_the_stack() {
    for deferred in [false, true] {
        let mut r = countdown(10_000, deferred).await;
        assert!(r.errors.is_empty());
        assert_eq!(body(&r).matches("next").count(), 10_002);
        assert!(body(&r).contains(r#"{"next":null}}}"#));
        drop(r.take_data());
        assert_eq!(body(&r), r#"{"data":null}"#);

        // A null at the bottom takes everything with it.
        let r = countdown(9_999, deferred).await;
        assert_eq!(body(&r).split_once(",\"errors\"").unwrap().0, r#"{"data":{"next":null}"#);
        assert_eq!(r.errors.len(), 1);
        assert_eq!(r.errors[0].path.as_ref().map(Vec::len), Some(10_001));
    }
}

#[tokio::test]
async fn large_results_yield_to_other_tasks() {
    let n = i64::from(YIELD_EVERY) * 2;
    let s = schema(vec![
        object("Query", vec![("l", field("[T]", move |_| Resolved::ok((0..n).map(Value::Int).collect::<Vec<_>>())))]),
        object("T", vec![("n", field("Int", |p| Resolved::ok(p.source.clone())))]),
    ]);
    let ticks = Arc::new(AtomicUsize::new(0));
    let other = tokio::spawn({
        let ticks = ticks.clone();
        async move {
            loop {
                ticks.fetch_add(1, Ordering::Relaxed);
                tokio::task::yield_now().await;
            }
        }
    });
    let r = run(&s, "{ l { n } }").await;
    other.abort();
    assert!(ticks.load(Ordering::Relaxed) >= 2);
    let v = r.data_value();
    let l = v.key("l").as_list().unwrap();
    assert_eq!(l.len(), n as usize);
    assert_eq!(l[n as usize - 1].key("n"), &Value::Int(n - 1));
}

#[tokio::test]
async fn data_can_be_taken_or_cleared() {
    let s = data_types();
    let mut r = run(&s, "{ a }").await;
    assert!(r.has_data());
    let data = r.take_data().unwrap();
    assert!(!r.has_data() && r.data_value().is_null());
    let mut out = Vec::new();
    data.write_json(&mut out);
    assert_eq!(out, br#"{"a":"Apple"}"#);
    let mut r = run(&s, "{ a }").await;
    r.clear_data();
    r.errors.push(GqlError::new("too large"));
    assert_eq!(body(&r), r#"{"data":null,"errors":[{"message":"too large","locations":[]}]}"#);
}

/// Without resolve_type, each possible object's is_type_of decides
/// (graphql-go's default type resolver); none matching is the usual error.
#[tokio::test]
async fn abstract_types_fall_back_to_is_type_of() {
    let with_check = |t: TypeDef, check: crate::types::IsTypeOfFn| match t {
        TypeDef::Object(o) => TypeDef::Object(ObjectDef { is_type_of: Some(check), ..o }),
        t => t,
    };
    let s = schema(vec![
        object(
            "Query",
            vec![
                (
                    "pets",
                    field("[Pet]", |_| {
                        Resolved::ok(json(r#"[{"name":"Odie","barks":true},{"name":"Tom","meows":true}]"#))
                    }),
                ),
                ("odd", field("Pet", |_| Resolved::ok(json(r#"{"name":"Nemo"}"#)))),
            ],
        ),
        TypeDef::Union(UnionDef {
            name: "Pet".into(),
            description: None,
            types: vec!["Dog".into(), "Cat".into()],
            resolve_type: None,
        }),
        with_check(object("Dog", vec![("name", plain("String"))]), |v| v.key("barks").as_bool() == Some(true)),
        with_check(object("Cat", vec![("name", plain("String"))]), |v| v.key("meows").as_bool() == Some(true)),
    ]);
    let r = run(&s, "{ pets { __typename ... on Dog { name } ... on Cat { name } } }").await;
    assert_eq!(body(&r), r#"{"data":{"pets":[{"__typename":"Dog","name":"Odie"},{"__typename":"Cat","name":"Tom"}]}}"#);
    let r = run(&s, "{ odd { __typename } }").await;
    assert_eq!(
        errors(&r),
        ["Abstract type Pet must resolve to an Object type at runtime for field Query.odd with value \
          \"map[name:Nemo]\", received \"<nil>\". @1:3/odd"]
    );
}

/// A resolver can ask where its value goes (graphql-go's ResolveInfo.Path).
#[tokio::test]
async fn resolvers_see_their_path() {
    let path = || {
        field("String", |p| {
            let parts: Vec<String> = p
                .info
                .path()
                .iter()
                .map(|s| match s {
                    crate::PathSegment::Key(k) => k.to_string(),
                    crate::PathSegment::Index(i) => i.to_string(),
                })
                .collect();
            Resolved::ok(parts.join("."))
        })
    };
    let s = schema(vec![
        object("Query", vec![("items", field("[Item]", |_| Resolved::ok(json("[{},{}]")))), ("here", path())]),
        object("Item", vec![("at", path())]),
    ]);
    let r = run(&s, "{ here items { at } x: items { y: at } }").await;
    assert_eq!(
        body(&r),
        r#"{"data":{"here":"here","items":[{"at":"items.0.at"},{"at":"items.1.at"}],"x":[{"y":"x.0.y"},{"y":"x.1.y"}]}}"#
    );
}
