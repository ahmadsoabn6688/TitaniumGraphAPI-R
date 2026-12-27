//! End-to-end tests for the `where` surface: string operators, the
//! configurable filter surface (filterable columns, operator allow-lists,
//! custom operators) and filtering through relationships.
//!
//! Fixture recap (testdata/blog.sql): users 1 ada, 2 grace, 3 alan (inactive),
//! 4 root (admin). Posts: 1 "Notes on the Analytical Engine" (ada), 2 "Draft:
//! poetry and math" (ada, the only unpublished one), 3 "Compilers for humans"
//! (grace), 4 "On computable numbers" (alan). Comments: 1 on post 1 by grace,
//! 2 on post 1 by alan, 3 on post 3 by ada, 4 on post 4 by ada, 5 on post 4 by
//! grace.

use gqlgate::Registry;
use gqlgate_config::CustomOperator;
use serde_json::{Value as Json, json};

use crate::harness::{DEFAULT_CONFIG_TEMPLATE, Env, Setup, demo_config, demo_modeling_sql, open_gate};
use crate::helpers::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_string_operators() {
    let setup = Setup::default().sql([
        "INSERT INTO posts (id, author_id, title, body, published) VALUES (5, 1, '50% off_sale!', 'promo', 1)",
        "ALTER TABLE documents ADD COLUMN tag VARCHAR(20) COLLATE utf8mb4_general_ci NULL",
        "UPDATE documents SET tag = 'Alpha' WHERE id = 1",
        "UPDATE documents SET tag = 'beta' WHERE id = 2",
    ]);
    let Some(env) = Env::new(setup).await else { return };
    let admin = env.token("admin", 4);
    let q = "query($w: posts_bool_exp) { posts_connection(where: $w) { nodes { id } } }";
    let post = async |token: &str, label: &str, op: &str, val: &str, want: &[i64]| {
        let vars = json!({"w": {"title": {op: val}}});
        want_ids(label, ids(&env, token, q, "posts_connection.nodes", vars).await, want);
    };

    for (label, op, val, want) in [
        ("_like is case-sensitive on a _bin column", "_like", "%engine%", &[][..]),
        ("_ilike", "_ilike", "%ENGINE%", &[1]),
        ("_nilike", "_nilike", "%DRAFT%", &[1, 3, 4, 5]),
        ("_iregex", "_iregex", "^(notes|on)", &[1, 4]),
        ("_niregex", "_niregex", "^(notes|on)", &[2, 3, 5]),
        ("_icontains", "_icontains", "COMPUT", &[4]),
        ("_contains", "_contains", "the A", &[1]),
        ("_contains is case-sensitive", "_contains", "the a", &[]),
        ("_starts_with", "_starts_with", "Notes", &[1]),
        ("_starts_with is case-sensitive", "_starts_with", "notes", &[]),
        ("_istarts_with", "_istarts_with", "notes", &[1]),
        ("_iends_with", "_iends_with", "NUMBERS", &[4]),
        ("_ends_with", "_ends_with", "sale!", &[5]),
        // % and _ in the value are literals, not wildcards.
        ("_contains %", "_contains", "%", &[5]),
        ("_contains %%", "_contains", "%%", &[]),
        ("_contains 0% o", "_contains", "0% o", &[5]),
        ("_starts_with _", "_starts_with", "_", &[]),
        ("_contains _", "_contains", "_", &[5]),
        ("_ends_with !", "_ends_with", "!", &[5]),
        ("_icontains F_S", "_icontains", "F_S", &[5]),
    ] {
        post(&admin, label, op, val, want).await;
    }

    // On a _ci column the i-variants use the collation, and the
    // case-sensitive literal operators still compare exactly.
    let dq = "query($w: documents_bool_exp) { documents_connection(where: $w) { nodes { id } } }";
    for (label, op, val, want) in [
        ("ci _starts_with exact", "_starts_with", "Alpha", &[1][..]),
        ("ci _starts_with wrong case", "_starts_with", "alpha", &[]),
        ("ci _istarts_with", "_istarts_with", "ALPHA", &[1]),
        ("ci _ilike", "_ilike", "%ETA", &[2]),
        ("ci _iregex", "_iregex", "^(alpha|BETA)$", &[1, 2]),
    ] {
        let vars = json!({"w": {"tag": {op: val}}});
        want_ids(label, ids(&env, &admin, dq, "documents_connection.nodes", vars).await, want);
    }

    // The anonymous row filter still applies (post 2 is unpublished)...
    post("", "anonymous _icontains", "_icontains", "draft", &[]).await;
    post("", "anonymous _istarts_with", "_istarts_with", "n", &[1]).await;
    // ...the demo's anonymous filter surface withholds scan-heavy operators
    // and the body column...
    env.gql("", q, json!({"w": {"title": {"_niregex": "^on"}}})).await.must_fail("_niregex");
    env.gql("", q, json!({"w": {"body": {"_icontains": "x"}}})).await.must_fail("body");
    // ...and hidden columns cannot be probed with the new operators.
    let uq = r#"{ users_connection(where: {email: {_istarts_with: "ada"}}) { nodes { id } } }"#;
    env.gql("", uq, json!(null)).await.must_fail("email");
    let uq = "query($w: users_bool_exp) { users_connection(where: $w) { nodes { id } } }";
    env.gql("", uq, json!({"w": {"email": {"_icontains": "@"}}})).await.must_fail("email");

    // _contains keeps its JSON meaning on JSON columns.
    let jq = "query($v: JSON) { users_connection(where: {metadata: {_contains: $v}}) { nodes { id } } }";
    let got = ids(&env, &admin, jq, "users_connection.nodes", json!({"v": {"tier": "gold"}})).await;
    want_ids("JSON _contains", got, &[1]);

    // String operators are not offered on non-string columns.
    let vq = r#"{ posts_connection(where: {views: {_ilike: "4%"}}) { nodes { id } } }"#;
    env.gql(&admin, vq, json!(null)).await.must_fail("_ilike");

    // They work in aggregates and mutations too.
    let aq = r#"{ posts_aggregate(where: {title: {_istarts_with: "on "}}) { count } }"#;
    want_int(&env.must_gql(&admin, aq, json!(null)).await, "posts_aggregate.count", 1);
    let mq = r#"mutation { update_posts(where: {title: {_contains: "%"}}, _set: {views: 50}) { affected_rows } }"#;
    want_int(&env.must_gql(&admin, mq, json!(null)).await, "update_posts.affected_rows", 1);
    assert_eq!(env.query_int("SELECT views FROM posts WHERE id = 5", &[]).await, 50, "post 5 views");
}

