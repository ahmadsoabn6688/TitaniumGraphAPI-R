r"""Differential test: the same requests against the Go gateway and the Rust
gateway, each on its own identical copy of the demo schema, compared response
by response (status, CORS headers, JSON body).

    python bench/parity/diff.py http://localhost:18081 http://localhost:18082

Expected differences are listed in INTENTIONAL and reported separately.
Exit status 1 when an unexpected difference is found.

Both run the demo gqlgate.yaml with GQLGATE_JWT_SECRET set to SECRET below.
The Go gateway refuses the keys it does not know, so give it a copy without
them:

    sed '/^ *\(expose_db_errors\|allow_insecure_secret\|active_column\):/d' gqlgate.yaml
"""

import asyncio
import base64
import hashlib
import hmac
import json
import re
import sys
import time
import urllib.error
import urllib.request

import websockets

GO, RUST = sys.argv[1], sys.argv[2]
SECRET = b"dev-secret-change-me-0123456789abcdef"


def jwt(claims, secret=SECRET):
    enc = lambda b: base64.urlsafe_b64encode(b).rstrip(b"=").decode()
    head = enc(json.dumps({"alg": "HS256", "typ": "JWT"}).encode())
    body = enc(json.dumps(claims).encode())
    sig = hmac.new(secret, f"{head}.{body}".encode(), hashlib.sha256).digest()
    return f"{head}.{body}.{enc(sig)}"


NOW = int(time.time())
T = {
    "anon": None,
    "ada": jwt({"sub": 1, "iat": NOW, "exp": NOW + 3600}),
    "grace": jwt({"sub": 2, "iat": NOW, "exp": NOW + 3600}),
    "admin": jwt({"sub": 4, "iat": NOW, "exp": NOW + 3600}),
    "expired": jwt({"sub": 1, "iat": NOW - 7200, "exp": NOW - 3600}),
    "badsig": jwt({"sub": 1, "iat": NOW, "exp": NOW + 3600}, b"another-secret-another-secret-0123"),
    "nosub": jwt({"iat": NOW, "exp": NOW + 3600}),
    "unknownuser": jwt({"sub": 999, "iat": NOW, "exp": NOW + 3600}),
    "garbage": "not.a.jwt",
}

