//! The `tables:` block: names, docs, keys and declared relationships.

use gqlgate_catalog::Column;

use super::{ADMIN, assert_err, blog_gate, try_blog};
use crate::model::{join_mismatch, keyable_column};
use crate::testutil::{Gate, col, field, has_query, input_field};

fn docs(g: &Gate, ty: &str, name: &str) -> (String, String) {
    let f = field(g.schema("admin"), ty, name).unwrap_or_else(|| panic!("{ty}.{name} missing"));
    (f.description.clone().unwrap_or_default(), f.deprecation_reason.clone().unwrap_or_default())
}

fn type_description(g: &Gate, name: &str) -> String {
    match g.schema("admin").get_type(name) {
        Some(gqlgate_graphql::TypeDef::Object(o)) => o.description.clone().unwrap_or_default(),
        other => panic!("type {name}: {other:?}"),
    }
}

#[tokio::test]
async fn defaults() {
    let g = blog_gate("", ADMIN).await;
    let s = g.schema("admin");
    for f in ["users_by_pk", "users_connection", "users_aggregate", "posts_by_pk", "users_by_email"] {
        assert!(has_query(s, f), "default field {f} missing");
    }
    assert_eq!(docs(&g, "posts", "author").0, "Row of users referenced by author_id");
    assert_eq!(docs(&g, "users", "posts").0, "Rows of posts whose author_id reference this row");
    assert!(field(s, "users", "posts_aggregate").is_some());
    // A comment is only used with descriptions_from_comments.
    assert_eq!(type_description(&g, "posts"), "Row of table appdb.posts");
}

#[tokio::test]
async fn custom_names() {
    let tables = r#"
posts:
  type_name: Post
  description: "A blog post."
  root_fields:
    connection: allPosts
    by_pk: {name: post, description: "One post.", deprecated: "use allPosts"}
    insert_one: {name: createPost}
  columns:
    title: {name: headline, description: "The headline", deprecated: "use subject"}
  relationships:
    writer: {foreign_key: fk_posts_author, description: "Who wrote it", deprecated: "use author_id"}
users:
  columns:
    email: mail
  relationships:
    articles: {foreign_key: fk_posts_author}
"#;
    let g = blog_gate(tables, ADMIN).await;
    let s = g.schema("admin");
    for f in ["allPosts", "post", "posts_aggregate", "users_by_mail"] {
        assert!(has_query(s, f), "query field {f} missing");
    }
    for f in ["posts_connection", "posts_by_pk", "users_by_email"] {
        assert!(!has_query(s, f), "query field {f} should be renamed away");
    }
    let mutations = &s.mutation_type().expect("Mutation").fields;
    assert!(mutations.contains_key("createPost") && mutations.contains_key("insert_posts"));
    for t in [
        "Post",
        "Post_bool_exp",
        "Post_connection",
        "Post_aggregate_result",
        "Post_insert_input",
        "Post_mutation_response",
    ] {
        assert!(s.get_type(t).is_some(), "type {t} missing");
    }
    assert!(s.get_type("posts").is_none(), "type posts should be renamed to Post");
    assert_eq!(type_description(&g, "Post"), "A blog post.");
    assert_eq!(docs(&g, "Post", "headline"), ("The headline".into(), "use subject".into()));
    assert!(field(s, "Post", "title").is_none(), "the SQL column name is no field once renamed");
    assert_eq!(docs(&g, "Post", "writer"), ("Who wrote it".into(), "use author_id".into()));
    assert!(field(s, "Post", "author").is_none(), "a renamed FK relationship keeps no generated name");
    assert!(field(s, "users", "articles").is_some() && field(s, "users", "articles_aggregate").is_some());
    assert_eq!(docs(&g, "Query", "post"), ("One post.".into(), "use allPosts".into()));
    // The where input uses the GraphQL column names.
    assert!(input_field(s, "Post_bool_exp", "headline").is_some());
    assert!(input_field(s, "Post_bool_exp", "title").is_none());
    assert!(input_field(s, "Post_bool_exp", "writer").is_some());
}

