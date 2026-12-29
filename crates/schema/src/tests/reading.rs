//! Connections, relationship loading and vector search on TiDB: responses,
//! and how many statements they take.

use gqlgate_graphql::Value;

use super::sqllog::{SqlLog, Statement};
use crate::hooks::Hooks;
use crate::testutil::{Gate, gate_on, has_query, json, messages, with_db, with_gate};

/// server.debug: the statements are logged, so that tests can count them.
const READ_ALL: &str = "server: {debug: true}
roles: {r: {tables: {\"*\": {select: true}}}}";

/// The response data, compared as JSON values (key order is the document's).
async fn check(g: &Gate, query: &str, want: &str) {
    let got = g.data("r", query).await;
    assert_eq!(json(&got), json(want), "{query}\n got {got}\nwant {want}");
}

async fn error(g: &Gate, query: &str) -> String {
    let r = g.run("r", query).await;
    assert!(!r.errors.is_empty(), "{query} must fail");
    messages(&r)
}

/// How many of these logged statements contain `text`, ignoring case. The
/// gateway's own log is exact; TiDB's statement summary is not, since it keeps
/// a bounded number of statements and evicts the rest on a busy server.
fn executions(seen: &[Statement], text: &str) -> usize {
    let text = text.to_lowercase();
    seen.iter().filter(|s| s.sql.to_lowercase().contains(&text)).count()
}

/// Walks a connection to its end; returns every node and the number of pages.
async fn walk(g: &Gate, field: &str, args: &str, nodes: &str) -> (Vec<Value>, usize) {
    let mut after = String::new();
    let mut all = Vec::new();
    for page in 1..20 {
        let q = format!(
            "{{ c: {field}({args} after: \"{after}\") {{ nodes {{ {nodes} }} page_info {{ has_next_page end_cursor }} }} }}"
        );
        let data = json(&g.data("r", &q).await);
        let c = data.key("c");
        all.extend(c.key("nodes").as_list().expect("nodes").iter().cloned());
        let info = c.key("page_info");
        if *info.key("has_next_page") != Value::Bool(true) {
            return (all, page);
        }
        after = info.key("end_cursor").as_str().expect("a cursor with every next page").to_owned();
    }
    panic!("{field} never ends");
}

const BLOG: &[&str] = &[
    "CREATE TABLE users (id BIGINT PRIMARY KEY, name VARCHAR(50) NOT NULL, manager_id BIGINT,
       CONSTRAINT fk_users_manager FOREIGN KEY (manager_id) REFERENCES users (id))",
    "CREATE TABLE posts (id BIGINT PRIMARY KEY, author_id BIGINT NOT NULL, title VARCHAR(50) NOT NULL, score INT NOT NULL,
       CONSTRAINT fk_posts_author FOREIGN KEY (author_id) REFERENCES users (id))",
    "INSERT INTO users VALUES (1, 'Ada', NULL), (2, 'Bob', 1), (3, 'Cyd', 2), (4, 'Dan', 1)",
    "INSERT INTO posts VALUES (10, 1, 'a', 5), (11, 1, 'b', 9), (12, 1, 'c', 7), (13, 2, 'd', 1), (14, 2, 'e', 2),
       (15, 3, 'f', 3)",
];

#[tokio::test]
async fn nested_lists_are_paged_per_parent() {
    with_gate(BLOG, READ_ALL, |g| async move {
        // Ordered by a column that is not selected.
        check(
            &g,
            "{ users_connection { nodes { name posts(order_by: [{score: desc}], limit: 2) { title } } } }",
            r#"{"users_connection": {"nodes": [
                {"name": "Ada", "posts": [{"title": "b"}, {"title": "c"}]},
                {"name": "Bob", "posts": [{"title": "e"}, {"title": "d"}]},
                {"name": "Cyd", "posts": [{"title": "f"}]}, {"name": "Dan", "posts": []}]}}"#,
        )
        .await;
        // Different arguments on the same relationship, in primary key order
        // without order_by; limit 0 is an empty page.
        check(
            &g,
            r#"{ users_connection(first: 2) { nodes {
                 page: posts(limit: 1, offset: 1) { title }
                 none: posts(limit: 0) { title }
                 past: posts(offset: 9) { title }
                 high: posts(where: {score: {_gt: 4}}) { title } } } }"#,
            r#"{"users_connection": {"nodes": [
                {"page": [{"title": "b"}], "none": [], "past": [], "high": [{"title": "a"}, {"title": "b"}, {"title": "c"}]},
                {"page": [{"title": "e"}], "none": [], "past": [], "high": []}]}}"#,
        )
        .await;
        assert_eq!(error(&g, "{ users_connection { nodes { posts(limit: -1) { id } } } }").await.lines().next(), Some("limit must be >= 0"));
        assert!(error(&g, "{ users_connection { nodes { posts(offset: -1) { id } } } }").await.contains("offset must be >= 0"));
    })
    .await;
}

