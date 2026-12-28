//! The `where` surface as a whole: which columns, operators and relationships
//! a role may filter on, and the SQL its filters compile to. Everything the
//! input types hide is also tried directly, the way values smuggled in
//! through variables would arrive.

use gqlgate_catalog::{Catalog, Column, Table};
use gqlgate_db::Db;
use gqlgate_graphql::{FieldError, Schema, TypeDef, Value};
use gqlgate_rbac::Identity;

use crate::filter::MAX_REL_FILTER_DEPTH;
use crate::hooks::Hooks;
use crate::sql::Condition;
use crate::testutil::{
    Fault, FaultProxy, Gate, build_on, col, config, field, fk, gate_on, input_field, json_map, pk, with_db, with_gate,
};

/// A small blog schema with every relationship shape: posts.author_id ->
/// users (object), users <- posts/comments (array), and the self-referential
/// users.manager_id -> users.
pub(super) fn blog() -> Catalog {
    let table = |name: &str, columns, foreign_keys| Table { foreign_keys, ..Table::new(name, false, columns) };
    let email = Column { collation: "utf8mb4_general_ci".into(), ..col("email", "varchar(50)") };
    let comments = table(
        "comments",
        vec![pk("id", "bigint"), col("post_id", "bigint"), col("user_id", "bigint"), col("body", "text")],
        vec![
            fk("fk_comments_post", "comments", "post_id", "posts", "id"),
            fk("fk_comments_user", "comments", "user_id", "users", "id"),
        ],
    );
    let posts = table(
        "posts",
        vec![
            pk("id", "bigint"),
            col("author_id", "bigint"),
            col("title", "varchar(50)"),
            col("body", "text"),
            col("published_on", "date"),
        ],
        vec![fk("fk_posts_author", "posts", "author_id", "users", "id")],
    );
    let users = table(
        "users",
        vec![
            pk("id", "bigint"),
            col("name", "varchar(50)"),
            email,
            col("manager_id", "bigint"),
            col("secret", "varchar(50)"),
            col("is_public", "tinyint"),
        ],
        vec![fk("fk_users_manager", "users", "manager_id", "users", "id")],
    );
    crate::testutil::catalog(vec![comments, posts, users])
}

/// The same tables for a real database.
const BLOG_DDL: [&str; 3] = [
    "CREATE TABLE users (id bigint PRIMARY KEY, name varchar(50) NOT NULL,
       email varchar(50) COLLATE utf8mb4_general_ci NOT NULL, manager_id bigint, secret varchar(50),
       is_public tinyint NOT NULL, CONSTRAINT fk_users_manager FOREIGN KEY (manager_id) REFERENCES users (id))",
    "CREATE TABLE posts (id bigint PRIMARY KEY, author_id bigint NOT NULL, title varchar(50) NOT NULL,
       CONSTRAINT fk_posts_author FOREIGN KEY (author_id) REFERENCES users (id))",
    "INSERT INTO users VALUES (1, 'Ada', 'ada@x', NULL, 's1', 1), (7, 'Bob', 'bob@x', 1, 's7', 0), \
       (8, 'Eve', 'eve@x', 1, 's8', 0)",
];

/// Role `r` may select everything, with `tables` on top (YAML flow entries).
fn role(tables: &str) -> String {
    format!("roles: {{r: {{tables: {{\"*\": {{select: true}}, {tables}}}}}}}")
}

async fn build(yaml: &str) -> Gate {
    Gate::offline(blog(), yaml).await.unwrap_or_else(|e| panic!("build: {e}"))
}

async fn build_err(yaml: &str) -> String {
    match Gate::offline(blog(), yaml).await {
        Ok(_) => panic!("must not build: {yaml}"),
        Err(e) => e,
    }
}

