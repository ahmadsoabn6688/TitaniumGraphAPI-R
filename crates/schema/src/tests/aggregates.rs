//! `<t>_aggregate` and `<rel>_aggregate`.

use gqlgate_catalog::{Catalog, Column, Table};

use super::assert_err;
use super::sqllog::SqlLog;
use crate::testutil::{Gate, catalog, col, field, field_names, fk, messages, pk, with_gate};

/// users <- posts <- comments (<- users), and users' own manager.
fn forum() -> Catalog {
    let big = |name: &str| col(name, "bigint");
    let str = |name: &str| col(name, "varchar(50)");
    let mut users = Table::new(
        "users",
        false,
        vec![
            pk("id", "bigint"),
            str("name"),
            str("email"),
            big("manager_id"),
            str("secret"),
            col("is_public", "tinyint"),
        ],
    );
    users.foreign_keys = vec![fk("fk_users_manager", "users", "manager_id", "users", "id")];
    let mut posts = Table::new(
        "posts",
        false,
        vec![pk("id", "bigint"), big("author_id"), str("title"), col("body", "text"), col("published_on", "date")],
    );
    posts.foreign_keys = vec![fk("fk_posts_author", "posts", "author_id", "users", "id")];
    let mut comments =
        Table::new("comments", false, vec![pk("id", "bigint"), big("post_id"), big("user_id"), col("body", "text")]);
    comments.foreign_keys = vec![
        fk("fk_comments_post", "comments", "post_id", "posts", "id"),
        fk("fk_comments_user", "comments", "user_id", "users", "id"),
    ];
    catalog(vec![comments, posts, users])
}

async fn forum_gate(tables: &str, rest: &str) -> Gate {
    let yaml = format!("roles: {{r: {{tables: {tables}}}}}\n{rest}");
    Gate::offline(forum(), &yaml).await.unwrap_or_else(|e| panic!("build: {e}"))
}

const ALL: &str = r#"{"*": {select: true}}"#;
const WITH_DELETE: &str = r#"{"*": {select: true, delete: true}}"#;

fn type_of(g: &Gate, ty: &str, name: &str) -> String {
    field(g.schema("r"), ty, name).map(|f| f.ty.to_string()).unwrap_or_else(|| "missing".into())
}

#[tokio::test]
async fn result_shape() {
    let g = forum_gate(WITH_DELETE, "").await;
    let names = |ty: &str| field_names(g.schema("r"), ty);
    assert_eq!(
        names("posts_aggregate_result"),
        "approx_count_distinct avg count count_columns count_distinct max min stddev stddev_pop stddev_samp sum \
         var_pop var_samp variance"
    );
    // Without count_type the row counts are Int!; the per-column ones 64-bit.
    for (ty, name, want) in [
        ("posts_aggregate_result", "count", "Int!"),
        ("posts_connection", "total_count", "Int!"),
        ("posts_mutation_response", "affected_rows", "Int!"),
        ("posts_count_distinct_fields", "author_id", "BigInt!"),
        ("posts_stddev_fields", "id", "Float"),
        ("posts_sum_fields", "id", "Decimal"),
        ("posts_avg_fields", "id", "Float"),
        ("posts_max_fields", "published_on", "Date"),
    ] {
        assert_eq!(type_of(&g, ty, name), want, "{ty}.{name}");
    }
    // count_columns covers every column, the distinct counts skip TEXT, the
    // statistics only take numbers.
    assert_eq!(names("posts_count_columns_fields"), "author_id body id published_on title");
    for f in ["count_distinct", "count_distinct_approx"] {
        assert_eq!(names(&format!("posts_{f}_fields")), "author_id id published_on title", "{f}");
    }
    for f in ["stddev", "stddev_pop", "stddev_samp", "variance", "var_pop", "var_samp"] {
        assert_eq!(names(&format!("posts_{f}_fields")), "author_id id", "{f}");
    }
}

