//! Object fields and typed JSON columns against TiDB, plus their build checks.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use futures::FutureExt;
use gqlgate_catalog::{Catalog, Table};
use gqlgate_db::Db;
use gqlgate_graphql::{Args, FieldError, InputValueDef, PathSegment, Response, TypeRef, Value};
use parking_lot::Mutex;

use super::{ADMIN, assert_err, blog, blog_yaml};
use crate::hooks::{Hooks, ObjectField, ObjectFieldParams, ObjectFieldResolver};
use crate::objectfield::validate_object_fields;
use crate::testutil::{Gate, catalog, col, config, field, gate_on, input_field, messages, nullable, pk, with_db};

const ROLES: &str = "
roles:
  full: {tables: {people: {select: true}}}
  limited: {tables: {people: {select: {allow: true, columns: [id]}}}}
";

const PEOPLE: &[&str] = &[
    "CREATE TABLE people (id BIGINT PRIMARY KEY, email VARCHAR(100), profile JSON, contacts JSON)",
    r#"INSERT INTO people VALUES
        (1, 'ada@example.com',
         '{"name": "Ada", "age": 36, "zip-code": "N1", "tags": ["math", "poetry"],
           "address": {"city": "London", "parent": {"city": "UK"}}, "extra": {"any": [1, 2]}}',
         '[{"city": "Paris"}, null, {"city": "Turin"}]'),
        (2, 'bad@example.com', '{"name": 7, "age": 1.5, "tags": ["x", 3], "address": "nowhere"}',
         '{"city": "not a list"}'),
        (3, 'none@example.com', '[1, 2]', '[{"city": "A"}, "oops", {"city": "B"}]')"#,
];

/// The same table without a database.
fn people() -> Catalog {
    let columns = vec![
        pk("id", "bigint"),
        nullable(col("email", "varchar(100)")),
        nullable(col("profile", "json")),
        nullable(col("contacts", "json")),
    ];
    catalog(vec![Table::new("people", false, columns)])
}

fn object_field(table: &str, name: &str, requires: &[&str], resolver: ObjectFieldResolver) -> ObjectField {
    ObjectField {
        table: table.into(),
        name: name.into(),
        allowed_roles: vec![],
        requires: requires.iter().map(|s| s.to_string()).collect(),
        ty: TypeRef::named("String"),
        args: Args::new(),
        description: String::new(),
        deprecation_reason: String::new(),
        types: vec![],
        resolver,
    }
}

fn row(f: impl Fn(ObjectFieldParams) -> Result<Value, FieldError> + Send + Sync + 'static) -> ObjectFieldResolver {
    ObjectFieldResolver::Row(Arc::new(move |p| std::future::ready(f(p)).boxed()))
}

fn batch(
    f: impl Fn(Vec<ObjectFieldParams>) -> Result<Vec<Value>, FieldError> + Send + Sync + 'static,
) -> ObjectFieldResolver {
    ObjectFieldResolver::Batch(Arc::new(move |ps| std::future::ready(f(ps)).boxed()))
}

fn constant() -> ObjectFieldResolver {
    row(|_| Ok("x".into()))
}

fn allowed(mut f: ObjectField, role: &str) -> ObjectField {
    f.allowed_roles = vec![role.into()];
    f
}

async fn gate(db: &Db, schema: &str, yaml: &str, object_fields: Vec<ObjectField>) -> Gate {
    let hooks = Hooks { object_fields, ..Default::default() };
    gate_on(db, schema, yaml, hooks).await.unwrap_or_else(|e| panic!("build: {e}"))
}