fn compile(g: &Gate, table: &str, expr: &str) -> Result<Condition, FieldError> {
    let id = Identity::new("r", json_map(r#"{"sub": 7}"#));
    g.view("r").where_sql(g.table("r", table), &json_map(expr), &id)
}

fn compiled(g: &Gate, table: &str, expr: &str) -> (String, Vec<Value>) {
    let c = compile(g, table, expr).unwrap_or_else(|e| panic!("{expr}: {}", e.message));
    (c.sql, c.args)
}

fn refused(g: &Gate, table: &str, expr: &str) -> String {
    compile(g, table, expr).expect_err(expr).message
}

/// The fields of an input type, sorted.
fn input_fields(s: &Schema, name: &str) -> Vec<String> {
    let Some(TypeDef::InputObject(o)) = s.get_type(name) else { panic!("no input type {name}") };
    let mut names: Vec<String> = o.fields.keys().map(|n| n.to_string()).collect();
    names.sort_unstable();
    names
}

fn offers(g: &Gate, table: &str, f: &str) -> bool {
    input_field(g.schema("r"), &format!("{table}_bool_exp"), f).is_some()
}

fn input_type(g: &Gate, ty: &str, f: &str) -> String {
    input_field(g.schema("r"), ty, f).unwrap_or_else(|| panic!("no {ty}.{f}")).ty.to_string()
}

#[tokio::test]
async fn text_operators_exist_only_on_strings() {
    let g = build(&role("")).await;
    let strings = input_fields(g.schema("r"), "String_comparison_exp");
    let numbers = input_fields(g.schema("r"), "BigInt_comparison_exp");
    for op in ["_like", "_nlike", "_ilike", "_regex", "_niregex", "_contains", "_istarts_with", "_iends_with"] {
        assert!(strings.contains(&op.to_string()), "{op}");
        assert!(!numbers.contains(&op.to_string()), "{op}");
    }
    assert_eq!(numbers, ["_eq", "_gt", "_gte", "_in", "_is_null", "_lt", "_lte", "_neq", "_nin"]);
}

#[tokio::test]
async fn relationship_filters_compile_to_correlated_exists() {
    let g = build(&role("")).await;
    assert_eq!(
        input_fields(g.schema("r"), "posts_bool_exp"),
        ["_and", "_not", "_or", "author", "author_id", "body", "comments", "id", "published_on", "title"]
    );
    assert_eq!(input_type(&g, "posts_bool_exp", "author"), "users_bool_exp");
    let (sql, args) = compiled(
        &g,
        "posts",
        r#"{"author": {"name": {"_eq": "Ada"}}, "comments": {}, "_not": {"comments": {"body": {"_icontains": "spam"}}}}"#,
    );
    assert_eq!(
        sql,
        "NOT (EXISTS (SELECT 1 FROM `appdb`.`comments` AS `__gqlgate_r1` WHERE `__gqlgate_r1`.`post_id` = \
         `appdb`.`posts`.`id` AND (LOWER(`__gqlgate_r1`.`body`) LIKE LOWER(?) ESCAPE '!'))) AND \
         EXISTS (SELECT 1 FROM `appdb`.`users` AS `__gqlgate_r2` WHERE `__gqlgate_r2`.`id` = \
         `appdb`.`posts`.`author_id` AND (`__gqlgate_r2`.`name` = ?)) AND \
         EXISTS (SELECT 1 FROM `appdb`.`comments` AS `__gqlgate_r3` WHERE `__gqlgate_r3`.`post_id` = \
         `appdb`.`posts`.`id`)"
    );
    assert_eq!(args, ["%spam%".into(), "Ada".into()]);
}

#[tokio::test]
async fn self_references_get_an_alias_per_level() {
    let g = build(&role("")).await;
    for f in ["manager", "users", "posts", "comments"] {
        assert!(offers(&g, "users", f), "{f}");
        assert!(field(g.schema("r"), "users", f).is_some(), "{f}");
    }
    assert_eq!(
        compiled(&g, "users", r#"{"manager": {"manager": {"name": {"_eq": "Boss"}}}}"#).0,
        "EXISTS (SELECT 1 FROM `appdb`.`users` AS `__gqlgate_r1` WHERE `__gqlgate_r1`.`id` = \
         `appdb`.`users`.`manager_id` AND (EXISTS (SELECT 1 FROM `appdb`.`users` AS `__gqlgate_r2` WHERE \
         `__gqlgate_r2`.`id` = `__gqlgate_r1`.`manager_id` AND (`__gqlgate_r2`.`name` = ?))))"
    );
    // The incoming self-relationship: "users" are the direct reports.
    assert_eq!(
        compiled(&g, "users", r#"{"users": {}}"#).0,
        "EXISTS (SELECT 1 FROM `appdb`.`users` AS `__gqlgate_r1` WHERE `__gqlgate_r1`.`manager_id` = \
         `appdb`.`users`.`id`)"
    );
}

#[tokio::test]
async fn nulls_are_refused_not_dropped() {
    // A null in a filter can only come from a variable. Dropping it (as the Go
    // version did) widens the filter, to every row for an update or delete.
    let g = build(&role("")).await;
    for (expr, message) in [
        (r#"{"id": null}"#, "id: null is not a valid filter; leave the field out instead"),
        (r#"{"_and": null}"#, "_and: null is not a valid filter; leave the field out instead"),
        (r#"{"_not": null}"#, "_not: null is not a valid filter; leave the field out instead"),
        (r#"{"author": null}"#, "author: null is not a valid filter; leave the field out instead"),
        (r#"{"_or": [null]}"#, "_or entries must be objects"),
        (r#"{"author": {"id": null}}"#, "id: null is not a valid filter; leave the field out instead"),
        (r#"{"id": {"_eq": null}}"#, "id._eq: null is not a valid comparison value, use _is_null"),
        (r#"{"id": {"_gt": null}}"#, "id._gt: null is not a valid comparison value, use _is_null"),
        (r#"{"title": {"_ilike": null}}"#, "title._ilike: null is not a valid comparison value, use _is_null"),
        (r#"{"id": {"_in": [1, null]}}"#, "id._in: null is not a valid list item, use _is_null"),
        (r#"{"id": {"_nin": [null]}}"#, "id._nin: null is not a valid list item, use _is_null"),
        (r#"{"id": {"_in": null}}"#, "id._in expects a list"),
        (r#"{"id": {"_is_null": null}}"#, "id._is_null expects a boolean"),
    ] {
        assert_eq!(refused(&g, "posts", expr), message, "{expr}");
    }
}

/// The logical operators and every generic operator, in one table.
#[tokio::test]
async fn predicates_compile_to_parameterized_sql() {
    let g = build(&role("")).await;
    let int = Value::Int;
    for (expr, sql, args) in [
        ("{}", "1=1", vec![]),
        (r#"{"_and": [], "_or": []}"#, "1=1", vec![]),
        (r#"{"id": {}}"#, "1=1", vec![]),
        (r#"{"_and": [{}, {"id": {"_gt": 1}}]}"#, "((1=1) AND (`id` > ?))", vec![int(1)]),
        (
            r#"{"_or": [{"id": {"_eq": 1}}, {"id": {"_gte": 2, "_lt": 3}}], "title": {"_neq": "x"}}"#,
            "((`id` = ?) OR (`id` >= ? AND `id` < ?)) AND `title` <> ?",
            vec![int(1), int(2), int(3), "x".into()],
        ),
        (r#"{"_not": {"id": {"_lte": 4}}}"#, "NOT (`id` <= ?)", vec![int(4)]),
        (r#"{"id": {"_in": [1, 2]}}"#, "`id` IN (?, ?)", vec![int(1), int(2)]),
        (r#"{"id": {"_nin": [1]}}"#, "`id` NOT IN (?)", vec![int(1)]),
        (r#"{"id": {"_in": []}}"#, "1=0", vec![]),
        (r#"{"id": {"_nin": []}}"#, "1=1", vec![]),
        (r#"{"id": {"_is_null": true}}"#, "`id` IS NULL", vec![]),
        (r#"{"id": {"_is_null": false}}"#, "`id` IS NOT NULL", vec![]),
        (r#"{"title": {"_like": "a%"}}"#, "`title` LIKE ?", vec!["a%".into()]),
        (r#"{"title": {"_nregex": "^a"}}"#, "`title` NOT REGEXP ?", vec!["^a".into()]),
        // A value is never part of the SQL text.
        (r#"{"title": {"_eq": "' OR 1=1 -- "}}"#, "`title` = ?", vec!["' OR 1=1 -- ".into()]),
    ] {
        assert_eq!(compiled(&g, "posts", expr), (sql.to_string(), args), "{expr}");
    }
    for (expr, message) in [
        (r#"{"id": {"_eq": null}}"#, "id._eq: null is not a valid comparison value, use _is_null"),
        (r#"{"id": {"_in": 1}}"#, "id._in expects a list"),
        (r#"{"id": {"_is_null": null}}"#, "id._is_null expects a boolean"),
        (r#"{"id": {"_contains": "x"}}"#, r#"operator "_contains" is not allowed on "id""#),
        (r#"{"id": 1}"#, r#"filter on "id" must be an object of operators"#),
        (r#"{"author": 1}"#, r#"filter on relationship "author" must be an object"#),
        (r#"{"_or": {}}"#, "_or must be a list"),
        (r#"{"_and": [1]}"#, "_and entries must be objects"),
        (r#"{"_not": []}"#, "_not must be an object"),
        (r#"{"id` = 1 OR `id": {"_eq": 1}}"#, r#"unknown filter column "id` = 1 OR `id""#),
    ] {
        assert_eq!(refused(&g, "posts", expr), message, "{expr}");
    }
}

#[tokio::test]
async fn an_unverified_target_filter_withholds_the_relationship() {
    // Without a database the target's row filter cannot be verified: fail
    // closed.
    let g = build(&role(r#"users: {select: {allow: true, filter: "is_public = 1"}}"#)).await;
    assert!(!offers(&g, "posts", "author"));
    assert_eq!(refused(&g, "posts", r#"{"author": {}}"#), r#"unknown filter column "author""#);
}

#[tokio::test]
async fn a_verified_target_filter_is_embedded_in_a_derived_table() {
    let yaml = role(r#"users: {select: {allow: true, filter: "is_public = 1 OR id = :jwt.sub"}}"#);
    let ddl = [&BLOG_DDL[..], &["INSERT INTO posts VALUES (1, 1, 'a'), (2, 7, 'b'), (3, 8, 'c')"]].concat();
    with_gate(&ddl, &yaml, |g| async move {
        let schema = &g.view("r").shared.catalog.schema_name;
        let (sql, args) = compiled(&g, "posts", r#"{"author": {"name": {"_eq": "Ada"}}}"#);
        assert_eq!(
            sql,
            format!(
                "EXISTS (SELECT 1 FROM (SELECT * FROM `{schema}`.`users` WHERE is_public = 1 OR id = ?) AS \
                 `__gqlgate_r1` WHERE `__gqlgate_r1`.`id` = `{schema}`.`posts`.`author_id` AND \
                 (`__gqlgate_r1`.`name` = ?))"
            )
        );
        // The role filter's arguments precede the predicate's.
        assert_eq!(args, [Value::Float(7.0), "Ada".into()]);
        // A claim the filter needs but the token lacks is an error, never "no
        // filter".
        let anonymous = Identity::new("r", json_map("{}"));
        let expr = json_map(r#"{"author": {}}"#);
        assert!(g.view("r").where_sql(g.table("r", "posts"), &expr, &anonymous).is_err());

        // Eve's row is hidden from user 7, so her post matches nothing, not
        // even `author: {}`.
        for (filter, want) in [
            ("{author: {}}", r#"[{"id":"1"},{"id":"2"}]"#),
            ("{_not: {author: {}}}", r#"[{"id":"3"}]"#),
            (r#"{author: {name: {_eq: "Eve"}}}"#, "[]"),
            // Through a second level, back to the filtered table.
            (r#"{author: {posts: {title: {_eq: "b"}}}}"#, r#"[{"id":"2"}]"#),
        ] {
            let q = format!("{{ posts_connection(where: {filter}) {{ nodes {{ id }} }} }}");
            let mut r = g.run_with("r", r#"{"sub": 7}"#, &q, "{}").await;
            assert!(r.errors.is_empty(), "{:?}", r.errors);
            let mut out = Vec::new();
            r.take_data().expect("data").write_json(&mut out);
            let out = String::from_utf8(out).expect("UTF-8").replace(r#""id":1}"#, r#""id":"1"}"#);
            let out = out.replace(r#""id":2}"#, r#""id":"2"}"#).replace(r#""id":3}"#, r#""id":"3"}"#);
            assert_eq!(out, format!(r#"{{"posts_connection":{{"nodes":{want}}}}}"#), "{filter}");
        }
    })
    .await;
}

/// A row filter naming something its own table lacks would bind to the outer
/// query's columns inside a subquery: relationships into it are withheld, the
/// build goes on.
#[tokio::test]
async fn a_filter_that_does_not_resolve_alone_withholds_relationships() {
    with_db(&BLOG_DDL, |db, schema| async move {
        for filter in ["author_id = 1", "is_public = nosuch(1)", "is_public = = 1"] {
            let yaml = role(&format!(r#"users: {{select: {{allow: true, filter: "{filter}"}}}}"#));
            let g = gate_on(&db, &schema, &yaml, Hooks::default()).await.expect(filter);
            assert!(!offers(&g, "posts", "author"), "{filter}");
            assert!(field(g.schema("r"), "posts", "author").is_some(), "navigation is unaffected");
            refused(&g, "posts", r#"{"author": {}}"#);
        }
        db.close().await;
    })
    .await;
}

#[tokio::test]
async fn hidden_targets_cannot_be_reached() {
    // No select on users: no author relationship at all.
    let g = build("roles: {r: {tables: {posts: {select: true}, comments: {select: true}}}}").await;
    assert!(!offers(&g, "posts", "author"));
    refused(&g, "posts", r#"{"author": {}}"#);

    // users readable, but secret hidden: not reachable through the
    // relationship either.
    let g = build(&role("users: {select: {allow: true, columns: [id, name]}}")).await;
    assert!(offers(&g, "posts", "author") && !offers(&g, "users", "secret"));
    assert_eq!(refused(&g, "posts", r#"{"author": {"secret": {"_eq": "x"}}}"#), r#"unknown filter column "secret""#);

    // The local join column is not readable: neither navigable nor filterable.
    let g = build(&role("posts: {select: {allow: true, columns: [id, title]}}")).await;
    assert!(!offers(&g, "posts", "author"));
    assert!(field(g.schema("r"), "posts", "author").is_none());
}

#[tokio::test]
async fn relationship_nesting_is_limited() {
    let g = build(&role("")).await;
    let nested = |n: usize| format!("{}{{}}{}", r#"{"manager": "#.repeat(n), "}".repeat(n));
    compiled(&g, "users", &nested(MAX_REL_FILTER_DEPTH));
    assert_eq!(
        refused(&g, "users", &nested(MAX_REL_FILTER_DEPTH + 1)),
        "relationship filters nest deeper than 8 levels"
    );
}

#[tokio::test]
async fn filterable_columns_and_operators() {
    let yaml = role("posts: {select: {allow: true, filterable_columns: {id: true, title: [_eq, _ilike]}}}");
    let g = build(&yaml).await;
    let s = g.schema("r");
    // comments joins on the filterable id; author on the hidden author_id.
    assert_eq!(input_fields(s, "posts_bool_exp"), ["_and", "_not", "_or", "comments", "id", "title"]);
    assert_eq!(input_type(&g, "posts_bool_exp", "title"), "posts_title_comparison_exp");
    assert_eq!(input_fields(s, "posts_title_comparison_exp"), ["_eq", "_ilike"]);
    assert_eq!(input_type(&g, "posts_bool_exp", "id"), "BigInt_comparison_exp");
    refused(&g, "posts", r#"{"body": {"_eq": "x"}}"#);
    refused(&g, "posts", r#"{"title": {"_like": "%x"}}"#);
    compiled(&g, "posts", r#"{"title": {"_ilike": "%x"}}"#);
    assert!(field(s, "posts", "body").is_some(), "filterable_columns must not hide columns from the output");
}

#[tokio::test]
async fn filter_operators_apply_table_wide() {
    let g = build(&role("posts: {select: {allow: true, filter_operators: [_eq, _in, _starts_with]}}")).await;
    let s = g.schema("r");
    assert_eq!(input_fields(s, "posts_title_comparison_exp"), ["_eq", "_in", "_starts_with"]);
    assert_eq!(input_fields(s, "posts_id_comparison_exp"), ["_eq", "_in"]);
    assert_eq!(input_type(&g, "users_bool_exp", "name"), "String_comparison_exp");

    // An empty list means none, so no relationship filters either.
    let g = build(&role("posts: {select: {allow: true, filter_operators: []}}")).await;
    assert_eq!(input_fields(g.schema("r"), "posts_bool_exp"), ["_and", "_not", "_or"]);
    for expr in [r#"{"title": {"_regex": "^N"}}"#, r#"{"id": {"_eq": 1}}"#, r#"{"author": {}}"#] {
        refused(&g, "posts", expr);
    }
    assert_eq!(input_type(&g, "users_bool_exp", "name"), "String_comparison_exp");
}

#[tokio::test]
async fn filter_relationships_is_an_allow_list() {
    let g = build(&role("posts: {select: {allow: true, filter_relationships: []}}")).await;
    assert!(!offers(&g, "posts", "author") && !offers(&g, "posts", "comments"));
    refused(&g, "posts", r#"{"author": {}}"#);
    assert!(field(g.schema("r"), "posts", "author").is_some(), "navigation is unaffected");

    let g = build(&role("posts: {select: {allow: true, filter_relationships: [author]}}")).await;
    assert!(offers(&g, "posts", "author") && !offers(&g, "posts", "comments"));

    let err = build_err(&role("posts: {select: {allow: true, filter_relationships: [writer]}}")).await;
    assert!(err.contains(r#""writer" is not a relationship of posts"#), "{err}");
}

#[tokio::test]
async fn relationship_filters_need_filterable_join_columns() {
    // `author: {id: {_eq: 2}}` is author_id = 2, which the role may not ask.
    let g = build(&role(
        "posts: {select: {allow: true, columns: [id, author_id, title], filterable_columns: [id, title]}}",
    ))
    .await;
    assert_eq!(input_fields(g.schema("r"), "posts_bool_exp"), ["_and", "_not", "_or", "comments", "id", "title"]);
    for expr in [r#"{"author": {"id": {"_eq": 2}}}"#, r#"{"author": {}}"#, r#"{"_not": {"author": {}}}"#] {
        refused(&g, "posts", expr);
    }
    assert!(field(g.schema("r"), "posts", "author").is_some(), "navigation is unaffected");

    // Array relationships join on users.id; manager on manager_id.
    let g = build(&role("users: {select: {allow: true, filterable_columns: [name, manager_id]}}")).await;
    assert_eq!(input_fields(g.schema("r"), "users_bool_exp"), ["_and", "_not", "_or", "manager", "manager_id", "name"]);
    refused(&g, "users", r#"{"posts": {"author_id": {"_eq": 1}}}"#);

    // Filterable, but without _eq: the same as not filterable.
    for perm in ["filterable_columns: {id: true, author_id: [_is_null]}", "filter_operators: [_ilike]"] {
        let g = build(&role(&format!("posts: {{select: {{allow: true, {perm}}}}}"))).await;
        assert!(!offers(&g, "posts", "author"), "{perm}");
        assert_eq!(offers(&g, "posts", "comments"), perm.starts_with("filterable"), "{perm}");
    }

    // Naming the relationship while hiding its join column fails the build; a
    // wildcard rule just withholds it.
    let err =
        build_err(&role("posts: {select: {allow: true, filterable_columns: [id], filter_relationships: [author]}}"))
            .await;
    assert!(err.contains(r#"join column "author_id""#), "{err}");
    let g = build(
        "roles: {r: {tables: {\"*\": {select: {allow: true, filterable_columns: [id, name], \
         filter_relationships: [author]}}}}}",
    )
    .await;
    assert!(!offers(&g, "posts", "author"));
}

#[tokio::test]
async fn the_filter_surface_is_validated() {
    for (perm, want) in [
        ("filter_operators: [_eqq]", r#"table "posts", select.filter_operators: unknown operator "_eqq""#),
        (
            "filterable_columns: {title: [_bogus]}",
            r#"table "posts", select.filterable_columns.title: unknown operator "_bogus""#,
        ),
        (
            "filterable_columns: {id: [_ilike]}",
            r#"table "posts", select.filterable_columns.id: operator "_ilike" does not apply to BigInt columns"#,
        ),
        ("columns: [id], filterable_columns: [title]", "title"),
        ("filterable_columns: [nope]", "nope"),
    ] {
        let err = build_err(&role(&format!("posts: {{select: {{allow: true, {perm}}}}}"))).await;
        assert!(err.contains(want), "{perm}: {err}");
    }
    // Wildcard rules skip what does not fit a table instead of failing.
    let g = build(
        "roles: {r: {tables: {\"*\": {select: {allow: true, \
         filterable_columns: {id: [_ilike, _eq], title: [_eq, _ilike]}}}}}}",
    )
    .await;
    assert!(offers(&g, "users", "id") && !offers(&g, "users", "title"));
    assert_eq!(input_fields(g.schema("r"), "posts_id_comparison_exp"), ["_eq"]);
}

/// Table a_b column c and table a column b_c make the same type name.
#[tokio::test]
async fn restricted_comparison_types_may_not_collide() {
    let table = |name: &str, c: &str| Table::new(name, false, vec![pk("id", "bigint"), col(c, "varchar(9)")]);
    let catalog = || crate::testutil::catalog(vec![table("a", "b_c"), table("a_b", "c")]);
    let ops = |ops: &str| format!("roles: {{r: {{tables: {{\"*\": {{select: {{allow: true{ops}}}}}}}}}}}");
    let err = Gate::offline(catalog(), &ops(", filter_operators: [_eq]")).await.err().expect("collision");
    assert!(
        err.contains(
            "restricted comparison types for a.b_c and a_b.c are both named \"a_b_c_comparison_exp\"; adjust \
             filterable_columns"
        ),
        "{err}"
    );
    assert!(Gate::offline(catalog(), &ops("")).await.is_ok());
}

const CUSTOM_OPERATORS: &str = r#"
schema_gen:
  custom_operators:
    - {name: _len_gt, argument: Int, applies_to: [String], sql: "CHAR_LENGTH({column}) > {value}"}
    - {name: _between_len, argument: Int, applies_to: [String], sql: "CHAR_LENGTH({column}) BETWEEN {value} AND {value} * 2"}
    - {name: _year_eq, argument: Int, applies_to: [Date, DateTime], sql: "YEAR({column}) = {value}"}
"#;

#[tokio::test]
async fn custom_operators_extend_the_surface() {
    let g = build(&(CUSTOM_OPERATORS.to_string() + &role(""))).await;
    let has = |ty: &str, op: &str| input_fields(g.schema("r"), ty).contains(&op.to_string());
    assert!(has("String_comparison_exp", "_len_gt") && has("String_comparison_exp", "_between_len"));
    assert!(!has("String_comparison_exp", "_year_eq") && has("Date_comparison_exp", "_year_eq"));
    assert_eq!(input_type(&g, "String_comparison_exp", "_len_gt"), "Int");
    let (sql, args) = compiled(&g, "posts", r#"{"title": {"_between_len": 3}, "author": {"name": {"_len_gt": 2}}}"#);
    assert_eq!(
        sql,
        "EXISTS (SELECT 1 FROM `appdb`.`users` AS `__gqlgate_r1` WHERE `__gqlgate_r1`.`id` = \
         `appdb`.`posts`.`author_id` AND ((CHAR_LENGTH(`__gqlgate_r1`.`name`) > ?))) AND \
         (CHAR_LENGTH(`title`) BETWEEN ? AND ? * 2)"
    );
    assert_eq!(args, [Value::Int(2), Value::Int(3), Value::Int(3)]);
    assert_eq!(refused(&g, "posts", r#"{"title": {"_len_gt": null}}"#), "title._len_gt: null is not a valid argument");

    // They obey allow-lists like built-in ones.
    let yaml = CUSTOM_OPERATORS.to_string() + &role("posts: {select: {allow: true, filter_operators: [_eq]}}");
    refused(&build(&yaml).await, "posts", r#"{"title": {"_len_gt": 3}}"#);
}

/// A template with a typo fails the build, not the first request.
#[tokio::test]
async fn custom_operators_are_dry_run() {
    with_db(&BLOG_DDL[..2], |db, schema| async move {
        let ok = CUSTOM_OPERATORS.to_string() + &role("");
        gate_on(&db, &schema, &ok, Hooks::default()).await.expect("valid operators");
        let bad = ok.replace("YEAR(", "YEARR(");
        let err = gate_on(&db, &schema, &bad, Hooks::default()).await.err().expect("must fail");
        assert!(err.starts_with(r#"custom operator "_year_eq": sql does not run on the database: "#), "{err}");
    })
    .await;
}

/// Builds `yaml` on the database through a [`FaultProxy`] that applies
/// `fault` (pattern, fault). Database calls of the build time out after a
/// second.
async fn through_proxy(
    db: &Db,
    schema: &str,
    yaml: &str,
    fault: Option<(&str, Fault)>,
) -> (Result<Gate, String>, FaultProxy) {
    let (via, proxy) = FaultProxy::open(schema).await;
    if let Some((pattern, fault)) = fault {
        proxy.on(pattern, fault);
    }
    let mut cfg = config(yaml);
    cfg.database.query_timeout_seconds = 1;
    (build_on(db, via, schema, cfg, Hooks::default()).await, proxy)
}

/// The dry run of a role's select filter: a filter the database rejects
/// withholds the relationships into its table, while trouble of the
/// database itself (a timeout, the network, a lock wait, a TiKV timeout)
/// fails the build, so a reload keeps the previous schema instead of
/// publishing one with fields silently missing.
#[tokio::test]
async fn role_filter_dry_run_errors() {
    with_db(&BLOG_DDL[..2], |db, schema| async move {
        let yaml = role(r#"users: {select: {allow: true, filter: "is_public = 1"}}"#);
        let dry_run = format!("SELECT 1 FROM `{schema}`.`users` WHERE (is_public = 1) LIMIT 0");

        let (g, proxy) = through_proxy(&db, &schema, &yaml, None).await;
        let g = g.unwrap_or_else(|e| panic!("build: {e}"));
        assert!(offers(&g, "posts", "author"), "verified: relationships into users are offered");
        assert!(proxy.statements().contains(&dry_run), "{:?}", proxy.statements());

        for code in [1054, 1064, 1146, 1305] {
            let (g, _) = through_proxy(&db, &schema, &yaml, Some((&dry_run, Fault::Error(code, "bad filter")))).await;
            let g = g.unwrap_or_else(|e| panic!("error {code}: the build must succeed: {e}"));
            assert!(!offers(&g, "posts", "author"), "error {code}: author must be withheld");
        }

        let prefix = r#"building schema for role "r": table "users": verifying the select filter: "#;
        for (name, fault, detail) in [
            ("timeout", Fault::Stall, "context deadline exceeded"),
            ("network", Fault::Hangup, ""),
            (
                "lock wait",
                Fault::Error(1205, "Lock wait timeout exceeded"),
                "Error 1205 (HY000): Lock wait timeout exceeded",
            ),
            ("tikv", Fault::Error(9002, "TiKV server timeout"), "Error 9002 (HY000): TiKV server timeout"),
        ] {
            match through_proxy(&db, &schema, &yaml, Some((&dry_run, fault))).await.0 {
                Ok(_) => panic!("{name}: the build must fail"),
                Err(e) => assert!(e.starts_with(prefix) && e.ends_with(detail), "{name}: {e}"),
            }
        }
    })
    .await;
}

/// The probe of the collation framework decides how the case-insensitive
/// operators are rendered; a probe that fails fails the build.
#[tokio::test]
async fn collation_probe() {
    const PROBE: &str = "SELECT _utf8mb4'A' COLLATE utf8mb4_general_ci LIKE _utf8mb4'a'";
    let icontains = r#"{"email": {"_icontains": "ada"}}"#;
    with_db(&BLOG_DDL[..1], move |db, schema| async move {
        let yaml = role("");
        let (g, proxy) = through_proxy(&db, &schema, &yaml, None).await;
        let g = g.unwrap_or_else(|e| panic!("build: {e}"));
        assert!(proxy.statements().iter().any(|s| s == PROBE), "{:?}", proxy.statements());
        assert_eq!(compiled(&g, "users", icontains).0, "`email` LIKE ? ESCAPE '!'", "new collation framework");

        // Old framework: *_ci compares as binary, so LOWER() on both sides.
        let (g, _) = through_proxy(&db, &schema, &yaml, Some((PROBE, Fault::Rewrite("SELECT 0")))).await;
        let g = g.unwrap_or_else(|e| panic!("build: {e}"));
        assert_eq!(compiled(&g, "users", icontains).0, "LOWER(`email`) LIKE LOWER(?) ESCAPE '!'");

        for fault in [Fault::Hangup, Fault::Error(1105, "connection refused")] {
            match through_proxy(&db, &schema, &yaml, Some((PROBE, fault.clone()))).await.0 {
                Ok(_) => panic!("{fault:?}: a failed probe must fail the build"),
                Err(e) => assert!(e.starts_with("checking collation support: "), "{fault:?}: {e}"),
            }
        }
    })
    .await;
}