# (name, token, query, variables, extra headers). Mutations change state; both
# gateways run the same sequence, so their data stays identical.
Q = [
    # --- reads, every generated field kind ----------------------------------
    ("readme_page", "anon", '{ posts_connection(first: 5, where: {author: {name: {_ilike: "%ada%"}}}) { nodes { id title stats { commentCount } tags { tag } comments_aggregate { count } } page_info { has_next_page end_cursor } } }', None, {}),
    ("readme_native_json_unique", "admin", '{ author_activity(args: {since: "2026-01-01"}) { name posts view_rank author { email } } users_by_email(email: "ada@example.com") { name metadata { tier tags } } }', None, {}),
    ("readme_inbox", "ada", "{ _role comment_inbox_connection(first: 2) { nodes { post_title body } } }", None, {}),
    ("readme_role_header", "admin", "{ _role comment_inbox_connection(first: 2) { nodes { post_title body } } }", None, {"X-Gqlgate-Role": "author"}),
    ("role_header_not_allowed", "ada", "{ _role }", None, {"X-Gqlgate-Role": "admin"}),
    ("role_header_anon", "anon", "{ _role }", None, {"X-Gqlgate-Role": "author"}),
    ("by_pk", "admin", "{ posts_by_pk(id: 1) { id title author { name } } missing: posts_by_pk(id: 999) { id } }", None, {}),
    ("pages_walk_1", "admin", "{ posts_connection(first: 2) { nodes { id } page_info { has_next_page end_cursor } total_count } }", None, {}),
    ("cursor_from_go_works_everywhere", "admin", 'query($a: String) { posts_connection(first: 2, after: $a) { nodes { id } page_info { has_next_page end_cursor } } }', {"a": "@cursor"}, {}),
    ("cursor_invalid", "admin", '{ posts_connection(after: "nope") { nodes { id } } }', None, {}),
    ("first_negative", "admin", "{ posts_connection(first: -1) { nodes { id } } }", None, {}),
    ("first_too_big", "admin", "{ posts_connection(first: 100000) { nodes { id } } }", None, {}),
    ("aggregates_all", "admin", "{ posts_aggregate { count sum { views rating } avg { views } min { title views } max { published_on } count_columns { rating } count_distinct { author_id } approx_count_distinct { author_id } stddev { views } stddev_pop { views } stddev_samp { views } variance { views } var_pop { views } var_samp { views } } }", None, {}),
    ("aggregate_where_empty", "admin", "{ posts_aggregate(where: {id: {_gt: 100}}) { count sum { views } avg { rating } } }", None, {}),
    ("nested_aggregates", "admin", "{ users_connection { nodes { id posts_aggregate { count max { views } } comments_aggregate(where: {body: {_icontains: \"a\"}}) { count } } } }", None, {}),
    ("nested_lists", "admin", "{ users_connection { nodes { name posts(order_by: [{views: desc}], limit: 1) { title views } } } }", None, {}),
    ("nested_list_offset_where", "admin", "{ users_connection { nodes { name posts(where: {published: {_eq: true}}, order_by: [{id: asc}], limit: 5, offset: 1) { id } } } }", None, {}),
    ("view_and_logical_key", "admin", "{ post_stats_connection { nodes { post_id author_id commentCount last_comment_at post { title } } } post_stats_by_pk(post_id: 1) { commentCount } }", None, {}),
    ("keyless_declared_key", "admin", "{ post_tags_connection { nodes { post_id tag } total_count } post_tags_by_pk(post_id: 1, tag: \"math\") { tag } }", None, {}),
    ("vector_search", "admin", '{ documents_nearest_by_embedding(to: "[1,2,3]", first: 3) { distance node { title } } c: documents_nearest_by_embedding(to: "[1,2,3]", metric: COSINE, first: 2, where: {title: {_neq: "alpha"}}) { node { title } } }', None, {}),
    ("vector_bad", "admin", '{ documents_nearest_by_embedding(to: "[1,2]", first: 3) { distance } }', None, {}),
    ("typed_json", "admin", "{ users_connection { nodes { id metadata { tier tags } } } }", None, {}),
    ("json_filters", "admin", '{ users_connection(where: {metadata: {_has_key: "tier"}}) { nodes { id } } b: users_connection(where: {metadata: {_contains: "{\\"tier\\": \\"gold\\"}"}}) { nodes { id } } }', None, {}),
    ("native_connection", "admin", "{ author_activity_connection(first: 1) { nodes { name view_rank } page_info { has_next_page } } }", None, {}),
    ("native_where_limit", "admin", '{ author_activity(where: {posts: {_gte: 1}}, limit: 2) { name } }', None, {}),
    ("native_preset_not_client_arg", "ada", "{ comment_inbox(args: {author: 2}) { body } }", None, {}),
    ("native_required_arg", "admin", "{ comment_inbox { body } }", None, {}),
    ("native_anon", "anon", "{ author_activity { name views } }", None, {}),
    ("descriptions", "admin", '{ __type(name: "post_tags") { description fields { name description } } s: __type(name: "post_stats") { description } }', None, {}),
    ("typename_fragments_aliases_directives", "admin", 'query($yes: Boolean = true, $no: Boolean = false) { a: posts_by_pk(id: 1) { __typename ...P b: title @include(if: $no) c: title @skip(if: $no) ... on posts { views @include(if: $yes) } } } fragment P on posts { id title }', None, {}),
    ("multiple_ops_named", "admin", "query A { posts_by_pk(id: 1) { id } } query B { posts_by_pk(id: 2) { id } }", None, {"@operationName": "B"}),
    ("multiple_ops_unnamed", "admin", "query A { posts_by_pk(id: 1) { id } } query B { posts_by_pk(id: 2) { id } }", None, {}),
    ("concurrent_roots", "admin", "{ a: posts_aggregate { count } b: users_aggregate { count } c: comments_aggregate { count } d: post_tags_aggregate { count } e: documents_aggregate { count } }", None, {}),
    ("variables_default_and_coercion", "admin", 'query($id: BigInt = 3, $ids: [BigInt!]) { a: posts_by_pk(id: $id) { id } b: posts_connection(where: {id: {_in: $ids}}) { nodes { id } } }', {"ids": 2}, {}),
    ("variables_bad_type", "admin", 'query($id: BigInt!) { posts_by_pk(id: $id) { id } }', {"id": "abc"}, {}),
    ("variables_missing_required", "admin", 'query($id: BigInt!) { posts_by_pk(id: $id) { id } }', None, {}),
    # --- filters --------------------------------------------------------------
    ("filter_ops_numeric", "admin", "{ a: posts_connection(where: {views: {_gt: 100, _lte: 999}}) { nodes { id } } b: posts_connection(where: {id: {_nin: [1, 2]}}) { nodes { id } } c: posts_connection(where: {rating: {_is_null: true}}) { nodes { id } } d: posts_connection(where: {id: {_neq: 1, _lt: 4, _gte: 2}}) { nodes { id } } }", None, {}),
    ("filter_ops_string", "admin", '{ a: posts_connection(where: {title: {_like: "%e%"}}) { nodes { id } } b: posts_connection(where: {title: {_nlike: "%e%"}}) { nodes { id } } c: posts_connection(where: {title: {_ilike: "NOTES%"}}) { nodes { id } } d: posts_connection(where: {title: {_regex: "^[A-C]"}}) { nodes { id } } e: posts_connection(where: {title: {_iregex: "^on "}}) { nodes { id } } f: posts_connection(where: {title: {_contains: "for"}}) { nodes { id } } g: posts_connection(where: {title: {_istarts_with: "notes"}}) { nodes { id } } h: posts_connection(where: {title: {_ends_with: "humans"}}) { nodes { id } } i: posts_connection(where: {title: {_icontains: "%"}}) { nodes { id } } j: posts_connection(where: {title: {_nregex: "a"}}) { nodes { id } } k: posts_connection(where: {title: {_niregex: "A"}}) { nodes { id } } l: posts_connection(where: {title: {_nilike: "%A%"}}) { nodes { id } } }', None, {}),
    ("filter_logic", "admin", '{ a: posts_connection(where: {_or: [{id: {_eq: 1}}, {id: {_eq: 4}}]}) { nodes { id } } b: posts_connection(where: {_not: {published: {_eq: true}}}) { nodes { id } } c: posts_connection(where: {_and: [{published: {_eq: true}}, {views: {_gt: 300}}]}) { nodes { id } } }', None, {}),
    ("filter_custom_operator", "admin", "{ posts_connection(where: {published_on: {_year_eq: 2026}}) { nodes { id } } }", None, {}),
    ("filter_relationships", "admin", '{ a: users_connection(where: {posts: {}}) { nodes { id } } b: users_connection(where: {_not: {posts: {}}}) { nodes { id } } c: posts_connection(where: {comments: {user: {name: {_eq: "Ada Lovelace"}}}}) { nodes { id } } d: posts_aggregate(where: {author: {is_active: {_eq: false}}}) { count } }', None, {}),
    ("filter_anon_surface_allowed", "anon", '{ posts_connection(where: {title: {_istarts_with: "on"}}) { nodes { id title } } }', None, {}),
    ("filter_anon_surface_denied_op", "anon", '{ posts_connection(where: {title: {_like: "%a%"}}) { nodes { id } } }', None, {}),
    ("filter_anon_hidden_column", "anon", "{ posts_connection(where: {views: {_gt: 1}}) { nodes { id } } }", None, {}),
    ("filter_anon_rel_hidden_rows", "anon", '{ users_connection(where: {posts: {published_on: {_is_null: true}}}) { nodes { id } } }', None, {}),
    ("filter_via_variable_object", "admin", "query($w: posts_bool_exp) { posts_connection(where: $w) { nodes { id } } }", {"w": {"author_id": {"_in": [1, 2]}, "title": {"_starts_with": "N"}}}, {}),
    ("filter_unknown_column_via_variable", "anon", "query($w: posts_bool_exp) { posts_connection(where: $w) { nodes { id } } }", {"w": {"views": {"_gt": 1}}}, {}),
    # --- RBAC reads -----------------------------------------------------------
    ("anon_row_filter", "anon", "{ posts_connection { nodes { id title } total_count } posts_aggregate { count } }", None, {}),
    ("anon_hidden_column", "anon", "{ posts_connection { nodes { published } } }", None, {}),
    ("anon_hidden_table", "anon", "{ audit_log_connection { nodes { id } } }", None, {}),
    ("anon_by_pk_hidden_row", "anon", "{ posts_by_pk(id: 2) { id } }", None, {}),
    ("author_view_filter", "ada", "{ post_stats_connection { nodes { post_id commentCount } } }", None, {}),
    ("author_hidden_user_columns", "ada", "{ users_connection { nodes { email } } }", None, {}),
    ("admin_users_hidden_password", "admin", "{ users_connection { nodes { password } } }", None, {}),
    # --- auth -----------------------------------------------------------------
    ("token_expired", "expired", "{ _role }", None, {}),
    ("token_bad_signature", "badsig", "{ _role }", None, {}),
    ("token_no_sub", "nosub", "{ _role }", None, {}),
    ("token_unknown_user", "unknownuser", "{ _role }", None, {}),
    ("token_garbage", "garbage", "{ _role }", None, {}),
    # --- errors and limits ----------------------------------------------------
    ("syntax_error", "admin", "{ posts_connection { ", None, {}),
    ("unknown_field", "admin", "{ nope }", None, {}),
    ("depth_limit", "admin", "{ users_connection { nodes { posts { author { posts { author { posts { author { posts { author { posts { author { posts { author { posts { author { name } } } } } } } } } } } } } } } } }", None, {}),
    ("introspection_full", "admin", "query { __schema { queryType { name } mutationType { name } subscriptionType { name } types { kind name description fields(includeDeprecated: true) { name description args { name type { kind name ofType { kind name ofType { kind name } } } defaultValue } type { kind name ofType { kind name ofType { kind name ofType { kind name } } } } isDeprecated deprecationReason } inputFields { name type { kind name ofType { kind name ofType { kind name } } } defaultValue } interfaces { name } enumValues(includeDeprecated: true) { name } possibleTypes { name } } directives { name locations args { name } } } }", None, {}),
    ("introspection_full_cached", "admin", "query { __schema { queryType { name } mutationType { name } subscriptionType { name } types { kind name description fields(includeDeprecated: true) { name description args { name type { kind name ofType { kind name ofType { kind name } } } defaultValue } type { kind name ofType { kind name ofType { kind name ofType { kind name } } } } isDeprecated deprecationReason } inputFields { name type { kind name ofType { kind name ofType { kind name } } } defaultValue } interfaces { name } enumValues(includeDeprecated: true) { name } possibleTypes { name } } directives { name locations args { name } } } }", None, {}),
    ("introspection_type_var", "ada", "query($t: String!) { __type(name: $t) { name fields { name } } }", {"t": "posts"}, {}),
    ("introspection_type_var_other", "ada", "query($t: String!) { __type(name: $t) { name fields { name } } }", {"t": "users"}, {}),
    ("introspection_anon", "anon", "{ __schema { types { name } } }", None, {}),
    # --- mutations --------------------------------------------------------------
    ("insert_one_preset", "ada", 'mutation { insert_posts_one(object: {title: "From the diff", body: "b", published: true}) { id author_id title } }', None, {}),
    ("insert_preset_not_settable", "ada", 'mutation { insert_posts_one(object: {title: "x", author_id: 2}) { id } }', None, {}),
    ("insert_many_returning", "admin", 'mutation { insert_comments(objects: [{post_id: 1, user_id: 1, body: "c1"}, {post_id: 3, user_id: 2, body: "c2"}]) { affected_rows returning { post_id body } } }', None, {}),
    ("insert_check_fails", "grace", 'mutation { insert_comments_one(object: {post_id: 2, body: "sneaky"}) { id } }', None, {}),
    ("insert_check_ok", "grace", 'mutation { insert_comments_one(object: {post_id: 1, body: "fine"}) { post_id user_id body } }', None, {}),
    ("update_own", "ada", 'mutation { update_posts(where: {id: {_in: [1, 3]}}, _set: {body: "edited"}) { affected_rows returning { id body } } }', None, {}),
    ("update_by_pk_others", "ada", 'mutation { update_posts_by_pk(id: 3, _set: {title: "hijack"}) { id } }', None, {}),
    ("update_hidden_column", "ada", 'mutation { update_posts_by_pk(id: 1, _set: {views: 1}) { id } }', None, {}),
    ("update_by_unique_key", "admin", 'mutation { update_users_by_email(email: "alan@example.com", _set: {is_active: true}) { id is_active } }', None, {}),
    ("delete_own_comment_scope", "grace", "mutation { delete_comments(where: {body: {_eq: \"fine\"}}) { affected_rows } }", None, {}),
    ("delete_by_pk_none", "admin", "mutation { delete_posts_by_pk(id: 999) { id } }", None, {}),
    ("fk_violation", "admin", 'mutation { insert_comments_one(object: {post_id: 999, user_id: 1, body: "x"}) { id } }', None, {}),
    ("unique_violation", "admin", 'mutation { insert_users_one(object: {username: "ada", password: "x", name: "dup", email: "dup@example.com"}) { id } }', None, {}),
    ("anon_cannot_mutate", "anon", 'mutation { insert_posts_one(object: {title: "x"}) { id } }', None, {}),
    ("mutation_query_root_refused", "admin", 'mutation { b: post_tags_aggregate(where: {post_id: {_eq: 3}}) { count } }', None, {}),
    ("mutation_multi_root_ok", "admin", 'mutation { a: insert_post_tags(objects: [{post_id: 3, tag: "rust"}]) { affected_rows returning { tag } } b: update_posts_by_pk(id: 4, _set: {views: 1000}) { views } c: insert_comments_one(object: {post_id: 4, user_id: 2, body: "multi"}) { post { title } } }', None, {}),
    ("mutation_partial_failure", "admin", 'mutation { a: update_posts_by_pk(id: 4, _set: {views: 1001}) { views } b: insert_comments_one(object: {post_id: 999, user_id: 2, body: "x"}) { id } c: update_posts_by_pk(id: 4, _set: {views: 1002}) { views } }', None, {}),
    ("after_mutations_state", "admin", "{ posts_connection { nodes { id author_id title body views } } comments_aggregate { count } post_tags_connection { nodes { post_id tag } } }", None, {}),
    # --- hooks (signup / signin in hooks/) ---------------------------------
    ("signup", "anon", 'mutation { signup(username: "zed", password: "pw-123456", name: "Zed", email: "zed@example.com") }', None, {}),
    ("signup_duplicate", "anon", 'mutation { signup(username: "zed", password: "pw-123456", name: "Zed", email: "zed2@example.com") }', None, {}),
    ("signin_ok", "anon", 'mutation { signin(username: "zed", password: "pw-123456") }', None, {}),
    ("signin_bad", "anon", 'mutation { signin(username: "zed", password: "wrong-password") }', None, {}),
    # --- corrections (README, Differences): intentional ---------------------------
    ("first_zero", "admin", "{ posts_connection(first: 0) { nodes { id } page_info { has_next_page end_cursor } } }", None, {}),
    ("json_has_key_literal", "admin", '{ users_connection(where: {metadata: {_has_key: "*"}}) { nodes { id } } }', None, {}),
    ("unsent_filter_variable", "admin", "query($v: BigInt) { posts_aggregate(where: {id: {_eq: $v}}) { count } }", {}, {}),
    ("null_eq_variable", "admin", "query($v: BigInt) { posts_aggregate(where: {id: {_eq: $v}}) { count } }", {"v": None}, {}),
    ("null_set_variable", "admin", "mutation($b: String) { update_posts_by_pk(id: 2, _set: {body: $b}) { id body } }", {"b": None}, {}),
    ("null_literal_set", "admin", "mutation { update_posts_by_pk(id: 2, _set: {body: null}) { id body } }", None, {}),
]

