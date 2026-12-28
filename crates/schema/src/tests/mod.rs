//! Tests that span several modules.

mod aggregates;
mod builder;
mod collisions;
mod filter;
mod model;
mod mutation_schema;
mod natives;
mod projection;
mod reading;
mod runtime;
mod sqllog;
mod subscription;
mod writes;

use gqlgate_catalog::{Catalog, Column, Table, UniqueKey};

use crate::testutil::{Gate, catalog, col, fk, nullable, pk};

/// A small blog catalog: users <- posts (FK fk_posts_author), a
/// self-referencing categories table, a keyless table and a view.
fn blog() -> Catalog {
    let big = |name: &str| col(name, "bigint");
    let str = |name: &str| col(name, "varchar(50)");
    let mut users = Table::new(
        "users",
        false,
        vec![pk("id", "bigint"), Column { comment: "Display name".into(), ..str("name") }, str("email")],
    );
    users.unique_keys = vec![UniqueKey { name: "uq_email".into(), columns: vec!["email".into()] }.into()];
    let mut posts = Table::new("posts", false, vec![pk("id", "bigint"), big("author_id"), str("title")]);
    posts.comment = "Blog posts".into();
    posts.foreign_keys = vec![fk("fk_posts_author", "posts", "author_id", "users", "id")];
    let mut categories = Table::new("categories", false, vec![pk("id", "bigint"), nullable(big("parent_id"))]);
    categories.foreign_keys = vec![fk("fk_cat_parent", "categories", "parent_id", "categories", "id")];
    let events =
        Table::new("events", false, vec![nullable(big("user_id")), str("message"), nullable(col("payload", "json"))]);
    let stats = ["post_id", "author_id", "comment_count"].map(|n| nullable(big(n)));
    catalog(vec![users, posts, categories, events, Table::new("post_stats", true, stats.into())])
}

const ADMIN: &str = r#"
  admin:
    tables:
      "*": {select: true, insert: true, update: true, delete: true}
      post_stats: {select: true}
"#;

fn indent(yaml: &str, by: &str) -> String {
    yaml.lines().map(|l| format!("{by}{l}\n")).collect()
}

/// The config of a `tables:` block, a `roles:` block and further top-level
/// blocks.
fn blog_yaml(tables: &str, roles: &str, rest: &str) -> String {
    let tables = if tables.trim().is_empty() { String::new() } else { format!("tables:\n{}", indent(tables, "  ")) };
    format!("{tables}roles:\n{roles}\n{rest}")
}

async fn try_blog(tables: &str, roles: &str, rest: &str) -> Result<Gate, String> {
    Gate::offline(blog(), &blog_yaml(tables, roles, rest)).await
}

async fn blog_gate(tables: &str, roles: &str) -> Gate {
    try_blog(tables, roles, "").await.unwrap_or_else(|e| panic!("build: {e}"))
}

/// Fails unless `result` is an error containing `want`.
fn assert_err<T>(what: &str, result: Result<T, String>, want: &str) {
    match result {
        Ok(_) => panic!("{what}: built, want an error with {want:?}"),
        Err(e) => assert!(e.contains(want), "{what}: {e:?}, want {want:?}"),
    }
}
