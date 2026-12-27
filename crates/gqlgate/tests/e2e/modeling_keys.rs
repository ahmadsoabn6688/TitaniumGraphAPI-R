//! Regressions for the modeling validation rules: declared relationships
//! need columns of the same collation, declared keys refuse ENUM/SET columns,
//! column renames cannot shadow the where operators, and a named view that
//! has become invalid fails with an error naming it.

use gqlgate::Registry;
use serde_json::json;

use crate::harness::{Env, Setup, open_gate};
use crate::helpers::*;
use crate::modeling::checks::*;

const DECL_COLLATION_SQL: [&str; 7] = [
    "CREATE TABLE pb (
       code VARCHAR(10) COLLATE utf8mb4_general_ci NOT NULL PRIMARY KEY,
       note VARCHAR(20) NOT NULL
     )",
    "INSERT INTO pb VALUES ('abc', 'public'), ('xyz', 'secret')",
    "CREATE TABLE pc (
       id INT NOT NULL PRIMARY KEY,
       code VARCHAR(10) COLLATE utf8mb4_general_ci NOT NULL
     )",
    "INSERT INTO pc VALUES (1, 'ABC'), (2, 'nope'), (3, 'XYZ')",
    "CREATE TABLE pa (
       id INT NOT NULL PRIMARY KEY,
       code VARCHAR(10) COLLATE utf8mb4_bin NOT NULL
     )",
    "INSERT INTO pa VALUES (1, 'ABC'), (2, 'abc')",
    "CREATE TABLE pn (
       id INT NOT NULL PRIMARY KEY,
       ref VARCHAR(10) COLLATE utf8mb4_general_ci NULL UNIQUE
     )",
];

const DECL_COLLATION_TABLES: &str = "tables:
  pc:
    relationships:
      b: {type: object, target: pb, mapping: {code: code}}
";

const DECL_NULLABLE_UNIQUE_TABLES: &str = "tables:
  pc:
    relationships:
      n: {type: object, target: pn, mapping: {code: ref}}
";

/// viewer cannot see pb's secret rows; limited cannot select pb at all.
const DECL_COLLATION_ROLES: &str = r#"roles:
  admin:
    tables:
      "*":
        select: true
  viewer:
    tables:
      pc:
        select: true
      pb:
        select:
          allow: true
          filter: "note <> 'secret'"
  limited:
    tables:
      pc:
        select: true
  anonymous:
    tables:
      pc:
        select: true
"#;

/// With matching collations the relationship field and its where filter agree
/// for every role; a mapping between columns of different collations is
/// refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_declared_relationship_collation() {
    let setup = Setup::default().sql(DECL_COLLATION_SQL).extra_yaml(DECL_COLLATION_TABLES);
    let Some(mut env) = Env::new(setup.roles_yaml(DECL_COLLATION_ROLES)).await else { return };
    let q = "{
        all: pc_connection { nodes { id b { code } } }
        has: pc_connection(where: {b: {}}) { nodes { id } }
        hasNot: pc_connection(where: {_not: {b: {}}}) { nodes { id } }
    }";
    // general_ci: 'ABC' = 'abc', 'XYZ' = 'xyz'; pb's 'xyz' row is hidden from
    // viewer.
    for (role, want) in [("admin", &[1, 3][..]), ("viewer", &[1])] {
        let r = env.must_gql(&env.token(role, 1), q, json!({})).await;
        let mut related: Vec<i64> =
            r.list("all.nodes").iter().filter(|n| !n["b"].is_null()).filter_map(|n| n["id"].as_i64()).collect();
        related.sort_unstable();
        let has = r.ids("has.nodes");
        assert_eq!(related, has, "{role}: rows with a related b vs where {{b: {{}}}}");
        assert_eq!(has.len() + r.ids("hasNot.nodes").len(), 3, "{role}: has + has-not: {}", r.raw);
        // A TiDB without the new collation framework compares by bytes.
        if env.query_int("SELECT 'ABC' = _utf8mb4'abc' COLLATE utf8mb4_general_ci", &[]).await == 1 {
            want_ids(role, has, want);
        }
    }
    // Negative: a role that cannot select pb has neither the field nor the
    // filter.
    let limited = env.token("limited", 1);
    env.gql(&limited, "{ pc_connection(where: {b: {}}) { nodes { id } } }", json!({})).await.must_fail("b");
    env.gql(&limited, "{ pc_connection { nodes { id b { code } } } }", json!({})).await.must_fail("b");

    // utf8mb4_bin -> utf8mb4_general_ci is refused, naming both collations.
    let bin = "  pa:\n    relationships:\n      b: {type: object, target: pb, mapping: {code: code}}\n";
    let res = env.reload_extra(&format!("{DECL_COLLATION_TABLES}{bin}")).await;
    want_err("bin vs general_ci mapping", res, &["utf8mb4_bin", "utf8mb4_general_ci"]);
    // An object relationship onto a nullable UNIQUE column is refused, and
    // the error says which unique indexes count.
    let res = env.reload_extra(DECL_NULLABLE_UNIQUE_TABLES).await;
    want_err("object onto nullable unique", res, &["NOT NULL and indexed in full"]);
    // The previous schema keeps serving.
    env.must_gql(&env.token("admin", 1), "{ pc_connection { nodes { b { code } } } }", json!({})).await;
}

