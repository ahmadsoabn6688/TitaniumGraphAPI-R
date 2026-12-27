//! Data modeling: views as read-only tables, declared (non-FK)
//! relationships, logical keys and keyless tables, and custom GraphQL names,
//! descriptions and deprecations from the tables: section.

use serde_json::{Value, json};

use self::checks::*;
use crate::harness::{Env, GqlResult, Setup, demo_config, demo_modeling_sql};
use crate::helpers::*;

pub mod checks;

/// Adds a view, a keyless table with a declared key and a keyless table
/// without one to the blog fixture.
const MODELING_SQL: [&str; 6] = [
    "CREATE VIEW post_stats AS
       SELECT p.id AS post_id, p.author_id, COUNT(c.id) AS comment_count
       FROM posts p LEFT JOIN comments c ON c.post_id = p.id
       GROUP BY p.id, p.author_id",
    "CREATE VIEW secret_view AS SELECT id, username, password FROM users",
    "CREATE TABLE tags (
       post_ref BIGINT NOT NULL,
       seq INT NOT NULL,
       label VARCHAR(20) NOT NULL COMMENT 'Tag text'
     ) COMMENT 'Post tags'",
    "INSERT INTO tags VALUES (1, 1, 'math'), (1, 2, 'history'), (3, 1, 'go'), (4, 1, 'math')",
    "CREATE TABLE event_log (
       ts DATETIME NOT NULL,
       level VARCHAR(10) NOT NULL,
       message VARCHAR(100) NOT NULL,
       user_id BIGINT NULL
     ) COMMENT 'Append-only events'",
    "INSERT INTO event_log VALUES
       ('2026-01-01 10:00:00', 'error', 'disk full', 1),
       ('2026-01-01 11:00:00', 'info', 'login', 1),
       ('2026-01-02 09:00:00', 'error', 'timeout', 2),
       ('2026-01-03 09:00:00', 'info', 'logout', NULL)",
];

const MODELING_TABLES_YAML: &str = r#"tables:
  post_stats:
    primary_key: [post_id]
    type_name: PostStats
    description: "Comment statistics per post."
    root_fields:
      connection: postStatsPage
      by_pk: {name: postStats, deprecated: "use posts.stats"}
      aggregate: postStatsAggregate
    columns:
      comment_count: {name: commentCount, description: "Number of comments"}
    relationships:
      post: {type: object, target: posts, mapping: {post_id: id}}
  posts:
    columns:
      body: {deprecated: "use title"}
    relationships:
      stats: {type: object, target: post_stats, mapping: {id: post_id}, deprecated: "experimental"}
      tag_list: {type: array, target: tags, mapping: {id: post_ref}, description: "Tags of the post"}
      writer: {foreign_key: fk_posts_author, description: "The author"}
  tags:
    primary_key: [post_ref, seq]
    columns:
      label: tagLabel
  users:
    relationships:
      events: {type: array, target: event_log, mapping: {id: user_id}}
"#;

/// admin reads everything (views must still be named); author sees its own
/// stats only, tags without seq (so no cursor), and no events; reader has
/// only the "*" wildcard, which never covers a view.
const MODELING_ROLES: &str = r#"roles:
  admin:
    tables:
      "*":
        select: true
        insert: true
        update: true
        delete: true
      post_stats:
        select: true
  author:
    tables:
      users:
        select:
          allow: true
          columns: [id, name]
      posts:
        select: true
      post_stats:
        select:
          allow: true
          filter: "author_id = :jwt.sub"
      tags:
        select:
          allow: true
          columns: [post_ref, label]
  reader:
    tables:
      "*":
        select: true
  anonymous:
    tables:
      posts:
        select:
          allow: true
          columns: [id, author_id, title]
          filter: "published = 1"
      tags:
        select: true
"#;

async fn modeling_env() -> Option<Env> {
    let setup = Setup::default().sql(MODELING_SQL).extra_yaml(MODELING_TABLES_YAML).roles_yaml(MODELING_ROLES);
    Env::new(setup.config(|c| c.schema_gen.descriptions_from_comments = true)).await
}

