//! The request runtime: role selection through the role header (allowed roles
//! from a claim, an identity column or a role table), concurrent query root
//! fields, hook-provided object fields on table types and typed JSON columns.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use gqlgate::Registry;
use gqlgate_config::{AllowedRolesTable, Config, DEFAULT_ROLE_HEADER, RoleLookup};
use gqlgate_graphql::{FieldError, InputValueDef, TypeRef, Value};
use gqlgate_schema::{ObjectField, ObjectFieldParams, ObjectFieldResolver};
use serde_json::json;

use crate::harness::{DEFAULT_CONFIG_TEMPLATE, Env, GqlResult, Setup, demo_config, demo_modeling_sql, open_gate};
use crate::helpers::*;
use crate::modeling::checks::*;

/// The default config with other jwt settings in place of its role_claim
/// line.
fn jwt_template(jwt_yaml: &str) -> String {
    replace_once(DEFAULT_CONFIG_TEMPLATE, "  role_claim: role\n", jwt_yaml)
}

/// A request naming a role in the role header ("" = no such header).
async fn as_role(env: &Env, token: &str, role: &str, query: &str) -> GqlResult {
    let bearer = format!("Bearer {token}");
    let mut headers = Vec::new();
    if !token.is_empty() {
        headers.push(("Authorization", bearer.as_str()));
    }
    if !role.is_empty() {
        headers.push((DEFAULT_ROLE_HEADER, role));
    }
    env.do_(&headers, query, json!({})).await
}

/// The request is refused with 403 and no data, never served as some other
/// role.
async fn want_forbidden(env: &Env, what: &str, token: &str, role: &str) {
    let r = as_role(env, token, role, "{ _role }").await;
    assert_eq!(r.status, 403, "{what}: want 403, got HTTP {}: {}", r.status, r.raw);
    assert!(r.data.is_null(), "{what}: a refused request must carry no data: {}", r.raw);
}