INTENTIONAL = {
    "token_garbage": "Rust requires strict base64url in tokens (README, Differences); both answer 401",
    "mutation_partial_failure": "Rust flags the errors with mutation_applied: an earlier field committed",
    "first_zero": "Rust says has_next_page: true when a row matches; Go always said false",
    "json_has_key_literal": "Rust compares the key literally; Go read \"*\" as a JSON path wildcard",
    "unsent_filter_variable": "an unsent filter variable is an error in Rust; Go dropped the condition and matched every row",
    "null_eq_variable": "a null comparison is an error in Rust; Go dropped it and matched every row",
    "null_set_variable": "Rust sets NULL; Go dropped the column and refused the empty _set",
    "null_literal_set": "Rust parses the null literal (GraphQL spec) and sets NULL; graphql-go v0.8.1 has no null literal",
    "depth_limit": "same 400 and message; Rust adds extensions.code query_too_complex",
    "malformed_json": "same 400 and message; Rust adds extensions.code bad_request",
    "empty_query": "same 400 and message; Rust adds extensions.code bad_request",
    "batch_array": "both 400; Rust says batching is not supported (bad_request) instead of naming a Go type",
}

# extensions.code values the Go version does not send (it has no code for
# these errors): README "Differences from the Go version". They are left out
# of the comparison, so the messages are still compared.
RUST_ONLY_CODES = {
    "parse_failed", "validation_failed", "invalid_filter", "invalid_cursor", "invalid_input", "hook_error",
    "internal_error", "bad_request", "unauthorized", "forbidden", "method_not_allowed", "payload_too_large",
    "unsupported_media_type", "too_many_requests", "service_unavailable", "request_timeout", "query_too_complex",
    "introspection_disabled", "invalid_credentials", "too_many_attempts", "account_disabled",
}


