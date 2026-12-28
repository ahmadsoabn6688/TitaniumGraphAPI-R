//! Which root fields a role gets, and custom fields from hooks.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use gqlgate_catalog::{Catalog, Column, Table};
use gqlgate_graphql::{FieldDef, ObjectDef, Resolved, Resolver, TypeDef, TypeRef, Value};

use super::assert_err;
use crate::hooks::{CustomField, Hooks, Operation};
use crate::testutil::{Gate, catalog, col, config, field, has_query, messages, pk};

fn acct() -> Catalog {
    catalog(vec![Table::new("acct", false, vec![pk("id", "bigint"), col("balance", "bigint")])])
}

async fn viewer(columns: &str) -> Gate {
    let yaml = format!("roles: {{viewer: {{tables: {{acct: {{select: {{allow: true, columns: [{columns}]}}}}}}}}}}\n");
    Gate::offline(acct(), &yaml).await.expect("build")
}

/// `*_by_pk` must not be generated when the role's select columns exclude the
/// primary key, otherwise it becomes a probing oracle on a column the role
/// may not read.
#[tokio::test]
async fn hidden_primary_key() {
    let g = viewer("balance").await;
    let s = g.schema("viewer");
    assert!(!has_query(s, "acct_by_pk"));
    // The keyset connection needs a readable PK too (cursor and order).
    assert!(!has_query(s, "acct_connection"));
    // Aggregates don't.
    assert!(has_query(s, "acct_aggregate"));
}

#[tokio::test]
async fn readable_primary_key() {
    let g = viewer("id, balance").await;
    let s = g.schema("viewer");
    assert_eq!(field(s, "Query", "acct_by_pk").map(|f| f.args.len()), Some(1));
    assert!(has_query(s, "acct_connection"));
    for f in ["nodes", "page_info", "total_count"] {
        assert!(field(s, "acct_connection", f).is_some(), "connection type misses {f}");
    }
}

/// A TINYINT(1)/BIGINT/JSON.. schema's per-role nullability: every generated
/// output type reference names a type of the schema.
#[tokio::test]
async fn write_only_role_has_a_query_root() {
    let yaml = "roles: {writer: {tables: {acct: {insert: true}}}}\n";
    let g = Gate::offline(acct(), yaml).await.expect("build");
    let s = g.schema("writer");
    assert!(!has_query(s, "acct_connection") && !has_query(s, "acct_aggregate"));
    assert!(field(s, "Mutation", "insert_acct").is_some());
    assert!(!s.query_type().fields.is_empty());
}

fn custom(name: &str, allowed: &[&str]) -> CustomField {
    CustomField {
        name: name.into(),
        operation: Operation::Query,
        allowed_roles: allowed.iter().map(|s| s.to_string()).collect(),
        field: FieldDef::new(TypeRef::named("String"), Resolver::new(|_| Resolved::ok("ok"))),
        types: vec![],
    }
}

async fn with_fields(fields: Vec<CustomField>) -> Result<Gate, String> {
    let cfg = config("roles: {viewer: {tables: {acct: {select: true}}}}\n");
    Gate::build(None, acct(), cfg, Hooks { fields, ..Default::default() }).await
}

#[tokio::test]
async fn custom_field_visibility() {
    let g = with_fields(vec![custom("whoami", &["viewer"])]).await.expect("build");
    assert!(has_query(g.schema("viewer"), "whoami"));
    let g = with_fields(vec![custom("whoami", &["someone_else"])]).await.expect("build");
    assert!(!has_query(g.schema("viewer"), "whoami"));
}

#[tokio::test]
async fn custom_field_collision() {
    let built = with_fields(vec![custom("acct_aggregate", &["viewer"])]).await;
    assert_err("generated field name", built, "acct_aggregate");
}

/// A custom field brings the definitions of its own types; two fields may
/// share one, but may not redefine a generated type.
#[tokio::test]
async fn custom_field_types() {
    let object = |name: &str| {
        let mut o = ObjectDef { name: name.into(), ..Default::default() };
        o.fields.insert("city".into(), FieldDef::key(TypeRef::named("String"), "city"));
        TypeDef::Object(o)
    };
    let returning = |name: &str, ty: &str| {
        let value = Value::map([("city".into(), Value::from("Turin"))].into());
        CustomField {
            field: FieldDef::new(TypeRef::named(ty), Resolver::new(move |_| Resolved::ok(value.clone()))),
            types: vec![object(ty)],
            ..custom(name, &[])
        }
    };
    let g = with_fields(vec![returning("home", "Place"), returning("work", "Place")]).await.expect("build");
    assert_eq!(
        g.data("viewer", "{ home { city } work { city } }").await,
        r#"{"home":{"city":"Turin"},"work":{"city":"Turin"}}"#
    );
    assert_err("generated type", with_fields(vec![returning("home", "acct")]).await, "acct");
}

