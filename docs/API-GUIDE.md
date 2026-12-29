# GQL Gate API guide for UI developers

This guide tells you which query or mutation to use for each UI task, and
what the gateway sends back. The examples use the demo blog schema
(`users`, `posts`, `comments`, `post_tags`, `post_stats`, `documents`); the
pattern is the same for any table: replace `posts` with your table name.

Every example below was run against the demo stack (`docker compose up`,
`gqlgate.yaml` as shipped). Responses are real; long lists are trimmed.

Contents:

1. [Basics: endpoint, request, types](#1-basics-endpoint-request-types)
2. [Auth and roles](#2-auth-and-roles)
3. [Exploring the API in GraphiQL](#exploring-the-api-in-graphiql)
4. [Lists: filter, page, count](#4-lists-filter-page-count)
5. [Sorting and offset pagination](#5-sorting-and-offset-pagination)
6. [Filters (`where`)](#6-filters-where)
7. [One row: by primary key or unique key](#7-one-row-by-primary-key-or-unique-key)
8. [Relationships and nested data](#8-relationships-and-nested-data)
9. [Aggregates and dashboards](#9-aggregates-and-dashboards)
10. [Reports (native queries) and vector search](#10-reports-native-queries-and-vector-search)
11. [Insert](#11-insert)
12. [Upsert (not supported) and what to do instead](#12-upsert-not-supported-and-what-to-do-instead)
13. [Update](#13-update)
14. [Delete](#14-delete)
15. [`returning` and `affected_rows`](#15-returning-and-affected_rows)
16. [Several mutations in one request](#16-several-mutations-in-one-request)
17. [Nulls and variables](#17-nulls-and-variables)
18. [Errors](#18-errors)
19. [Limits a UI can hit](#19-limits-a-ui-can-hit)
20. [Live queries (subscriptions)](#20-live-queries-subscriptions)
21. [Client code](#21-client-code)
22. [Cheat sheet: UI task to operation](#22-cheat-sheet-ui-task-to-operation)

---

## 1. Basics: endpoint, request, types

- One endpoint: `POST http://localhost:8080/graphql` (the path is
  `server.path`).
- Body: `{"query": "...", "variables": {...}, "operationName": "..."}` as
  `Content-Type: application/json`.
- Only `POST` runs operations. A `GET` gets `405` (or the GraphiQL page when
  the browser asks for HTML). Batched requests (a JSON array of operations)
  are not supported: `400`.
- WebSocket on the same URL for live queries (section 20).
- `GET /healthz` answers `ok`.

```bash
curl -s http://localhost:8080/graphql \
  -H 'Content-Type: application/json' \
  -d '{"query":"{ _role }"}'
# {"data":{"_role":"anonymous"}}
```

### Names the gateway generates per table

For a table `posts` the role may read and write:

| Kind | Field |
|---|---|
| list (cursor pages) | `posts_connection(first, after, where)` |
| one row by primary key | `posts_by_pk(id: ...)` |
| one row by a unique key | `users_by_email(email: ...)`, `users_by_username(username: ...)` |
| counts and statistics | `posts_aggregate(where)` |
| bounded list (only for tables without a readable key) | `<t>_list(limit, where)` |
| insert | `insert_posts(objects)`, `insert_posts_one(object)` |
| update | `update_posts(where, _set)`, `update_posts_by_pk(id, _set)`, `update_users_by_email(email, _set)` |
| delete | `delete_posts(where)`, `delete_posts_by_pk(id)`, `delete_users_by_email(email)` |
| live query | the same read fields under `subscription { ... }` |

Which of these exist depends on the role (section 2). A field the role may
not use is not in its schema at all.

### Scalar types on the wire

| GraphQL type | Database type | JSON value | Example |
|---|---|---|---|
| `BigInt` | `BIGINT` | number | `101000` (mind values above 2^53 in JavaScript) |
| `Int` | `INT` | number | `0` |
| `Float` | `DOUBLE`, `FLOAT` | number | `0.0085` |
| `Decimal` | `DECIMAL` | string (exact) | `"12.50"` |
| `Boolean` | `TINYINT(1)` | boolean | `true` |
| `String` | `VARCHAR`, `TEXT` | string | `"From Rust"` |
| `Date` | `DATE` | string | `"2026-12-29"` |
| `DateTime` | `DATETIME`, `TIMESTAMP` | RFC 3339 string | `"2026-12-29T07:45:04Z"` |
| `JSON` | `JSON` | any JSON | `{"tier":"gold"}` |
| `Vector` | `VECTOR` | string | `"[1,2,3]"` |
| `Bytes` | binary | base64 string | |

`count`, `total_count` and `affected_rows` are `BigInt!` in the demo
(`schema_gen.count_type: BigInt`); they are still plain JSON numbers.
`sum` is a `Decimal` string, `avg` a `Float`. An invalid value (for example
`"2026-02-30"` for a `Date`) is refused before anything runs.

---

## 2. Auth and roles

### The token

Send a JWT in the `Authorization` header:

```http
POST /graphql
Authorization: Bearer <jwt>
Content-Type: application/json
```

- No header: the request runs as the anonymous role (`anonymous` in the
  demo). If the config has no `anonymous_role`, a token is required.
- A bad, malformed or expired token: HTTP `401`, `{"errors":[{"message":"invalid token: ..."}]}`.
- In the demo the token holds only the user id (`sub`) and `exp`. The
  gateway reads the role from the `users.role` column on every request
  (`jwt.role_lookup`). Other deployments may put the role in the token
  (`role_claim`); the UI does not need to care.
- A token whose user row was deleted: `403`.

### Which role am I?

Every role has the field `_role`:

```graphql
{ _role }
```

```json
{ "data": { "_role": "author" } }
```

### The schema differs per role

Each role gets its own schema. In the demo:

| Role | Can do |
|---|---|
| `anonymous` | read published `posts` (no `views`, `rating`, `published`), `users` (`id`, `name`), `comments`, `post_tags`, `post_stats`, `documents`; `author_activity`; `signup`, `signin`; live queries on `posts` |
| `author` | read `users` (`id`, `name`, `is_active`, `created_at`), all `posts`, `comments`, `post_tags`, own `post_stats`; insert/update/delete own `posts`; insert `comments`, delete own ones; `comment_inbox`; live queries on `posts` |
| `admin` | everything on every table; `author_activity`, `comment_inbox`; no live queries |

What this means for a UI:

- A column the role cannot read is not a field. Asking for it is a
  validation error, not `null`:

  ```graphql
  # as anonymous
  { posts_by_pk(id: 1) { id views } }
  ```
  ```json
  { "data": null,
    "errors": [{ "message": "Cannot query field \"views\" on type \"posts\".",
                 "locations": [{ "line": 1, "column": 27 }] }] }
  ```

- A mutation the role cannot run does not exist (`Cannot query field
  "insert_posts_one" on type "Mutation".`).
- Rows the role may not see are never returned. Counts and `total_count`
  count only those rows. Example: anonymous sees only published posts, so
  `posts_by_pk(id: 2)` (a draft) returns `null` for anonymous.
- Some insert columns are set by the server (presets). For an author,
  `author_id` of a new post is always the caller's id, and the field does
  not exist in `posts_insert_input`.
- Build the UI for one role, and generate types with that role's token
  (section 21).

### Switching roles: `X-Gqlgate-Role`

A user can be allowed to act as another role (in the demo, `users.allowed_roles`;
user 4 `root` is admin and may act as `author`). Send the role per request:

```http
Authorization: Bearer <admin token>
X-Gqlgate-Role: author
```

```graphql
{ _role comment_inbox(limit: 1) { comment_id body } }
```

```json
{ "data": { "_role": "author", "comment_inbox": [] } }
```

- Without the header the user's own role is used.
- A role the user is not allowed: `403`, `role "admin" is not among the caller's allowed roles`.
- Anonymous callers cannot switch: `403`, `role "author" is not allowed for unauthenticated requests`.

### Sign up and sign in (demo hooks)

The demo ships two custom mutations for the **anonymous** role only (send
them without an `Authorization` header). Both return a JWT string valid for
24 hours. There is no refresh token: sign in again when it expires.

```graphql
mutation SignUp($u: String!, $p: String!, $n: String) {
  signup(username: $u, password: $p, name: $n)
}
# variables: {"u": "alice", "p": "password123", "n": "Alice"}
```

```json
{ "data": { "signup": "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJleHAiOjE3OTg2MTY4MDIsImlhdCI6MTc5ODUzMDQwMiwic3ViIjoxMTAxfQ.zM8a..." } }
```

```graphql
mutation SignIn($u: String!, $p: String!) { signin(username: $u, password: $p) }
```

- `signup` arguments: `username` (3+ characters), `password` (8 to 72
  bytes), optional `name` and `email`. New users get the `author` role.
- Errors (no `extensions.code`, show the message):
  `invalid username or password`, `account is disabled`,
  `could not create account (username or email may already be taken)`,
  `username must be at least 3 characters and password at least 8`.
- These come from `hooks/src/auth.rs`. A real deployment may sign users in
  elsewhere and not have them.

---

## Exploring the API in GraphiQL

When `server.graphiql` is on (development only), open
`http://localhost:8080/graphql` in a browser. You get GraphiQL 6 with a
**GQL Gate** panel on the left (the first icon; it is open on the first
visit).

- **Sign in.** If the gateway has a sign-in hook (the demo has `signin` and
  `signup`), the panel shows a form for it. Signing in puts
  `{"Authorization": "Bearer <token>"}` into the Headers tab for you.
  Otherwise paste that line into the Headers tab yourself. The Headers
  editor accepts comments and trailing commas.
- **Role.** The panel and the bar under the response show the role your
  headers authorize (`Role: author`). A rejected token or headers that are
  not valid JSON are shown there in red.
- **Docs follow the role.** Each role has its own schema, so whenever the
  headers change, GraphiQL loads that role's schema again: Docs,
  autocomplete, the Query Builder and the examples then show only what that
  role can use.
- **Examples.** For every root field of the role (lists and pages, lookups
  by key, aggregates, native queries, inserts, bulk updates and deletes,
  subscriptions) the panel has a ready-made operation, grouped by table. A
  click opens it in a new tab with its variables filled in and shown. The
  comments at the top say what the field does, which optional variables it
  takes and an example `where`. Bulk `update_`/`delete_` examples say that
  they change every row the `where` matches. Run with Ctrl+Enter (Cmd+Enter
  on a Mac).
- **Query Builder** (the list icon) builds a selection by ticking fields;
  **History** and **Collections** keep earlier and saved operations.
- **Tabs keep their own headers**, so one tab can run as `admin` and another
  as `author`. A tab opened with `+` starts with the headers of the tab it was
  opened from.
- **Subscriptions** run in GraphiQL too: the tab's headers travel in the
  WebSocket `connection_init` payload, and the Run button turns into Stop.
- The headers, including the token, are kept in the browser's local storage
  so they survive a reload. Turn that off under Settings (the gear icon), and
  never turn GraphiQL on in production.

GraphiQL loads its code from `esm.sh`, so the browser needs internet access.
The API itself does not.

---

## 4. Lists: filter, page, count

Use `<table>_connection`. It returns a page of `nodes`, a `page_info` and,
if you ask for it, `total_count`.

```graphql
query Feed($after: String) {
  posts_connection(first: 3, after: $after, where: {title: {_icontains: "engine"}}) {
    nodes { id title published_on author { name } }
    page_info { has_next_page end_cursor }
    total_count
  }
}
# variables: {"after": null}   (anonymous)
```

```json
{ "data": { "posts_connection": {
  "nodes": [ { "id": 1, "title": "Notes on the Analytical Engine",
               "published_on": "2026-01-15", "author": { "name": "Ada Lovelace" } } ],
  "page_info": { "has_next_page": false, "end_cursor": "eyJrIjpbIjEiXSwicyI6IjFkb3gyZ2JzYnNrZmcifQ" },
  "total_count": 1 } } }
```

### Next page (cursor / keyset)

Pass `page_info.end_cursor` back as `after`. Keep `where` the same. Stop
when `has_next_page` is `false`.

```graphql
query MyPosts($after: String, $where: posts_bool_exp) {
  posts_connection(first: 2, after: $after, where: $where) {
    nodes { id title }
    page_info { has_next_page end_cursor }
  }
}
```

Page 1, variables `{"after": null, "where": {"author_id": {"_eq": 1}}}`:

```json
{ "data": { "posts_connection": {
  "nodes": [ { "id": 1, "title": "Notes on the Analytical Engine" },
             { "id": 2, "title": "Draft: poetry and math" } ],
  "page_info": { "has_next_page": true, "end_cursor": "eyJrIjpbIjIiXSwicyI6IjEwbnZyeHY2bzg4dWEifQ" } } } }
```

Page 2, variables `{"after": "eyJrIjpbIjIiXSwicyI6IjEwbnZyeHY2bzg4dWEifQ", "where": {"author_id": {"_eq": 1}}}`:

```json
{ "data": { "posts_connection": {
  "nodes": [ { "id": 5, "title": "From Rust" } ],
  "page_info": { "has_next_page": false, "end_cursor": "eyJrIjpbIjUiXSwicyI6IjEwbnZyeHY2bzg4dWEifQ" } } } }
```

Rules:

| Rule | Detail |
|---|---|
| Order | Always by primary key, ascending. There is no `order_by` and no `offset` on `_connection` (see section 5). |
| Page size | `first` defaults to 25 (`schema_gen.default_page_size`) and is clamped to 200 (`max_page_size`). `first: 500` returns 200 rows. `first: 0` returns no rows; `first: -1` is an error. |
| Direction | Forward only. There is no `before`, `last`, `start_cursor` or `has_previous_page`. For a "previous" button, keep the cursors of earlier pages in the UI. |
| Cursor | Opaque string. It is bound to the `where` it came from. |
| `total_count` | Runs a `COUNT` only when selected. Leave it out on big tables if you do not show it. |

A cursor reused with another filter, or a broken cursor, fails the field:

```json
{ "data": null,
  "errors": [{ "message": "cursor does not match this query's filter; start a fresh page without `after`",
               "locations": [{ "line": 1, "column": 54 }], "path": ["posts_connection"] }] }
```

```json
{ "data": null, "errors": [{ "message": "invalid cursor", "path": ["posts_connection"], "locations": [...] }] }
```

So: when the user changes a filter, reset `after` to `null`.

### Tables without a readable key

A table or view the role has no readable key for gets `<t>_list(limit,
where)` instead: at most `limit` rows (default 25, max 200), in no
particular order, no paging. Narrow it with `where`. The demo has no such
table.

---

## 5. Sorting and offset pagination

Top-level lists cannot be sorted or offset. Both arguments are rejected:

```graphql
{ posts_connection(first: 2, order_by: {views: desc}) { nodes { id } } }
```

```json
{ "data": null,
  "errors": [{ "message": "Unknown argument \"order_by\" on field \"posts_connection\" of type \"Query\".",
               "locations": [{ "line": 1, "column": 30 }] }] }
```

(`offset` gives the same error.) This is deliberate: primary-key order is a
cheap range scan on TiDB; arbitrary sorts and offsets are not.

What you can do:

1. **Sort and page a nested list.** Array relationships (section 8) take
   `order_by`, `limit` and `offset`:

   ```graphql
   # author
   { users_by_pk(id: 1) {
       name
       posts(order_by: [{views: desc}, {id: asc}], limit: 2, offset: 1) { id title views }
   } }
   ```

   ```json
   { "data": { "users_by_pk": { "name": "Ada Lovelace", "posts": [
     { "id": 2, "title": "Draft: poetry and math", "views": 0 },
     { "id": 5, "title": "From Rust", "views": 0 } ] } } }
   ```

   `order_by` takes a list of `{column: asc | desc}` objects, applied in
   order. Only `asc` and `desc` exist (no `nulls_first` variants).

2. **Sort the loaded page in the client.** Fine for small, filtered sets.

3. **Ask the backend team for a native query** (section 10) when a screen
   needs a server-side ranking ("top 10 by views"). Native queries are
   added in the gateway config, not by the UI.

---

## 6. Filters (`where`)

`where` takes `<table>_bool_exp`. Fields at the same level are ANDed.

```graphql
# anonymous
{ posts_connection(first: 3, where: {
    _or: [ {id: {_in: [1, 3]}}, {published_on: {_year_eq: 2025}} ],
    created_at: {_gte: "2020-01-01T00:00:00Z"}
  }) { nodes { id published_on created_at } } }
```

```json
{ "data": { "posts_connection": { "nodes": [
  { "id": 1, "published_on": "2026-01-15", "created_at": "2026-12-28T07:11:32Z" },
  { "id": 3, "published_on": "2026-03-02", "created_at": "2026-12-28T07:11:32Z" },
  { "id": 1001, "published_on": "2025-01-02", "created_at": "2026-12-28T07:14:44Z" } ] } } }
```

### Operators

| Column type | Operators |
|---|---|
| every comparable type | `_eq _neq _gt _gte _lt _lte _in _nin _is_null` |
| `Boolean` | `_eq _neq _is_null` |
| `String` | the above plus `_like _nlike _ilike _nilike _regex _nregex _iregex _niregex _contains _icontains _starts_with _istarts_with _ends_with _iends_with` |
| `JSON` | `_eq _neq _is_null _contains` (JSON containment) `_has_key` |
| `Date`, `DateTime` (demo) | also `_year_eq: Int`, a custom operator from `gqlgate.yaml` |
| logic | `_and: [...]`, `_or: [...]`, `_not: {...}` |

- `_contains`, `_starts_with` and `_ends_with` (and their `_i` forms) take
  plain text: `%` and `_` in the value are matched literally. Use them for
  search boxes.
- `_like` and `_ilike` take a pattern with `%` and `_` wildcards.
- The `_i...` operators ignore case.
- `_starts_with` can use an index; `_contains`, `_ends_with` and regexes
  scan. Prefer prefix search on big tables.
- To match NULL use `{_is_null: true}`. A `null` comparison value is an
  error (section 17).

### Filter on related rows

Each relationship is also a filter field:

```graphql
# object relationship: the related row matches
{ posts_connection(first: 5, where: {author: {name: {_eq: "Grace Hopper"}}}) { nodes { id title } } }
# -> [{ "id": 3, "title": "Compilers for humans" }]

# array relationship: at least one related row matches
{ posts_connection(first: 5, where: {comments: {body: {_icontains: "brilliant"}}}) { nodes { id title } } }
# -> [{ "id": 1, "title": "Notes on the Analytical Engine" }]

# _not + {} = has none
{ users_connection(first: 3, where: {_not: {posts: {}}}) { nodes { id name } } }
# -> [{ "id": 4, "name": "Root Admin" }, { "id": 5, "name": "Zed" }, { "id": 100, "name": "User 0" }]
```

`{}` on an array relationship means "has at least one". Relationship
filters nest up to 8 levels.

### The filter surface can be narrower than the columns

A role may read a column but not filter on it, or use only some operators.
In the demo, anonymous can read `posts.body` but not filter on it, and
`title` only allows `_eq _in _starts_with _istarts_with _icontains`
(type `posts_title_comparison_exp`). Check the role's `<table>_bool_exp` in
GraphiQL or in the generated types before building filter UI.

---

## 7. One row: by primary key or unique key

```graphql
query Post($id: BigInt!) { posts_by_pk(id: $id) { id title } }
```

- Returns the row, or `null` when it does not exist **or** the role may not
  see it. Show "not found" for both.
- A composite key takes every key column:
  `post_tags_by_pk(post_id: 1, tag: "math") { post_id tag }`.
- Every UNIQUE index on NOT NULL columns gets a lookup named
  `<table>_by_<col>[_and_<col>]`:

```graphql
# admin
{ users_by_email(email: "ada@example.com") { id username name metadata { tier tags } }
  users_by_username(username: "nobody") { id } }
```

```json
{ "data": {
  "users_by_email": { "id": 1, "username": "ada", "name": "Ada Lovelace",
                      "metadata": { "tier": "gold", "tags": ["founder"] } },
  "users_by_username": null } }
```

(`metadata` is a JSON column the config gives a typed shape, so you select
sub-fields. An untyped JSON column comes back as one JSON value.)

---

## 8. Relationships and nested data

Relationships come from foreign keys and from the config. Object
relationships return one row (or `null`); array relationships return a list
and take `where`, `order_by`, `limit`, `offset`. Each array relationship
also has `<rel>_aggregate(where)`.

```graphql
# anonymous
{ posts_by_pk(id: 1) {
    id title
    author { id name }                                           # object (FK)
    comments(order_by: [{created_at: desc}], limit: 2) {         # array (FK)
      id body user { name } }
    comments_aggregate { count }                                 # nested aggregate
    stats { commentCount }                                       # object (declared, from a view)
    tags { tag }                                                 # array (declared)
} }
```

```json
{ "data": { "posts_by_pk": {
  "id": 1, "title": "Notes on the Analytical Engine",
  "author": { "id": 1, "name": "Ada Lovelace" },
  "comments": [ { "id": 1, "body": "Brilliant work!", "user": { "name": "Grace Hopper" } },
                { "id": 2, "body": "This inspired my paper.", "user": { "name": "Alan Turing" } } ],
  "comments_aggregate": { "count": 2 },
  "stats": { "commentCount": 2 },
  "tags": [ { "tag": "history" }, { "tag": "math" } ] } } }
```

Things to know:

- **A nested list without `limit` returns at most 25 rows.** It is not
  "all children". User 100 has 100 posts: `posts { id }` returns 25 and
  `posts(limit: 1000) { id }` returns 100. `limit` is clamped to 200. To
  show "N comments" use `<rel>_aggregate { count }`, not the list length.
- Nested rows are loaded in batches (one query per relationship level, not
  one per parent), so nesting in a list is fine.
- The related table's permissions apply. If the role cannot read the
  target table, the relationship field does not exist.
- Field names can differ from column names when the config renames them
  (`post_stats.comment_count` is `commentCount`). Trust the schema.
- Relationships go one way unless both sides are declared. In the demo
  `posts.tags` exists but `post_tags` has no `post` field.

---

## 9. Aggregates and dashboards

`<table>_aggregate(where)` computes only what you select, in one query.

| Field | Returns | Applies to |
|---|---|---|
| `count` | number of rows | |
| `sum { col }` | `Decimal` string | numeric columns |
| `avg { col }` | `Float` | numeric columns |
| `min { col }`, `max { col }` | the column's type | readable columns |
| `count_columns { col }` | non-null values | readable columns |
| `count_distinct { col }` | exact distinct count | not JSON/TEXT/VECTOR |
| `approx_count_distinct { col }` | fast estimate | same |
| `stddev`, `stddev_samp`, `stddev_pop`, `variance`, `var_samp`, `var_pop` | `Float` | numeric columns |

Over zero rows, counts are `0` and the rest `null`. There is no `GROUP BY`
except per parent row through `<rel>_aggregate`.

### A dashboard in one request

Use aliases. Independent root fields of a query run in parallel (up to
`server.max_parallel_root_fields`, 4 in the demo).

```graphql
# author
query Dashboard {
  all:    posts_aggregate { count }
  drafts: posts_aggregate(where: {published: {_eq: false}}) { count }
  stats:  posts_aggregate(where: {published: {_eq: true}}) {
    sum { views } avg { views } max { published_on } min { published_on }
    count_distinct { author_id }
  }
  latest: posts_connection(first: 3, where: {published: {_eq: true}}) { nodes { id title } }
}
```

```json
{ "data": {
  "all": { "count": 100005 },
  "drafts": { "count": 50002 },
  "stats": { "sum": { "views": "0" }, "avg": { "views": 0 },
             "max": { "published_on": "2026-12-01" }, "min": { "published_on": "2025-01-02" },
             "count_distinct": { "author_id": 503 } },
  "latest": { "nodes": [ { "id": 1, "title": "Notes on the Analytical Engine" },
                         { "id": 3, "title": "Compilers for humans" },
                         { "id": 4, "title": "On computable numbers" } ] } } }
```

The root fields read at separate moments, so two numbers in one request are
not guaranteed to be from the same instant. Put numbers that must agree in
one `_aggregate` field.

### Per-row counts (a "posts per author" table)

```graphql
# author
{ users_connection(first: 3) { nodes {
    id name
    posts_aggregate { count sum { views } }
    published: posts_aggregate(where: {published: {_eq: true}}) { count }
} } }
```

```json
{ "data": { "users_connection": { "nodes": [
  { "id": 1, "name": "Ada Lovelace", "posts_aggregate": { "count": 3, "sum": { "views": "0" } }, "published": { "count": 1 } },
  { "id": 2, "name": "Grace Hopper", "posts_aggregate": { "count": 1, "sum": { "views": "0" } }, "published": { "count": 1 } },
  { "id": 3, "name": "Alan Turing",  "posts_aggregate": { "count": 1, "sum": { "views": "0" } }, "published": { "count": 1 } } ] } } }
```

---

## 10. Reports (native queries) and vector search

### Native queries

The backend can publish a fixed SQL report as a root field. The UI passes
`args`, can filter the result with `where`, and gets `<name>(args, where,
limit)` (unordered list) and, when the report has a key,
`<name>_connection(args, where, first, after)` (cursor pages). There is no
`_aggregate`, `_by_pk` or `order_by`, and they are read-only.

```graphql
# admin
{ author_activity(args: {since: "2026-02-01"}, limit: 3) {
    author_id name posts views view_rank author { email } } }
```

```json
{ "data": { "author_activity": [
  { "author_id": 639, "name": "User 539", "posts": 43, "views": "0", "view_rank": 1,
    "author": { "email": "u539@example.com" } },
  ... ] } }
```

Arguments the server fills in from the token (presets) are not in `args`.
For an author, `comment_inbox` always returns the caller's own inbox and
takes no `args`:

```graphql
# author
{ comment_inbox_connection(first: 2) {
    nodes { comment_id post_title body commenter { name } }
    page_info { has_next_page end_cursor } } }
```

```json
{ "data": { "comment_inbox_connection": {
  "nodes": [ { "comment_id": 1, "post_title": "Notes on the Analytical Engine", "body": "Brilliant work!", "commenter": { "name": "Grace Hopper" } },
             { "comment_id": 2, "post_title": "Notes on the Analytical Engine", "body": "This inspired my paper.", "commenter": { "name": "Alan Turing" } } ],
  "page_info": { "has_next_page": false, "end_cursor": "eyJrIjpbIjIiXSwicyI6ImI4Zm1jdmhvcHc0diJ9" } } } }
```

The same report can have different columns and rows per role (anonymous
gets `author_activity` without `views`, only the top 3 ranks).

### Vector search ("similar items")

Every `VECTOR` column gets `<table>_nearest_by_<column>(to, metric, first,
where)`. `metric` is `COSINE` (default), `L2`, `L1` or `INNER_PRODUCT`.

```graphql
{ documents_nearest_by_embedding(to: "[1,2,3]", metric: COSINE, first: 2) {
    node { id title } distance } }
```

```json
{ "data": { "documents_nearest_by_embedding": [
  { "node": { "id": 1, "title": "alpha" }, "distance": 0 },
  { "node": { "id": 3, "title": "gamma" }, "distance": 0.00853986601633272 } ] } }
```

---

## 11. Insert

### One row: `insert_<table>_one`

Returns the new row (with defaults and the generated id), or `null`.

```graphql
# author
mutation NewPost($post: posts_insert_input!) {
  insert_posts_one(object: $post) { id title author_id published created_at author { name } }
}
# variables: {"post": {"title": "apiguide: first draft", "body": "Hello"}}
```

```json
{ "data": { "insert_posts_one": {
  "id": 101000, "title": "apiguide: first draft", "author_id": 1, "published": false,
  "created_at": "2026-12-29T07:45:04Z", "author": { "name": "Ada Lovelace" } } } }
```

- `author_id` came from the token (a preset). It is not in
  `posts_insert_input`; sending it is a validation error
  (`In field "author_id": Unknown field.`).
- Required input fields (`title: String!`) are NOT NULL columns without a
  default. Omitted optional fields get the column default.
- `insert_<t>_one` exists only when the role can read the whole primary key.
  It returns `null` (the row was still written) if the role's read filter
  hides the new row.

### Many rows: `insert_<table>`

```graphql
mutation NewPosts($posts: [posts_insert_input!]!) {
  insert_posts(objects: $posts) { affected_rows returning { id title published } }
}
# variables: {"posts": [{"title": "apiguide: bulk 1"},
#                       {"title": "apiguide: bulk 2", "published": true, "published_on": "2026-12-29"}]}
```

```json
{ "data": { "insert_posts": { "affected_rows": 2, "returning": [
  { "id": 101001, "title": "apiguide: bulk 1", "published": false },
  { "id": 101002, "title": "apiguide: bulk 2", "published": true } ] } } }
```

- The whole list is one transaction. If one object fails, nothing is
  written (verified: a list with one too-long title wrote no rows).
- `returning` comes back in input order.
- There is no nested insert (a post with its comments in one object).
  Insert the parent, take its `id` from the result, then insert the
  children.

### Write checks

A role can have a server-side check on the rows it writes. In the demo an
author may comment only on posts that are published or their own:

```graphql
# author, post 1000 is another author's draft
mutation ($p: BigInt!) { insert_comments_one(object: {post_id: $p, body: "apiguide comment"}) { id } }
```

```json
{ "data": { "insert_comments_one": null },
  "errors": [{ "message": "permission check failed: a row written by this insert on \"comments\" does not satisfy the role's insert check; nothing was written",
               "path": ["insert_comments_one"], "locations": [...],
               "extensions": { "code": "permission_error" } }] }
```

---

## 12. Upsert (not supported) and what to do instead

There is no `on_conflict` argument and no upsert mutation. Do it in two
steps, keyed on the unique key the form edits:

1. Try the insert.
2. If the error has `extensions.code: "constraint_violation"`, run the
   update by that key.

```graphql
mutation Create($u: users_insert_input!) { insert_users_one(object: $u) { id username name } }
```

```json
{ "data": { "insert_users_one": null },
  "errors": [{ "message": "Error 1062 (23000): Duplicate entry 'apiguide_tmp' for key 'users.username'",
               "path": ["insert_users_one"], "locations": [...],
               "extensions": { "code": "constraint_violation", "db_error_number": 1062 } }] }
```

(The database text in `message` and `db_error_number` appear only because
the demo runs with `server.debug: true`. In production the message is
`unique constraint violated: a row with the same key already exists`.)

```graphql
mutation Update($username: String!, $set: users_set_input!) {
  update_users_by_username(username: $username, _set: $set) { id username name }
}
# variables: {"username": "apiguide_tmp", "set": {"name": "API Guide v2"}}
```

```json
{ "data": { "update_users_by_username": { "id": 1101, "username": "apiguide_tmp", "name": "API Guide v2" } } }
```

The two steps are separate transactions. If a concurrent delete can happen
between them, the update returns `null`; treat that as "try again".

---

## 13. Update

Updates set columns with `_set`. **`_set` is the only update operator:**
there is no `_inc`, `_append`, `_delete_key` and so on. To increment a
counter, read it, then `_set` the new value (not atomic), or ask the
backend for a custom mutation.

### By primary key

```graphql
mutation EditPost($id: BigInt!, $changes: posts_set_input!) {
  update_posts_by_pk(id: $id, _set: $changes) { id title body published published_on }
}
# variables: {"id": 101000, "changes": {"title": "apiguide: first draft (edited)"}}
```

```json
{ "data": { "update_posts_by_pk": {
  "id": 101000, "title": "apiguide: first draft (edited)", "body": "Hello",
  "published": false, "published_on": null } } }
```

- Returns the row after the update, or `null` when the row does not exist
  or the role may not update it. In the demo, an author updating post 3
  (Grace's) gets `{"update_posts_by_pk": null}` and nothing changes.
- Only columns in `<table>_set_input` can be set. For an author that is
  `title body published published_on`.
- Send only the changed fields. An empty `_set` is an error:
  `"_set must contain at least one column"`. If the form has no changes,
  skip the request.
- A field sent as `null` sets the column to NULL; an omitted field is left
  as it is (section 17).

### By a unique key

`update_<table>_by_<col>` works like `_by_pk` (example in section 12).

### Many rows with `where`

```graphql
mutation Publish($where: posts_bool_exp!, $set: posts_set_input!) {
  update_posts(where: $where, _set: $set) {
    affected_rows
    returning { id title published published_on }
  }
}
# variables: {"where": {"title": {"_starts_with": "apiguide: bulk"}},
#             "set": {"published": true, "published_on": "2026-12-29"}}
```

```json
{ "data": { "update_posts": { "affected_rows": 2, "returning": [
  { "id": 101001, "title": "apiguide: bulk 1", "published": true, "published_on": "2026-12-29" },
  { "id": 101002, "title": "apiguide: bulk 2", "published": true, "published_on": "2026-12-29" } ] } } }
```

- Only rows the role may update are touched. Rows outside its update rule
  are not an error; they are just not counted:
  `update_posts(where: {author_id: {_eq: 2}}, _set: {title: "x"})` as
  author 1 returns `{"affected_rows": 0}`.
- `where` is required. `where: {}` means every row the role may update.
- All matching rows change in one transaction.

---

## 14. Delete

### By primary key or unique key

```graphql
mutation ($id: BigInt!) { delete_posts_by_pk(id: $id) { id title } }
# variables: {"id": 101012}
```

```json
{ "data": { "delete_posts_by_pk": { "id": 101012, "title": "apiguide: tmp b" } } }
```

Returns the deleted row, or `null` when there was nothing the role may
delete (missing, already deleted, or someone else's). `delete_users_by_username(username: ...)`
works the same way.

### Many rows with `where`

```graphql
# a user deleting their own comments, then all their posts
mutation {
  delete_comments(where: {user_id: {_eq: 1101}}) { affected_rows returning { id body } }
  delete_posts(where: {}) { affected_rows returning { id title } }
}
```

```json
{ "data": {
  "delete_comments": { "affected_rows": 1, "returning": [ { "id": 300008, "body": "apiguide comment" } ] },
  "delete_posts": { "affected_rows": 2, "returning": [
    { "id": 101011, "title": "apiguide: tmp a" }, { "id": 101013, "title": "apiguide: tmp c" } ] } } }
```

- **`where: {}` deletes every row the role may delete.** For an author that
  is all of their posts. Never build `where` from optional UI state without
  checking it (see section 17 for how an omitted variable can empty a
  filter).
- A row that other rows still reference fails with
  `foreign_key_violation` (delete the children first, as above):

```json
{ "data": { "delete_posts_by_pk": null },
  "errors": [{ "message": "Error 1451 (23000): Cannot delete or update a parent row: a foreign key constraint fails (...)",
               "path": ["delete_posts_by_pk"], "locations": [...],
               "extensions": { "code": "foreign_key_violation", "db_error_number": 1451 } }] }
```

---

## 15. `returning` and `affected_rows`

`insert_<t>`, `update_<t>` and `delete_<t>` return `<t>_mutation_response`:

| Field | Meaning |
|---|---|
| `affected_rows` | rows inserted, updated or deleted |
| `returning { ... }` | those rows, with any fields and relationships |

- `returning` shows rows through the role's **read** permission. A row the
  role wrote but cannot read is counted in `affected_rows` and missing from
  `returning`.
- Order: inserts in input order, updates in key order.
- Ask for `returning` only when you use it; without it an update or delete
  is a single statement.
- `returning` rows count against the response row limit (section 19).
- All `<t>_mutation_response` types implement the interface
  `mutation_response { affected_rows }`. Apollo users who query through that
  interface need `possibleTypes` (section 21).

The `_one` / `_by_pk` / `_by_<key>` mutations return the row itself (or
`null`), not a mutation response.

---

## 16. Several mutations in one request

You can put several mutation fields in one request. They run one after the
other, in document order. **They are not one transaction.** Each field
commits on its own, and a failed field does not stop the ones after it:

```graphql
# author; $long is a 300-character string (too long for title)
mutation ($long: String!) {
  a: insert_posts_one(object: {title: "apiguide: multi a"}) { id }
  b: insert_posts_one(object: {title: $long}) { id }
  c: insert_posts_one(object: {title: "apiguide: multi c"}) { id }
}
```

```json
{ "data": { "a": { "id": 101004 }, "b": null, "c": { "id": 101005 } },
  "errors": [{ "message": "Error 1406 (22001): Data too long for column 'title' at row 1",
               "path": ["b"], "locations": [...],
               "extensions": { "code": "data_too_long", "db_error_number": 1406 } }] }
```

`a` and `c` were committed. `b` was not.

Worse: when the failing field is a bulk mutation (its result type is
non-null, `posts_mutation_response!`), the error turns the whole `data`
into `null`, and you cannot see that earlier fields committed:

```graphql
mutation ($long: String!) {
  a: insert_posts_one(object: {title: "apiguide: multi d"}) { id }
  b: insert_posts(objects: [{title: $long}]) { affected_rows }
}
```

```json
{ "data": null,
  "errors": [{ "message": "Error 1406 (22001): Data too long for column 'title' at row 1",
               "path": ["b"], "extensions": { "code": "data_too_long", "db_error_number": 1406 }, "locations": [...] }] }
```

The post "apiguide: multi d" was written anyway.

What to do:

- When writes must succeed or fail together, use **one** mutation field:
  `insert_<t>(objects: [...])` for several rows of one table, or
  `update_<t>` / `delete_<t>` with a `where` that covers all rows. Each of
  these is a single transaction.
- Writes to several tables that must be atomic need a custom mutation from
  the backend (a hook).
- If you do send several fields, look at `errors[].path` to see which one
  failed, and refetch before retrying.

---

## 17. Nulls and variables

GraphQL tells "sent as `null`" apart from "not sent". So does the gateway:

| Where | Variable not sent | Variable sent as `null` |
|---|---|---|
| comparison, `{id: {_eq: $v}}` | **the comparison is dropped** | error `id._eq: null is not a valid comparison value, use _is_null` |
| filter field, `{author_id: $c}` | the field is dropped | error `author_id: null is not a valid filter; leave the field out instead` |
| whole `where: $w` (queries) | no filter | no filter |
| `_set: {body: $v}` | column not changed | column set to NULL |
| insert `object: {body: $v}` | column default | NULL (a NOT NULL column gives `not_null_violation`) |
| native query argument | NULL | NULL |

Verified examples:

```graphql
query ($author: BigInt) { posts_aggregate(where: {author_id: {_eq: $author}}) { count } }
```

- variables `{}` → `{"count": 100008}` (every post: the filter was dropped)
- variables `{"author": null}` → error `author_id._eq: null is not a valid comparison value, use _is_null`

```graphql
mutation ($id: BigInt!, $body: String, $t: String) {
  update_posts_by_pk(id: $id, _set: {body: $body, title: $t}) { id title body }
}
```

- `{"id": 101000, "body": null}` → `body` becomes `null`.
- `{"id": 101000, "t": "apiguide: first draft (v3)"}` → only `title`
  changes; `body` is untouched.

**The trap:** a filter variable you forget to send is silently removed from
the filter. A bulk mutation then reaches more rows than intended. Verified:

```graphql
mutation ($id: BigInt) {
  update_posts(where: {title: {_starts_with: "apiguide"}, id: {_eq: $id}}, _set: {body: "widened"}) { affected_rows }
}
# variables: {}  ->  {"affected_rows": 4}  (every matching post, not one)
```

Rules for UI code:

- Declare filter variables of bulk updates and deletes as non-null
  (`$id: BigInt!`). Then a missing value is a validation error.
- Better: use `update_<t>_by_pk` / `delete_<t>_by_pk` for single rows.
- Build `where` objects in code and pass the whole object as one variable
  (`where: $where`), leaving out keys for empty UI filters.
- There is no `null` literal in the query text: `{_eq: null}` written inline
  is a syntax error (`Syntax Error ... Unexpected Name "null"`). Nulls come
  from variables only.
- To match NULL values use `{_is_null: true}`.

---

## 18. Errors

### Shape

Errors follow the GraphQL spec:

```json
{ "data": { "update_posts_by_pk": null },
  "errors": [{ "message": "Error 1048 (23000): Column 'title' cannot be null",
               "locations": [{ "line": 1, "column": 25 }],
               "path": ["update_posts_by_pk"],
               "extensions": { "code": "not_null_violation", "db_error_number": 1048 } }] }
```

- `data` and `errors` can both be present (partial success). Always check
  `errors`.
- `path` names the field (by alias) that failed.
- `extensions.code` is set for database and permission errors (table
  below). Validation errors (unknown field, wrong type), cursor errors,
  `null` filter errors and errors from custom hooks (`signup`, `signin`)
  have **no** `code`. Treat a missing code as "show the message" or as a
  client bug.
- `db_error_number` and the raw database text appear only with
  `server.debug: true` (the demo). In production the message is a fixed,
  safe text.

### Codes

| `extensions.code` | Cause | What the UI should do |
|---|---|---|
| `constraint_violation` | duplicate unique value | "This name/email is already taken" on the field |
| `foreign_key_violation` | referenced row missing, or row still referenced | "Cannot delete: still in use" / "The parent no longer exists" |
| `not_null_violation` | NULL into a required column | mark the field required |
| `data_too_long` | value longer than the column | show the length limit |
| `data_exception` | value out of range or invalid | "Invalid value" |
| `check_violation` | a table CHECK constraint failed | show the message |
| `permission_error` | the role's write check failed | "You cannot do this" |
| `conflict` | lock wait, deadlock, write conflict | retry the request |
| `timeout` | ran past `database.query_timeout_seconds` | narrow the query, retry |
| `response_too_large` | response row/byte limit | ask for fewer rows |
| `json_shape_mismatch` | stored JSON does not fit its declared shape | the field is `null`; rest is fine |
| `database_error` | anything else | generic error |

Two extra flags tell you not to repeat a write blindly:

- `extensions.mutation_applied: true`: the request failed (timeout or
  response limit), but a mutation in it was committed.
- `extensions.outcome_unknown: true` (code `database_error`): the
  connection broke during commit; the write may or may not be applied.
  Refetch before retrying.

### HTTP status

| Status | When | Body |
|---|---|---|
| 200 | the operation ran, even with GraphQL errors | `{"data": ..., "errors": [...]}` |
| 400 | malformed JSON, no query, query too deep | `{"errors": [...]}` |
| 401 | missing (when no anonymous role), invalid or expired token | `{"errors": [...]}` |
| 403 | role not allowed (`X-Gqlgate-Role`), user row deleted | `{"errors": [...]}` |
| 405 | not `POST` | |

On 401, send the user to sign in. On 403, show "not allowed".

---

## 19. Limits a UI can hit

| Limit | Demo value | What happens |
|---|---|---|
| page size (`first`, `limit`) | default 25, max 200 | clamped silently |
| nested list without `limit` | 25 | silently only 25 rows |
| query depth (`server.max_query_depth`) | 15 (default) | HTTP 400 `query depth 20 exceeds the configured maximum of 15` |
| rows per response (`server.max_response_rows`) | 10,000 | `data: null`, code `response_too_large` |
| bytes per response (`server.max_response_bytes`) | off | one `response_too_large` error |
| request body | 1 MiB | HTTP 400 `invalid request body: http: request body too large` |
| query timeout (`database.query_timeout_seconds`) | 30 s | code `timeout` |
| relationship filter nesting | 8 levels | field error `relationship filters nest deeper than 8 levels` |

The row limit counts every row in the response, nested ones included:
`users_connection(first: 200) { nodes { posts(limit: 100) { id } } }` can
return 20,000 rows and fails:

```json
{ "data": null,
  "errors": [{ "message": "response row limit exceeded: the request reads more than 10000 rows (server.max_response_rows); ask for fewer rows with first/limit/where or split the request",
               "path": ["users_connection", "nodes", 102, "posts"], "locations": [...],
               "extensions": { "code": "response_too_large" } }] }
```

When `returning` rows go over the limit, the mutation is rolled back. When
only rows nested inside `returning` go over, the write stays and the error
has `mutation_applied: true`.

---

## 20. Live queries (subscriptions)

A role can subscribe to tables it has `select.subscribe` on. In the demo:
`anonymous` and `author` on `posts`. `admin` has none.

- Subscribable fields: `<t>_by_pk`, `<t>_connection`, `<t>_aggregate`,
  unique-key lookups (and native queries granted with `subscribe`). Same
  names and arguments as the queries.
- **One root field per subscription.**
- The gateway re-runs the query every poll interval (1 s in the demo; 5 s
  for `posts_aggregate`) and pushes a result only when it changed. The first
  result is always pushed. Changes that cancel out between two polls are
  not seen.
- Protocol: WebSocket on the GraphQL URL with subprotocol
  `graphql-transport-ws` (the `graphql-ws` npm library). The older
  `subscriptions-transport-ws` protocol is not supported.
- Browsers cannot set WebSocket headers. Send the token in the
  `connection_init` payload: `{"Authorization": "Bearer <jwt>"}`, optionally
  with `"X-Gqlgate-Role": "author"`. Both keys may also sit under `headers`.
- Each subscription costs one database query per interval. Prefer `_by_pk`
  and narrow `where` filters.

Protocol trace (author, verified):

```text
> {"type":"connection_init","payload":{"Authorization":"Bearer <jwt>"}}
< {"type":"connection_ack"}
> {"id":"1","type":"subscribe","payload":{
     "query":"subscription MyDrafts($w: posts_bool_exp) { posts_connection(first: 10, where: $w) { nodes { id title published } } }",
     "variables":{"w":{"title":{"_starts_with":"apiguide: live"}}}}}
< {"id":"1","type":"next","payload":{"data":{"posts_connection":{"nodes":[]}}}}
      (another client inserts a post)
< {"id":"1","type":"next","payload":{"data":{"posts_connection":{"nodes":[{"id":101008,"title":"apiguide: live 1","published":false}]}}}}
      (it is deleted)
< {"id":"1","type":"next","payload":{"data":{"posts_connection":{"nodes":[]}}}}
> {"id":"1","type":"complete"}
```

- A query or mutation sent on the socket runs once (`next`, then
  `complete`).
- An invalid operation gets an `error` message for that id; the socket
  stays open:
  `{"id":"3","type":"error","payload":[{"message":"Cannot query field \"users_connection\" on type \"Subscription\". ..."}]}`
- A subscription operation sent over HTTP POST runs once and returns the
  current result.

Close codes a client may see:

| Code | Meaning | Client action |
|---|---|---|
| 4401 | token expired (or subscribe before ack) | get a new token, reconnect |
| 4403 | bad token, role not allowed, or a role with no subscriptions (`Forbidden: role admin has no subscriptions`); also when the user's role changes | do not retry blindly |
| 4400, 4406, 4409, 4429 | protocol misuse | client bug |
| 1013 | too many sockets for this user or the gateway | retry later |
| 1001 | server shutting down or subscriptions disabled | reconnect later |

Limits in the demo: 20 subscriptions per socket, 10 sockets per user.
Open one socket per app and run all subscriptions on it (the `graphql-ws`
client does this).

---

## 21. Client code

All of the code below was run against the demo (Node 24 with `graphql`
17.2, `graphql-ws` 6.5, `@apollo/client` 4.3, `@urql/core` 6.0,
`@graphql-codegen/cli` 8.0 with `client-preset` 7.0). In Node pass
`webSocketImpl: WebSocket` from the `ws` package to `createClient`; browsers
do not need it.

### Plain `fetch`

```ts
const URL = "http://localhost:8080/graphql";

async function gql<T>(query: string, variables?: Record<string, unknown>, token?: string): Promise<T> {
  const res = await fetch(URL, {
    method: "POST",
    headers: {
      "Content-Type": "application/json",
      ...(token ? { Authorization: `Bearer ${token}` } : {}),
    },
    body: JSON.stringify({ query, variables }),
  });
  const body = await res.json();
  if (!res.ok) throw new Error(`HTTP ${res.status}: ${body.errors?.[0]?.message}`); // 400/401/403
  if (body.errors?.length) throw Object.assign(new Error(body.errors[0].message), { errors: body.errors, data: body.data });
  return body.data as T;
}

const data = await gql("query ($id: BigInt!) { posts_by_pk(id: $id) { id title } }", { id: 1 }, token);
// { posts_by_pk: { id: 1, title: "Notes on the Analytical Engine" } }
```

### Apollo Client (4.x)

```ts
import { ApolloClient, ApolloLink, HttpLink, InMemoryCache, gql } from "@apollo/client";
import { SetContextLink } from "@apollo/client/link/context";
import { GraphQLWsLink } from "@apollo/client/link/subscriptions";
import { createClient } from "graphql-ws";

const getToken = () => localStorage.getItem("token");

const wsClient = createClient({
  url: "ws://localhost:8080/graphql",
  connectionParams: () => {
    const token = getToken();
    return token ? { Authorization: `Bearer ${token}` } : {};
  },
});

const authLink = new SetContextLink((prev) => {
  const token = getToken();
  return { headers: { ...prev.headers, ...(token ? { Authorization: `Bearer ${token}` } : {}) } };
});

const link = ApolloLink.split(
  ({ operationType }) => operationType === "subscription",
  new GraphQLWsLink(wsClient),
  authLink.concat(new HttpLink({ uri: "http://localhost:8080/graphql" })),
);

export const client = new ApolloClient({
  link,
  cache: new InMemoryCache({
    // Only needed if you query `... on mutation_response`.
    possibleTypes: { mutation_response: ["posts_mutation_response", "comments_mutation_response"] },
    typePolicies: {
      Query: {
        fields: {
          // Infinite scroll: one cache entry per filter, pages appended.
          posts_connection: {
            keyArgs: ["where"],
            merge(existing, incoming) {
              if (!existing) return incoming;
              return { ...incoming, nodes: [...existing.nodes, ...incoming.nodes] };
            },
          },
        },
      },
    },
  }),
});

const FEED = gql`
  query Feed($after: String) {
    posts_connection(first: 2, after: $after, where: {author_id: {_eq: 1}}) {
      nodes { id title }
      page_info { has_next_page end_cursor }
    }
  }
`;
// first page: client.query / useQuery(FEED)
// next page:  fetchMore({ variables: { after: data.posts_connection.page_info.end_cursor } })
```

Verified: page 1 returned ids `[1, 2]`, `fetchMore` returned `[5, ...]`,
and the cache held the merged list. A null filter value came back as a
`CombinedGraphQLErrors` error with the gateway's message. On Apollo Client
3.x use `setContext` from `@apollo/client/link/context` and `split` with
`getMainDefinition` instead of `SetContextLink` and `ApolloLink.split`.

### urql

```ts
import { Client, fetchExchange, subscriptionExchange } from "@urql/core";
import { createClient as createWsClient } from "graphql-ws";

const wsClient = createWsClient({
  url: "ws://localhost:8080/graphql",
  connectionParams: () => ({ Authorization: `Bearer ${getToken()}` }),
});

export const client = new Client({
  url: "http://localhost:8080/graphql",
  preferGetMethod: false, // required: the gateway runs operations on POST only
  fetchOptions: () => ({ headers: { Authorization: `Bearer ${getToken()}` } }),
  exchanges: [
    fetchExchange,
    subscriptionExchange({
      forwardSubscription(request) {
        const input = { ...request, query: request.query || "" };
        return { subscribe: (sink) => ({ unsubscribe: wsClient.subscribe(input, sink) }) };
      },
    }),
  ],
});

const r = await client.query("query ($id: BigInt!) { posts_by_pk(id: $id) { id title } }", { id: 1 }).toPromise();
```

Without `preferGetMethod: false`, urql 6 sends queries as `GET` and every
query fails with `[GraphQL] use POST for GraphQL requests`.

### graphql-ws on its own

```ts
import { createClient } from "graphql-ws";

const client = createClient({
  url: "ws://localhost:8080/graphql",
  connectionParams: () => ({ Authorization: `Bearer ${token}` }),
});

const stop = client.subscribe(
  { query: "subscription { posts_aggregate(where: {author_id: {_eq: 1}}) { count } }" },
  {
    next: (r) => console.log(r.data),   // { posts_aggregate: { count: 11 } }
    error: (e) => console.error(e),     // close events (4401, 4403, ...) arrive here
    complete: () => {},
  },
);
// later: stop();
```

### TypeScript types with GraphQL Code Generator

The schema is different per role, so **introspect with a token of the role
the UI runs as.** Types generated as admin compile against fields an author
does not have; without a token you get the anonymous schema.

```bash
npm i -D @graphql-codegen/cli @graphql-codegen/client-preset
```

`codegen.ts`:

```ts
import type { CodegenConfig } from "@graphql-codegen/cli";

const config: CodegenConfig = {
  schema: [
    {
      "http://localhost:8080/graphql": {
        headers: { Authorization: `Bearer ${process.env.GQLGATE_TOKEN}` },
        // add "X-Gqlgate-Role": "author" here to generate a role you switch to
      },
    },
  ],
  documents: ["src/**/*.{ts,tsx}"],
  ignoreNoDocuments: true,
  generates: {
    "./src/gql/": {
      preset: "client",
      config: {
        scalars: {
          BigInt: "number",
          Decimal: "string",
          Date: "string",
          DateTime: "string",
          JSON: "unknown",
          Vector: "string",
          Bytes: "string",
        },
      },
    },
    "./schema.author.graphql": { plugins: ["schema-ast"] }, // optional: a readable copy of the schema
  },
};
export default config;
```

```bash
GQLGATE_TOKEN=<author jwt> npx graphql-codegen --config codegen.ts
```

```ts
import { graphql } from "./gql";

export const FeedQuery = graphql(`
  query Feed($after: String, $where: posts_bool_exp) {
    posts_connection(first: 20, after: $after, where: $where) {
      nodes { id title published_on author { name } }
      page_info { has_next_page end_cursor }
    }
  }
`);
```

Generated result type (verified):

```ts
export type FeedQuery = { posts_connection: { nodes: Array<{ id: number, title: string,
  published_on: string | null, author: { name: string } | null }>,
  page_info: { has_next_page: boolean, end_cursor: string | null } } };
```

Input types keep the null/omitted difference: `Posts_Set_Input` has
`body?: string | null | undefined`, where `null` clears the column and
`undefined` leaves it alone. Map `BigInt` to `string` or `bigint` with a
custom scalar parser if your ids can pass 2^53.

---

## 22. Cheat sheet: UI task to operation

| UI task | Operation |
|---|---|
| Who am I / which role | `{ _role }` |
| Sign up / sign in (demo, anonymous) | `signup(username, password, name, email)` / `signin(username, password)` → JWT |
| Act as another allowed role | header `X-Gqlgate-Role: <role>` |
| List with filter | `<t>_connection(first: 20, where: {...}) { nodes {...} page_info { has_next_page end_cursor } }` |
| Next page / infinite scroll | same query with `after: <end_cursor>`; same `where` |
| Total for "N results" | add `total_count` to the connection, or `<t>_aggregate(where) { count }` |
| Sort a top-level list | not available: primary-key order only; sort client-side or ask for a native query |
| Sorted, offset list of children | `parent { <rel>(order_by: [{col: desc}], limit: 20, offset: 40) {...} }` |
| Search box | `where: {title: {_icontains: $q}}` (or `_istarts_with` on big tables) |
| Filter by related row | `where: {author: {name: {_eq: $n}}}`, `where: {comments: {}}`, `_not: {posts: {}}` |
| Detail page | `<t>_by_pk(id: $id)`; `null` = not found or not allowed |
| Look up by email / username | `<t>_by_<col>(<col>: $v)` |
| Children of a row | `<rel>(limit: ...)` (25 rows if no `limit`) |
| Child count per row | `<rel>_aggregate { count }` |
| KPI tiles | aliased `<t>_aggregate(where) { count sum {...} avg {...} max {...} }` in one query |
| Report / ranking | native query `<name>(args, where, limit)` or `<name>_connection(...)` |
| Similar items | `<t>_nearest_by_<vector col>(to, metric, first)` |
| Create one | `insert_<t>_one(object: $o) { id ... }` |
| Create many (atomic) | `insert_<t>(objects: $list) { affected_rows returning { id } }` |
| Create with children | insert parent, then children with the returned id (not atomic) |
| Upsert | insert; on `constraint_violation` run `update_<t>_by_<key>` |
| Edit one | `update_<t>_by_pk(id: $id, _set: $changes)`; send only changed fields |
| Edit by unique key | `update_<t>_by_<col>(<col>: $v, _set: $changes)` |
| Bulk edit | `update_<t>(where: $where, _set: $changes) { affected_rows }` |
| Increment a counter | no `_inc`: read then `_set`, or a custom mutation |
| Clear a field | `_set: {col: $v}` with `$v = null` |
| Delete one | `delete_<t>_by_pk(id: $id) { id }`; `null` = nothing deleted |
| Bulk delete | `delete_<t>(where: $where) { affected_rows }`; `where: {}` = everything allowed |
| Several writes that must be atomic | one bulk field, or a custom mutation; several fields are separate transactions |
| Match NULL | `{col: {_is_null: true}}` |
| Live list / counter / record | `subscription { <t>_connection(...) }`, `<t>_aggregate`, `<t>_by_pk` over `graphql-ws` |
| Types for the UI | GraphQL Code Generator with the token of the UI's role |