#[tokio::test]
async fn count_types() {
    for (rest, want) in
        [("", "Int!"), ("schema_gen: {count_type: Int}", "Int!"), ("schema_gen: {count_type: BigInt}", "BigInt!")]
    {
        let g = forum_gate(WITH_DELETE, rest).await;
        assert_eq!(type_of(&g, "posts_aggregate_result", "count"), want);
        assert_eq!(type_of(&g, "posts_connection", "total_count"), want);
        assert_eq!(type_of(&g, "posts_mutation_response", "affected_rows"), want);
        assert_eq!(type_of(&g, "posts_count_distinct_fields", "id"), "BigInt!");
    }
}

// An object type without fields is invalid, so a function that applies to no
// readable column is left out.
#[tokio::test]
async fn buckets_without_columns_are_left_out() {
    let g = forum_gate(r#"{"*": {select: true}, users: {select: {allow: true, columns: [name, email]}}}"#, "").await;
    let s = g.schema("r");
    let want = "approx_count_distinct count count_columns count_distinct max min";
    assert_eq!(field_names(s, "users_aggregate_result"), want);
    assert!(s.get_type("users_sum_fields").is_none() && s.get_type("users_stddev_fields").is_none());
}

#[tokio::test]
async fn nested_fields() {
    let g = forum_gate(ALL, "").await;
    let s = g.schema("r");
    for f in ["posts_aggregate", "comments_aggregate", "users_aggregate"] {
        assert!(field(s, "users", f).is_some(), "users.{f}");
    }
    let f = field(s, "users", "posts_aggregate").expect("the field");
    assert_eq!(f.ty.to_string(), "posts_aggregate_result!");
    assert_eq!(f.description.as_deref(), Some("Aggregates over the posts rows whose author_id reference this row."));
    let args: Vec<String> = f.args.iter().map(|(n, a)| format!("{n}: {}", a.ty)).collect();
    assert_eq!(args, ["where: posts_bool_exp"]);
    // Object relationships get none.
    assert!(field(s, "posts", "author_aggregate").is_none());
    assert!(field(s, "posts", "comments_aggregate").is_some());

    // Neither does a child table the role cannot select.
    let g = forum_gate("{users: {select: true}, posts: {select: true}}", "").await;
    assert!(field(g.schema("r"), "users", "comments_aggregate").is_none());
    assert!(field(g.schema("r"), "posts", "comments_aggregate").is_none());

    // The result follows the child's column permissions.
    let g = forum_gate(r#"{"*": {select: true}, posts: {select: {allow: true, columns: [id, author_id, title]}}}"#, "")
        .await;
    assert!(field(g.schema("r"), "posts_max_fields", "body").is_none());
}

#[tokio::test]
async fn names_make_way_for_columns() {
    let mut c = forum();
    let mut columns: Vec<Column> = c.tables["users"].columns.iter().map(|c| (**c).clone()).collect();
    columns.push(col("posts_aggregate", "int"));
    let mut tables: Vec<Table> = c.table_order.iter().map(|n| (*c.tables[n]).clone()).collect();
    for t in &mut tables {
        t.incoming_fks.clear();
        if &*t.name == "users" {
            let foreign_keys = t.foreign_keys.clone();
            *t = Table { foreign_keys, ..Table::new("users", false, columns.clone()) };
        }
    }
    c = catalog(tables);
    let g = Gate::offline(c, &format!("roles: {{r: {{tables: {ALL}}}}}")).await.unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(type_of(&g, "users", "posts_aggregate"), "Int!");
    assert_eq!(type_of(&g, "users", "posts_aggregate_by_author_id"), "posts_aggregate_result!");
}

#[tokio::test]
async fn type_names_are_reserved() {
    let build = |second: &'static str| async move {
        let table = |n: &str| Table::new(n, false, vec![pk("id", "bigint")]);
        Gate::offline(catalog(vec![table("posts"), table(second)]), &format!("roles: {{r: {{tables: {ALL}}}}}")).await
    };
    assert_err("a generated type's name", build("posts_count_distinct_fields").await, "collides");
    assert!(build("posts_stats").await.is_ok());
}

const DDL: [&str; 6] = [
    "CREATE TABLE users (id BIGINT PRIMARY KEY, name VARCHAR(20) COLLATE utf8mb4_general_ci NOT NULL UNIQUE)",
    "CREATE TABLE posts (id BIGINT PRIMARY KEY, author_id BIGINT, title VARCHAR(20) NOT NULL, score DECIMAL(20,4),
      hidden INT NOT NULL, KEY (author_id), CONSTRAINT fk_a FOREIGN KEY (author_id) REFERENCES users (id))",
    "CREATE TABLE notes (id BIGINT PRIMARY KEY, user_name VARCHAR(20) COLLATE utf8mb4_general_ci, n INT NOT NULL)",
    "INSERT INTO users VALUES (1, 'ada'), (2, 'bob'), (3, 'Cleo')",
    "INSERT INTO posts VALUES (10, 1, 'a', 1.5000, 0), (11, 1, 'b', 2.2500, 0), (12, 1, 'x', 9, 0), (13, 3, 'a', NULL, 0),
      (14, 3, 'secret', 100, 1), (15, NULL, 'a', 7, 0)",
    "INSERT INTO notes VALUES (1, 'ADA', 5), (2, 'ada ', 6), (3, 'cleo', 1), (4, NULL, 9)",
];