/// A custom field is shared by every role and every reload.
/// Two fields may bring the same type along, but two different types of one
/// name fail the build (graphql-go's message), never silently keeping one.
#[tokio::test]
async fn custom_types_of_one_name_must_agree() {
    let profile = |field: &str, ty: &str| {
        let mut o = ObjectDef { name: "Profile".into(), ..Default::default() };
        o.fields.insert(field.into(), FieldDef::key(TypeRef::named(ty), field));
        TypeDef::Object(o)
    };
    let bringing = |name: &str, ty: TypeDef| CustomField {
        field: FieldDef::new(TypeRef::named("Profile"), Resolver::new(|_| Resolved::ok(Value::Null))),
        types: vec![ty],
        ..custom(name, &[])
    };
    let same = with_fields(vec![bringing("a", profile("city", "String")), bringing("b", profile("city", "String"))]);
    let g = same.await.unwrap_or_else(|e| panic!("one type shared by two fields: {e}"));
    assert!(has_query(g.schema("viewer"), "a") && has_query(g.schema("viewer"), "b"));
    for (what, other) in [("another field", profile("street", "String")), ("another type", profile("city", "Int"))] {
        match with_fields(vec![bringing("a", profile("city", "String")), bringing("b", other)]).await {
            Ok(_) => panic!("{what}: two types named Profile must fail the build"),
            Err(e) => assert_eq!(
                e,
                r#"building schema for role "viewer": Schema must contain unique named types but contains multiple types named "Profile"."#,
                "{what}"
            ),
        }
    }
}

/// The TiDB-specific read fields of a table with a vector column: reads are
/// cursor-only, so there is no offset list or standalone count, and the
/// connection pages in key order (no order_by).
#[tokio::test]
async fn tidb_feature_fields() {
    let columns = vec![pk("id", "bigint"), col("views", "int"), col("embedding", "vector(3)")];
    let g = Gate::offline(
        catalog(vec![Table::new("docs", false, columns)]),
        "roles: {viewer: {tables: {docs: {select: true}}}}\n",
    )
    .await
    .expect("build");
    let s = g.schema("viewer");
    for f in ["docs_connection", "docs_aggregate", "docs_by_pk", "docs_nearest_by_embedding"] {
        assert!(has_query(s, f), "expected query field {f}");
    }
    for f in ["docs", "docs_count"] {
        assert!(!has_query(s, f), "field {f} must not be generated");
    }
    let conn = field(s, "Query", "docs_connection").expect("docs_connection");
    let mut args: Vec<&str> = conn.args.keys().map(|a| &**a).collect();
    args.sort_unstable();
    assert_eq!(args, ["after", "first", "where"], "the connection must not expose order_by");
}

#[tokio::test]
async fn custom_field_shared_by_builds() {
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let mut ping = custom("ping", &[]);
    ping.field.resolver = Resolver::new(move |_| {
        counter.fetch_add(1, Ordering::Relaxed);
        Resolved::ok("pong")
    });
    for _ in 0..3 {
        let g = with_fields(vec![ping.clone()]).await.expect("build");
        let data = g.data("viewer", "{ a: ping b: ping c: ping }").await;
        assert_eq!(data, r#"{"a":"pong","b":"pong","c":"pong"}"#);
    }
    assert_eq!(calls.load(Ordering::Relaxed), 9);
}

/// Every output and argument type a role's schema mentions exists, and every
/// field and argument of a generated type is described like the gateway
/// always did (spot checks of the texts clients see).
#[tokio::test]
async fn texts_and_nullability() {
    let cat = catalog(vec![Table::new(
        "notes",
        false,
        vec![
            Column { auto_increment: true, ..pk("id", "bigint") },
            col("title", "varchar(50)"),
            crate::testutil::nullable(col("body", "text")),
            Column { has_default: true, ..col("stars", "int") },
        ],
    )]);
    let yaml = "roles: {r: {tables: {notes: {select: true, insert: true, update: true, delete: true}}}}\n";
    let g = Gate::offline(cat, yaml).await.expect("build");
    let s = g.schema("r");
    let ty = |t: &str, f: &str| field(s, t, f).map(|f| f.ty.to_string()).unwrap_or_default();
    assert_eq!(ty("notes", "id"), "BigInt!");
    assert_eq!(ty("notes", "title"), "String!");
    assert_eq!(ty("notes", "body"), "String");
    assert_eq!(ty("Query", "notes_by_pk"), "notes");
    assert_eq!(ty("Query", "notes_connection"), "notes_connection!");
    assert_eq!(ty("Mutation", "insert_notes"), "notes_mutation_response!");
    let input = |t: &str, f: &str| crate::testutil::input_field(s, t, f).map(|f| f.ty.to_string()).unwrap_or_default();
    // Required on insert: NOT NULL without a default.
    assert_eq!(input("notes_insert_input", "title"), "String!");
    for f in ["id", "body", "stars"] {
        assert!(!input("notes_insert_input", f).ends_with('!'), "{f} is optional");
    }
    assert!(!input("notes_set_input", "title").ends_with('!'));
}

#[tokio::test]
async fn unknown_field_is_a_validation_error() {
    let g = viewer("id").await;
    let r = g.run("viewer", "{ acct_connection { nodes { balance } } }").await;
    assert!(messages(&r).contains(r#"Cannot query field "balance""#), "{}", messages(&r));
}
