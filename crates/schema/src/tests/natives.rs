//! Native queries: the statements they run, argument presets, build errors.

use gqlgate_catalog::{Catalog, Table, UniqueKey};
use gqlgate_config::Config;

use super::assert_err;
use super::sqllog::SqlLog;
use crate::hooks::Hooks;
use crate::testutil::{
    Gate, HEADER, catalog, col, config, field, field_names, gate_on, has_query, input_field, json, messages, nullable,
    pk, with_db, with_gate,
};

const DDL: [&str; 2] = [
    "CREATE TABLE people (id BIGINT PRIMARY KEY, email VARCHAR(50), born DATETIME(6))",
    "INSERT INTO people VALUES (1, 'ada@example.com', '2026-01-02 03:04:05.5'), (2, 'Bob@example.com', NULL)",
];

const YAML: &str = r#"
server: {debug: true}
native_queries:
  people_by_domain:
    sql: |
      SELECT id, email, LOWER(email) AS lower_email -- trailing comment
      FROM people WHERE email LIKE :pattern AND (:min_id IS NULL OR id > :min_id)
    arguments:
      pattern: String!
      min_id: {type: BigInt, description: "Lower id bound"}
    columns:
      id: BigInt!
      email: String
      lower_email: {type: String, name: lowerEmail}
    key: [id]
    relationships:
      person: {type: object, target: people, mapping: {id: id}}
  born_at:
    sql: "SELECT id FROM people WHERE born = :at"
    arguments: {at: DateTime}
  nullable_key:
    sql: "SELECT id, NULLIF(id, 1) AS k FROM people"
    key: [k]
roles:
  full:
    tables:
      people: {select: true}
    native_queries:
      people_by_domain: true
      born_at: true
      nullable_key: true
  limited:
    tables:
      people: {select: {allow: true, columns: [id]}}
    native_queries:
      people_by_domain:
        allow: true
        columns: [id, lower_email]
        filter: "id <> :jwt.banned"
        presets: {pattern: ":jwt.domain"}
        filterable_columns: [id]
  none:
    tables:
      people: {select: true}
"#;

fn people() -> Catalog {
    let mut t = Table::new("people", false, vec![pk("id", "bigint"), nullable(col("email", "varchar(50)"))]);
    t.unique_keys = vec![UniqueKey { name: "uk_email".into(), columns: vec!["email".into()] }.into()];
    catalog(vec![t])
}