def canon(v):
    """Order-insensitive form; volatile values masked."""
    if isinstance(v, dict):
        v = {k: canon(x) for k, x in v.items()}
        ext = v.get("extensions")
        if "message" in v and isinstance(ext, dict) and ext.get("code") in RUST_ONLY_CODES:
            ext = {k: x for k, x in ext.items() if k != "code"}
            if ext:
                v["extensions"] = ext
            else:
                del v["extensions"]
        return v
    if isinstance(v, list):
        items = [canon(x) for x in v]
        return items
    if isinstance(v, str):
        # Each gateway runs on its own copy of the schema.
        v = v.replace("appdb_go", "appdb").replace("appdb_rs", "appdb")
        # graphql-go picks "Did you mean" suggestions in Go map order, which
        # changes from request to request; compare the message without them.
        v = re.sub(r' Did you mean .*\?$', ' Did you mean …?', v)
        if re.fullmatch(r"[\w-]+\.[\w-]+\.[\w-]+", v) and v.startswith("eyJ"):
            return "<jwt>"
        if re.fullmatch(r"20\d\d-\d\d-\d\dT\d\d:\d\d:\d\d(\.\d+)?Z", v) and v[:10] == time.strftime("%Y-%m-%d", time.gmtime()):
            return "<now>"
    return v


