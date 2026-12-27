//! Column pruning and relationship naming.

use std::sync::Arc;

use futures::FutureExt;
use gqlgate_catalog::Table;
use gqlgate_graphql::{Args, TypeRef, Value};

use super::sqllog::SqlLog;
use crate::hooks::{Hooks, ObjectField, ObjectFieldResolver};
use crate::testutil::{Gate, catalog, col, fk, gate_on, nullable, pk, with_db};

const DDL: &[&str] = &[
    "CREATE TABLE users (id BIGINT PRIMARY KEY, name VARCHAR(20), bio TEXT, extra JSON)",
    "CREATE TABLE posts (id BIGINT PRIMARY KEY, author_id BIGINT, title VARCHAR(20), body TEXT,
        CONSTRAINT fk_author FOREIGN KEY (author_id) REFERENCES users (id))",
    "INSERT INTO users VALUES (1, 'ada', 'long', '{}'), (2, 'bob', 'longer', '[]')",
    "INSERT INTO posts VALUES (1, 1, 'a', 'x'), (2, 1, 'b', 'y'), (3, 2, 'c', 'z')",
];

const OPEN: &str = r#"
server: {debug: true}
roles: {r: {tables: {"*": {select: true, insert: true, update: true, delete: true}}}}
"#;

/// The columns of the first SELECT list of every statement reading `table`.
fn lists(log: &SqlLog, table: &str) -> Vec<String> {
    let from = format!("`{table}`");
    let list = |sql: String| {
        let (list, rest) = sql.strip_prefix("SELECT ")?.split_once(" FROM ")?;
        rest.contains(&from).then(|| list.to_string())
    };
    log.take().into_iter().filter_map(|s| list(s.sql)).collect()
}

#[tokio::test]
async fn reads_only_the_needed_columns() {
    with_db(DDL, |db, schema| async move {
        let initials = ObjectField {
            table: "users".into(),
            name: "initials".into(),
            allowed_roles: vec![],
            requires: vec!["name".into(), "bio".into()],
            ty: TypeRef::named("String"),
            args: Args::new(),
            description: String::new(),
            deprecation_reason: String::new(),
            types: vec![],
            resolver: ObjectFieldResolver::Row(Arc::new(|p| {
                let name = p.row.get("name").and_then(Value::as_str).unwrap_or_default().to_string();
                std::future::ready(Ok(name.into())).boxed()
            })),
        };
        let hooks = Hooks { object_fields: vec![initials], ..Default::default() };
        let g = gate_on(&db, &schema, OPEN, hooks).await.unwrap_or_else(|e| panic!("{e}"));
        let log = SqlLog::start();

        // The key is always read; aliases do not matter.
        let data = g.data("r", "{ users_by_pk(id: 1) { n: name } }").await;
        assert_eq!(data, r#"{"users_by_pk":{"n":"ada"}}"#);
        assert_eq!(lists(&log, "users"), ["`id`, `name`"]);

        // Fragments, and an object field's required columns.
        g.data("r", "{ users_by_pk(id: 1) { ...F } } fragment F on users { ... on users { initials } }").await;
        assert_eq!(lists(&log, "users"), ["`id`, `name`, `bio`"]);

        // Nothing but __typename, and everything.
        g.data("r", "{ users_by_pk(id: 1) { __typename } }").await;
        assert_eq!(lists(&log, "users"), ["`id`"]);
        g.data("r", "{ users_by_pk(id: 1) { id name bio extra } }").await;
        assert_eq!(lists(&log, "users"), ["`id`, `name`, `bio`, `extra`"]);

        // One projection per table and operation: what any selection site needs.
        g.data("r", "{ a: users_by_pk(id: 1) { name } b: users_by_pk(id: 2) { bio } }").await;
        assert_eq!(lists(&log, "users"), ["`id`, `name`, `bio`", "`id`, `name`, `bio`"]);

        // The join column is read although nothing selects it; variables under
        // @include count as selected.
        let query = "query($x: Boolean!) { posts_connection { nodes { title author { bio @include(if: $x) } } } }";
        let r = g.run_with("r", "{}", query, r#"{"x": false}"#).await;
        assert!(r.errors.is_empty(), "{:?}", r.errors);
        let seen = log.take();
        let reads = |from: &str| seen.iter().find(|s| s.sql.contains(from)).map(|s| s.sql.clone()).unwrap_or_default();
        assert!(reads("`posts`").starts_with("SELECT `id`, `author_id`, `title` FROM"), "{seen:?}");
        assert!(reads("`users`").starts_with("SELECT `id`, `bio` FROM"), "{seen:?}");
    })
    .await;
}

/// What a mutation returns is projected like a read, and a later request with
/// the same text selects the same.
#[tokio::test]
async fn projections_per_operation() {
    with_db(DDL, |db, schema| async move {
        let g = gate_on(&db, &schema, OPEN, Hooks::default()).await.unwrap_or_else(|e| panic!("{e}"));
        for (title, want) in [("n1", "n1"), ("n2", "n2")] {
            let query = format!(
                r#"mutation {{ update_posts_by_pk(id: 3, _set: {{title: "{title}"}}) {{ title author {{ name }} }} }}"#
            );
            let data = g.data("r", &query).await;
            assert_eq!(data, format!(r#"{{"update_posts_by_pk":{{"title":"{want}","author":{{"name":"bob"}}}}}}"#));
        }
        let data = g.data("r", "{ users_connection { nodes { posts(order_by: {id: desc}) { title } } } }").await;
        assert_eq!(
            data,
            r#"{"users_connection":{"nodes":[{"posts":[{"title":"b"},{"title":"a"}]},{"posts":[{"title":"n2"}]}]}}"#
        );
    })
    .await;
}

/// Generated relationship names make way for columns and for each other.
#[tokio::test]
async fn relationship_names() {
    let mut msgs = Table::new(
        "msgs",
        false,
        vec![
            pk("id", "bigint"),
            nullable(col("sender_id", "bigint")),
            col("sender", "varchar(9)"),
            nullable(col("receiver", "bigint")),
            nullable(col("cc", "bigint")),
        ],
    );
    msgs.foreign_keys = vec![
        fk("fk_s", "msgs", "sender_id", "people", "id"),
        fk("fk_r", "msgs", "receiver", "people", "id"),
        fk("fk_c", "msgs", "cc", "people", "id"),
    ];
    let people = Table::new("people", false, vec![pk("id", "bigint")]);
    let yaml = "roles: {r: {tables: {msgs: {select: true}, people: {select: true}}}}\n";
    let g = Gate::offline(catalog(vec![msgs, people]), yaml).await.expect("build");
    let names = |table: &str| -> Vec<String> {
        g.table("r", table).rels.iter().map(|r| format!("{} {}", r.name, r.agg_name).trim_end().into()).collect()
    };
    assert_eq!(names("msgs"), ["sender_by_sender_id", "people", "people_by_cc"]);
    assert_eq!(
        names("people"),
        [
            "msgs msgs_aggregate",
            "msgs_by_receiver msgs_by_receiver_aggregate",
            "msgs_by_cc msgs_by_cc_aggregate"
        ]
    );
}