#[tokio::test]
async fn statements_and_arguments() {
    with_gate(&DDL, YAML, |g| async move {
        let log = SqlLog::start();
        let got = g
            .data(
                "full",
                r#"{ people_by_domain(args: {pattern: "%@example.com", min_id: 0}, where: {lowerEmail: {_eq: "bob@example.com"}},
                     limit: 500) { id email lowerEmail person { email } } }"#,
            )
            .await;
        assert_eq!(
            got,
            r#"{"people_by_domain":[{"id":2,"email":"Bob@example.com","lowerEmail":"bob@example.com","person":{"email":"Bob@example.com"}}]}"#
        );
        let seen = log.take();
        assert_eq!(
            seen[0].sql,
            "SELECT `id`, `email`, `lower_email` FROM (SELECT id, email, LOWER(email) AS lower_email  \n\
             FROM people WHERE email LIKE ? AND (? IS NULL OR id > ?)\n) AS `__gqlgate_nq` WHERE (`lower_email` = ?) LIMIT ?"
        );
        // Parameters bind in placeholder order (a name used twice twice), then
        // the where, then the limit clamped to max_page_size.
        assert_eq!(seen[0].args, "[%@example.com 0 0 bob@example.com 200]");

        // Only what is selected is read. An omitted optional argument is NULL.
        g.data("full", r#"{ people_by_domain(args: {pattern: "a"}) { lowerEmail } }"#).await;
        let seen = log.take();
        assert!(seen[0].sql.starts_with("SELECT `id`, `lower_email` FROM"), "{}", seen[0].sql);
        assert_eq!(seen[0].args, "[a <nil> <nil> 25]");
        for q in [
            "{ people_by_domain { id } }",
            "{ people_by_domain(args: {min_id: 1}) { id } }",
            r#"{ people_by_domain(args: {pattern: "a"}, limit: -1) { id } }"#,
        ] {
            assert!(!g.run("full", q).await.errors.is_empty(), "{q}");
        }
        let r = g.run("full", r#"{ people_by_domain(args: {pattern: "a"}, limit: -1) { id } }"#).await;
        assert_eq!(messages(&r), "limit must be >= 0");
        assert!(log.take().is_empty());
        // A DateTime is bound with its fraction.
        let got = g.data("full", r#"{ born_at(args: {at: "2026-01-02T04:04:05.5+01:00"}) { id } }"#).await;
        assert_eq!(got, r#"{"born_at":[{"id":1}]}"#);
        assert_eq!(log.take()[0].args, "[2026-01-02 03:04:05.5 25]");
    })
    .await;
}

#[tokio::test]
async fn connections() {
    with_gate(&DDL, YAML, |g| async move {
        let log = SqlLog::start();
        let got = g
            .data(
                "full",
                r#"{ people_by_domain_connection(args: {pattern: "%"}, first: 1) {
                     nodes { id } page_info { has_next_page end_cursor } total_count } }"#,
            )
            .await;
        let got = json(&got);
        let conn = got.key("people_by_domain_connection");
        assert_eq!(conn.key("nodes"), &json(r#"[{"id": 1}]"#));
        assert_eq!(conn.key("total_count"), &2.into());
        assert_eq!(conn.key("page_info").key("has_next_page"), &true.into());
        let cursor = conn.key("page_info").key("end_cursor").as_str().expect("a cursor").to_owned();
        let seen = log.take();
        assert!(seen[0].sql.ends_with("AS `__gqlgate_nq` WHERE 1=1 ORDER BY `id` ASC LIMIT ?"), "{}", seen[0].sql);
        assert!(seen[1].sql.starts_with("SELECT COUNT(*) FROM (SELECT id"), "{}", seen[1].sql);

        // The cursor is bound to the argument values and the filter.
        let next = |args: &str| {
            let q = format!("{{ people_by_domain_connection({args}, after: \"{cursor}\") {{ nodes {{ id }} }} }}");
            let g = &g;
            async move { g.run("full", &q).await }
        };
        for other in [
            r#"args: {pattern: "b"}"#,
            r#"args: {pattern: "%", min_id: 1}"#,
            r#"args: {pattern: "%"}, where: {id: {_gt: 0}}"#,
        ] {
            assert!(messages(&next(other).await).contains("cursor does not match"), "{other}");
        }
        let r = next(r#"args: {pattern: "%"}"#).await;
        assert!(r.errors.is_empty(), "{}", messages(&r));
        assert_eq!(r.data_value(), json(r#"{"people_by_domain_connection": {"nodes": [{"id": 2}]}}"#));
        let seen = log.take();
        assert!(seen[0].sql.contains("WHERE (`id` > ?) ORDER BY"), "{}", seen[0].sql);
        assert_eq!(seen[0].args, "[% <nil> <nil> 1 26]");

        // A cursor cannot seek past a NULL key, so such rows are left out.
        let got = g.data("full", "{ nullable_key_connection { nodes { id } total_count } }").await;
        assert_eq!(got, r#"{"nullable_key_connection":{"nodes":[{"id":2}],"total_count":1}}"#);
        assert!(log.take()[0].sql.contains("WHERE (`k` IS NOT NULL) ORDER BY"));
    })
    .await;
}

#[tokio::test]
async fn presets_and_row_filter() {
    with_gate(&DDL, YAML, |g| async move {
        assert!(!has_query(g.schema("none"), "people_by_domain"));
        let s = g.schema("limited");
        assert!(input_field(s, "people_by_domain_arguments", "pattern").is_none(), "the preset must be hidden");
        assert!(input_field(s, "people_by_domain_arguments", "min_id").is_some());
        assert_eq!(field_names(s, "people_by_domain"), "id lowerEmail person");
        assert!(input_field(s, "people_by_domain_bool_exp", "lowerEmail").is_none());
        assert!(input_field(s, "people_by_domain_bool_exp", "id").is_some());

        let log = SqlLog::start();
        let run =
            |claims: &'static str, query: &'static str, vars: &'static str| g.run_with("limited", claims, query, vars);
        // args is optional: the only client argument is.
        let claims = r#"{"domain": "%@example.com", "banned": 2}"#;
        let r = run(claims, "{ people_by_domain { id lowerEmail } }", "{}").await;
        assert!(r.errors.is_empty(), "{}", messages(&r));
        assert_eq!(r.data_value(), json(r#"{"people_by_domain": [{"id": 1, "lowerEmail": "ada@example.com"}]}"#));
        let seen = log.take();
        assert!(seen[0].sql.ends_with("WHERE (id <> ?) LIMIT ?"), "{}", seen[0].sql);
        assert_eq!(seen[0].args, "[%@example.com <nil> <nil> 2 25]");

        // Neither the preset nor a hidden column gets in through variables.
        for (query, vars) in [
            (
                "query($a: people_by_domain_arguments) { people_by_domain(args: $a) { id } }",
                r#"{"a": {"pattern": "%"}}"#,
            ),
            (
                "query($w: people_by_domain_bool_exp) { people_by_domain(where: $w) { id } }",
                r#"{"w": {"email": {"_eq": "x"}}}"#,
            ),
        ] {
            assert!(!run(claims, query, vars).await.errors.is_empty(), "{query}");
        }
        // A null or missing claim fails closed.
        let q = "{ people_by_domain { id } }";
        let r = run(r#"{"domain": null, "banned": 1}"#, q, "{}").await;
        assert_eq!(messages(&r), r#"argument preset "pattern": the value is null (a preset never binds NULL)"#);
        let r = run(r#"{"banned": 1}"#, q, "{}").await;
        assert!(messages(&r).contains(r#"JWT claim "domain", which is missing"#), "{}", messages(&r));
        assert!(log.take().is_empty());
    })
    .await;
}

// The database's own verdict on statements and filters.
#[tokio::test]
async fn checked_against_the_database() {
    with_db(&DDL, |db, schema| async move {
        let build = |query: &str, perm: &str| {
            let yaml = format!(
                "native_queries: {{q: {query}}}\nroles: {{r: {{tables: {{people: {{select: true}}}}, native_queries: {{q: {perm}}}}}}}"
            );
            let (db, schema) = (&db, &schema);
            async move { gate_on(db, schema, &yaml, Default::default()).await }
        };
        assert_err(
            "a bad statement",
            build("{sql: SELECT nope FROM people}", "true").await,
            "native_queries.q.sql: the statement does not run against the database: ",
        );
        assert_err(
            "a filter over a missing column",
            build("{sql: SELECT id FROM people}", r#"{allow: true, filter: "email = 'x'"}"#).await,
            r#"role "r", native query "q": verifying the filter: "#,
        );
        assert_err(
            "two columns with one name",
            build(r#"{sql: "SELECT id AS `a b`, id AS `a.b` FROM people"}"#, "true").await,
            r#"native_queries.q.columns: result columns "a b" and "a.b" both map to GraphQL name "a_b"; alias or rename one"#,
        );
        // Without a database the declared columns are the result; with one,
        // a declaration must name a column the statement returns.
        assert_err(
            "a column the statement does not return",
            build("{sql: SELECT id FROM people, columns: {id: BigInt, nope: Int}}", "true").await,
            r#"native_queries.q.columns: the statement returns no column "nope""#,
        );
        // Types come from the database where none is declared.
        let g = build("{sql: 'SELECT id AS n, email FROM people', columns: {email: String!}}", "true").await;
        let g = g.unwrap_or_else(|e| panic!("{e}"));
        let ty = |f| field(g.schema("r"), "q", f).map(|f| f.ty.to_string());
        assert_eq!((ty("n"), ty("email")), (Some("BigInt".into()), Some("String!".into())));
    })
    .await;
}

async fn offline(natives: &str, role: &str) -> Result<Gate, String> {
    Gate::offline(people(), &format!("native_queries: {natives}\nroles: {{full: {role}}}")).await
}

/// A role may only grant declared native queries. The config rejects such a
/// grant when it is loaded; the build rejects it too, for a config made in
/// code.
#[tokio::test]
async fn undeclared_grant() {
    const NATIVES: &str = "native_queries: {q: {sql: SELECT id FROM people, columns: {id: BigInt}}}\n";
    let err = Config::parse(format!("{HEADER}{NATIVES}roles: {{full: {{native_queries: {{other: true}}}}}}\n"));
    assert_err(
        "the config",
        err.map_err(|e| e.to_string()),
        r#"role "full", native query "other": no such entry under native_queries"#,
    );

    let mut cfg = config(&format!("{NATIVES}roles: {{full: {{native_queries: {{q: true}}}}}}\n"));
    let role = cfg.roles.get_mut("full").and_then(Option::as_mut).expect("role full");
    role.native_queries.insert("other".into(), None);
    assert_err(
        "the build",
        Gate::build(None, people(), cfg, Hooks::default()).await,
        r#"building schema for role "full": role "full" grants native query "other", which is not declared under native_queries"#,
    );
}

#[tokio::test]
async fn build_errors() {
    const TABLE: &str = "{tables: {people: {select: true}}}";
    const GRANT: &str = "{native_queries: {q: true}}";
    let q = |rest: &str| format!("{{q: {{sql: SELECT id FROM people, columns: {{id: BigInt}}{rest}}}}}");
    let min = |ty: &str| {
        format!(
            "{{q: {{sql: 'SELECT id FROM people WHERE id > :min', arguments: {{min: {ty}}}, columns: {{id: BigInt}}}}}}"
        )
    };
    let preset = |v: &str| format!("{{native_queries: {{q: {{allow: true, presets: {{{v}}}}}}}}}");
    let table_like = |name: &str| format!("{{{name}: {{sql: SELECT 1 AS id, columns: {{id: Int}}}}}}");
    for (what, natives, role, want) in [
        ("a table field's name", table_like("people_connection"), TABLE.into(), "collides with table people"),
        (
            "an unknown key",
            q(", key: [nope]"),
            GRANT.into(),
            r#"native_queries.q.key: the statement returns no column "nope""#,
        ),
        (
            "an unkeyable key",
            "{q: {sql: SELECT id FROM people, columns: {id: JSON}, key: [id]}}".into(),
            GRANT.into(),
            r#"native_queries.q.key: column "id" (json) cannot be a key column"#,
        ),
        (
            "an untyped column",
            "{q: {sql: 'SELECT id, email FROM people', columns: {id: BigInt, email: {name: mail}}}}".into(),
            GRANT.into(),
            r#"no usable type for result column "email"; declare one (columns: {email: String})"#,
        ),
        (
            "an operator name",
            "{q: {sql: SELECT id AS _or, columns: {_or: BigInt}}}".into(),
            GRANT.into(),
            r#"result column "_or" maps to "_or", a logical operator of where; rename it (columns: {_or: {name: …}})"#,
        ),
        (
            "an unknown readable column",
            q(""),
            "{native_queries: {q: {allow: true, columns: [nope]}}}".into(),
            r#"column "nope" does not exist"#,
        ),
        (
            "a relationship to a missing column",
            q(", relationships: {p: {type: object, target: people, mapping: {id: nope}}}"),
            GRANT.into(),
            "has no column",
        ),
        (
            "a relationship between types",
            q(", relationships: {p: {type: object, target: people, mapping: {id: email}}}"),
            GRANT.into(),
            "join-compatible",
        ),
        (
            "a literal of the wrong type",
            min("Int!"),
            preset("min: not-a-number"),
            r#""not-a-number" is not an integer"#,
        ),
        ("a literal out of range", min("Int"), preset("min: '3000000000'"), "range of Int"),
        ("a literal date", min("Date"), preset("min: '2026-13-45'"), "does not fit type Date"),
        (
            "a table's list field",
            table_like("people_list"),
            TABLE.into(),
            r#""people_list" for native query "people_list" collides with table people"#,
        ),
        (
            "a root field named like a table's",
            q(", root_fields: {list: {name: people_list}}"),
            TABLE.into(),
            r#""people_list" for native query "q" collides with table people"#,
        ),
        // It would silently replace the lookup otherwise.
        (
            "a unique-key lookup's name",
            table_like("people_by_email"),
            TABLE.into(),
            r#""people_by_email" for native query "people_by_email" collides with table people"#,
        ),
        (
            "a type's name",
            q(", type_name: people"),
            TABLE.into(),
            r#"generated type name "people" for native query "q""#,
        ),
    ] {
        assert_err(what, offline(&natives, &role).await, want);
    }
    let g = offline("{}", TABLE).await.unwrap_or_else(|e| panic!("{e}"));
    assert!(has_query(g.schema("full"), "people_by_email"));
}

// Without a database the columns come from the declarations.
#[tokio::test]
async fn without_a_database() {
    let natives = "{q: {sql: 'SELECT id, email FROM people WHERE id > :a', arguments: {a: Int!}, key: [id],
                        columns: {id: BigInt!, email: String}, root_fields: {list: {name: qs, deprecated: old}}}}";
    let g = offline(natives, "{native_queries: {q: true}}").await.unwrap_or_else(|e| panic!("{e}"));
    let s = g.schema("full");
    assert_eq!(field(s, "q", "id").map(|f| f.ty.to_string()).as_deref(), Some("BigInt!"));
    let list = field(s, "Query", "qs").expect("the list field");
    assert_eq!(list.ty.to_string(), "[q!]!");
    assert_eq!(list.deprecation_reason.as_deref(), Some("old"));
    assert_eq!(
        list.description.as_deref(),
        Some("Up to `limit` rows of native query q matching the filter, in no particular order.")
    );
    let args = |f: &str| {
        let f = field(s, "Query", f).expect("the field");
        let mut args: Vec<String> = f.args.iter().map(|(n, a)| format!("{n}: {}", a.ty)).collect();
        args.sort_unstable();
        args.join(", ")
    };
    assert_eq!(args("qs"), "args: q_arguments!, limit: Int, where: q_bool_exp");
    assert_eq!(args("q_connection"), "after: String, args: q_arguments!, first: Int, where: q_bool_exp");
    assert_eq!(field(s, "q_connection", "nodes").map(|f| f.ty.to_string()).as_deref(), Some("[q!]!"));

    // A role that cannot read the key cannot page.
    let g = offline(natives, "{native_queries: {q: {allow: true, columns: [email]}}}").await;
    let g = g.unwrap_or_else(|e| panic!("{e}"));
    assert!(has_query(g.schema("full"), "qs") && !has_query(g.schema("full"), "q_connection"));
}