#[tokio::test]
async fn custom_name_collisions() {
    for (name, tables, want) in [
        ("type name of another table", "posts:\n  type_name: users\n", "both map to GraphQL name"),
        // users_bool_exp vs users_bool_bool_exp: fine
        ("type derived name", "posts:\n  type_name: users_bool\n", ""),
        ("type clash with derived", "posts:\n  type_name: users_connection\n", "collides"),
        ("root field of another table", "posts:\n  root_fields:\n    by_pk: users_aggregate\n", "collides"),
        ("mutation field", "posts:\n  root_fields:\n    delete: insert_users\n", "collides"),
        ("column onto another column", "posts:\n  columns:\n    title: author_id\n", "both map"),
        (
            "relationship onto a column",
            "posts:\n  relationships:\n    title: {foreign_key: fk_posts_author}\n",
            "field of column",
        ),
        (
            "declared vs generated FK name",
            "posts:\n  relationships:\n    author: {type: object, target: users, mapping: {author_id: id}}\n",
            "already used",
        ),
        ("reserved type", "posts:\n  type_name: page_info\n", "collides"),
    ] {
        let built = try_blog(tables, ADMIN, "").await;
        if want.is_empty() {
            assert!(built.is_ok(), "{name}: {:?}", built.err());
        } else {
            assert_err(name, built, want);
        }
    }
}

#[tokio::test]
async fn validation() {
    let rel = |table: &str, name: &str, spec: &str| format!("{table}:\n  relationships:\n    {name}: {spec}\n");
    for (name, tables, want) in [
        ("unknown table", "nope:\n  type_name: X\n".to_string(), "not among the exposed"),
        ("unknown column", "posts:\n  columns:\n    nope: x\n".into(), "no column"),
        ("pk on table with pk", "posts:\n  primary_key: [title]\n".into(), "already has a primary key"),
        ("pk unknown column", "events:\n  primary_key: [nope]\n".into(), "no column"),
        ("pk json column", "events:\n  primary_key: [payload]\n".into(), "cannot be a key column"),
        ("view mutation root", "post_stats:\n  root_fields:\n    insert: x\n".into(), "view"),
        ("unknown fk", rel("posts", "w", "{foreign_key: nope}"), "no foreign-key relationship"),
        ("ambiguous self fk", rel("categories", "p", "{foreign_key: fk_cat_parent}"), "ambiguous"),
        ("unknown target", rel("posts", "x", "{type: array, target: nope, mapping: {id: a}}"), "not among the exposed"),
        (
            "unknown target column",
            rel("posts", "x", "{type: array, target: events, mapping: {author_id: nope}}"),
            "no column",
        ),
        (
            "incompatible types",
            rel("posts", "x", "{type: array, target: events, mapping: {title: user_id}}"),
            "join-compatible",
        ),
        ("json join", rel("events", "x", "{type: array, target: users, mapping: {payload: name}}"), "join-compatible"),
        (
            "object onto non-unique",
            rel("users", "ev", "{type: object, target: events, mapping: {id: user_id}}"),
            "object relationship",
        ),
        // The error says which unique indexes count (nullable / prefix ones
        // do not).
        (
            "object onto non-unique explains",
            rel("users", "ev", "{type: object, target: events, mapping: {id: user_id}}"),
            "NOT NULL and indexed in full",
        ),
        (
            "fk named twice",
            "posts:\n  relationships:\n    a1: {foreign_key: fk_posts_author}\n    a2: {foreign_key: posts.fk_posts_author}\n"
                .into(),
            "already named",
        ),
    ] {
        assert_err(name, try_blog(&tables, ADMIN, "").await, want);
    }
    // A self-referencing FK is disambiguated by the relationship's type.
    let typed = "categories:\n  relationships:\n    parent: {foreign_key: fk_cat_parent, type: object}\n    children: {foreign_key: fk_cat_parent, type: array}\n";
    let g = blog_gate(typed, ADMIN).await;
    assert!(field(g.schema("admin"), "categories", "parent").is_some());
    assert!(field(g.schema("admin"), "categories", "children_aggregate").is_some());
}