// --- allowed roles + role header ---------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_role_header_from_claim() {
    let template = jwt_template("  role_claim: role\n  allowed_roles_claim: app.roles\n");
    let Some(env) = Env::new(Setup::default().config_template(template)).await else { return };
    let token = env.token_with("author", 1, json!({"app": {"roles": ["admin"]}}));
    let q = "{ _role users_connection { nodes { id email } } }";

    // No header: the default role from the role claim, which cannot read
    // email.
    env.gql(&token, q, json!({})).await.must_fail("email");
    want_string(&env.must_gql(&token, "{ _role }", json!({})).await, "_role", "author");
    // The header switches to an allowed role for this request only.
    let r = as_role(&env, &token, "admin", q).await.must_ok();
    want_string(&r, "_role", "admin");
    want_string(&r, "users_connection.nodes.0.email", "ada@example.com");
    // Naming the default role is fine.
    want_string(&as_role(&env, &token, "author", "{ _role }").await.must_ok(), "_role", "author");

    let plain = env.token("author", 2); // no allowed roles at all
    let ghost = env.token_with("author", 1, json!({"app": {"roles": ["superuser"]}}));
    for (what, token, role) in [
        ("role not in the allowed list", plain.as_str(), "admin"),
        ("allowed but not configured", &ghost, "superuser"),
        ("anonymous cannot pick a role", "", "admin"),
        ("anonymous cannot pick author", "", "author"),
        ("allowed list does not include", &token, "anonymous"),
    ] {
        want_forbidden(&env, what, token, role).await;
    }
    // Anonymous without a header keeps working, and may name itself.
    for role in ["", "anonymous"] {
        want_string(&as_role(&env, "", role, "{ _role }").await.must_ok(), "_role", "anonymous");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_role_header_without_allowed_roles() {
    // The default config has no allowed-roles source.
    let Some(env) = Env::new(Setup::default()).await else { return };
    let token = env.token_with("author", 1, json!({"roles": ["admin"]}));
    want_forbidden(&env, "no allowed-roles source", &token, "admin").await;
    want_string(&as_role(&env, &token, "author", "{ _role }").await.must_ok(), "_role", "author");
    // Without the header nothing changes.
    want_string(&env.must_gql(&token, "{ _role }", json!({})).await, "_role", "author");
}

const LOOKUP_JWT: &str = "  role_lookup:\n    table: users\n    id_claim: sub\n";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_role_header_from_identity_column() {
    let setup = Setup::default()
        .sql([
            "ALTER TABLE users ADD COLUMN allowed_roles VARCHAR(200) NULL",
            r#"UPDATE users SET allowed_roles = '["admin"]' WHERE id = 1"#,
            "UPDATE users SET allowed_roles = 'admin, author' WHERE id = 2",
        ])
        .config_template(jwt_template(&format!("{LOOKUP_JWT}    allowed_roles_column: allowed_roles\n")));
    let Some(env) = Env::new(setup).await else { return };
    let ada = env.sign_claims(json!({"sub": 1})); // author; may be admin (JSON list)
    let grace = env.sign_claims(json!({"sub": 2})); // author; may be admin (comma list)
    let alan = env.sign_claims(json!({"sub": 3})); // author; NULL list
    let gone = env.sign_claims(json!({"sub": 99})); // no identity row

    for token in [&ada, &grace] {
        let r = as_role(&env, token, "admin", "{ _role users_connection { nodes { email } } }").await.must_ok();
        want_string(&r, "_role", "admin");
        want_len(&r, "users_connection.nodes", 4);
    }
    // The default role comes from the role column.
    want_string(&env.must_gql(&ada, "{ _role }", json!({})).await, "_role", "author");
    for (what, token, role) in [
        ("NULL allowed list", alan.as_str(), "admin"),
        ("deleted identity", &gone, "author"),
        ("unconfigured role", &ada, "editor"),
        ("anonymous switches", "", "admin"),
    ] {
        want_forbidden(&env, what, token, role).await;
    }
    // A revoked grant takes effect on the next request (no cache configured).
    env.exec("UPDATE users SET allowed_roles = NULL WHERE id = 1", &[]).await;
    want_forbidden(&env, "revoked", &ada, "admin").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_role_header_from_role_table() {
    let table = "    allowed_roles_table: {table: user_roles, id_column: uid, role_column: role_name}\n";
    let setup = Setup::default()
        .sql([
            "CREATE TABLE user_roles (uid BIGINT NOT NULL, role_name VARCHAR(32) NOT NULL, PRIMARY KEY (uid, role_name))",
            "INSERT INTO user_roles VALUES (2, 'admin'), (2, 'anonymous')",
        ])
        .config_template(jwt_template(&format!("{LOOKUP_JWT}{table}")));
    let Some(env) = Env::new(setup).await else { return };
    let ada = env.sign_claims(json!({"sub": 1}));
    let grace = env.sign_claims(json!({"sub": "2"})); // string ids bind too

    want_string(&as_role(&env, &grace, "admin", "{ _role }").await.must_ok(), "_role", "admin");
    // As anonymous she sees only published posts.
    let r = as_role(&env, &grace, "anonymous", "{ _role posts_connection { nodes { id } } }").await.must_ok();
    want_string(&r, "_role", "anonymous");
    want_len(&r, "posts_connection.nodes", 3);
    want_forbidden(&env, "ada has no admin row", &ada, "admin").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_role_lookup_allowed_roles_startup_checks() {
    let Some(env) = Env::new(Setup::default()).await else { return };
    let missing_column = |lookup: &mut RoleLookup| lookup.allowed_roles_column = "nope".into();
    let missing_table = |lookup: &mut RoleLookup| {
        lookup.allowed_roles_table = Some(AllowedRolesTable {
            table: "nope".into(),
            schema: lookup.schema.clone(),
            id_column: "user_id".into(),
            role_column: "role".into(),
        });
    };
    for (what, edit) in
        [("missing column", &missing_column as &(dyn Fn(&mut RoleLookup) + Sync)), ("missing table", &missing_table)]
    {
        let mut config = env.config.clone();
        config.jwt.role_lookup = RoleLookup {
            table: "users".into(),
            schema: env.db_name.clone(),
            id_claim: "sub".into(),
            id_column: "id".into(),
            role_column: "role".into(),
            ..Default::default()
        };
        edit(&mut config.jwt.role_lookup);
        want_err(what, open_gate(&config, Registry::default()).await, &["nope"]);
    }
}

/// role_lookup.active_column refuses a deactivated user exactly like one
/// that does not exist, and an integer id column takes only integer ids: a
/// string the database would cast to some user's id is a bad token.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_role_lookup_active_users_and_integer_ids() {
    let jwt = format!("{LOOKUP_JWT}    active_column: is_active\n");
    let Some(env) = Env::new(Setup::default().config_template(jwt_template(&jwt))).await else { return };
    let status = async |claims: serde_json::Value| {
        let r = env.gql(&env.sign_claims(claims), "{ _role }", json!({})).await;
        (r.status, r.raw)
    };
    let ada = env.sign_claims(json!({"sub": 1}));
    want_string(&env.must_gql(&ada, "{ _role }", json!({})).await, "_role", "author");
    // Alan (user 3) is inactive in the fixture.
    for sub in [3, 99] {
        let (code, body) = status(json!({"sub": sub})).await;
        assert_eq!(code, 403, "user {sub}: {body}");
        assert!(body.contains(&format!(r#"no identity found for token sub \"{sub}\""#)), "user {sub}: {body}");
    }
    // A deactivation applies to the next request (no cache configured).
    env.exec("UPDATE users SET is_active = 0 WHERE id = 1", &[]).await;
    assert_eq!(env.gql(&ada, "{ _role }", json!({})).await.status, 403);

    want_string(&env.must_gql(&env.sign_claims(json!({"sub": "2"})), "{ _role }", json!({})).await, "_role", "author");
    for sub in ["2 OR 1=1", "2-abc", "2.0", " 2", ""] {
        let (code, body) = status(json!({"sub": sub})).await;
        assert_eq!(code, 401, "sub {sub:?}: {body}");
        assert!(body.contains(r#"token claim \"sub\" must be an integer user id"#), "sub {sub:?}: {body}");
    }

    // The active column must exist.
    let mut config = env.config.clone();
    config.jwt.role_lookup.active_column = "enabled".into();
    want_err("missing active column", open_gate(&config, Registry::default()).await, &["enabled", "active_column"]);
}

/// jwt.max_token_lifetime_seconds refuses tokens valid for longer than that,
/// tokens issued in the future are refused, and the gateway's own tokens fit
/// the cap.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_token_lifetime_and_issue_time() {
    let Some(env) = Env::new(Setup::default().config(|c| c.jwt.max_token_lifetime_seconds = 600)).await else {
        return;
    };
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let q = "{ _role }";
    want_string(&env.must_gql(&env.token("author", 1), q, json!({})).await, "_role", "author");
    for (what, claims, want) in [
        ("a day", json!({"role": "author", "exp": now + 86_400}), "token expires too late"),
        ("issued later", json!({"role": "author", "exp": now + 60, "iat": now + 3600}), "token used before issued"),
    ] {
        let r = env.gql(&env.sign_claims(claims), q, json!({})).await;
        assert_eq!(r.status, 401, "{what}: {}", r.raw);
        assert!(r.raw.contains(want), "{what}: {}", r.raw);
    }
    let fits = json!({"role": "author", "exp": now + 590, "iat": now - 86_400});
    want_string(&env.must_gql(&env.sign_claims(fits), q, json!({})).await, "_role", "author");
}

// --- concurrent root fields --------------------------------------------------

const SLOW_TABLES: &str = "tables:\n  slow_users:\n    primary_key: [id]\n";

const SLOW_ROLES: &str = r#"roles:
  admin:
    tables:
      "*":
        select: true
      slow_users:
        select: true
  author:
    tables:
      posts:
        select: true
      slow_users:
        select:
          allow: true
          columns: [id, slept]
  anonymous:
    tables:
      posts:
        select:
          allow: true
          columns: [id, title]
          filter: "published = 1"
"#;

/// Adds a view whose every row takes 0.4s to produce (SLEEP runs per output
/// row), so overlapping root fields are measurable.
fn slow_setup() -> Setup {
    let view = "CREATE VIEW slow_users AS SELECT id, name, SLEEP(0.4) AS slept FROM users";
    Setup::default().sql([view]).extra_yaml(SLOW_TABLES).roles_yaml(SLOW_ROLES)
}

/// Three 0.4s root fields (the Go suite's request).
async fn time_slow_fields(env: &Env, token: &str) -> Duration {
    // As in the Go suite: SLEEP runs for every row the view produces, whatever
    // the query selects, so each root field takes 0.4s.
    let q = "{ a: slow_users_by_pk(id: 1) { id slept } b: slow_users_by_pk(id: 2) { id }
        c: slow_users_by_pk(id: 3) { id } }";
    let start = Instant::now();
    let r = env.must_gql(token, q, json!({})).await;
    let took = start.elapsed();
    want_int(&r, "a.id", 1);
    want_int(&r, "b.id", 2);
    want_int(&r, "c.id", 3);
    took
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_concurrent_root_fields() {
    let Some(parallel) = Env::new(slow_setup()).await else { return };
    let one_by_one = slow_setup().config(|c| c.server.max_parallel_root_fields = 1);
    let Some(serial) = Env::new(one_by_one).await else { return };
    assert_eq!(parallel.config.server.max_parallel_root_fields, 4, "default cap");
    let (admin, author) = (parallel.token("admin", 4), parallel.token("author", 1));

    // About 0.4s together, 1.2s one after another.
    for (role, token) in [("admin", &admin), ("author", &author)] {
        let took = time_slow_fields(&parallel, token).await;
        assert!(took <= Duration::from_millis(1000), "{role}: {took:?}; the root fields did not overlap");
    }
    let took = time_slow_fields(&serial, &serial.token("admin", 4)).await;
    assert!(took >= Duration::from_millis(1150), "{took:?}; max_parallel_root_fields: 1 must run them one by one");

    // Negative RBAC holds per root field: author cannot read slow_users.name,
    // and anonymous has no slow_users at all.
    let q = "{ a: slow_users_by_pk(id: 1) { name } b: posts_aggregate { count } }";
    parallel.gql(&author, q, json!({})).await.must_fail("name");
    let q = "{ a: slow_users_by_pk(id: 1) { id } b: posts_aggregate { count } }";
    parallel.gql("", q, json!({})).await.must_fail("slow_users_by_pk");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_concurrent_root_fields_results() {
    let query = "query Dash($min: BigInt) {
        a: posts_aggregate { count }
        b: posts_connection(first: 2, where: {id: {_gte: $min}}) { nodes { id title author { name } comments { body user { name } } } page_info { has_next_page } }
        c: users_connection { nodes { id posts_aggregate { count } } }
        d: comments_by_pk(id: 1) { body post { title } }
        ...More
        _role
    }
    fragment More on Query { e: posts_by_pk(id: 2) { title } }";
    // The same request against a parallel and a serial gateway gives the same
    // response, per role.
    let Some(parallel) = Env::new(Setup::default()).await else { return };
    let one_by_one = Setup::default().config(|c| c.server.max_parallel_root_fields = 1);
    let Some(serial) = Env::new(one_by_one).await else { return };
    for role in ["admin", "author"] {
        let p = parallel.must_gql(&parallel.token(role, 1), query, json!({"min": 1})).await;
        let s = serial.must_gql(&serial.token(role, 1), query, json!({"min": 1})).await;
        assert_eq!(p.raw, s.raw, "{role}: parallel and serial responses differ");
    }
    // Anonymous: published posts only, in every root field.
    let q = "{ a: posts_aggregate { count } b: posts_connection { nodes { id } } c: posts_by_pk(id: 2) { id } }";
    let r = parallel.must_gql("", q, json!({})).await;
    want_int(&r, "a.count", 3);
    want_len(&r, "b.nodes", 3);
    want_null(&r, "c");
    let q = "{ a: posts_aggregate { count } b: users_connection { nodes { email } } }";
    parallel.gql("", q, json!({})).await.must_fail("email");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_concurrent_root_fields_limits() {
    let Some(env) = Env::new(Setup::default().config(|c| c.server.max_response_rows = Some(5))).await else { return };
    let admin = env.token("admin", 4);
    let q = "{ a: posts_connection { nodes { id } } b: users_connection { nodes { id } } c: comments_connection { nodes { id } } }";
    let r = env.gql(&admin, q, json!({})).await;
    want_no_data(&r);
    assert_eq!(r.errors.len(), 1, "want one error: {}", r.raw);
    want_code(&r, "response_too_large");
    // An error of one concurrent root field keeps its path; a nullable root
    // field that fails leaves the others intact.
    let r = env.gql(&admin, r#"{ a: posts_connection(after: "bogus") { nodes { id } } }"#, json!({})).await;
    assert_eq!(r.errors.len(), 1, "want one error: {}", r.raw);
    assert_eq!(r.errors[0].path.first(), Some(&json!("a")), "want an error at path a: {}", r.raw);
    let q = "{ a: users_by_pk(id: 1) { id } b: posts_by_pk(id: 1) { id } }";
    let r = env.must_gql(&admin, q, json!({})).await;
    want_int(&r, "a.id", 1);
    want_int(&r, "b.id", 1);
}

/// The per-request cap must leave a pooled connection free, and a hot reload
/// cannot resize the pool (it is sized once at startup), so it cannot raise
/// the cap past the pool actually in use.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_concurrent_root_fields_pool_guard() {
    let Some(env) = Env::new(Setup::default()).await else { return };
    let original = std::fs::read_to_string(&env.config_path).expect("read the config file");
    let rewrite = |pool: u32, parallel: u32| {
        let y = replace_once(&original, "  max_open_conns: 10\n", &format!("  max_open_conns: {pool}\n"));
        replace_once(&y, "server:\n", &format!("server:\n  max_parallel_root_fields: {parallel}\n"))
    };
    // Equal to the pool: one request could hold every connection.
    let equal = env.config_path.with_file_name("equal.yaml");
    std::fs::write(&equal, rewrite(10, 10)).expect("write equal.yaml");
    let res = Config::load(&equal).map_err(|e| e.to_string());
    want_err("cap == pool", res, &["must be less than database.max_open_conns"]);

    // A reload that grows the pool to 40 and the cap to 20 is rejected: the
    // live pool stays at 10.
    std::fs::write(&env.config_path, rewrite(40, 20)).expect("write the config file");
    let res = env.gate.reload().await.map_err(|e| e.to_string());
    want_err("a pool-size change on reload", res, &["max_open_conns"]);
    // The previous config keeps serving, for every role.
    let q = "{ a: posts_aggregate { count } b: users_aggregate { count } }";
    let r = env.must_gql(&env.token("admin", 4), q, json!({})).await;
    want_int(&r, "a.count", 4);
    want_int(&r, "b.count", 4);
    want_int(&env.must_gql("", "{ a: posts_aggregate { count } }", json!({})).await, "a.count", 3);
    env.gql("", "{ users_connection { nodes { email } } }", json!({})).await.must_fail("email");
}

// --- object fields -----------------------------------------------------------

/// A field that runs once per row.
fn row_field(
    table: &str,
    name: &str,
    ty: &str,
    f: impl Fn(&ObjectFieldParams) -> Value + Send + Sync + 'static,
) -> ObjectField {
    let resolver = ObjectFieldResolver::Row(Arc::new(move |p| {
        let v = f(&p);
        Box::pin(async move { Ok(v) })
    }));
    ObjectField {
        table: table.into(),
        name: name.into(),
        allowed_roles: Vec::new(),
        requires: Vec::new(),
        ty: TypeRef::named(ty),
        args: Default::default(),
        description: String::new(),
        deprecation_reason: String::new(),
        types: Vec::new(),
        resolver,
    }
}

/// published_posts of every user in the batch, with one query.
async fn count_published(batch: Vec<ObjectFieldParams>) -> Result<Vec<Value>, FieldError> {
    let Some(first) = batch.first() else { return Ok(Vec::new()) };
    let ids: Vec<Value> = batch.iter().map(|p| p.row.get("id").cloned().unwrap_or_default()).collect();
    let marks = vec!["?"; ids.len()].join(",");
    let sql = format!(
        "SELECT author_id, COUNT(*) FROM posts WHERE published = 1 AND author_id IN ({marks}) GROUP BY author_id"
    );
    let counts = first.db.query(&sql, &ids).await.map_err(|e| FieldError::new(e.to_string()))?.rows;
    let count = |id: &Value| counts.iter().find(|r| r[0] == *id).map_or(Value::Int(0), |r| r[1].clone());
    Ok(ids.iter().map(count).collect())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_object_fields() {
    let batches = Arc::new(AtomicUsize::new(0));
    let batch_rows = Arc::new(AtomicUsize::new(0));

    // Visible to every role that can read email (admin only here).
    let mut avatar_url = row_field("users", "avatar_url", "String", |p| {
        let email = p.row.get("email").and_then(Value::as_str).unwrap_or("?");
        let size = p.args.get("size").and_then(Value::as_i64).unwrap_or(-1);
        Value::from(format!("https://avatars.example/{email}?s={size}"))
    });
    avatar_url.requires = vec!["email".into()];
    avatar_url.args.insert("size".into(), InputValueDef::new(TypeRef::named("Int")).default(80_i64));

    // Batched: one query per wave of users, whatever the row count.
    let mut published_posts = row_field("users", "published_posts", "Int", |_| Value::Null);
    published_posts.requires = vec!["id".into()];
    let (calls, rows) = (batches.clone(), batch_rows.clone());
    published_posts.resolver = ObjectFieldResolver::Batch(Arc::new(move |batch| {
        calls.fetch_add(1, Ordering::SeqCst);
        rows.fetch_add(batch.len(), Ordering::SeqCst);
        Box::pin(count_published(batch))
    }));

    // Uses the caller's claims; only for authors.
    let mut is_mine = row_field("posts", "is_mine", "Boolean", |p| {
        Value::from(p.row.get("author_id").is_some() && p.row.get("author_id") == p.claims.get("sub"))
    });
    is_mine.requires = vec!["author_id".into()];
    is_mine.allowed_roles = vec!["author".into()];

    let setup = Setup::default().registry(|r| {
        r.object_field(avatar_url);
        r.object_field(published_posts);
        r.object_field(is_mine);
    });
    let Some(env) = Env::new(setup).await else { return };
    let (admin, author) = (env.token("admin", 4), env.token("author", 1));

    let q = "{ users_connection { nodes { id avatar_url big: avatar_url(size: 200) published_posts } } }";
    let r = env.must_gql(&admin, q, json!({})).await;
    want_string(&r, "users_connection.nodes.0.avatar_url", "https://avatars.example/ada@example.com?s=80");
    want_string(&r, "users_connection.nodes.1.big", "https://avatars.example/grace@example.com?s=200");
    // ada has 1 published post (post 2 is a draft), grace 1, alan 1, root 0.
    assert_eq!(ints(&r, "users_connection.nodes", "published_posts"), [1, 1, 1, 0], "{}", r.raw);
    assert_eq!(batches.load(Ordering::SeqCst), 1, "published_posts batches");
    assert_eq!(batch_rows.load(Ordering::SeqCst), 4, "published_posts rows");

    // Through a relationship, as another role: author reads users.id (so it
    // gets published_posts) but not email (so no avatar_url).
    let q = "{ posts_connection { nodes { id is_mine author { published_posts } } } }";
    let r = env.must_gql(&author, q, json!({})).await;
    let mine: Vec<_> = r.list("posts_connection.nodes").iter().map(|n| &n["is_mine"]).collect();
    assert_eq!(mine, [true, true, false, false], "is_mine: {}", r.raw);
    want_int(&r, "posts_connection.nodes.2.author.published_posts", 1);

    // Negative RBAC: author cannot read email, so avatar_url does not exist
    // for it; is_mine is for authors only (admin and anonymous both read
    // posts.author_id, yet do not get it).
    let q = "{ users_connection { nodes { avatar_url } } }";
    env.gql(&author, q, json!({})).await.must_fail(r#"Cannot query field "avatar_url""#);
    for token in [admin.as_str(), ""] {
        let q = "{ posts_connection { nodes { is_mine } } }";
        env.gql(token, q, json!({})).await.must_fail(r#"Cannot query field "is_mine""#);
    }

    // In a mutation's returning (rows read inside the write's transaction).
    let q = r#"mutation { update_posts(where: {id: {_eq: 1}}, _set: {title: "Notes"}) {
        returning { id is_mine author { published_posts } } } }"#;
    let r = env.must_gql(&author, q, json!({})).await;
    assert_eq!(r.get("update_posts.returning.0.is_mine"), true, "returning: {}", r.raw);
    want_int(&r, "update_posts.returning.0.author.published_posts", 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_object_field_startup_errors() {
    let Some(env) = Env::new(Setup::default()).await else { return };
    let field = |table, name| row_field(table, name, "String", |_| Value::Null);
    for (f, want) in [
        (field("users", "name"), r#"collides with the field of column "name""#),
        (ObjectField { requires: vec!["nope".into()], ..field("users", "x") }, r#"requires column "nope""#),
        (field("posts", "comments"), "collides with the relationship field"),
        (ObjectField { allowed_roles: vec!["ghost".into()], ..field("users", "x") }, r#"role "ghost""#),
    ] {
        let mut registry = Registry::default();
        registry.object_field(f);
        want_err(want, open_gate(&env.config, registry).await, &[want]);
    }
}

/// A declared relationship called posts_aggregate pushes the posts aggregate
/// to posts_aggregate_by_author_id; a hook field may not take that name and
/// replace the aggregate.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_object_field_renamed_aggregate() {
    let extra = "tables:
  users:
    relationships:
      posts_aggregate: {type: array, target: comments, mapping: {id: user_id}}
";
    let Some(env) = Env::new(Setup::default().extra_yaml(extra)).await else { return };
    let mut registry = Registry::default();
    registry.object_field(row_field("users", "posts_aggregate_by_author_id", "String", |_| "hook".into()));
    let res = open_gate(&env.config, registry).await;
    want_err("a hook field named like the renamed aggregate", res, &["collides with the nested aggregate field"]);

    // The renamed aggregate itself works for admin and author (ada has two
    // posts); anonymous only counts the published one (row filter) and cannot
    // read users.email.
    for token in [env.token("admin", 4), env.token("author", 1)] {
        let q = "{ users_by_pk(id: 1) { posts_aggregate_by_author_id { count } posts_aggregate { id } } }";
        want_int(&env.must_gql(&token, q, json!({})).await, "users_by_pk.posts_aggregate_by_author_id.count", 2);
    }
    let q = "{ users_by_pk(id: 1) { posts_aggregate_by_author_id { count } } }";
    want_int(&env.must_gql("", q, json!({})).await, "users_by_pk.posts_aggregate_by_author_id.count", 1);
    let q = "{ users_by_pk(id: 1) { email } }";
    env.gql("", q, json!({})).await.must_fail(r#"Cannot query field "email""#);
}

// --- typed JSON columns ------------------------------------------------------

const JSON_TYPES_YAML: &str = r#"json_types:
  UserMetadata:
    description: "Profile data kept in users.metadata."
    fields:
      tier: String
      tags: "[String]"
      score: {type: Int, description: "Loyalty score"}
  OrderItem:
    fields:
      sku: String
      qty: Int
      attrs: ItemAttrs
  ItemAttrs:
    fields:
      color: String
      gift_wrap: {type: Boolean, key: "gift-wrap"}
tables:
  users:
    columns:
      metadata: {json_type: UserMetadata}
  orders:
    columns:
      items: {name: lines, json_type: "[OrderItem]"}
"#;

const ORDERS_TABLE: &str = "CREATE TABLE orders (id BIGINT PRIMARY KEY, user_id BIGINT NOT NULL, items JSON NULL)";

const ORDERS_SQL: [&str; 3] = [
    ORDERS_TABLE,
    r#"INSERT INTO orders VALUES
       (1, 1, '[{"sku": "A-1", "qty": 2, "attrs": {"color": "red", "gift-wrap": true}}, {"sku": "B-2", "qty": 1}]'),
       (2, 2, '{"sku": "not-a-list"}'),
       (3, 2, NULL)"#,
    r#"UPDATE users SET metadata = '{"tier": 5, "tags": ["x"], "score": 7}' WHERE id = 3"#,
];

const JSON_ROLES: &str = r#"roles:
  admin:
    tables:
      "*":
        select: true
        insert: true
        update: true
  author:
    tables:
      users:
        select:
          allow: true
          columns: [id, name]
      orders:
        select:
          allow: true
          filter: "user_id = :jwt.sub"
  anonymous:
    tables:
      posts:
        select: true
"#;

fn json_setup(sql: &[&str]) -> Setup {
    Setup::default().sql(sql.iter().copied()).extra_yaml(JSON_TYPES_YAML).roles_yaml(JSON_ROLES)
}

/// The response has exactly `n` errors, all json_shape_mismatch.
#[track_caller]
fn want_mismatches(r: &GqlResult, n: usize) {
    assert_eq!(r.errors.len(), n, "want {n} errors: {}", r.raw);
    assert!(r.errors.iter().all(|e| e.code() == "json_shape_mismatch"), "want json_shape_mismatch: {}", r.raw);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_typed_json_columns() {
    let Some(env) = Env::new(json_setup(&ORDERS_SQL)).await else { return };
    let (admin, author) = (env.token("admin", 4), env.token("author", 1));

    let q = "{ users_connection { nodes { id metadata { tier tags score } } } }";
    let r = env.gql(&admin, q, json!({})).await;
    want_string(&r, "users_connection.nodes.0.metadata.tier", "gold");
    assert_eq!(r.get("users_connection.nodes.1.metadata.tags"), &json!(["navy"]));
    // A missing key and an SQL NULL are null.
    want_null(&r, "users_connection.nodes.0.metadata.score");
    want_null(&r, "users_connection.nodes.3.metadata");
    // User 3 stored a number as tier: that field is null with a coded error,
    // the rest of the row and the response are intact.
    assert_eq!(r.get("users_connection.nodes.2.metadata"), &json!({"tier": null, "tags": ["x"], "score": 7}));
    want_mismatches(&r, 1);
    assert!(r.errors[0].message.contains("UserMetadata.tier"), "{}", r.raw);

    // Arrays of nested objects, a renamed column and a JSON key that is not a
    // GraphQL name.
    let q = "{ orders_connection { nodes { id lines { sku qty attrs { color gift_wrap } } } } }";
    let r = env.gql(&admin, q, json!({})).await;
    want_string(&r, "orders_connection.nodes.0.lines.0.attrs.color", "red");
    assert_eq!(r.get("orders_connection.nodes.0.lines.0.attrs.gift_wrap"), true, "order 1: {}", r.raw);
    want_int(&r, "orders_connection.nodes.0.lines.1.qty", 1);
    want_null(&r, "orders_connection.nodes.0.lines.1.attrs");
    // Order 2 holds an object where a list is declared.
    want_null(&r, "orders_connection.nodes.1.lines");
    want_null(&r, "orders_connection.nodes.2.lines");
    want_mismatches(&r, 1);

    // Writes still take a JSON value, and returning reads it typed; where
    // keeps the JSON operators.
    let q = r#"mutation { update_users_by_pk(id: 3, _set: {metadata: {tier: "bronze", tags: []}}) {
        metadata { tier tags } } }"#;
    let r = env.must_gql(&admin, q, json!({})).await;
    want_string(&r, "update_users_by_pk.metadata.tier", "bronze");
    let q = r#"{ users_connection(where: {metadata: {_contains: {tier: "gold"}}}) { nodes { id } } }"#;
    want_ids("_contains", ids(&env, &admin, q, "users_connection.nodes", json!({})).await, &[1]);

    // The author sees only its own orders (row filter) with the same typed
    // shape; it cannot read users.metadata, filter on it, or see its type.
    let q = "{ orders_connection { nodes { id lines { sku } } } }";
    want_ids("author orders", ids(&env, &author, q, "orders_connection.nodes", json!({})).await, &[1]);
    let q = "{ users_connection { nodes { metadata { tier } } } }";
    env.gql(&author, q, json!({})).await.must_fail("metadata");
    let q = "{ users_connection(where: {metadata: {_is_null: false}}) { nodes { id } } }";
    env.gql(&author, q, json!({})).await.must_fail("metadata");
    let r = env.must_gql(&author, r#"{ __type(name: "UserMetadata") { name } }"#, json!({})).await;
    want_null(&r, "__type");
    let q = r#"{ __type(name: "UserMetadata") { description fields { name } } }"#;
    let r = env.must_gql(&admin, q, json!({})).await;
    want_string(&r, "__type.description", "Profile data kept in users.metadata.");
    want_len(&r, "__type.fields", 3);
    // Anonymous cannot reach orders at all.
    env.gql("", "{ orders_connection { nodes { id } } }", json!({})).await.must_fail("orders_connection");
}

/// One element of the wrong kind nulls only that element (with an error at
/// its path); the other elements still resolve.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_typed_json_list_elements() {
    let sql = [
        ORDERS_TABLE,
        r#"INSERT INTO orders VALUES
           (1, 1, '[{"sku": "A-1"}, "oops", {"sku": "B-2"}]'),
           (2, 2, '[{"sku": "C-3"}, 42]')"#,
        r#"UPDATE users SET metadata = '{"tier": "gold", "tags": ["a", 7, "c"]}' WHERE id = 1"#,
    ];
    let Some(env) = Env::new(json_setup(&sql)).await else { return };
    let (admin, author) = (env.token("admin", 4), env.token("author", 1));

    let q = "{ orders_connection { nodes { id lines { sku } } } }";
    let order_1 = json!([{"sku": "A-1"}, null, {"sku": "B-2"}]);
    let r = env.gql(&admin, q, json!({})).await;
    assert_eq!(r.get("orders_connection.nodes.0.lines"), &order_1, "{}", r.raw);
    assert_eq!(r.get("orders_connection.nodes.1.lines"), &json!([{"sku": "C-3"}, null]), "{}", r.raw);
    want_mismatches(&r, 2);
    for order in [0, 1] {
        let path = [json!("orders_connection"), json!("nodes"), json!(order), json!("lines"), json!(1)];
        assert!(r.errors.iter().any(|e| e.path == path), "want an error at {path:?}: {}", r.raw);
    }

    let r = env.gql(&admin, "{ users_by_pk(id: 1) { metadata { tier tags } } }", json!({})).await;
    assert_eq!(r.get("users_by_pk.metadata"), &json!({"tier": "gold", "tags": ["a", null, "c"]}), "{}", r.raw);
    want_mismatches(&r, 1);
    assert!(r.errors[0].message.contains("UserMetadata.tags[1]"), "{}", r.raw);

    // The author sees its own order the same way, never order 2 (row filter),
    // and cannot read users.metadata at all.
    let r = env.gql(&author, q, json!({})).await;
    want_ids("author orders", r.ids("orders_connection.nodes"), &[1]);
    assert_eq!(r.get("orders_connection.nodes.0.lines"), &order_1, "{}", r.raw);
    want_mismatches(&r, 1);
    let q = "{ users_by_pk(id: 1) { metadata { tags } } }";
    env.gql(&author, q, json!({})).await.must_fail("metadata");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_typed_json_startup_and_reload() {
    let Some(mut env) = Env::new(json_setup(&ORDERS_SQL)).await else { return };
    // json_type on a non-JSON column is rejected and the previous config
    // keeps serving.
    let bad = replace_once(
        JSON_TYPES_YAML,
        "      metadata: {json_type: UserMetadata}",
        "      name: {json_type: UserMetadata}",
    );
    want_err("json_type on a varchar", env.reload_extra(&bad).await, &["json_type needs a JSON column"]);
    let admin = env.token("admin", 4);
    env.must_gql(&admin, "{ users_by_pk(id: 1) { metadata { tier } } }", json!({})).await;
    // Without the declaration the column is the JSON scalar again.
    want_ok("without json_types", env.reload_extra("").await);
    let r = env.must_gql(&admin, "{ users_by_pk(id: 1) { metadata } }", json!({})).await;
    want_string(&r, "users_by_pk.metadata.tier", "gold");
}

/// Runs the demo gqlgate.yaml's role selection (allowed roles from the
/// identity table), typed users.metadata and root-field parallelism over the
/// blog schema the demo seeds.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_demo_config_runtime() {
    let demo = demo_config();
    assert!(!demo.jwt.role_lookup.allowed_roles_column.is_empty(), "the demo config no longer shows allowed roles");
    assert!(demo.json_types.get("UserMetadata").is_some_and(Option::is_some), "it no longer shows typed JSON");
    let setup = Setup::default()
        .sql([
            demo_modeling_sql().as_str(),
            "ALTER TABLE users ADD COLUMN allowed_roles VARCHAR(200) NULL",
            r#"UPDATE users SET allowed_roles = '["author"]' WHERE id = 4"#,
        ])
        .config(move |c| {
            use_demo_schema(c, &demo);
            c.server.max_parallel_root_fields = demo.server.max_parallel_root_fields;
            c.jwt = demo.jwt.clone();
            // The identity table lives in the private test database, never
            // the demo's appdb.
            c.jwt.role_lookup.schema = c.database.schema.clone();
        });
    let Some(env) = Env::new(setup).await else { return };
    let (root, ada) = (env.sign_claims(json!({"sub": 4})), env.sign_claims(json!({"sub": 1})));

    let q = "{ _role users_by_pk(id: 1) { metadata { tier tags } } posts_aggregate { count } }";
    let r = env.must_gql(&root, q, json!({})).await;
    want_string(&r, "_role", "admin");
    want_string(&r, "users_by_pk.metadata.tier", "gold");
    want_int(&r, "posts_aggregate.count", 4);
    let r = as_role(&env, &root, "author", "{ _role posts_aggregate { count } }").await.must_ok();
    want_string(&r, "_role", "author");
    as_role(&env, &root, "author", "{ users_by_pk(id: 1) { metadata { tier } } }").await.must_fail("metadata");
    want_forbidden(&env, "ada may not act as admin", &ada, "admin").await;

    // A draft, and what hangs off it, stays with its author: post 2 is
    // ada's draft.
    env.exec("INSERT INTO comments (post_id, user_id, body) VALUES (2, 1, 'note to self')", &[]).await;
    env.exec("INSERT INTO post_tags (post_id, tag) VALUES (2, 'wip')", &[]).await;
    let grace = env.sign_claims(json!({"sub": 2}));
    let q = "{ posts_connection { nodes { post_id: id } } comments_connection { nodes { post_id } }
        post_tags_connection { nodes { post_id } } }";
    for (who, token, sees_draft) in [("ada", ada.as_str(), true), ("grace", &grace, false), ("anonymous", "", false)] {
        let r = env.must_gql(token, q, json!({})).await;
        for list in ["posts_connection", "comments_connection", "post_tags_connection"] {
            let draft = r.list(&format!("{list}.nodes")).iter().any(|n| n["post_id"] == json!(2));
            assert_eq!(draft, sees_draft, "{who}, {list}: {}", r.raw);
        }
    }
    env.gql("", "{ documents_connection { nodes { id } } }", json!({})).await.must_fail("documents_connection");
    // users.is_active = 0 locks alan (user 3) out.
    assert_eq!(env.gql(&env.sign_claims(json!({"sub": 3})), "{ _role }", json!({})).await.status, 403);
}

/// Every error carries an `extensions.code`: the gateway's own, and a hook's
/// (its own code, or `hook_error`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_every_error_has_a_code() {
    use gqlgate::prelude::{CustomField, FieldDef, Operation, Resolved, Resolver, hook_fn};

    let custom = |name: &str, result: fn() -> Result<Value, FieldError>| CustomField {
        name: name.into(),
        operation: Operation::Query,
        allowed_roles: vec![],
        field: FieldDef::new(
            TypeRef::named("String"),
            Resolver::new(move |_| Resolved::defer(async move { result() })),
        ),
        types: vec![],
    };
    let setup = Setup::default()
        .extra_yaml("hooks:\n  tables:\n    comments:\n      before_insert: [e2e_refuse]\n")
        .registry(|r| {
            r.custom_field(custom("plain_failure", || Err("no luck".into())));
            r.custom_field(custom("coded_failure", || Err(FieldError::coded("teapot", "short and stout"))));
            r.mutation_hook("e2e_refuse", hook_fn(|_| Box::pin(async { Err("comments are closed".into()) })));
        });
    let Some(env) = Env::new(setup).await else { return };
    let admin = env.token("admin", 4);
    for (query, vars, code) in [
        ("{ posts_connection { nodes { id }", json!({}), "parse_failed"),
        ("{ nope }", json!({}), "validation_failed"),
        ("query($id: BigInt!) { posts_by_pk(id: $id) { id } }", json!({}), "validation_failed"),
        ("query($id: BigInt!) { posts_by_pk(id: $id) { id } }", json!({"id": "x"}), "validation_failed"),
        (r#"{ posts_connection(after: "x") { nodes { id } } }"#, json!({}), "invalid_cursor"),
        (
            "query($id: BigInt) { posts_aggregate(where: {id: {_eq: $id}}) { count } }",
            json!({"id": null}),
            "invalid_filter",
        ),
        (
            "query($w: posts_bool_exp) { posts_aggregate(where: $w) { count } }",
            json!({"w": {"_not": null}}),
            "invalid_filter",
        ),
        ("{ posts_connection(first: -1) { nodes { id } } }", json!({}), "invalid_input"),
        ("mutation($b: String) { update_posts_by_pk(id: 1, _set: {body: $b}) { id } }", json!({}), "invalid_input"),
        ("{ plain_failure }", json!({}), "hook_error"),
        ("{ coded_failure }", json!({}), "teapot"),
        (
            r#"mutation { insert_comments_one(object: {post_id: 1, user_id: 1, body: "x"}) { id } }"#,
            json!({}),
            "hook_error",
        ),
    ] {
        let r = env.gql(&admin, query, vars).await;
        assert!(!r.errors.is_empty(), "{query}: {}", r.raw);
        for e in &r.errors {
            assert_eq!(e.code(), code, "{query}: {}", r.raw);
        }
    }
}