const ENUM_KEY_SQL: [&str; 4] = [
    "CREATE TABLE en (
       e ENUM('zeta','alpha','mid') NOT NULL,
       n INT NOT NULL
     )",
    "INSERT INTO en VALUES ('zeta', 1), ('alpha', 2), ('mid', 3)",
    "CREATE VIEW en_text AS SELECT CAST(e AS CHAR(10)) AS e, n FROM en",
    "CREATE TABLE en_ref (id INT NOT NULL PRIMARY KEY, e ENUM('zeta','alpha','mid') NOT NULL)",
];

const ENUM_KEY_ROLES: &str = r#"roles:
  admin:
    tables:
      "*":
        select: true
      en_text:
        select: true
  reader:
    tables:
      en_text:
        select:
          allow: true
          columns: [n]
  anonymous:
    tables:
      en_ref:
        select: true
"#;

/// An ENUM column cannot be a declared key or a declared join column (it
/// sorts by member index, so a cursor seeking on its value skips rows);
/// keying a view on the value cast to text pages through every row.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_enum_keys_rejected() {
    let setup = Setup::default().sql(ENUM_KEY_SQL).roles_yaml(ENUM_KEY_ROLES);
    let Some(mut env) = Env::new(setup.extra_yaml("tables:\n  en_text:\n    primary_key: [e]\n")).await else { return };
    for (name, yaml, want) in [
        ("enum key", "tables:\n  en:\n    primary_key: [e]\n", "cannot be a key column"),
        (
            "enum join",
            "tables:\n  en_ref:\n    relationships:\n      x: {type: array, target: en, mapping: {e: e}}\n",
            "join-compatible",
        ),
    ] {
        want_err(name, env.reload_extra(yaml).await, &[want]);
    }
    // The cast view pages through all three rows one at a time.
    let admin = env.token("admin", 1);
    let q = "query($after: String) { en_text_connection(first: 1, after: $after) {
        nodes { e } page_info { has_next_page end_cursor } } }";
    let mut seen = Vec::new();
    let mut vars = json!({});
    for _ in 0..4 {
        let r = env.must_gql(&admin, q, vars).await;
        seen.extend(r.list("en_text_connection.nodes").iter().map(|n| n["e"].as_str().unwrap_or("?").to_string()));
        if r.get("en_text_connection.page_info.has_next_page") != true {
            break;
        }
        vars = json!({"after": r.string("en_text_connection.page_info.end_cursor")});
    }
    assert_eq!(seen, ["alpha", "mid", "zeta"], "paged keys");
    // Negative: reader cannot read the key column, so it has no connection
    // (only the bounded list) and cannot filter on e.
    let reader = env.token("reader", 1);
    env.gql(&reader, "{ en_text_connection { nodes { n } } }", json!({})).await.must_fail("en_text_connection");
    env.gql(&reader, r#"{ en_text_list(where: {e: {_eq: "zeta"}}) { n } }"#, json!({})).await.must_fail("e");
    let r = env.must_gql(&reader, "{ en_text_list { n } }", json!({})).await;
    want_len(&r, "en_text_list", 3);
}

/// A column renamed _and/_or/_not would replace the where operator, so the
/// config is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_column_renamed_to_operator() {
    let Some(mut env) = Env::new(Setup::default()).await else { return };
    for op in ["_and", "_or", "_not"] {
        let res = env.reload_extra(&format!("tables:\n  posts:\n    columns:\n      title: {op}\n")).await;
        want_err(op, res, &["logical operator"]);
    }
    // The logical operators still work, for admin and for author.
    let q = "{ posts_connection(where: {_and: [{id: {_eq: 1}}], _not: {id: {_eq: 2}}}) { nodes { id } } }";
    for role in ["admin", "author"] {
        let r = env.must_gql(&env.token(role, 1), q, json!({})).await;
        want_ids(role, r.ids("posts_connection.nodes"), &[1]);
    }
    // Negative: anonymous cannot filter on a column it may not filter by.
    let q = r#"{ posts_connection(where: {_and: [{body: {_eq: "x"}}]}) { nodes { id } } }"#;
    env.gql("", q, json!({})).await.must_fail("body");
}

/// A named view whose base table was dropped is listed without columns; a
/// reload (and a fresh start) fails with an error naming the view, and the
/// previous schema keeps serving.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_invalid_view_rejected() {
    let roles = r#"roles:
  admin:
    tables:
      "*":
        select: true
      vx:
        select: true
  reader:
    tables:
      posts:
        select: true
  anonymous:
    tables:
      posts:
        select: true
"#;
    let setup = Setup::default().roles_yaml(roles).sql([
        "CREATE TABLE tmpx (id INT NOT NULL PRIMARY KEY, label VARCHAR(10))",
        "INSERT INTO tmpx VALUES (1, 'one')",
        "CREATE VIEW vx AS SELECT id, label FROM tmpx",
    ]);
    let Some(mut env) = Env::new(setup).await else { return };
    let (admin, reader) = (env.token("admin", 1), env.token("reader", 1));
    env.must_gql(&admin, "{ vx_list { label } }", json!({})).await;
    // Negative: reader does not name vx, so it never sees it.
    env.gql(&reader, "{ vx_list { label } }", json!({})).await.must_fail("vx_list");

    env.exec("DROP TABLE tmpx", &[]).await;
    want_err("reload with an invalid view", env.reload(roles).await, &[r#"view "vx" has no columns"#]);
    env.must_gql(&reader, "{ posts_connection { nodes { id } } }", json!({})).await;

    let opened = open_gate(&env.config, Registry::default()).await;
    want_err("Gate::open with an invalid view", opened, &[r#"view "vx" has no columns"#]);
}