def sort_lists(v):
    if isinstance(v, dict):
        return {k: sort_lists(x) for k, x in v.items()}
    if isinstance(v, list):
        return sorted((sort_lists(x) for x in v), key=lambda x: json.dumps(x, sort_keys=True))
    return v


def post(base, tok, query, variables, headers):
    body = {"query": query}
    if variables is not None:
        body["variables"] = variables
    if "@operationName" in headers:
        body["operationName"] = headers["@operationName"]
    h = {"Content-Type": "application/json", **{k: v for k, v in headers.items() if not k.startswith("@")}}
    if tok:
        h["Authorization"] = f"Bearer {tok}"
    return http(base + "/graphql", json.dumps(body).encode(), h, "POST")


def http(url, data=None, headers=None, method="GET"):
    req = urllib.request.Request(url, data=data, headers=headers or {}, method=method)
    try:
        with urllib.request.urlopen(req, timeout=60) as r:
            return r.status, dict(r.headers), r.read()
    except urllib.error.HTTPError as e:
        return e.code, dict(e.headers), e.read()


def parse(raw):
    try:
        return json.loads(raw)
    except ValueError:
        return {"<text>": raw.decode(errors="replace").strip()[:200]}


def compare(name, a, b, results):
    same = a == b
    results.append((name, same, a, b))