/// A view is a query-only type with a cursor connection on its declared key,
/// a by-key lookup and aggregates; it has no mutations, its row filter
/// applies, and a role must name it to see it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_views_read_only_with_logical_key() {
    let Some(mut env) = modeling_env().await else { return };
    let admin = env.token("admin", 4);

    let q = "{
        p1: postStatsPage(first: 2) { nodes { post_id commentCount post { title } } page_info { has_next_page end_cursor } total_count }
        one: postStats(post_id: 4) { commentCount }
        postStatsAggregate { count sum { commentCount } }
    }";
    let r = env.must_gql(&admin, q, json!({})).await;
    want_ids("first page", ints(&r, "p1.nodes", "post_id"), &[1, 2]);
    want_int(&r, "p1.nodes.0.commentCount", 2);
    assert_eq!(r.string("p1.nodes.0.post.title"), "Notes on the Analytical Engine");
    want_int(&r, "p1.total_count", 4);
    want_int(&r, "one.commentCount", 2);
    want_int(&r, "postStatsAggregate.count", 4);
    want_int(&r, "postStatsAggregate.sum.commentCount", 5);

    // Second page through the cursor on the declared key.
    let q =
        "query($c: String) { postStatsPage(first: 2, after: $c) { nodes { post_id } page_info { has_next_page } } }";
    let r = env.must_gql(&admin, q, json!({"c": r.string("p1.page_info.end_cursor")})).await;
    want_ids("second page", ints(&r, "postStatsPage.nodes", "post_id"), &[3, 4]);

    // No mutations on the view, even for a role with every write on "*".
    let r = env.must_gql(&admin, r#"{ __type(name: "Mutation") { fields { name } } }"#, json!({})).await;
    for f in r.list("__type.fields") {
        let name = f["name"].as_str().unwrap_or_default();
        assert!(!name.contains("post_stats") && !name.contains("PostStats"), "view has mutation field {name}");
    }

    // The view's row filter applies: author 1 sees only its own posts' stats.
    let author = env.token("author", 1);
    let r = env.must_gql(&author, "{ postStatsPage { nodes { post_id } } }", json!({})).await;
    want_len(&r, "postStatsPage.nodes", 2);
    let r = env.must_gql(&author, "{ postStats(post_id: 3) { commentCount } }", json!({})).await;
    want_null(&r, "postStats");

    // Negative: the "*" wildcard never exposes a view, nor do unnamed views
    // exist at all; anonymous was not granted the view.
    let reader = env.token("reader", 2);
    env.gql(&reader, "{ postStatsPage { nodes { post_id } } }", json!({})).await.must_fail("postStatsPage");
    env.gql(&admin, "{ secret_view_list { password } }", json!({})).await.must_fail("secret_view_list");
    env.gql("", "{ postStatsPage { nodes { post_id } } }", json!({})).await.must_fail("postStatsPage");

    // Negative: granting a write on a view is rejected (hot reload keeps the
    // previous config serving).
    let bad = replace_once(
        MODELING_ROLES,
        "      post_stats:\n        select: true\n",
        "      post_stats:\n        select: true\n        insert: true\n",
    );
    want_err("reload with a write on a view", env.reload(&bad).await, &["view"]);
    env.must_gql(&admin, "{ postStats(post_id: 1) { commentCount } }", json!({})).await;
}

