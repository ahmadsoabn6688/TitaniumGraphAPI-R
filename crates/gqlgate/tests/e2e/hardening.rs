//! The limits and headers that protect the gateway, over HTTP against the
//! real generated schema: request cost, aliases, introspection per role,
//! media types, batches and response headers.

use serde_json::json;

use crate::harness::{Env, Setup};

/// `{"errors":[{"message":..,"extensions":{"code":..}}]}` with this status.
#[track_caller]
fn refused(r: &crate::harness::GqlResult, status: u16, code: &str, message: &str) {
    assert_eq!((r.status, r.errors.len()), (status, 1), "{}", r.raw);
    assert_eq!((r.errors[0].code(), r.errors[0].message.as_str()), (code, message), "{}", r.raw);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_request_cost_and_aliases() {
    let setup = Setup::default().config(|c| {
        c.server.max_query_cost = 100;
        c.server.max_aliases = 10;
    });
    let Some(env) = Env::new(setup).await else { return };
    let admin = env.token("admin", 4);

    // 1 + 10 posts x (comments + author) = 21.
    let q = "query($n: Int) { posts_connection(first: $n) { nodes { comments(limit: 20) { id } author { name } } } }";
    env.must_gql(&admin, q, json!({"n": 10})).await;
    // 1 + 50 x 2 = 101, from a variable or a literal.
    let over =
        "query cost 101 exceeds server.max_query_cost (100); ask for smaller pages (first, limit) or nest fewer lists";
    refused(&env.gql(&admin, q, json!({"n": 50})).await, 400, "query_too_complex", over);
    let literal = q.replace("query($n: Int) ", "").replace("first: $n", "first: 50");
    refused(&env.gql(&admin, &literal, json!(null)).await, 400, "query_too_complex", over);
    // The default page size (25) when none is given: 1 + 25 x (1 + 25 x 1) = 651.
    let nested = "{ users_connection { nodes { posts { author { name } } } } }";
    let r = env.gql(&admin, nested, json!(null)).await;
    refused(&r, 400, "query_too_complex", &over.replace("101", "651"));

    // Many copies of one expensive field.
    let wide: String = (0..11).map(|i| format!("a{i}: comments_aggregate {{ count }} ")).collect();
    let r = env.gql("", &format!("{{ {wide} }}"), json!(null)).await;
    refused(&r, 400, "query_too_complex", "query has 11 aliased fields, more than server.max_aliases (10)");
    let ten: String = (0..10).map(|i| format!("a{i}: comments_aggregate {{ count }} ")).collect();
    env.must_gql("", &format!("{{ {ten} }}"), json!(null)).await;
}

/// The defaults leave the documented queries alone and stop the abusive
/// ones.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_default_limits() {
    let Some(env) = Env::new(Setup::default()).await else { return };
    assert_eq!(
        (env.config.server.max_aliases, env.config.server.max_query_cost, env.config.server.max_operations),
        (100, 50_000, 50)
    );
    let admin = env.token("admin", 4);
    let page = "{ posts_connection(first: 200) { nodes { id author { name } comments(limit: 200) { id user { name } } \
                comments_aggregate { count } } total_count } }";
    env.must_gql(&admin, page, json!(null)).await;
    // A page of 200 under a page of 200 that reads two things per row:
    // 1 + 200 x (1 + 200 x 2).
    let lists = "{ users_connection(first: 200) { nodes { posts(limit: 200) { author { name } \
                 comments(limit: 200) { id } } } } }";
    let r = env.gql(&admin, lists, json!(null)).await;
    assert_eq!((r.status, r.errors[0].code()), (400, "query_too_complex"), "{}", r.raw);
    assert!(r.errors[0].message.starts_with("query cost 80201 exceeds"), "{}", r.raw);
    let typenames: String = (0..101).map(|i| format!("t{i}: __typename ")).collect();
    let r = env.gql("", &format!("{{ {typenames} }}"), json!(null)).await;
    assert_eq!((r.status, r.errors[0].code()), (400, "query_too_complex"), "{}", r.raw);
    let operations: String = (0..51).map(|i| format!("query q{i} {{ __typename }} ")).collect();
    let body = json!({"query": operations, "operationName": "q0"}).to_string();
    let r = env.http("POST", "/graphql", &[("Content-Type", "application/json")], &body).await;
    assert_eq!(r.status, 400, "{}", r.body);
    assert!(r.body.contains("document has 51 operations, more than server.max_operations (50)"), "{}", r.body);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_introspection_per_role() {
    let roles = format!(
        "{}\n  reader:\n    introspection: true\n    tables:\n      posts: {{select: true}}\n",
        crate::harness::DEFAULT_ROLES_YAML
    );
    let setup = Setup::default().roles_yaml(roles).config(|c| c.server.introspection = Some(false));
    let Some(env) = Env::new(setup).await else { return };
    let q = "{ __schema { queryType { name } } }";
    let disabled = "introspection (__schema, __type) is disabled for this role";
    for (token, role) in [(String::new(), "anonymous"), (env.token("admin", 4), "admin")] {
        refused(&env.gql(&token, q, json!(null)).await, 400, "introspection_disabled", disabled);
        let r = env.gql(&token, r#"{ __type(name: "posts") { name } }"#, json!(null)).await;
        refused(&r, 400, "introspection_disabled", disabled);
        let r = env.must_gql(&token, "{ __typename _role }", json!(null)).await;
        assert_eq!(r.string("_role"), role);
        // Validation errors name no other fields.
        let r = env.gql(&token, "{ posts_conection { nodes { id } } }", json!(null)).await;
        assert_eq!(r.errors[0].message, r#"Cannot query field "posts_conection" on type "Query"."#, "{}", r.raw);
    }
    let reader = env.token("reader", 4);
    let r = env.must_gql(&reader, q, json!(null)).await;
    assert_eq!(r.string("__schema.queryType.name"), "Query");
    let r = env.gql(&reader, "{ posts_conection { nodes { id } } }", json!(null)).await;
    assert!(r.errors[0].message.contains("Did you mean"), "{}", r.raw);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_request_shape_and_headers() {
    let Some(env) = Env::new(Setup::default()).await else { return };
    let query = r#"{"query":"{ posts_aggregate { count } }"}"#;
    for headers in
        [vec![], vec![("Content-Type", "text/plain")], vec![("Content-Type", "application/x-www-form-urlencoded")]]
    {
        let r = env.http("POST", "/graphql", &headers, query).await;
        assert_eq!(r.status, 415, "{headers:?}");
        assert_eq!(
            r.body,
            "{\"errors\":[{\"message\":\"Content-Type must be application/json\",\"extensions\":{\"code\":\"unsupported_media_type\"}}]}\n"
        );
    }
    let json_type = [("Content-Type", "application/json; charset=utf-8")];
    let r = env.http("POST", "/graphql", &json_type, query).await;
    assert_eq!(r.status, 200, "{}", r.body);
    for (name, value) in [
        ("cache-control", "no-store"),
        ("referrer-policy", "no-referrer"),
        ("x-frame-options", "DENY"),
        ("x-content-type-options", "nosniff"),
        ("content-security-policy", "frame-ancestors 'none'"),
    ] {
        assert_eq!(r.header(name), Some(value), "{name}");
    }
    assert_eq!(r.header("strict-transport-security"), None);

    let r = env.http("POST", "/graphql", &json_type, &format!("[{query}]")).await;
    assert_eq!(
        (r.status, r.body.as_str()),
        (
            400,
            "{\"errors\":[{\"message\":\"batched requests are not supported: send one operation per request\",\"extensions\":{\"code\":\"bad_request\"}}]}\n"
        )
    );
}