async def ws_session(base, token):
    """A live query as an author: initial result, a push after a write, complete."""
    url = base.replace("http", "ws") + "/graphql"
    out = []
    async with websockets.connect(url, subprotocols=["graphql-transport-ws"], open_timeout=10) as ws:
        await ws.send(json.dumps({"type": "connection_init", "payload": {"Authorization": f"Bearer {token}"}}))
        out.append(json.loads(await asyncio.wait_for(ws.recv(), 10)))
        q = "subscription { posts_aggregate(where: {author_id: {_eq: 2}}) { count } }"
        await ws.send(json.dumps({"id": "1", "type": "subscribe", "payload": {"query": q}}))
        out.append(json.loads(await asyncio.wait_for(ws.recv(), 10)))
        # A write through HTTP; the next poll pushes the new count.
        post(base, T["grace"], 'mutation { insert_posts_one(object: {title: "live", published: true}) { id } }', None, {})
        out.append(json.loads(await asyncio.wait_for(ws.recv(), 15)))
        await ws.send(json.dumps({"id": "2", "type": "subscribe", "payload": {"query": "subscription { users_connection { nodes { id } } }"}}))
        out.append(json.loads(await asyncio.wait_for(ws.recv(), 10)))
        await ws.send(json.dumps({"id": "1", "type": "complete"}))
        await ws.send(json.dumps({"type": "ping"}))
        out.append(json.loads(await asyncio.wait_for(ws.recv(), 10)))
    return out