/// Relationships declared by column mapping behave like FK ones (nested
/// lists with args, nested aggregates, relationship filters, the target's
/// row filter) and stay hidden from roles that cannot read the target or the
/// join column.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_declared_relationships() {
    let Some(env) = modeling_env().await else { return };
    let admin = env.token("admin", 4);

    let q = "{ posts_connection { nodes {
        id
        stats { commentCount }
        tag_list(order_by: [{seq: desc}]) { tagLabel }
        tag_list_aggregate { count }
        writer { name }
    } } }";
    let r = env.must_gql(&admin, q, json!({})).await;
    want_int(&r, "posts_connection.nodes.0.stats.commentCount", 2);
    want_int(&r, "posts_connection.nodes.1.stats.commentCount", 0);
    assert_eq!(r.string("posts_connection.nodes.0.tag_list.0.tagLabel"), "history", "seq desc: {}", r.raw);
    want_int(&r, "posts_connection.nodes.0.tag_list_aggregate.count", 2);
    want_int(&r, "posts_connection.nodes.1.tag_list_aggregate.count", 0);
    assert_eq!(r.string("posts_connection.nodes.2.writer.name"), "Grace Hopper", "renamed FK relationship");
    // The renamed FK relationship no longer has its generated name.
    env.gql(&admin, "{ posts_connection { nodes { author { name } } } }", json!({})).await.must_fail("author");

    // Relationship filters through declared relationships (and their renamed
    // columns), in both directions.
    let q = "{ posts_connection(where: {stats: {commentCount: {_gt: 1}}}) { nodes { id } } }";
    want_ids("posts with >1 comment", env.must_gql(&admin, q, json!({})).await.ids("posts_connection.nodes"), &[1, 4]);
    let q = r#"{ posts_connection(where: {tag_list: {tagLabel: {_eq: "math"}}}) { nodes { id } } }"#;
    want_ids("posts tagged math", env.must_gql(&admin, q, json!({})).await.ids("posts_connection.nodes"), &[1, 4]);

    // Array relationship to a keyless table.
    let q = r#"{ users_connection { nodes { id events(where: {level: {_eq: "error"}}) { message } events_aggregate { count } } } }"#;
    let r = env.must_gql(&admin, q, json!({})).await;
    assert_eq!(r.string("users_connection.nodes.0.events.0.message"), "disk full", "user 1 errors: {}", r.raw);
    want_int(&r, "users_connection.nodes.0.events_aggregate.count", 2);
    want_int(&r, "users_connection.nodes.2.events_aggregate.count", 0);

    // The target's row filter applies inside the declared relationship and in
    // filters through it: author 1 cannot see post 4's stats (author 3).
    let author = env.token("author", 1);
    let r = env.must_gql(&author, "{ posts_connection { nodes { id stats { commentCount } } } }", json!({})).await;
    want_int(&r, "posts_connection.nodes.0.stats.commentCount", 2);
    want_int(&r, "posts_connection.nodes.3.id", 4);
    want_null(&r, "posts_connection.nodes.3.stats");
    let q = "{ posts_connection(where: {stats: {commentCount: {_gt: 1}}}) { nodes { id } } }";
    let r = env.must_gql(&author, q, json!({})).await;
    want_ids("author 1 filter through stats", r.ids("posts_connection.nodes"), &[1]);

    // Negative: author cannot read event_log, so users.events does not exist
    // for it, and anonymous cannot read post_stats, so posts.stats does not
    // exist (neither as a field nor in where).
    let q = "{ users_connection { nodes { events { message } } } }";
    env.gql(&author, q, json!({})).await.must_fail("events");
    env.gql("", "{ posts_connection { nodes { stats { commentCount } } } }", json!({})).await.must_fail("stats");
    env.gql("", "{ posts_connection(where: {stats: {}}) { nodes { id } } }", json!({})).await.must_fail("stats");
    // Anonymous reads tags fully, including through the declared relationship
    // (only published posts).
    let r = env.must_gql("", "{ posts_connection { nodes { id tag_list { tagLabel } } } }", json!({})).await;
    want_ids("anonymous posts", r.ids("posts_connection.nodes"), &[1, 3, 4]);
}