#[tokio::test]
async fn object_fields() {
    with_db(PEOPLE, |db, schema| async move {
        let batches = Arc::new(Mutex::new(Vec::<usize>::new()));
        let seen = batches.clone();
        let mut greeting = object_field(
            "people",
            "greeting",
            &["email"],
            batch(move |ps| {
                seen.lock().push(ps.len());
                ps.iter()
                    .map(|p| {
                        // Exactly the required columns.
                        assert_eq!(p.row.shape().names().len(), 1);
                        let prefix = p.args.get("prefix").and_then(Value::as_str).unwrap_or_default();
                        let email = p.row.get("email").and_then(Value::as_str).unwrap_or_default();
                        let sub = p.claims.get("sub").and_then(Value::as_str).unwrap_or_default();
                        Ok(format!("{prefix}{email} as {} ({sub})", p.role).into())
                    })
                    .collect()
            }),
        );
        greeting.args.insert("prefix".into(), InputValueDef::new(TypeRef::named("String")));
        let id_label = object_field(
            "people",
            "id_label",
            &["id"],
            row(|p| Ok(format!("person-{}", p.row.get("id").and_then(Value::as_i64).unwrap_or_default()).into())),
        );
        let ghost = object_field("ghost_table", "nothing", &[], constant());
        let g = gate(&db, &schema, ROLES, vec![greeting, allowed(id_label, "limited"), ghost]).await;

        let query = r#"{ people_connection { nodes { id greeting(prefix: "hi ") g2: greeting } } }"#;
        let data = g.data("full", query).await;
        assert!(data.contains(r#""greeting":"hi ada@example.com as full (u-full)""#), "{data}");
        assert!(data.contains(r#""g2":"none@example.com as full (u-full)""#), "{data}");
        // One batch per distinct argument set, each covering every row.
        assert_eq!(*batches.lock(), [3, 3]);

        // limited cannot read email, so greeting is not in its schema;
        // id_label is only for limited.
        let r = g.run("limited", "{ people_connection { nodes { greeting } } }").await;
        assert!(messages(&r).contains(r#"Cannot query field "greeting""#), "{}", messages(&r));
        let r = g.run("full", "{ people_connection { nodes { id_label } } }").await;
        assert!(!r.errors.is_empty(), "full is not among id_label's roles");
        let data = g.data("limited", "{ people_connection { nodes { id id_label } } }").await;
        assert!(data.contains(r#""id_label":"person-2""#), "{data}");
        // The required column need not be selected.
        let data = g.data("limited", "{ people_by_pk(id: 3) { id_label } }").await;
        assert_eq!(data, r#"{"people_by_pk":{"id_label":"person-3"}}"#);
    })
    .await;
}

#[tokio::test]
async fn object_field_failures() {
    with_db(PEOPLE, |db, schema| async move {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let fields = vec![
            object_field("people", "short", &[], batch(|_| Ok(vec!["only one".into()]))),
            object_field("people", "crash", &[], batch(|_| panic!("hook bug"))),
            object_field("people", "fails", &["id"], row(|_| Err(FieldError::coded("nope", "refused")))),
            object_field(
                "people",
                "crash_row",
                &["id"],
                row(move |p| {
                    counter.fetch_add(1, Ordering::Relaxed);
                    assert_ne!(p.row.get("id").and_then(Value::as_i64), Some(2), "row bug");
                    Ok("fine".into())
                }),
            ),
        ];
        let g = gate(&db, &schema, ROLES, fields).await;
        let r = g.run("full", "{ people_connection { nodes { id short crash } } }").await;
        let msgs = messages(&r);
        assert!(msgs.contains("returned 1 results for 3 rows"), "{msgs}");
        assert!(msgs.contains("object field people.crash: internal error"), "{msgs}");
        assert!(!msgs.contains("hook bug"), "a panic's text stays in the log: {msgs}");
        // The rows themselves still resolve.
        assert_eq!(nodes(&r).len(), 3);

        let r = g.run("full", "{ people_connection { nodes { fails crash_row } } }").await;
        assert_eq!(r.errors.iter().filter(|e| e.code() == Some("nope")).count(), 3);
        assert!(messages(&r).contains("object field people.crash_row: internal error"));
        assert_eq!(nodes(&r)[2].key("crash_row"), &Value::from("fine"));
        assert_eq!(calls.load(Ordering::Relaxed), 3);
    })
    .await;
}

fn nodes(r: &Response) -> Vec<Value> {
    match r.data_value().key("people_connection").key("nodes") {
        Value::List(l) => l.to_vec(),
        other => panic!("no nodes: {other:?} ({})", messages(r)),
    }
}

#[tokio::test]
async fn object_field_build_errors() {
    let build = async |f: ObjectField| {
        Gate::build(None, people(), config(ROLES), Hooks { object_fields: vec![f], ..Default::default() }).await
    };
    assert_err(
        "column name",
        build(object_field("people", "email", &[], constant())).await,
        r#"collides with the field of column "email""#,
    );
    assert_err(
        "unknown column",
        build(object_field("people", "x", &["nope"], constant())).await,
        r#"requires column "nope""#,
    );
}

#[test]
fn object_field_registrations() {
    let cfg = config("roles: {r: {}}\n");
    let ok = || object_field("people", "x", &[], constant());
    for (fields, want) in [
        (vec![ok()], ""),
        (vec![object_field("people", "bad name", &[], constant())], "valid GraphQL Name"),
        (vec![object_field("", "x", &[], constant())], "needs a Table"),
        (vec![ObjectField { ty: TypeRef::named(""), ..ok() }], "Type is required"),
        (vec![allowed(ok(), "ghost")], r#"role "ghost""#),
        (vec![ok(), ok()], "registered twice"),
    ] {
        let got = validate_object_fields(&cfg, &fields);
        if want.is_empty() {
            assert_eq!(got, Ok(()));
        } else {
            assert_err(want, got, want);
        }
    }
}

/// When `<rel>_aggregate` is taken (here by a declared relationship of that
/// name) the nested aggregate is renamed, and a hook field may not take the
/// renamed field's name either.
#[tokio::test]
async fn renamed_nested_aggregate() {
    let tables = "
users:
  relationships:
    posts_aggregate: {type: array, target: events, mapping: {id: user_id}}
";
    let roles = format!(
        "{ADMIN}
  reader:
    tables:
      users: {{select: {{allow: true, columns: [id]}}}}
      posts: {{select: {{allow: true, columns: [id, title]}}}}
"
    );
    let yaml = blog_yaml(tables, &roles, "");
    let build = async |object_fields: Vec<ObjectField>| {
        Gate::build(None, blog(), config(&yaml), Hooks { object_fields, ..Default::default() }).await
    };
    let renamed = "posts_aggregate_by_author_id";
    let g = build(vec![]).await.expect("build");
    assert!(field(g.schema("admin"), "users", renamed).is_some());
    // reader cannot read events, so its posts_aggregate relationship is
    // absent and posts' aggregate keeps the plain name.
    assert!(field(g.schema("reader"), "users", "posts_aggregate").is_some());

    let users = |name: &str, role: &str| vec![allowed(object_field("users", name, &[], constant()), role)];
    let collides = "collides with the nested aggregate field";
    assert_err("renamed aggregate", build(users(renamed, "admin")).await, collides);
    assert_err("plain aggregate", build(users("posts_aggregate", "reader")).await, collides);
    // For reader the renamed name is free, so the field mounts there.
    let g = build(users(renamed, "reader")).await.expect("build");
    assert_eq!(field(g.schema("reader"), "users", renamed).map(|f| f.ty.to_string()).as_deref(), Some("String"));
}

// --- typed JSON columns ---------------------------------------------------------

const JSON_TYPES: &str = r#"
json_types:
  Profile:
    description: "A person's profile"
    fields:
      name: String
      age: {type: Int, description: "Years"}
      zip: {type: String, key: zip-code}
      tags: "[String]"
      address: Address
      extra: JSON
  Address:
    fields: {city: String, parent: Address}
"#;

fn typed(extra_types: &str, columns: &str) -> String {
    format!("{ROLES}{JSON_TYPES}{extra_types}\ntables: {{people: {{columns: {{{columns}}}}}}}\n")
}

const TYPED_COLUMNS: &str = r#"profile: {json_type: Profile}, contacts: {json_type: "[Address]"}"#;

#[tokio::test]
async fn typed_json_columns() {
    with_db(PEOPLE, |db, schema| async move {
        let g = gate(&db, &schema, &typed("", TYPED_COLUMNS), vec![]).await;
        let full = g.schema("full");
        assert!(full.get_type("Profile").is_some());
        assert_eq!(field(full, "people", "contacts").map(|f| f.ty.to_string()).as_deref(), Some("[Address]"));
        // Writes and filters keep the JSON scalar.
        assert_eq!(
            input_field(full, "people_bool_exp", "profile").map(|f| f.ty.to_string()).as_deref(),
            Some("JSON_comparison_exp")
        );

        let query = "{ people_connection { nodes {
            id profile { name age zip tags address { city parent { city } } extra } contacts { city } } } }";
        let r = g.run("full", query).await;
        let data = r.data_value();
        let got = nodes(&r).iter().map(gqlgate_graphql::exec::to_json_string).collect::<Vec<_>>();
        assert_eq!(got.len(), 3, "{data:?}");
        // Keys sorted. A value of the wrong kind is null with an error, and
        // the rest of the row intact; inside a list only the mismatched
        // element is null.
        assert_eq!(
            got[0],
            concat!(
                r#"{"contacts":[{"city":"Paris"},null,{"city":"Turin"}],"id":1,"#,
                r#""profile":{"address":{"city":"London","parent":{"city":"UK"}},"age":36,"#,
                r#""extra":{"any":[1,2]},"name":"Ada","tags":["math","poetry"],"zip":"N1"}}"#
            )
            .replace(r#""id":1"#, &format!(r#""id":{}"#, id_json(&nodes(&r)[0]))),
        );
        let second = &nodes(&r)[1];
        for f in ["name", "age", "address"] {
            assert!(second.key("profile").key(f).is_null(), "row 2 profile.{f}");
        }
        assert_eq!(gqlgate_graphql::exec::to_json_string(second.key("profile").key("tags")), r#"["x",null]"#);
        assert!(second.key("contacts").is_null() && !second.key("id").is_null());
        let third = &nodes(&r)[2];
        assert!(third.key("profile").is_null());
        assert_eq!(
            gqlgate_graphql::exec::to_json_string(third.key("contacts")),
            r#"[{"city":"A"},null,{"city":"B"}]"#
        );

        let mut got: Vec<&str> = r.errors.iter().map(|e| e.message.as_str()).collect();
        got.sort_unstable();
        let mut want = [
            "Profile.name: the stored JSON holds a number where a String is declared",
            "Profile.age: the stored JSON holds a fractional number where an Int is declared",
            "Profile.tags[1]: the stored JSON holds a number where a String is declared",
            "Profile.address: the stored JSON holds a string where an object Address is declared",
            "people.contacts: the stored JSON holds an object where a list [Address] is declared",
            "people.profile: the stored JSON holds an array where an object Profile is declared",
            "people.contacts[1]: the stored JSON holds a string where an object Address is declared",
        ];
        want.sort_unstable();
        assert_eq!(got, want);
        // An element's error carries the element's path.
        let paths: Vec<String> = r.errors.iter().map(|e| path(e.path.as_deref().unwrap_or_default())).collect();
        for p in ["people_connection.nodes.2.contacts.1", "people_connection.nodes.1.profile.tags.1"] {
            assert!(paths.iter().any(|got| got == p), "no error at {p}: {paths:?}");
        }

        // limited cannot read profile, so neither the field nor the declared
        // types exist in its schema.
        let limited = g.schema("limited");
        assert!(limited.get_type("Profile").is_none() && limited.get_type("Address").is_none());
        for query in [
            "{ people_connection { nodes { profile { name } } } }",
            "{ people_connection(where: {profile: {_is_null: false}}) { nodes { id } } }",
        ] {
            assert!(!g.run("limited", query).await.errors.is_empty(), "{query}");
        }
    })
    .await;
}

fn id_json(node: &Value) -> String {
    gqlgate_graphql::exec::to_json_string(node.key("id"))
}

fn path(p: &[PathSegment]) -> String {
    p.iter()
        .map(|s| match s {
            PathSegment::Key(k) => k.to_string(),
            PathSegment::Index(i) => i.to_string(),
        })
        .collect::<Vec<_>>()
        .join(".")
}

#[tokio::test]
async fn typed_json_build_errors() {
    let varchar = typed("", "email: {json_type: Profile}");
    assert_err("varchar", Gate::offline(people(), &varchar).await, "json_type needs a JSON column");
    let clash = typed("  people_connection: {fields: {a: Int}}\n", TYPED_COLUMNS);
    assert_err("name of a generated type", Gate::offline(people(), &clash).await, "people_connection");
    // Without json_type the column stays the JSON scalar.
    let g = Gate::offline(people(), ROLES).await.expect("build");
    assert_eq!(field(g.schema("full"), "people", "profile").map(|f| f.ty.to_string()).as_deref(), Some("JSON"));
}