async def ws_unauthenticated(base):
    url = base.replace("http", "ws") + "/graphql"
    async with websockets.connect(url, subprotocols=["graphql-transport-ws"], open_timeout=10) as ws:
        await ws.send(json.dumps({"id": "1", "type": "subscribe", "payload": {"query": "subscription { posts_aggregate { count } }"}}))
        try:
            await asyncio.wait_for(ws.recv(), 10)
        except websockets.ConnectionClosed as e:
            return {"close_code": e.rcvd.code if e.rcvd else None, "reason": e.rcvd.reason if e.rcvd else None}
    return {"close_code": None}


def main():
    results = []
    cursor = {}
    for name, tok, query, variables, headers in Q:
        pair = []
        for base in (GO, RUST):
            v = variables
            if v and v.get("a") == "@cursor":
                v = {"a": cursor.get(base)}
            status, _, raw = post(base, T[tok], query, v, headers)
            body = parse(raw)
            if name == "pages_walk_1":
                cursor[base] = body["data"]["posts_connection"]["page_info"]["end_cursor"]
            if name.startswith("introspection"):
                body = sort_lists(body)
            pair.append((status, canon(body)))
        compare(name, pair[0], pair[1], results)
    # The cursors themselves: one gateway's cursor must work on the other.
    compare("cursor_strings_identical", cursor.get(GO), cursor.get(RUST), results)

    # HTTP surface.
    for name, path, method, headers, data in [
        ("healthz", "/healthz", "GET", {}, None),
        ("graphiql_page", "/graphql", "GET", {"Accept": "text/html"}, None),
        ("get_query", "/graphql?query=%7B%20posts_aggregate%20%7B%20count%20%7D%20%7D", "GET", {"Accept": "application/json"}, None),
        ("get_mutation_refused", "/graphql?query=mutation%20%7B%20signin(username%3A%22a%22%2C%20password%3A%22b%22)%20%7D", "GET", {"Accept": "application/json"}, None),
        ("cors_preflight", "/graphql", "OPTIONS", {"Origin": "https://app.example.com", "Access-Control-Request-Method": "POST", "Access-Control-Request-Headers": "authorization, content-type, x-gqlgate-role"}, None),
        ("malformed_json", "/graphql", "POST", {"Content-Type": "application/json"}, b"{not json"),
        ("empty_query", "/graphql", "POST", {"Content-Type": "application/json"}, b'{"query": ""}'),
        ("batch_array", "/graphql", "POST", {"Content-Type": "application/json"}, b'[{"query": "{ __typename }"}]'),
        ("wrong_path", "/nope", "GET", {}, None),
        ("put_method", "/graphql", "PUT", {"Content-Type": "application/json"}, b'{"query": "{ __typename }"}'),
    ]:
        pair = []
        for base in (GO, RUST):
            status, h, raw = http(base + path, data, headers, method)
            keep = {k.lower(): v for k, v in h.items() if k.lower().startswith("access-control") or k.lower() == "content-type"}
            body = parse(raw) if name != "graphiql_page" else {"has_graphiql": b"graphiql" in raw.lower()}
            pair.append((status, keep, canon(body)))
        compare(name, pair[0], pair[1], results)

    # Subscriptions over graphql-transport-ws.
    for name, fn in [("ws_live_query", lambda b: ws_session(b, T["ada"])), ("ws_unauthenticated", ws_unauthenticated)]:
        pair = [canon(asyncio.run(fn(base))) for base in (GO, RUST)]
        compare(name, pair[0], pair[1], results)

    unexpected = 0
    for name, same, a, b in results:
        if same:
            print(f"SAME      {name}")
        elif name in INTENTIONAL:
            print(f"EXPECTED  {name}: {INTENTIONAL[name]}\n    go:   {json.dumps(a)[:300]}\n    rust: {json.dumps(b)[:300]}")
        else:
            unexpected += 1
            print(f"DIFFERENT {name}\n    go:   {json.dumps(a)[:600]}\n    rust: {json.dumps(b)[:600]}")
    print(f"\n{len(results)} comparisons: {sum(s for _, s, _, _ in results)} identical, "
          f"{sum(1 for n, s, _, _ in results if not s and n in INTENTIONAL)} intentional, {unexpected} unexpected")
    sys.exit(1 if unexpected else 0)


if __name__ == "__main__":
    main()