/// A table without a primary key gets a bounded list; with a declared key it
/// gets a cursor connection and by-key lookup, but only for roles that can
/// read the whole key.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_keyless_tables() {
    let Some(env) = modeling_env().await else { return };
    let admin = env.token("admin", 4);

    let q = r#"{ event_log_list(limit: 10, where: {level: {_eq: "error"}}) { message } }"#;
    let r = env.must_gql(&admin, q, json!({})).await;
    want_len(&r, "event_log_list", 2);
    let r = env.must_gql(&admin, "{ event_log_list(limit: 1) { message } }", json!({})).await;
    want_len(&r, "event_log_list", 1);
    // No cursor field without a key, and no offset / order_by on the list.
    for (q, want) in [
        ("{ event_log_connection { nodes { message } } }", "event_log_connection"),
        ("{ event_log_list(offset: 1) { message } }", "offset"),
        ("{ event_log_list(order_by: [{ts: desc}]) { message } }", "order_by"),
    ] {
        env.gql(&admin, q, json!({})).await.must_fail(want);
    }

    // Declared key: connection in key order + lookup by the composite key.
    let q = "{
        tags_connection(first: 3) { nodes { post_ref seq tagLabel } page_info { has_next_page } }
        tags_by_pk(post_ref: 1, seq: 2) { tagLabel }
    }";
    let r = env.must_gql(&admin, q, json!({})).await;
    assert_eq!(r.string("tags_connection.nodes.1.tagLabel"), "history", "key order: {}", r.raw);
    assert_eq!(r.string("tags_by_pk.tagLabel"), "history");
    // Writes on a keyless table never use the logical key.
    let q = r#"mutation { update_tags_by_pk(post_ref: 1, seq: 2, _set: {tagLabel: "x"}) { seq } }"#;
    env.gql(&admin, q, json!({})).await.must_fail("update_tags_by_pk");

    // Negative: author cannot read seq, so no cursor over (post_ref, seq) and
    // no by-key lookup: only the bounded list, without seq.
    let author = env.token("author", 1);
    for (q, want) in [
        ("{ tags_connection { nodes { tagLabel } } }", "tags_connection"),
        ("{ tags_by_pk(post_ref: 1, seq: 1) { tagLabel } }", "tags_by_pk"),
        ("{ tags_list { seq } }", "seq"),
        ("{ tags_list(where: {seq: {_eq: 1}}) { tagLabel } }", "seq"),
    ] {
        env.gql(&author, q, json!({})).await.must_fail(want);
    }
    let r = env.must_gql(&author, "{ tags_list(where: {post_ref: {_eq: 1}}) { tagLabel } }", json!({})).await;
    want_len(&r, "tags_list", 2);
}

#[track_caller]
fn field<'a>(r: &'a GqlResult, path: &str, name: &str) -> &'a Value {
    let found = r.list(path).iter().find(|f| f["name"] == name);
    found.unwrap_or_else(|| panic!("{path} has no field {name}: {}", r.raw))
}

/// Renamed types, root fields and columns; config descriptions and
/// deprecations; TiDB comments as descriptions (opt-in).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_custom_names_and_docs() {
    let Some(env) = modeling_env().await else { return };
    let admin = env.token("admin", 4);

    let q = r#"{
        stats: __type(name: "PostStats") { description fields(includeDeprecated: true) { name description isDeprecated deprecationReason } }
        posts: __type(name: "posts") { fields(includeDeprecated: true) { name description isDeprecated deprecationReason } }
        tags: __type(name: "tags") { description fields { name description } }
        events: __type(name: "event_log") { description }
        users: __type(name: "users") { description }
        root: __type(name: "Query") { fields(includeDeprecated: true) { name isDeprecated deprecationReason } }
    }"#;
    let r = env.must_gql(&admin, q, json!({})).await;
    assert_eq!(r.string("stats.description"), "Comment statistics per post.");
    for (path, name, key, want) in [
        ("stats.fields", "commentCount", "description", json!("Number of comments")),
        ("posts.fields", "body", "isDeprecated", json!(true)),
        ("posts.fields", "body", "deprecationReason", json!("use title")),
        ("posts.fields", "stats", "deprecationReason", json!("experimental")),
        ("posts.fields", "writer", "description", json!("The author")),
        ("posts.fields", "tag_list", "description", json!("Tags of the post")),
        ("root.fields", "postStats", "deprecationReason", json!("use posts.stats")),
        // Comments (descriptions_from_comments: true).
        ("tags.fields", "tagLabel", "description", json!("Tag text")),
    ] {
        assert_eq!(field(&r, path, name)[key], want, "{path}.{name}.{key}");
    }
    assert_eq!(r.string("tags.description"), "Post tags");
    assert_eq!(r.string("events.description"), "Append-only events");
    let users = r.string("users.description");
    assert!(users.starts_with("Row of table"), "users (no comment) description = {users:?}");

    // The renamed column is the field name everywhere: output, where,
    // aggregates; the SQL name is gone.
    let q = "{ postStatsAggregate(where: {commentCount: {_gte: 0}}) { max { commentCount } } }";
    env.must_gql(&admin, q, json!({})).await;
    env.gql(&admin, "{ postStatsPage { nodes { comment_count } } }", json!({})).await.must_fail("comment_count");
    let q = "{ post_stats_connection { nodes { post_id } } }";
    env.gql(&admin, q, json!({})).await.must_fail("post_stats_connection");
    // Deprecated fields still work.
    env.must_gql(&admin, "{ postStats(post_id: 1) { commentCount } posts_by_pk(id: 1) { body } }", json!({})).await;
}