const YAML: &str = r#"
server: {debug: true}
schema_gen: {count_type: BigInt}
tables:
  users:
    relationships:
      notes: {type: array, target: notes, mapping: {name: user_name}}
roles:
  r:
    tables:
      users: {select: true}
      notes: {select: {allow: true, columns: [id, n]}}
      posts: {select: {allow: true, columns: [id, author_id, title, score], filter: "hidden <> :jwt.level"}}
"#;

const CLAIMS: &str = r#"{"level": 1}"#;

async fn data(g: &Gate, query: &str) -> String {
    let mut r = g.run_with("r", CLAIMS, query, "{}").await;
    assert!(r.errors.is_empty(), "{query}\n{}", messages(&r));
    let mut out = Vec::new();
    r.take_data().expect("data").write_json(&mut out);
    String::from_utf8(out).expect("UTF-8")
}

#[tokio::test]
async fn root_aggregates() {
    with_gate(&DDL, YAML, |g| async move {
        let log = SqlLog::start();
        let got = data(
            &g,
            r#"{ posts_aggregate(where: {id: {_lt: 15}}) { count ...F } }
               fragment F on posts_aggregate_result { sum { score s: score } avg { score } max { title } min { id }
                 count_columns { score } count_distinct { title } approx_count_distinct { title } stddev_pop { id } }"#,
        )
        .await;
        assert_eq!(
            got,
            r#"{"posts_aggregate":{"count":4,"sum":{"score":"12.7500","s":"12.7500"},"avg":{"score":4.25},"max":{"title":"x"},"min":{"id":10},"count_columns":{"score":3},"count_distinct":{"title":3},"approx_count_distinct":{"title":3},"stddev_pop":{"id":1.118033988749895}}}"#
        );
        let seen = log.take();
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert!(
            seen[0].sql.starts_with(
                "SELECT COUNT(*), SUM(`score`), AVG(`score`), MIN(`id`), MAX(`title`), COUNT(`score`), \
                 COUNT(DISTINCT `title`), APPROX_COUNT_DISTINCT(`title`), STDDEV_POP(`id`) FROM "
            ) && seen[0].sql.ends_with(".`posts` WHERE (`id` < ?) AND (hidden <> ?)"),
            "{}",
            seen[0].sql
        );
        // Nothing but the count is computed for { count }; an empty set has
        // null sums and zero counts.
        data(&g, "{ posts_aggregate { count } }").await;
        assert!(log.take()[0].sql.starts_with("SELECT COUNT(*) FROM "));
        let none = data(&g, "{ posts_aggregate(where: {id: {_lt: 0}}) { count sum { id } count_distinct { id } } }").await;
        assert_eq!(none, r#"{"posts_aggregate":{"count":0,"sum":{"id":null},"count_distinct":{"id":0}}}"#);
        let bare = data(&g, "{ posts_aggregate { sum { __typename } } }").await;
        assert_eq!(bare, r#"{"posts_aggregate":{"sum":{"__typename":"posts_sum_fields"}}}"#);
    })
    .await;
}

// All parents are served by ONE GROUP BY query that carries the child's row
// filter and the client's where; parents without child rows get 0 / null.
#[tokio::test]
async fn nested_aggregates_are_batched() {
    with_gate(&DDL, YAML, |g| async move {
        let log = SqlLog::start();
        let got = data(
            &g,
            r#"{ users_connection { nodes { id posts_aggregate(where: {title: {_neq: "x"}}) {
                 count sum { score } count_distinct { title } } } } }"#,
        )
        .await;
        assert_eq!(
            got,
            concat!(
                r#"{"users_connection":{"nodes":["#,
                r#"{"id":1,"posts_aggregate":{"count":2,"sum":{"score":"3.7500"},"count_distinct":{"title":2}}},"#,
                r#"{"id":2,"posts_aggregate":{"count":0,"sum":{"score":null},"count_distinct":{"title":0}}},"#,
                r#"{"id":3,"posts_aggregate":{"count":1,"sum":{"score":null},"count_distinct":{"title":1}}}]}}"#
            )
        );
        let grouped: Vec<_> = log.take().into_iter().filter(|s| s.sql.contains("GROUP BY")).collect();
        assert_eq!(grouped.len(), 1, "{grouped:?}");
        let sql = grouped[0].sql.replace(&*g.view("r").shared.catalog.schema_name, "appdb");
        assert_eq!(
            sql,
            "SELECT `author_id`, COUNT(*), SUM(`score`), COUNT(DISTINCT `title`) FROM `appdb`.`posts` \
             USE INDEX (`author_id`) WHERE (`author_id` IN (?, ?, ?)) AND (`title` <> ?) AND (hidden <> ?) \
             GROUP BY `author_id`"
        );

        // Two selections of one field with different aggregates or filters
        // each get their own numbers; equal ones share a batch.
        let got = data(
            &g,
            r#"{ users_connection(first: 1) { nodes { a: posts_aggregate { count } b: posts_aggregate { max { id } }
                 c: posts_aggregate(where: {id: {_gt: 11}}) { count } d: posts_aggregate { count } } } }"#,
        )
        .await;
        assert_eq!(
            got,
            r#"{"users_connection":{"nodes":[{"a":{"count":3},"b":{"max":{"id":12}},"c":{"count":1},"d":{"count":3}}]}}"#
        );
        assert_eq!(log.take().iter().filter(|s| s.sql.contains("GROUP BY")).count(), 3);
    })
    .await;
}

