//! The shape of the mutation surface: unique-key lookups and point
//! mutations, the mutation response types, and the build checks of write
//! permissions.

use std::sync::Arc;

use gqlgate_catalog::{Catalog, Column, Table, UniqueKey};
use gqlgate_graphql::{
    FieldDef, InputObjectDef, InputValueDef, ObjectDef, Resolved, Resolver, Schema, TypeDef, TypeRef, Value,
};

use super::assert_err;
use crate::hooks::{CustomField, Hooks, Operation};
use crate::testutil::{Gate, col, config, field, field_names, has_query};

fn table_mut<'a>(c: &'a mut Catalog, name: &str) -> &'a mut Table {
    Arc::make_mut(c.tables.get_mut(name).unwrap_or_else(|| panic!("no table {name}")))
}

/// The filter tests' blog with a unique key on users.email, a composite one
/// on posts (author_id, title), and comments keyed by a column named "pk".
fn unique_key_catalog() -> Catalog {
    let mut c = super::filter::blog();
    let uk = |name: &str, cols: &[&str]| -> Arc<UniqueKey> {
        UniqueKey { name: name.into(), columns: cols.iter().map(|c| (*c).into()).collect() }.into()
    };
    table_mut(&mut c, "users").unique_keys = vec![uk("uq_email", &["email"])];
    table_mut(&mut c, "posts").unique_keys = vec![uk("uq_author_title", &["author_id", "title"])];
    let comments = table_mut(&mut c, "comments");
    let pk = Arc::new(Column { ordinal: comments.columns.len(), ..col("pk", "bigint") });
    comments.columns.push(pk.clone());
    comments.column_map.insert("pk".into(), pk);
    comments.unique_keys = vec![uk("uq_pk", &["pk"])];
    c
}

/// The comments table without its primary key.
fn keyless_comments() -> Catalog {
    let mut c = unique_key_catalog();
    table_mut(&mut c, "comments").primary_key.clear();
    c
}

/// Builds role `r` with these table permissions (YAML flow entries) and
/// further top-level blocks.
async fn build(cat: Catalog, tables: &str, rest: &str, hooks: Hooks) -> Result<Gate, String> {
    let cfg = config(&format!("roles: {{r: {{tables: {{{tables}}}}}}}\n{rest}"));
    Gate::build(None, cat, cfg, hooks).await
}

async fn unique_role(tables: &str) -> Gate {
    build(unique_key_catalog(), tables, "", Hooks::default()).await.unwrap_or_else(|e| panic!("build: {e}"))
}

fn has_mutation(s: &Schema, name: &str) -> bool {
    field(s, "Mutation", name).is_some()
}

fn field_type(s: &Schema, ty: &str, name: &str) -> String {
    field(s, ty, name).unwrap_or_else(|| panic!("no field {ty}.{name}")).ty.to_string()
}

fn arg_names(s: &Schema, name: &str) -> Vec<String> {
    let f = field(s, "Query", name).unwrap_or_else(|| panic!("no query field {name}"));
    f.args.keys().map(|a| a.to_string()).collect()
}

const ALL: &str = r#""*": {select: true, insert: true, update: true, delete: true}"#;