/// Exercises the configurable filter surface.
const FILTER_ROLES: &str = r#"roles:
  admin:
    tables:
      "*":
        select: true
        insert: true
        update: true
        delete: true
  reader:
    tables:
      posts:
        select:
          allow: true
          columns: [id, author_id, title, body, published, published_on]
          filterable_columns:
            id: all
            author_id: all
            title: [_eq, _istarts_with]
            published_on: all
          filter_relationships: [author]
      users:
        select:
          allow: true
          columns: [id, name, email]
          filter_operators: [_eq, _in]
      comments:
        select: true
  member:
    tables:
      users:
        select:
          allow: true
          columns: [id, name]
          filter: "id = :jwt.sub"
      posts:
        select: true
  postsonly:
    tables:
      posts:
        select: true
  leaky:
    tables:
      users:
        select:
          allow: true
          filter: "published = 1"
      posts:
        select: true
  anonymous:
    tables:
      posts:
        select: true
"#;

const CUSTOM_OPS: &str = r#"  custom_operators:
    - name: _year_eq
      argument: Int
      applies_to: [Date, DateTime]
      sql: "YEAR({column}) = {value}"
    - name: _len_gt
      argument: Int
      applies_to: [String]
      sql: "CHAR_LENGTH({column}) > {value}"
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_filter_surface() {
    let page_size = "  max_page_size: 200\n";
    let template = DEFAULT_CONFIG_TEMPLATE.replacen(page_size, &format!("{page_size}{CUSTOM_OPS}"), 1);
    let setup = Setup::default().roles_yaml(FILTER_ROLES).config_template(template);
    let Some(mut env) = Env::new(setup).await else { return };
    let admin = env.token("admin", 4);
    let reader = env.token("reader", 1);
    let q = "query($w: posts_bool_exp) { posts_connection(where: $w) { nodes { id } } }";
    let posts = |token: &str, w: Json| ids(&env, token, q, "posts_connection.nodes", json!({"w": w}));

    // The reader's where type only carries the configured surface.
    assert_eq!(
        input_field_names(&env, &reader, "posts_bool_exp").await,
        ["_and", "_not", "_or", "author", "author_id", "id", "published_on", "title"],
        "reader posts_bool_exp"
    );
    assert_eq!(
        input_field_names(&env, &reader, "posts_title_comparison_exp").await,
        ["_eq", "_istarts_with"],
        "reader title operators"
    );
    assert_eq!(
        input_field_names(&env, &reader, "users_name_comparison_exp").await,
        ["_eq", "_in"],
        "reader users.name operators"
    );
    // The admin keeps the full, shared comparison types.
    let names = input_field_names(&env, &admin, "String_comparison_exp").await;
    for op in ["_like", "_len_gt"] {
        assert!(names.iter().any(|n| n == op), "admin String_comparison_exp = {names:?}, want {op}");
    }

    // Allowed: configured columns/operators and the author relationship.
    want_ids("reader _istarts_with", posts(&reader, json!({"title": {"_istarts_with": "notes"}})).await, &[1]);
    want_ids("reader author", posts(&reader, json!({"author": {"name": {"_eq": "Ada Lovelace"}}})).await, &[1, 2]);
    want_ids("reader custom op on Date", posts(&reader, json!({"published_on": {"_year_eq": 2026}})).await, &[1, 3, 4]);

    // Negative: operators, columns and relationships outside the surface,
    // whether inline or smuggled in through variables.
    env.gql(&reader, r#"{ posts_connection(where: {title: {_like: "%"}}) { nodes { id } } }"#, json!(null))
        .await
        .must_fail("_like");
    for (w, want) in [
        (json!({"title": {"_len_gt": 3}}), "_len_gt"),
        (json!({"body": {"_eq": "x"}}), "body"),
        (json!({"published": {"_eq": false}}), "published"),
        (json!({"comments": {}}), "comments"),
        (json!({"author": {"name": {"_ilike": "%ada%"}}}), "_ilike"),
    ] {
        env.gql(&reader, q, json!({"w": w})).await.must_fail(want);
    }
    // Non-filterable columns stay selectable.
    let r = env.must_gql(&reader, "{ posts_by_pk(id: 2) { body published } }", json!(null)).await;
    want_string(&r, "posts_by_pk.body", "Unpublished musings.");

    // Custom operators for the unrestricted admin.
    want_ids("admin _len_gt", posts(&admin, json!({"title": {"_len_gt": 25}})).await, &[1]);
    let uq = "{ users_connection(where: {created_at: {_year_eq: 1999}}) { nodes { id } } }";
    want_ids("admin _year_eq on DateTime", ids(&env, &admin, uq, "users_connection.nodes", json!(null)).await, &[]);
    want_ids("admin unrestricted", posts(&admin, json!({"body": {"_icontains": "cobol"}})).await, &[3]);

    // The target table's row filter applies inside relationship filters,
    // with its JWT claims bound: member (sub 2) only "sees" user 2.
    let member = env.token("member", 2);
    want_ids("member author:{}", posts(&member, json!({"author": {}})).await, &[3]);
    want_ids("member _not author:{}", posts(&member, json!({"_not": {"author": {}}})).await, &[1, 2, 4]);
    want_ids("admin author:{}", posts(&admin, json!({"author": {}})).await, &[1, 2, 3, 4]);

    // A role that cannot select the target gets no relationship filter.
    let by_author = json!({"w": {"author": {}}});
    env.gql(&env.token("postsonly", 1), q, by_author.clone()).await.must_fail("author");

    // A target row filter that does not resolve against its own table
    // ("published" is a posts column, not a users one) must never be embedded
    // in a correlated subquery, where it would silently bind to the outer
    // posts row. The gateway starts, but withholds the relationship.
    let leaky = env.token("leaky", 1);
    let names = input_field_names(&env, &leaky, "posts_bool_exp").await;
    assert!(!names.iter().any(|n| n == "author"), "leaky must not get the author relationship filter: {names:?}");
    env.gql(&leaky, q, by_author.clone()).await.must_fail("author");

    // A custom operator whose SQL does not run fails startup.
    let mut bad = env.config.clone();
    bad.schema_gen.custom_operators = vec![CustomOperator {
        name: "_bad".to_owned(),
        argument: "Int".to_owned(),
        sql: "NO_SUCH_FN({column}) = {value}".to_owned(),
        ..Default::default()
    }];
    match open_gate(&bad, Registry::default()).await {
        Ok(gate) => {
            gate.close().await;
            panic!("a custom operator with invalid SQL must fail startup");
        }
        Err(e) => assert!(e.contains("_bad"), "startup error should name the operator: {e}"),
    }

    // Hot reload rebuilds the surface: drop the reader's relationship filters.
    let roles = FILTER_ROLES.replacen("filter_relationships: [author]", "filter_relationships: []", 1);
    env.reload(&roles).await.expect("reload");
    env.gql(&reader, q, by_author).await.must_fail("author");
    let got = ids(&env, &reader, q, "posts_connection.nodes", json!({"w": {"title": {"_istarts_with": "on"}}})).await;
    want_ids("reader after reload", got, &[4]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_relationship_filters() {
    let Some(env) = Env::new(Setup::default()).await else { return };
    let admin = env.token("admin", 4);
    let pq = "query($w: posts_bool_exp) { posts_connection(where: $w) { nodes { id } total_count } }";
    let uq = "query($w: users_bool_exp) { users_connection(where: $w) { nodes { id } } }";
    let cq = "query($w: comments_bool_exp) { comments_connection(where: $w) { nodes { id } } }";
    let posts = |token: &str, w: Json| ids(&env, token, pq, "posts_connection.nodes", json!({"w": w}));
    let users = |token: &str, w: Json| ids(&env, token, uq, "users_connection.nodes", json!({"w": w}));
    let by_ada = json!({"author": {"name": {"_eq": "Ada Lovelace"}}});

    // Object relationship: the related row matches.
    want_ids("author name", posts(&admin, by_ada.clone()).await, &[1, 2]);
    // Array relationship: at least one related row matches; {} = has any; _not = has none.
    want_ids("has comments", posts(&admin, json!({"comments": {}})).await, &[1, 3, 4]);
    want_ids("no comments", posts(&admin, json!({"_not": {"comments": {}}})).await, &[2]);
    want_ids(
        "users with an unpublished post",
        users(&admin, json!({"posts": {"published": {"_eq": false}}})).await,
        &[1],
    );
    want_ids("users without posts", users(&admin, json!({"_not": {"posts": {}}})).await, &[4]);

    // An _and inside an array relationship is ONE EXISTS (the same comment
    // must satisfy both); two relationship predicates may match different rows.
    let (by_grace, inspired) = (json!({"user_id": {"_eq": 2}}), json!({"body": {"_icontains": "inspired"}}));
    want_ids("same comment", posts(&admin, json!({"comments": {"_and": [by_grace, inspired]}})).await, &[]);
    want_ids(
        "different comments",
        posts(&admin, json!({"_and": [{"comments": by_grace}, {"comments": inspired}]})).await,
        &[1],
    );
    want_ids(
        "_or across relationships",
        posts(
            &admin,
            json!({"_or": [{"author": {"is_active": {"_eq": false}}}, {"comments": {"body": {"_icontains": "cobol"}}}]}),
        )
        .await,
        &[3, 4],
    );

    // Nesting: users whose posts received a comment from Grace.
    want_ids(
        "nested",
        users(&admin, json!({"posts": {"comments": {"user": {"name": {"_eq": "Grace Hopper"}}}}})).await,
        &[1, 3],
    );
    let on_inactive = json!({"w": {"post": {"author": {"is_active": {"_eq": false}}}}});
    want_ids(
        "comments on inactive authors' posts",
        ids(&env, &admin, cq, "comments_connection.nodes", on_inactive).await,
        &[4, 5],
    );

    // Works in total_count, aggregates, nested relationship where args and pagination.
    want_int(&env.must_gql(&admin, pq, json!({"w": by_ada})).await, "posts_connection.total_count", 2);
    let q = r#"{ posts_aggregate(where: {comments: {user: {name: {_eq: "Ada Lovelace"}}}}) { count sum { views } } }"#;
    want_int(&env.must_gql(&admin, q, json!(null)).await, "posts_aggregate.count", 2);
    let q = "{ users_by_pk(id: 1) { posts(where: {comments: {}}) { id } } }";
    want_ids("nested relationship where arg", ids(&env, &admin, q, "users_by_pk.posts", json!(null)).await, &[1]);
    let q = "{ users_connection(where: {posts: {}}) { nodes { id posts(where: {_not: {comments: {}}}) { id } } } }";
    let got = ids(&env, &admin, q, "users_connection.nodes.0.posts", json!(null)).await;
    want_ids("batched nested where", got, &[2]);
    let q = "{ posts_connection(first: 1, where: {comments: {}}) { nodes { id } page_info { end_cursor } } }";
    let r = env.must_gql(&admin, q, json!(null)).await;
    let cursor = r.string("posts_connection.page_info.end_cursor");
    let q = "query($a: String) { posts_connection(first: 5, after: $a, where: {comments: {}}) { nodes { id } } }";
    want_ids("second page", ids(&env, &admin, q, "posts_connection.nodes", json!({"a": cursor})).await, &[3, 4]);

    // The author role reads users through a column subset; is_active is in it.
    let author = env.token("author", 1);
    want_ids("author role via is_active", posts(&author, json!({"author": {"is_active": {"_eq": false}}})).await, &[4]);

    // Negative RBAC for anonymous: the TARGET's row filter is applied inside
    // the subquery (post 2 is unpublished, so it cannot be matched)...
    let draft = json!({"posts": {"title": {"_icontains": "draft"}}});
    want_ids("admin sees the draft through users.posts", users(&admin, draft.clone()).await, &[1]);
    want_ids("anonymous cannot match the hidden draft", users("", draft).await, &[]);
    want_ids("anonymous: users with no VISIBLE posts", users("", json!({"_not": {"posts": {}}})).await, &[4]);
    // ...and hidden target columns cannot be filtered on through a relationship.
    env.gql("", uq, json!({"w": {"posts": {"published": {"_eq": false}}}})).await.must_fail("published");
    // The target's filter surface applies too (anonymous may not regex titles).
    env.gql("", uq, json!({"w": {"posts": {"title": {"_iregex": "draft"}}}})).await.must_fail("_iregex");
    env.gql("", pq, json!({"w": {"author": {"email": {"_eq": "ada@example.com"}}}})).await.must_fail("email");
    env.gql("", "{ users_connection(where: {posts: {published: {_eq: false}}}) { nodes { id } } }", json!(null))
        .await
        .must_fail("published");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_relationship_filter_mutations() {
    let setup = Setup::default().sql([
        "CREATE TABLE categories (
            id BIGINT PRIMARY KEY,
            parent_id BIGINT NULL,
            name VARCHAR(50) NOT NULL,
            CONSTRAINT fk_categories_parent FOREIGN KEY (parent_id) REFERENCES categories (id)
        )",
        "INSERT INTO categories (id, parent_id, name) VALUES (1, NULL, 'root'), (2, 1, 'books'), (3, 2, 'scifi'), \
         (4, 1, 'music')",
    ]);
    let Some(env) = Env::new(setup).await else { return };
    let admin = env.token("admin", 4);

    // Self-referential relationships: "parent" (object) and "categories"
    // (array of children), each nesting level aliased.
    let q = r#"{ categories_connection(where: {parent: {parent: {name: {_eq: "root"}}}}) { nodes { id } } }"#;
    want_ids("grandchildren of root", ids(&env, &admin, q, "categories_connection.nodes", json!(null)).await, &[3]);
    let q = "{ categories_connection(where: {categories: {categories: {}}}) { nodes { id } } }";
    want_ids("has grandchildren", ids(&env, &admin, q, "categories_connection.nodes", json!(null)).await, &[1]);

    // UPDATE/DELETE whose where reads the same table through a relationship
    // (the MySQL error-1093 shape) works on TiDB.
    let q = r#"mutation { update_categories(where: {categories: {}}, _set: {name: "branch"}) { affected_rows } }"#;
    // categories 1 and 2 have children
    want_int(&env.must_gql(&admin, q, json!(null)).await, "update_categories.affected_rows", 2);
    let q = "mutation { delete_categories(where: {_not: {categories: {}}, parent: {id: {_eq: 1}}}) { affected_rows } }";
    // leaf 4 under root
    want_int(&env.must_gql(&admin, q, json!(null)).await, "delete_categories.affected_rows", 1);
    let left = env.query_string("SELECT GROUP_CONCAT(id ORDER BY id) FROM categories", &[]).await;
    assert_eq!(left, "1,2,3", "categories left");
    let names = env.query_string("SELECT GROUP_CONCAT(name ORDER BY id) FROM categories", &[]).await;
    assert_eq!(names, "branch,branch,scifi", "category names");
    let q = "mutation { update_posts(where: {author: {posts: {id: {_eq: 2}}}}, _set: {views: 7}) { affected_rows } }";
    // the posts of the author of post 2
    want_int(&env.must_gql(&admin, q, json!(null)).await, "update_posts.affected_rows", 2);

    // The role's delete filter still applies on top of a relationship where:
    // grace (author 2) may delete her own comments and comments on her posts.
    let grace = env.token("author", 2);
    let q = "mutation { delete_comments(where: {post: {author_id: {_eq: 1}}}) { affected_rows } }";
    // on ada's posts, only her own
    want_int(&env.must_gql(&grace, q, json!(null)).await, "delete_comments.affected_rows", 1);
    let n = env.query_int("SELECT COUNT(*) FROM comments WHERE id IN (1, 2)", &[]).await;
    assert_eq!(n, 1, "comments 1,2 remaining, want alan's");
    let q = r#"mutation { delete_comments(where: {post: {title: {_starts_with: "Compilers"}}}) { affected_rows } }"#;
    want_int(&env.must_gql(&grace, q, json!(null)).await, "delete_comments.affected_rows", 1);
    // Anonymous has no mutations at all.
    env.gql("", "mutation { delete_comments(where: {post: {}}) { affected_rows } }", json!(null)).await.must_fail("");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_relationship_filter_nearest() {
    let setup = Setup::default().sql([
        "CREATE TABLE doc_tags (
            id BIGINT AUTO_INCREMENT PRIMARY KEY,
            doc_id BIGINT NOT NULL,
            tag VARCHAR(20) NOT NULL,
            CONSTRAINT fk_doc_tags_doc FOREIGN KEY (doc_id) REFERENCES documents (id)
        )",
        "INSERT INTO doc_tags (doc_id, tag) VALUES (1, 'red'), (3, 'red'), (2, 'blue')",
    ]);
    let Some(env) = Env::new(setup).await else { return };
    let q = r#"query($w: documents_bool_exp) {
        documents_nearest_by_embedding(to: "[1,2,3]", first: 5, where: $w) { node { id } }
    }"#;
    let r = env.must_gql(&env.token("admin", 4), q, json!({"w": {"doc_tags": {"tag": {"_eq": "red"}}}})).await;
    let n = r.list("documents_nearest_by_embedding").len();
    let got: Vec<i64> = (0..n).map(|i| r.int(&format!("documents_nearest_by_embedding.{i}.node.id"))).collect();
    want_ids("nearest red", got, &[1, 3]);
    // Anonymous can read documents but not doc_tags: no such filter for it.
    env.gql("", q, json!({"w": {"doc_tags": {}}})).await.must_fail("doc_tags");
}

/// Opens the gateway with the roles and custom operators of the demo
/// gqlgate.yaml (over the same blog schema the demo seeds), so the documented
/// examples keep working.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_demo_config_filters() {
    if std::env::var_os(crate::harness::ENV_DSN).is_none() {
        return;
    }
    let demo = demo_config();
    let setup = Setup::default().sql([demo_modeling_sql()]).config(|c| {
        c.roles = demo.roles;
        c.schema_gen.custom_operators = demo.schema_gen.custom_operators;
        c.tables = demo.tables;
        c.json_types = demo.json_types;
        c.native_queries = demo.native_queries;
    });
    let Some(env) = Env::new(setup).await else { return };

    let q = r#"{ posts_connection(where: {published_on: {_year_eq: 2026}, author: {name: {_eq: "Ada Lovelace"}}, title: {_istarts_with: "notes"}}) { nodes { id } } }"#;
    want_ids("anonymous demo filter", ids(&env, "", q, "posts_connection.nodes", json!(null)).await, &[1]);
    env.gql("", r#"{ posts_connection(where: {title: {_ilike: "%a%"}}) { nodes { id } } }"#, json!(null))
        .await
        .must_fail("_ilike");

    let admin = env.token("admin", 4);
    let q =
        r#"{ users_connection(where: {posts: {comments: {user: {name: {_eq: "Grace Hopper"}}}}}) { nodes { id } } }"#;
    let got = ids(&env, &admin, q, "users_connection.nodes", json!(null)).await;
    want_ids("admin demo relationship filter", got, &[1, 3]);
}