// Groups of a character key are matched by collation: the database reports an
// arbitrary spelling of it.
#[tokio::test]
async fn nested_aggregates_group_by_collation() {
    with_gate(&DDL, YAML, |g| async move {
        let got = data(&g, "{ users_connection { nodes { name notes_aggregate { count sum { n } } } } }").await;
        assert_eq!(
            got,
            concat!(
                r#"{"users_connection":{"nodes":["#,
                r#"{"name":"ada","notes_aggregate":{"count":2,"sum":{"n":"11"}}},"#,
                r#"{"name":"bob","notes_aggregate":{"count":0,"sum":{"n":null}}},"#,
                r#"{"name":"Cleo","notes_aggregate":{"count":1,"sum":{"n":"1"}}}]}}"#
            )
        );
    })
    .await;
}

#[tokio::test]
async fn hidden_columns_cannot_be_aggregated() {
    let g = forum_gate(r#"{"*": {select: true}, posts: {select: {allow: true, columns: [id, author_id]}}}"#, "").await;
    for q in [
        "{ users_connection { nodes { posts_aggregate { max { body } } } } }",
        "{ users_connection { nodes { posts_aggregate { count_columns { body } } } } }",
        r#"{ users_connection { nodes { posts_aggregate(where: {body: {_eq: "x"}}) { count } } } }"#,
        "{ posts_aggregate { max { body } } }",
    ] {
        let r = g.run("r", q).await;
        assert!(messages(&r).contains("body"), "{q}: {}", messages(&r));
    }
}