/// A character column with this charset and collation.
fn text(column_type: &str, charset: &str, collation: &str) -> Column {
    Column { charset: charset.into(), collation: collation.into(), ..col("c", column_type) }
}

#[test]
fn join_compatibility() {
    let plain = |t: &str| text(t, "", "");
    let bin = |t: &str| text(t, "utf8mb4", "utf8mb4_bin");
    for (a, b, ok) in [
        (plain("int"), plain("bigint"), true),
        (plain("varchar(10)"), plain("char(3)"), true),
        (plain("varchar(10)"), plain("int"), false),
        (plain("decimal(10,2)"), plain("decimal(10,2)"), true),
        (plain("decimal(10,2)"), plain("decimal(12,4)"), false),
        (plain("json"), plain("json"), false),
        (plain("text"), plain("varchar(10)"), false),
        (plain("tinyint(1)"), plain("int"), false),
        (plain("datetime"), plain("timestamp"), true),
        // ENUM / SET / BIT never join (nor key) a declared relationship.
        (plain("enum('a','b')"), plain("enum('a','b')"), false),
        (plain("set('a','b')"), plain("varchar(10)"), false),
        (plain("bit(8)"), plain("bit(8)"), false),
        // Character columns must share charset and collation.
        (bin("varchar(10)"), bin("varchar(10)"), true),
        (bin("varchar(10)"), bin("char(3)"), true),
        (bin("varchar(10)"), text("varchar(10)", "utf8mb4", "utf8mb4_general_ci"), false),
        (
            text("varchar(10)", "utf8mb4", "utf8mb4_general_ci"),
            text("varchar(10)", "utf8mb4", "utf8mb4_unicode_ci"),
            false,
        ),
        (text("varchar(10)", "utf8", "utf8_bin"), bin("varchar(10)"), false),
        (bin("varchar(10)"), plain("varchar(10)"), false),
    ] {
        let why = join_mismatch(&a, &b);
        assert_eq!(why.is_none(), ok, "{} {} / {} {}: {why:?}", a.column_type, a.collation, b.column_type, b.collation);
    }
    let why =
        join_mismatch(&bin("varchar(10)"), &text("varchar(10)", "utf8mb4", "utf8mb4_general_ci")).expect("mismatch");
    assert!(why.contains("utf8mb4_bin") && why.contains("utf8mb4_general_ci"), "{why}");
}

/// Declared keys exclude the types a keyset cursor cannot seek on in their
/// sort order (ENUM/SET sort by member index, not value).
#[test]
fn keyable_columns() {
    for t in ["int", "bigint", "varchar", "char", "datetime", "decimal", "binary"] {
        assert!(keyable_column(&col("c", t)), "{t}");
    }
    for t in ["enum", "set", "bit", "json", "vector", "text", "blob", "geometry", "point"] {
        assert!(!keyable_column(&col("c", t)), "{t}");
    }
}

/// Declared relationships become object / array fields with nested aggregates
/// and where entries, honoring RBAC.
#[tokio::test]
async fn declared_relationships() {
    let tables = r#"
post_stats:
  primary_key: [post_id]
  relationships:
    post: {type: object, target: posts, mapping: {post_id: id}}
posts:
  relationships:
    stats: {type: object, target: post_stats, mapping: {id: post_id}}
users:
  relationships:
    events: {type: array, target: events, mapping: {id: user_id}, description: "Their events"}
"#;
    let roles = format!(
        "{ADMIN}
  viewer:
    tables:
      posts: {{select: true}}
      users: {{select: {{allow: true, columns: [name]}}}}
      events: {{select: true}}
"
    );
    let g = blog_gate(tables, &roles).await;
    let s = g.schema("admin");
    assert_eq!(field(s, "posts", "stats").map(|f| f.ty.to_string()).as_deref(), Some("post_stats"));
    assert!(field(s, "post_stats", "post").is_some());
    let events = field(s, "users", "events").expect("users.events");
    assert_eq!(events.description.as_deref(), Some("Their events"));
    assert!(!events.args.is_empty());
    assert!(field(s, "users", "events_aggregate").is_some());
    assert!(input_field(s, "users_bool_exp", "events").is_some());

    // viewer cannot read post_stats, so posts.stats is absent; nor users.id
    // (the join column), so users.events is absent.
    let v = g.schema("viewer");
    assert!(field(v, "posts", "stats").is_none());
    assert!(field(v, "users", "events").is_none() && field(v, "users", "events_aggregate").is_none());
    assert!(v.get_type("post_stats").is_none(), "a view is only visible to a role that names it");
}