#[tokio::test]
async fn unique_key_fields() {
    let g = unique_role(r#""*": {select: true, update: true, delete: true}"#).await;
    let s = g.schema("r");
    for f in ["users_by_email", "posts_by_author_id_and_title"] {
        assert!(has_query(s, f), "query field {f} missing");
    }
    for f in [
        "update_users_by_email",
        "delete_users_by_email",
        "update_posts_by_author_id_and_title",
        "delete_posts_by_author_id_and_title",
    ] {
        assert!(has_mutation(s, f), "mutation field {f} missing");
    }
    assert_eq!(arg_names(s, "posts_by_author_id_and_title"), ["author_id", "title"], "both key columns");
    // comments.pk would be comments_by_pk, which the primary-key lookup
    // already is: the unique-key field is left out, the PK one stays.
    assert_eq!(arg_names(s, "comments_by_pk"), ["id"]);

    // A key column the role cannot read, or may not compare with _eq, gives
    // no lookup (it would probe a hidden column).
    let g = unique_role(
        "users: {select: {allow: true, columns: [id, name]}, update: true, delete: true}, \
         posts: {select: {allow: true, filterable_columns: {id: true, author_id: true, title: [_ilike]}}, update: true}",
    )
    .await;
    let s = g.schema("r");
    for f in ["users_by_email", "posts_by_author_id_and_title"] {
        assert!(!has_query(s, f), "{f} must not exist when a key column is hidden or not _eq-filterable");
    }
    for f in ["update_users_by_email", "delete_users_by_email", "update_posts_by_author_id_and_title"] {
        assert!(!has_mutation(s, f), "{f} must not exist when a key column is hidden or not _eq-filterable");
    }

    // Select only: lookups, no point mutations.
    let g = unique_role(r#""*": {select: true}"#).await;
    let s = g.schema("r");
    assert!(has_query(s, "users_by_email"));
    assert!(!has_mutation(s, "update_users_by_email") && !has_mutation(s, "delete_users_by_email"));
}

/// A custom field that already uses a unique-key field's name keeps it (the
/// generated field is the newcomer); fixed generated names still refuse one.
#[tokio::test]
async fn custom_field_replaces_unique_key_field() {
    let custom = |name: &str| CustomField {
        name: name.into(),
        operation: Operation::Query,
        allowed_roles: vec![],
        field: FieldDef::new(TypeRef::named("String"), Resolver::new(|_| Resolved::ok("custom"))),
        types: vec![],
    };
    let hooks = |name| Hooks { fields: vec![custom(name)], ..Default::default() };
    let g = build(unique_key_catalog(), r#""*": {select: true}"#, "", hooks("users_by_email")).await;
    let g = g.unwrap_or_else(|e| panic!("build: {e}"));
    assert_eq!(field_type(g.schema("r"), "Query", "users_by_email"), "String");
    assert_eq!(g.data("r", "{ users_by_email }").await, r#"{"users_by_email":"custom"}"#);

    let built = build(unique_key_catalog(), r#""*": {select: true}"#, "", hooks("users_by_pk")).await;
    assert_err(
        "users_by_pk",
        built,
        r#"custom query field "users_by_pk" collides with a generated field for role "r""#,
    );
}

#[tokio::test]
async fn mutation_response_types() {
    let g =
        unique_role("posts: {select: true, insert: true, update: true, delete: true}, comments: {insert: true}").await;
    let s = g.schema("r");
    match s.get_type("mutation_response") {
        Some(TypeDef::Interface(i)) => assert!(i.fields.contains_key("affected_rows")),
        other => panic!("mutation_response must stay an interface, got {other:?}"),
    }
    assert_eq!(field_names(s, "posts_mutation_response"), "affected_rows returning");
    assert_eq!(field_type(s, "posts_mutation_response", "returning"), "[posts!]!");
    // Insert only: nothing to return through.
    assert_eq!(field_names(s, "comments_mutation_response"), "affected_rows");
    for f in ["insert_posts", "update_posts", "delete_posts"] {
        assert_eq!(field_type(s, "Mutation", f), "posts_mutation_response!", "{f}");
    }
    match s.get_type("posts_mutation_response") {
        Some(TypeDef::Object(o)) => assert!(o.interfaces.iter().any(|i| &**i == "mutation_response")),
        other => panic!("posts_mutation_response: {other:?}"),
    }
}

/// schema_gen.mutation_response: shared keeps the pre-returning shape: one
/// mutation_response object with affected_rows only, returned by every bulk
/// mutation.
#[tokio::test]
async fn mutation_response_shared() {
    let tables = "posts: {select: true, insert: true, update: true, delete: true}";
    let g = build(unique_key_catalog(), tables, "schema_gen: {mutation_response: shared}\n", Hooks::default()).await;
    let g = g.unwrap_or_else(|e| panic!("build: {e}"));
    let s = g.schema("r");
    assert!(matches!(s.get_type("mutation_response"), Some(TypeDef::Object(_))), "an object in shared mode");
    assert_eq!(field_names(s, "mutation_response"), "affected_rows");
    assert!(s.get_type("posts_mutation_response").is_none(), "no per-table response type in shared mode");
    for f in ["insert_posts", "update_posts", "delete_posts"] {
        assert_eq!(field_type(s, "Mutation", f), "mutation_response!", "{f}");
    }
    // The single-row fields are unaffected.
    assert_eq!(field_type(s, "Mutation", "update_posts_by_pk"), "posts");
}

/// A write check finds the written rows again by primary key.
#[tokio::test]
async fn write_check_needs_primary_key() {
    for op in ["insert", "update"] {
        let tables = format!(r#"comments: {{{op}: {{allow: true, check: "user_id = :jwt.sub"}}}}"#);
        let built = build(keyless_comments(), &tables, "", Hooks::default()).await;
        let want = format!(r#"table "comments": the {op} check needs a primary key to find the written rows"#);
        assert_err(op, built, &want);
    }
}

/// A legacy insert.filter (accepted and ignored by earlier versions) must not
/// stop a config from booting where it cannot be enforced: on a table without
/// a primary key it is dropped, elsewhere it is enforced as the check.
#[tokio::test]
async fn legacy_insert_filter_without_primary_key() {
    let tables = r#""*": {select: true, insert: {allow: true, filter: "1 = 1"}}"#;
    let g = build(keyless_comments(), tables, "", Hooks::default()).await;
    let g = g.unwrap_or_else(|e| panic!("a wildcard insert.filter with a PK-less table must still build: {e}"));
    let s = g.schema("r");
    assert!(has_mutation(s, "insert_comments") && has_mutation(s, "insert_posts"));
    let check = |t: &str| g.table("r", t).access.insert.as_ref().expect("insert access").check.is_some();
    assert!(!check("comments"), "the legacy filter must not be enforced on the PK-less table");
    assert!(check("posts"), "the legacy filter must still be enforced on a table with a primary key");
}

/// A custom field whose own type is already named `<t>_mutation_response`
/// keeps the name; the generated type takes the next free numbered one.
#[tokio::test]
async fn mutation_response_avoids_custom_types() {
    let mut out = ObjectDef { name: "posts_mutation_response".into(), ..Default::default() };
    out.fields.insert("ok".into(), FieldDef::key(TypeRef::named("Boolean"), "ok"));
    let input = InputObjectDef {
        name: "users_mutation_response".into(),
        description: None,
        fields: [("x".into(), InputValueDef::new(TypeRef::named("String")))].into_iter().collect(),
        ..Default::default()
    };
    let ok = Value::map([("ok".into(), Value::from(true))].into());
    let mut publish = FieldDef::new(
        TypeRef::named("posts_mutation_response").non_null(),
        Resolver::new(move |_| Resolved::ok(ok.clone())),
    );
    publish.args.insert("in".into(), InputValueDef::new(TypeRef::named("users_mutation_response")));
    let hooks = Hooks {
        fields: vec![CustomField {
            name: "publish".into(),
            operation: Operation::Mutation,
            allowed_roles: vec![],
            field: publish,
            types: vec![TypeDef::Object(out), TypeDef::InputObject(input)],
        }],
        ..Default::default()
    };
    let g = build(unique_key_catalog(), ALL, "", hooks).await;
    let g = g.unwrap_or_else(|e| panic!("a custom type named like a mutation response must not break the build: {e}"));
    let s = g.schema("r");
    assert_eq!(field_type(s, "Mutation", "insert_posts"), "posts_mutation_response_1!");
    assert_eq!(field_type(s, "Mutation", "insert_users"), "users_mutation_response_1!");
    assert_eq!(field_type(s, "Mutation", "publish"), "posts_mutation_response!", "the custom field keeps its type");
    assert_eq!(field_type(s, "Mutation", "insert_comments"), "comments_mutation_response!", "unaffected tables");
}