/// A tables: entry that does not fit the schema, and a declared name
/// colliding with a generated one, fail the build (a hot reload keeps the
/// previous config serving).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_modeling_config_errors() {
    let Some(mut env) = Env::new(Setup::default()).await else { return };
    let admin = env.token("admin", 4);
    for (name, posts, want) in [
        (
            "object onto non-unique",
            "    relationships:\n      x: {type: object, target: comments, mapping: {id: post_id}}\n",
            "object relationship",
        ),
        (
            "unknown column",
            "    relationships:\n      x: {type: array, target: comments, mapping: {nope: post_id}}\n",
            "no column",
        ),
        (
            "type mismatch",
            "    relationships:\n      x: {type: array, target: comments, mapping: {title: post_id}}\n",
            "join-compatible",
        ),
        ("name collision", "    root_fields:\n      by_pk: users_by_pk\n", "collides"),
        ("column name collision", "    columns:\n      body: title\n", "both map"),
        ("primary key on table with one", "    primary_key: [title]\n", "already has a primary key"),
        (
            "relationship name vs FK name",
            "    relationships:\n      comments: {type: array, target: comments, mapping: {id: post_id}}\n",
            "already used",
        ),
    ] {
        want_err(name, env.reload_extra(&format!("tables:\n  posts:\n{posts}")).await, &[want]);
    }
    // The previous config keeps serving, and a valid tables: block applies.
    env.must_gql(&admin, "{ posts_by_pk(id: 1) { title } }", json!({})).await;
    want_ok("valid reload", env.reload_extra("tables:\n  posts:\n    root_fields:\n      by_pk: post\n").await);
    env.must_gql(&admin, "{ post(id: 1) { title } }", json!({})).await;
    env.gql(&admin, "{ posts_by_pk(id: 1) { title } }", json!({})).await.must_fail("posts_by_pk");
}

/// Runs the modeling examples of the demo gqlgate.yaml (view, logical keys,
/// declared relationships, comments) over the demo seed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_demo_config_modeling() {
    let demo = demo_config();
    let setup = Setup::default().sql([demo_modeling_sql()]).config(move |c| use_demo_schema(c, &demo));
    let Some(env) = Env::new(setup).await else { return };
    let q = r#"{
        posts_connection { nodes { id stats { commentCount } tags { tag } tags_aggregate { count } } }
        post_stats_connection { nodes { post_id commentCount post { title } } }
        post_tags_connection { nodes { post_id tag } }
        __type(name: "post_tags") { description }
    }"#;
    let r = env.must_gql("", q, json!({})).await;
    want_ids("anonymous posts", r.ids("posts_connection.nodes"), &[1, 3, 4]);
    want_int(&r, "posts_connection.nodes.0.stats.commentCount", 2);
    want_int(&r, "posts_connection.nodes.0.tags_aggregate.count", 2);
    want_len(&r, "post_stats_connection.nodes", 3);
    assert_eq!(r.string("__type.description"), "Free-form tags on posts");
    // Negative: anonymous may not read post_stats.author_id; author 1 sees
    // only its own posts' stats.
    env.gql("", "{ post_stats_connection { nodes { author_id } } }", json!({})).await.must_fail("author_id");
    let author = env.token("author", 1);
    let r = env.must_gql(&author, "{ post_stats_connection { nodes { post_id } } }", json!({})).await;
    want_len(&r, "post_stats_connection.nodes", 2);

    // A tag on a draft (post 2) must not reveal the draft to anonymous:
    // neither listed nor confirmed by filtering on its post_id.
    env.exec("INSERT INTO post_tags (post_id, tag) VALUES (2, 'secret')", &[]).await;
    let draft_tags = "{ post_tags_connection(where: {post_id: {_eq: 2}}) { nodes { tag } } }";
    let r = env.must_gql("", draft_tags, json!({})).await;
    want_len(&r, "post_tags_connection.nodes", 0);
    let r = env.must_gql("", "{ post_tags_connection { nodes { post_id } } }", json!({})).await;
    assert!(!ints(&r, "post_tags_connection.nodes", "post_id").contains(&2), "the draft is listed: {}", r.raw);
    let r = env.must_gql(&env.token("admin", 4), draft_tags, json!({})).await;
    want_len(&r, "post_tags_connection.nodes", 1);
}