/// The read key gates connection/by_pk; without a usable key a role gets
/// `<t>_list`; logical keys never drive mutations.
#[tokio::test]
async fn keys_and_list_fields() {
    let roles = format!(
        "{ADMIN}
  viewer:
    tables:
      events: {{select: {{allow: true, columns: [message]}}}}
      users: {{select: {{allow: true, columns: [name]}}}}
"
    );
    let g = blog_gate("events:\n  primary_key: [user_id, message]\n", &roles).await;
    let s = g.schema("admin");
    assert!(has_query(s, "events_connection") && has_query(s, "events_by_pk"));
    assert!(!has_query(s, "events_list"), "no list when a cursor is available");
    assert_eq!(field(s, "Query", "events_by_pk").map(|f| f.args.len()), Some(2));
    for f in ["update_events_by_pk", "delete_events_by_pk", "insert_events_one"] {
        assert!(field(s, "Mutation", f).is_none(), "a logical key must not create {f}");
    }
    assert!(field(s, "Mutation", "insert_events").is_some(), "bulk insert on a keyless table remains");

    let v = g.schema("viewer");
    assert!(!has_query(v, "events_connection") && !has_query(v, "events_by_pk"));
    let list = field(v, "Query", "events_list").expect("events_list for a role without a readable key");
    let mut args: Vec<&str> = list.args.keys().map(|a| &**a).collect();
    args.sort_unstable();
    assert_eq!(args, ["limit", "where"]);
    // A hidden real PK also yields the list (never the PK).
    assert!(has_query(v, "users_list") && !has_query(v, "users_connection"));

    // Keyless without config: list, no connection.
    let g = blog_gate("", ADMIN).await;
    let s = g.schema("admin");
    assert!(has_query(s, "events_list") && !has_query(s, "events_connection") && has_query(s, "post_stats_list"));
    assert!(!has_query(s, "users_list"), "tables with a readable PK get no list field");
}

/// A default `<t>_list` name that is already taken is left out (the newest
/// generated field yields), while a configured one is checked like any fixed
/// name.
#[tokio::test]
async fn list_name_yields() {
    let g = blog_gate("users:\n  root_fields:\n    by_pk: events_list\n", ADMIN).await;
    // users' by_pk (one id argument)
    assert_eq!(field(g.schema("admin"), "Query", "events_list").map(|f| f.args.len()), Some(1));
    let tables = "users:\n  root_fields:\n    by_pk: x\nevents:\n  root_fields:\n    list: x\n";
    assert_err("explicit list name", try_blog(tables, ADMIN, "").await, "collides");
}

#[tokio::test]
async fn descriptions_from_comments() {
    let tables = "users:\n  columns:\n    email: {description: \"From config\"}\n";
    let g = try_blog(tables, ADMIN, "schema_gen: {descriptions_from_comments: true}\n").await.expect("build");
    assert_eq!(type_description(&g, "posts"), "Blog posts");
    assert_eq!(docs(&g, "users", "name").0, "Display name");
    assert_eq!(docs(&g, "users", "email").0, "From config");
    assert_eq!(docs(&g, "users", "id").0, "Column id (bigint)");
    let off = blog_gate("", ADMIN).await;
    assert_eq!(docs(&off, "users", "name").0, "Column name (varchar(50))");
}