#[tokio::test]
async fn a_level_of_relationships_is_one_query() {
    with_gate(BLOG, READ_ALL, |g| async move {
        let log = SqlLog::start();
        // The same recursive field at every depth, plus both directions.
        check(
            &g,
            r#"{ users_connection { nodes { name manager { name manager { name manager { name } } } users { name } } }
                 posts_connection(first: 4) { nodes { author { name } } } }"#,
            r#"{"users_connection": {"nodes": [
                 {"name": "Ada", "manager": null, "users": [{"name": "Bob"}, {"name": "Dan"}]},
                 {"name": "Bob", "manager": {"name": "Ada", "manager": null}, "users": [{"name": "Cyd"}]},
                 {"name": "Cyd", "manager": {"name": "Bob", "manager": {"name": "Ada", "manager": null}}, "users": []},
                 {"name": "Dan", "manager": {"name": "Ada", "manager": null}, "users": []}]},
                "posts_connection": {"nodes": [{"author": {"name": "Ada"}}, {"author": {"name": "Ada"}},
                 {"author": {"name": "Ada"}}, {"author": {"name": "Bob"}}]}}"#,
        )
        .await;
        // Managers of all four users at once; those of the managers are known
        // by then. Then the posts' authors, and one window for the reports.
        let seen = log.take();
        assert_eq!(executions(&seen, "`users` where (`id` in"), 2);
        assert_eq!(executions(&seen, "row_number"), 1);
    })
    .await;
}

#[tokio::test]
async fn connections_page_and_count() {
    with_gate(BLOG, READ_ALL, |g| async move {
        let (nodes, pages) = walk(&g, "posts_connection", "first: 2,", "title").await;
        assert_eq!((nodes.len(), pages), (6, 3), "the last full page has no next one");
        check(&g, "{ posts_connection(first: 0) { nodes { id } page_info { has_next_page end_cursor } total_count } }",
            r#"{"posts_connection": {"nodes": [], "page_info": {"has_next_page": true, "end_cursor": null}, "total_count": 6}}"#).await;
        check(&g, "{ posts_connection(first: 0, where: {id: {_gt: 99}}) { page_info { has_next_page } } }",
            r#"{"posts_connection": {"page_info": {"has_next_page": false}}}"#).await;

        // Only the count is asked for: no page is read, but the arguments are
        // still checked.
        let log = SqlLog::start();
        check(&g, "{ posts_connection(where: {score: {_gt: 4}}) { total_count } }", r#"{"posts_connection": {"total_count": 3}}"#).await;
        assert_eq!(executions(&log.take(), "order by `id` limit"), 0);
        assert_eq!(error(&g, r#"{ posts_connection(after: "x") { total_count } }"#).await, "invalid cursor");
        // A null comparison value (a literal, or from a variable) is an
        // error, not a comparison left out (Go matched every row), and so is
        // one from a variable that was not sent.
        let null_eq = "id._eq: null is not a valid comparison value, use _is_null";
        assert_eq!(error(&g, "{ posts_connection(where: {id: {_eq: null}}) { total_count } }").await, null_eq);
        let q = "query($w: posts_bool_exp) { posts_connection(where: $w) { total_count } }";
        assert_eq!(messages(&g.run_with("r", "{}", q, r#"{"w": {"id": {"_eq": null}}}"#).await), null_eq);
        let q = "query($v: BigInt) { posts_connection(where: {id: {_eq: $v}}) { total_count } }";
        assert_eq!(messages(&g.run_with("r", "{}", q, r#"{"v": null}"#).await), null_eq);
        assert_eq!(
            messages(&g.run_with("r", "{}", q, "{}").await),
            "where.id._eq: variable $v was not provided; send it or remove the condition"
        );
        // A default counts as sent.
        let q = "query($v: BigInt = 13) { posts_connection(where: {id: {_eq: $v}}) { total_count } }";
        assert_eq!(json(&g.data_with("r", q, "{}").await), json(r#"{"posts_connection": {"total_count": 1}}"#));
        assert_eq!(error(&g, "{ posts_connection(first: -1) { nodes { id } } }").await, "first must be >= 0");

        // A cursor only fits the filter it came from.
        let q = "{ posts_connection(first: 1) { page_info { end_cursor } } }";
        let data = json(&g.data("r", q).await);
        let cursor = data.key("posts_connection").key("page_info").key("end_cursor").as_str().expect("cursor").to_owned();
        let q = format!("{{ posts_connection(after: \"{cursor}\", where: {{score: {{_gt: 1}}}}) {{ nodes {{ id }} }} }}");
        assert!(error(&g, &q).await.contains("does not match this query's filter"));

        check(&g, "{ a: posts_by_pk(id: 13) { title author { name } } b: posts_by_pk(id: 99) { title } }",
            r#"{"a": {"title": "d", "author": {"name": "Bob"}}, "b": null}"#).await;
    })
    .await;
}

/// The cursor carries every key type exactly: each walk visits every row
/// once, in order.
#[tokio::test]
async fn every_key_type_can_be_paged() {
    let tables: [(&str, &str, &[&str]); 9] = [
        ("k_time", "DATETIME(6)", &["'2024-01-01'", "'2024-01-01 00:00:00.000001'", "'2024-06-01 12:30:00.5'"]),
        ("k_date", "DATE", &["'0999-12-31'", "'2024-01-01'", "'2024-01-02'"]),
        ("k_bool", "TINYINT(1)", &["0", "1"]),
        ("k_dec", "DECIMAL(20,4)", &["-1.5", "0.0001", "123456789012345.6789"]),
        ("k_big", "BIGINT UNSIGNED", &["1", "9007199254740993", "18446744073709551615"]),
        ("k_bin", "VARBINARY(9)", &["X'00'", "X'9F3A01FF'", "X'FF'"]),
        ("k_ci", "VARCHAR(9) COLLATE utf8mb4_general_ci", &["'A'", "'b'", "'C'", "'z%_é'"]),
        ("k_float", "DOUBLE", &["-0.1", "1e-7", "1e21"]),
        ("k_clock", "TIME", &["'-01:00:00'", "'00:00:01'", "'100:00:00'"]),
    ];
    let mut ddl = Vec::new();
    for (name, column, keys) in tables {
        ddl.push(format!("CREATE TABLE {name} (k {column} NOT NULL PRIMARY KEY, n INT)"));
        ddl.extend(keys.iter().enumerate().map(|(n, k)| format!("INSERT INTO {name} VALUES ({k}, {n})")));
    }
    ddl.push("CREATE TABLE pair (a VARCHAR(5) NOT NULL, b TIMESTAMP NOT NULL, c INT, PRIMARY KEY (a, b))".into());
    ddl.push("INSERT INTO pair VALUES ('x', '2024-01-01 00:00:00', 1), ('x', '2024-01-02 00:00:00', 2), ('y', '2023-01-01 00:00:00', 3)".into());
    let ddl: Vec<&str> = ddl.iter().map(String::as_str).collect();
    with_gate(&ddl, READ_ALL, move |g| async move {
        for (name, column, keys) in tables {
            let (nodes, pages) = walk(&g, &format!("{name}_connection"), "first: 1,", "n").await;
            let visited: Vec<Option<i64>> = nodes.iter().map(|v| v.key("n").as_i64()).collect();
            assert_eq!(visited, (0..keys.len() as i64).map(Some).collect::<Vec<_>>(), "{column}");
            assert_eq!(pages, keys.len(), "{column}");
        }
        let (nodes, _) = walk(&g, "pair_connection", "first: 1,", "c").await;
        assert_eq!(Value::list(nodes), json(r#"[{"c": 1}, {"c": 2}, {"c": 3}]"#));
    })
    .await;
}

/// Character keys match like the database compares them: ignoring case and
/// trailing spaces under a *_ci collation.
#[tokio::test]
async fn relationships_follow_the_collation() {
    const DDL: &[&str] = &[
        "CREATE TABLE people (email VARCHAR(50) COLLATE utf8mb4_general_ci PRIMARY KEY, n INT)",
        "CREATE TABLE orders (id INT PRIMARY KEY, email VARCHAR(50) COLLATE utf8mb4_general_ci NOT NULL,
           CONSTRAINT fk_orders_person FOREIGN KEY (email) REFERENCES people (email))",
        "INSERT INTO people VALUES ('Ada@x', 1), ('bob@x', 2), ('straße', 3)",
        "INSERT INTO orders VALUES (1, 'ada@X'), (2, 'ADA@x '), (3, 'Ada@x'), (4, 'BOB@X'), (5, 'straße')",
    ];
    with_gate(DDL, READ_ALL, |g| async move {
        check(
            &g,
            "{ orders_connection { nodes { id people { n } } } }",
            r#"{"orders_connection": {"nodes": [{"id": 1, "people": {"n": 1}}, {"id": 2, "people": {"n": 1}},
                {"id": 3, "people": {"n": 1}}, {"id": 4, "people": {"n": 2}}, {"id": 5, "people": {"n": 3}}]}}"#,
        )
        .await;
        check(
            &g,
            "{ people_connection { nodes { n orders(limit: 2) { id } orders_aggregate { count } } } }",
            r#"{"people_connection": {"nodes": [
                {"n": 1, "orders": [{"id": 1}, {"id": 2}], "orders_aggregate": {"count": 3}},
                {"n": 2, "orders": [{"id": 4}], "orders_aggregate": {"count": 1}},
                {"n": 3, "orders": [{"id": 5}], "orders_aggregate": {"count": 1}}]}}"#,
        )
        .await;
    })
    .await;
}

/// Composite and decimal keys, and a declared relationship onto a key that is
/// not enforced.
#[tokio::test]
async fn composite_and_declared_keys() {
    const DDL: &[&str] = &[
        "CREATE TABLE regions (country CHAR(2), code DECIMAL(6,2), label VARCHAR(20), PRIMARY KEY (country, code))",
        "CREATE TABLE shops (id INT PRIMARY KEY, country CHAR(2), code DECIMAL(6,2), tag VARCHAR(9),
           CONSTRAINT fk_shops_region FOREIGN KEY (country, code) REFERENCES regions (country, code))",
        "CREATE TABLE tags (tag VARCHAR(9), info VARCHAR(9))",
        "INSERT INTO regions VALUES ('IT', 1.5, 'Piemonte'), ('IT', 2, 'Lazio'), ('DE', 1.5, 'Hessen')",
        "INSERT INTO shops VALUES (1, 'IT', 1.5, 'a'), (2, 'DE', 1.5, 'b'), (3, 'IT', NULL, NULL), (4, 'IT', 1.5, 'z')",
        "INSERT INTO tags VALUES ('a', 'one'), ('b', 'two'), ('b', 'two')",
    ];
    let yaml = format!(
        "{READ_ALL}
tables:
  tags: {{primary_key: [tag]}}
  shops:
    relationships:
      tag_info: {{type: object, target: tags, mapping: {{tag: tag}}}}"
    );
    with_gate(DDL, &yaml, |g| async move {
        check(
            &g,
            "{ shops_connection { nodes { id regions { label } tag_info { info } } } }",
            r#"{"shops_connection": {"nodes": [
                {"id": 1, "regions": {"label": "Piemonte"}, "tag_info": {"info": "one"}},
                {"id": 2, "regions": {"label": "Hessen"}, "tag_info": {"info": "two"}},
                {"id": 3, "regions": null, "tag_info": null},
                {"id": 4, "regions": {"label": "Piemonte"}, "tag_info": null}]}}"#,
        )
        .await;
        check(
            &g,
            "{ regions_connection { nodes { label shops { id } } } }",
            r#"{"regions_connection": {"nodes": [{"label": "Hessen", "shops": [{"id": 2}]},
                {"label": "Piemonte", "shops": [{"id": 1}, {"id": 4}]}, {"label": "Lazio", "shops": []}]}}"#,
        )
        .await;
    })
    .await;
}

/// The child's join column is not readable: the children are found all the
/// same, in one query, and its value is not revealed.
#[tokio::test]
async fn unreadable_join_columns_are_batched_and_stay_hidden() {
    let yaml = "server: {debug: true}
roles: {r: {tables: {users: {select: true},
        posts: {select: {allow: true, columns: [title], filter: \"score > 1\"}}}}}";
    with_gate(BLOG, yaml, |g| async move {
        let log = SqlLog::start();
        check(
            &g,
            "{ users_connection { nodes { name posts { title __typename } } } }",
            r#"{"users_connection": {"nodes": [
                {"name": "Ada", "posts": [{"title": "a", "__typename": "posts"}, {"title": "b", "__typename": "posts"},
                  {"title": "c", "__typename": "posts"}]},
                {"name": "Bob", "posts": [{"title": "e", "__typename": "posts"}]},
                {"name": "Cyd", "posts": [{"title": "f", "__typename": "posts"}]}, {"name": "Dan", "posts": []}]}}"#,
        )
        .await;
        assert_eq!(executions(&log.take(), "`posts`"), 1);
        assert!(error(&g, "{ users_connection { nodes { posts { author_id } } } }").await.contains("author_id"));
        assert!(
            error(&g, "{ users_connection { nodes { posts(order_by: [{score: asc}]) { title } } } }")
                .await
                .contains("score")
        );
        // The role cannot read the key, so there is no connection and no by_pk.
        let s = g.schema("r");
        assert!(has_query(s, "posts_list") && !has_query(s, "posts_connection") && !has_query(s, "posts_by_pk"));
        // No column at all is needed.
        check(
            &g,
            "{ posts_list(limit: 2) { __typename } }",
            r#"{"posts_list": [{"__typename": "posts"}, {"__typename": "posts"}]}"#,
        )
        .await;
    })
    .await;
}

#[tokio::test]
async fn vector_search() {
    const DDL: &[&str] = &[
        "CREATE TABLE docs (id INT PRIMARY KEY, kind VARCHAR(9), embedding VECTOR(3))",
        "INSERT INTO docs VALUES (1, 'a', '[1,0,0]'), (2, 'a', '[0,1,0]'), (3, 'b', '[1,1,0]'), (4, 'b', NULL)",
    ];
    let yaml = "roles:
  r: {tables: {docs: {select: true}}}
  filtered: {tables: {docs: {select: {allow: true, filter: \"kind = 'b'\"}}}}
  blind: {tables: {docs: {select: {allow: true, columns: [id, kind]}}}}";
    with_gate(DDL, yaml, |g| async move {
        // The row without a vector never appears.
        check(
            &g,
            r#"{ l2: docs_nearest_by_embedding(to: "[1,0,0]", metric: L2) { node { id } distance }
                 dot: docs_nearest_by_embedding(to: "[1,0,0]", metric: INNER_PRODUCT, first: 1, where: {kind: {_eq: "b"}}) { node { id kind } distance }
                 near: docs_nearest_by_embedding(to: "[2,0,0]", first: 1) { distance }
                 none: docs_nearest_by_embedding(to: "[2,0,0]", first: 0) { distance } }"#,
            r#"{"l2": [{"node": {"id": 1}, "distance": 0}, {"node": {"id": 3}, "distance": 1},
                  {"node": {"id": 2}, "distance": 1.4142135623730951}],
                "dot": [{"node": {"id": 3, "kind": "b"}, "distance": -1}], "near": [{"distance": 0}], "none": []}"#,
        )
        .await;
        let got = g.data("filtered", r#"{ docs_nearest_by_embedding(to: "[1,0,0]") { node { id } } }"#).await;
        assert_eq!(json(&got), json(r#"{"docs_nearest_by_embedding": [{"node": {"id": 3}}]}"#));
        assert!(!has_query(g.schema("blind"), "docs_nearest_by_embedding"));
        assert!(g.schema("blind").get_type("vector_metric").is_none());
        assert_eq!(error(&g, r#"{ docs_nearest_by_embedding(to: "[1]", first: -1) { distance } }"#).await, "first must be >= 0");
        // The wrong dimension is the database's complaint, not a crash.
        error(&g, r#"{ docs_nearest_by_embedding(to: "[1]") { distance } }"#).await;
    })
    .await;
}

/// Every string operator, against both kinds of collation.
#[tokio::test]
async fn string_operators_match_on_tidb() {
    const DDL: &[&str] = &[
        "CREATE TABLE t (id INT PRIMARY KEY, bin VARCHAR(20) NOT NULL, ci VARCHAR(20) COLLATE utf8mb4_general_ci NOT NULL, j JSON)",
        r#"INSERT INTO t VALUES (1, 'Notes 50%', 'Notes 50%', '{"a": [1, 2], "x.y": 1}'),
             (2, 'notes_500', 'notes_500', '{"b": null, "b c": 0}'), (3, 'x!', 'x!', NULL)"#,
    ];
    with_db(DDL, |db, schema| async move {
        let g = gate_on(&db, &schema, READ_ALL, Hooks::default()).await.expect("build");
        for (filter, want) in [
            (r#"{bin: {_starts_with: "Notes"}}"#, "[1]"),
            (r#"{ci: {_starts_with: "Notes"}}"#, "[1]"),
            (r#"{bin: {_istarts_with: "NOTES"}}"#, "[1, 2]"),
            (r#"{ci: {_istarts_with: "NOTES"}}"#, "[1, 2]"),
            (r#"{bin: {_contains: "0%"}}"#, "[1]"),
            (r#"{ci: {_contains: "S_5"}}"#, "[]"),
            (r#"{ci: {_icontains: "S_5"}}"#, "[2]"),
            (r#"{bin: {_ends_with: "!"}}"#, "[3]"),
            (r#"{bin: {_iends_with: "%"}}"#, "[1]"),
            (r#"{bin: {_nilike: "NOTES%"}}"#, "[3]"),
            (r#"{ci: {_ilike: "%S%"}}"#, "[1, 2]"),
            (r#"{bin: {_iregex: "^NOTES.5"}}"#, "[1, 2]"),
            (r#"{ci: {_niregex: "^NOTES"}}"#, "[3]"),
            (r#"{bin: {_regex: "^n"}}"#, "[2]"),
            (r#"{ci: {_in: ["NOTES_500", "X!"]}}"#, "[2, 3]"),
            ("{j: {_has_key: \"b\"}}", "[2]"),
            // Keys are matched literally, never as a JSON path.
            (r#"{j: {_has_key: "b c"}}"#, "[2]"),
            (r#"{j: {_has_key: "x.y"}}"#, "[1]"),
            (r#"{j: {_has_key: "x"}}"#, "[]"),
            (r#"{j: {_has_key: "*"}}"#, "[]"),
            (r#"{j: {_has_key: "**"}}"#, "[]"),
            (r#"{_not: {j: {_has_key: "a"}}}"#, "[2]"),
            ("{j: {_contains: {a: [2]}}}", "[1]"),
            ("{j: {_is_null: true}}", "[3]"),
            ("{_or: [{id: {_lt: 2}}, {_not: {id: {_nin: [3]}}}]}", "[1, 3]"),
        ] {
            let data = json(&g.data("r", &format!("{{ t_connection(where: {filter}) {{ nodes {{ id }} }} }}")).await);
            let nodes = data.key("t_connection").key("nodes").as_list().expect("nodes").iter();
            assert_eq!(Value::list(nodes.map(|n| n.key("id").clone()).collect()), json(want), "{filter}");
        }
        db.close().await;
    })
    .await;
}
