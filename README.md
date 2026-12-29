# GQL Gate Rust

**YAML in, GraphQL out.** GQL Gate connects to a **TiDB** database, reads the
tables of one schema, and serves a generated, role-aware GraphQL API for them,
with GraphiQL for development. One YAML file defines how JWTs are verified and
what each role may see and do, down to rows and columns.

This is the Rust version of the Go gateway `gqlgate`. It is meant to be a
drop-in replacement: the same config file, the same GraphQL schema, the same
HTTP and WebSocket behaviour. What does differ is listed in
[Differences from the Go version](#differences-from-the-go-version).

**Guides**, written so a developer or an AI agent can follow them step by step:

- [docs/DEPLOYMENT.md](docs/DEPLOYMENT.md): deploying with Docker Compose,
  plain Docker or Kubernetes, against the demo or your own TiDB, plus
  operations, troubleshooting and a production checklist.
- [docs/API-GUIDE.md](docs/API-GUIDE.md): for frontend developers. Which query
  or mutation to use for each UI task (lists, pages, filters, lookups,
  aggregates, bulk inserts, updates and deletes, subscriptions), errors,
  nulls, and client code for fetch, Apollo, urql and graphql-ws.

It is built for TiDB: collection reads use keyset cursor pagination on the
clustered primary key (a range scan without a sort), and it uses TiDB's
`APPROX_COUNT_DISTINCT`, `AUTO_RANDOM` keys and `VECTOR` distance functions.
TiDB is the only supported database. `docker compose up` starts a demo TiDB
with a small blog schema; for real use you point the gateway at your own.

GQL Gate only **verifies** tokens. Signup, login and issuing tokens are your
application's job: sign JWTs with the same secret (or key pair) and the
gateway takes it from there. Until your auth service exists, the command line
can mint development tokens (`-print-token`), and `hooks/src/auth.rs` holds a
working `signup` / `signin` for the demo schema.

```
┌────────────┐   Authorization: Bearer <jwt>   ┌─────────────────────────┐
│ any client │ ──────────────────────────────► │ gqlgate                 │
│ / GraphiQL │ ◄────────────────────────────── │  verify JWT → role      │
└────────────┘        GraphQL JSON             │  role schema → SQL      │
                                               │  RBAC filters → TiDB    │
                                               └─────────────────────────┘
```

## Features at a glance

| Area | What it generates / supports | Configured by | Details |
|---|---|---|---|
| Reads | `<t>_connection` (keyset cursor pages on the PK, `total_count`), `<t>_by_pk`, lookups by every unique key (`users_by_email`), bounded `<t>_list` for keyless tables/views | automatic | [Generated API](#generated-api-per-table-role-permitting), [Pagination](#pagination-cursor-only-keyset) |
| Filtering | `where` with `_and/_or/_not`, comparison, `_in`, `_is_null`, `_like`/`_ilike`, regex, literal `_contains`/`_starts_with`/`_ends_with` (+ case-insensitive), JSON `_contains`/`_has_key`, custom SQL-template operators, filters through object and array relationships | `schema_gen.custom_operators` | [Filter operators](#filter-operators), [Relationship filters](#filtering-through-relationships) |
| Aggregates | `count`, `sum`, `avg`, `min`/`max`, per-column and distinct counts (exact or approximate), stddev/variance; nested `<rel>_aggregate` on every array relationship; optional 64-bit counts | `schema_gen.count_type` | [Aggregates](#aggregates) |
| Relationships | from foreign keys or declared in YAML (no FK needed), batched (no N+1), nested `where`/`order_by`/`limit`/`offset` on array relationships | `tables.<t>.relationships` | [Declared relationships](#declared-relationships), [Dataloader](#relationship-batching-dataloader) |
| Modeling | read-only views, logical keys for views and keyless tables, renamed types/fields/root fields, descriptions (YAML or DB `COMMENT`s), `@deprecated`, typed JSON columns | `tables:`, `json_types:`, `schema_gen.descriptions_from_comments` | [Modeling](#modeling-views-keys-relationships-names) |
| Native queries | parameterized read-only `SELECT`/`WITH` as root fields with typed arguments, `where`, per-role columns, row filters, argument presets, cursor connection, relationships | `native_queries:`, `roles.<r>.native_queries` | [Native queries](#native-queries) |
| Mutations | insert (many / one), update and delete (by filter, by PK, by unique key), `returning` with relationships, column presets, write `check`s, coded DB errors | `roles.<r>.tables.<t>.insert/update/delete`, `schema_gen.mutation_response` | [Mutation results](#mutation-results-returning), [Write checks](#write-checks), [Errors](#errors) |
| Subscriptions | live queries over WebSocket (`graphql-transport-ws`) on the read root fields and native queries, pushed only on change, re-authenticated while open | `server.subscriptions`, `select.subscribe`, `tables.<t>.subscriptions` | [Subscriptions](#subscriptions-live-queries) |
| Auth & RBAC | alg-pinned JWT verification, role from a claim, the users table or a hook, per-request role selection header, per-role schemas, row filters with `:jwt.<claim>` parameters, column lists, restricted filter surface | `jwt:`, `roles:` | [YAML config](#the-yaml-config), [RBAC semantics](#rbac-semantics), [Role selection](#role-selection-allowed-roles) |
| Vector search | `<t>_nearest_by_<col>` top-K over `VECTOR` columns (cosine, L2, L1, inner product) | automatic | [Vector search](#vector-search-similarity--nearest) |
| Extensibility | compiled-in Rust hooks: mutation lifecycle hooks, custom root fields, computed fields on table types, custom role resolution | `hooks/`, `hooks:` | [Custom hooks](#custom-hooks--fields-the-hooks-directory) |
| Operations | concurrent query root fields, request cost/alias/depth limits, body limit, response row/byte limits, query timeout, concurrency and connection caps, hot config reload, GraphiQL, health check, Docker image, Kubernetes manifests | `server:` | [Concurrent root fields](#concurrent-root-fields), [Request limits](#request-limits), [Response limits](#response-limits), [Hot reload](#hot-config-reload-dev), [Deployment](#deployment) |

### Compared with Hasura v3

gqlgate shares many of Hasura's concepts (role-aware generated CRUD,
`where` boolean expressions, aggregates, argument presets, allowed roles with
a role header, native queries, write checks, per-role filter surfaces) and
keeps the familiar snake_case names (`<t>_by_pk`, `<t>_aggregate`,
`<t>_bool_exp`, `returning`, `_eq`/`_ilike`/…). Hasura v3 generates
camelCase names such as `postsById` by default; in gqlgate most type, field
and root-field names can be changed under `tables:`. It is a much smaller
tool: one TiDB schema behind one gateway, configured by one YAML file, not a
supergraph of data connectors. It covers a useful subset of what Hasura DDN
(v3) offers for a single SQL database and differs on purpose in places:

- **Pagination is cursor-only.** Top-level collections have no `offset` and
  no `order_by`; they page by the primary key (or a declared key), which is
  a range scan on TiDB at any depth.
- **Subscriptions poll.** TiDB has no `LISTEN/NOTIFY` or triggers, so each
  subscription re-runs its query on an interval; identical subscriptions are
  not multiplexed, and there are no streaming (`_stream`) subscriptions.
- **Custom logic is Rust code** compiled into the gateway (`hooks/`), not
  connectors, lambdas or webhooks.
- **Not (yet) available:** upserts, nested inserts, update operators other
  than `_set` (`_inc`, JSON append, …), `update_many`, `GROUP BY` and
  aggregate predicates in `where`, `distinct_on`, native mutations, inherited
  roles, Relay global IDs, Apollo Federation, persisted queries / allow-lists,
  response caching and rate limiting. See [Limitations](#limitations-deliberate-v1).

## Highlights

- **One GraphQL schema per role.** Introspection (and GraphiQL's
  autocompletion) only shows the tables and columns the role can access. A
  hidden column is not "denied": it does not exist in that role's schema.
- **Generated reads and writes** for every table: cursor pages, lookups by
  primary and unique key, aggregates, and inserts, updates and deletes that
  can return the written rows with their relationships. Each field exists
  only if the role is allowed to use it.
- **Relationships** from foreign keys, or declared in YAML where there are
  none (common on TiDB). The target table's columns and row filter apply to
  nested data too, and to filters through relationships.
- **Row-level security** with SQL filters that bind JWT claims
  (`filter: "author_id = :jwt.sub"`), **column presets** that force values on
  writes (`presets: {author_id: ":jwt.sub"}`), and **write checks** every
  written row must pass, or the whole mutation rolls back
  (`check: "org_id IN (:jwt.orgs)"`).
- **Roles from your users table** or from a token claim. With
  `jwt.role_lookup` a changed `role` column applies to the next request,
  without a new token. A user with several roles picks one per request with
  the `X-Gqlgate-Role` header.
- **Views, native SQL queries, typed JSON columns and your own names**, all
  from the YAML file.
- **Live queries** over WebSocket: the role's own query runs again on an
  interval, and the result is pushed only when it changed.
- **Your own Rust code**, compiled in: lifecycle hooks, custom root fields and
  computed fields on table types.
- **Safe by construction.** Claim values and client inputs are always bound as
  SQL parameters, identifiers come from `information_schema` and are quoted,
  one JWT algorithm is accepted, depth, body, rows and bytes are limited, and
  database errors are masked unless `server.expose_db_errors` is on.

## Quickstart

You need Docker with the Compose plugin. From the root of this repository:

```sh
docker compose up --build
```

That is the whole setup. It compiles the gateway with your `hooks/` directory,
starts a demo TiDB, loads the blog schema of
[`example/seed.sql`](example/seed.sql) into it, introspects it, and serves
**http://localhost:8080/graphql** (GraphiQL in the browser). The first build
compiles the Rust code and takes a few minutes; later builds reuse it.

The demo data survives restarts (a Docker volume holds it). The seeder loads it
only into an empty schema; reload it with
`docker compose run --rm -e GQLGATE_SEED_FORCE=1 seed`, and remove everything
with `docker compose down -v`.

**Get a development token** (in the demo, user `1` is an author and `4` an
admin) and paste `{"Authorization": "Bearer <token>"}` into GraphiQL's Headers
tab:

```sh
docker compose exec gqlgate gqlgate -config /etc/gqlgate/gqlgate.yaml -print-token 1
```

A few things to try in the demo (the comments in `gqlgate.yaml` explain each
piece of config):

```graphql
# any role: a cursor page with a relationship filter, a declared
# relationship (stats, from a view) and a nested aggregate
{ posts_connection(first: 5, where: {author: {name: {_ilike: "%ada%"}}}) {
    nodes { id title stats { commentCount } tags { tag } comments_aggregate { count } }
    page_info { has_next_page end_cursor } } }

# admin (token 4): a native query with a window function, typed JSON, unique-key lookup
{ author_activity(args: {since: "2026-01-01"}) { name posts view_rank author { email } }
  users_by_email(email: "ada@example.com") { name metadata { tier tags } } }

# author (token 1): comments on the caller's own posts; `author` is preset
# from the token. With token 4 plus the header "X-Gqlgate-Role": "author",
# admin is served the author schema (_role: "author", and an empty inbox).
{ _role comment_inbox_connection(first: 2) { nodes { post_title body } } }

# author (token 1) or anonymous: a live query (GraphiQL runs subscriptions too)
subscription { posts_aggregate { count } }
```

**You touch two things:**

- **`gqlgate.yaml`**: the database to expose, the roles, the JWT rules. It is
  mounted into the container, so edits are hot-reloaded without a rebuild.
- **`hooks/`**: drop `.rs` files into `hooks/src/` for custom logic (see
  [Custom hooks & fields](#custom-hooks--fields-the-hooks-directory)). They are
  compiled in by the next `docker compose up --build`.

### Point it at your own TiDB

Pass the connection through the environment, or put it in a `.env` file next to
`docker-compose.yml` (copy [`.env.example`](.env.example)). These variables
**take priority over `gqlgate.yaml`**. `--no-deps` starts only the gateway,
without the demo TiDB and its seeder:

```sh
GQLGATE_DB_HOST=my-tidb.internal GQLGATE_DB_PORT=4000 GQLGATE_DB_USER=svc_gql GQLGATE_DB_PASSWORD=... GQLGATE_DB_SCHEMA=mydb   docker compose up --build --no-deps gqlgate
```

A TiDB on your own machine is `host.docker.internal` from inside the
container. The demo seeder never touches your database: its config
([`example/gqlgate.demo-seed.yaml`](example/gqlgate.demo-seed.yaml)) is pinned
to the compose `tidb` service, and it refuses any host that is not local.

You can also edit `database.*` in the YAML. For a schema other than the demo's
you need your own `tables:`, `native_queries:` and `roles:` sections as well:
the gateway checks every name against the real schema and refuses to start when
a table or column does not exist. Also delete `hooks/src/auth.rs` unless you
want its `signup` and `signin` (then rebuild): they are written for the demo's
`users` table and need a role named `anonymous`. Until then the config below
stops at startup with `custom field "signup" allows role "anonymous", which is
not defined under roles:`. A small config to start from:

```yaml
database:
  host: my-tidb.internal
  schema: mydb
server:
  host: 0.0.0.0          # reachable from outside the container
  graphiql: true         # development only
  hot_reload: true
jwt:
  algorithm: HS256
  secret: ${GQLGATE_JWT_SECRET}
  role_claim: role       # the token carries the role
roles:
  admin:
    tables:
      "*": {select: true}
```

Without `role_lookup`, `-print-token` takes the role instead of a user id:
`-print-token admin -claims '{"sub": 1}'`.

### Without Docker

With Rust 1.90 or later and a C compiler (for the cryptography library):

```sh
export GQLGATE_JWT_SECRET="$(openssl rand -base64 48)"
# load the demo schema into a TiDB on 127.0.0.1:4000 (drops `appdb`)
cargo run --release -p gqlgate-cmd --bin gqlgate-seed -- -config example/gqlgate.yaml -file example/seed.sql
cargo run --release -p gqlgate-cmd --bin gqlgate -- -config example/gqlgate.yaml
```

[`example/gqlgate.yaml`](example/gqlgate.yaml) is a smaller config for the same
demo schema, on `127.0.0.1:4000`.

### Command line and environment

| Flag | Meaning |
|---|---|
| `-config <path>` | the YAML config (default `gqlgate.yaml`) |
| `-print-token <value>` | print a signed development JWT and exit (HS* only). The value is the user id when `jwt.role_lookup` is configured, otherwise the role |
| `-claims <json>` | extra claims for `-print-token`, as a JSON object |
| `-ttl <duration>` | lifetime of that token, such as `1h30m` (default 24 hours; at most `jwt.max_token_lifetime_seconds` when that is set) |
| `-healthcheck` | ask the gateway on this machine for `/healthz` and exit, 0 = healthy |

One or two dashes work, and so does `-name=value`.

| Variable | Meaning |
|---|---|
| `GQLGATE_DB_HOST`, `_PORT`, `_USER`, `_PASSWORD`, `_SCHEMA` | win over `database.*` in the config |
| `GQLGATE_JWT_SECRET` | not special to the gateway: the shipped configs refer to it as `${GQLGATE_JWT_SECRET}` |
| `GQLGATE_WAIT_DB` | seconds to keep retrying at startup; wins over `database.startup_wait_seconds` |
| `GQLGATE_LOG_FORMAT` | `json` writes one JSON object per line |
| `RUST_LOG` | log filter, such as `warn,gqlgate=debug`; wins over the level `server.debug` picks |

Logs go to stderr. `GET /healthz` answers `ok` as soon as the gateway listens,
which is only after the database was reached and introspected.

## Embedding in your own app

The gateway is a library too, the crate `gqlgate` in
[`crates/gqlgate`](crates/gqlgate/src/lib.rs). To run it as it is, with your
own hooks:

```rust
use gqlgate::{Gate, GateOptions, Registry, config::Config};

let mut registry = Registry::default();
registry.custom_field(my_field());       // hooks and fields, see below

let cfg = Config::load("gqlgate.yaml")?;
gqlgate::init_logging(cfg.server.debug); // unless you installed a tracing subscriber
let opts = GateOptions { config_path: Some("gqlgate.yaml".into()), registry };
let gate = Gate::open(cfg, opts).await?;
gate.listen_and_serve(async { _ = tokio::signal::ctrl_c().await }).await?;
gate.close().await;
```

`gqlgate::run(path, registry, shutdown)` does all of this in one call and also
waits for the database at startup. `gate.serve(listener, shutdown)` takes a
listener of yours.

To add the gateway to an existing HTTP server, pass requests to
`gate.server().handle(request)`. It takes any `http::Request` and serves
GraphQL (HTTP and WebSocket), GraphiQL and `/healthz`. With axum, for example:

```rust
use std::net::SocketAddr;

use axum::Router;
use axum::body::Body;
use axum::extract::{ConnectInfo, Request};
use axum::routing::{any, post};
use gqlgate::server::PeerAddr;

let server = gate.server().clone();
let graphql = any(move |ConnectInfo(peer): ConnectInfo<SocketAddr>, mut req: Request| {
    let server = server.clone();
    async move {
        req.extensions_mut().insert(PeerAddr(peer)); // counts anonymous sockets per client
        server.handle(req).await.map(Body::new)
    }
});
let app = Router::new()
    .route("/graphql", graphql.clone())          // the server.path of your config
    .route("/healthz", graphql)
    .route("/signup", post(your_signup_handler)); // you issue the JWTs

axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>())
    .with_graceful_shutdown(shutdown)
    .await?;
gate.close().await; // closes open subscription WebSockets, then the pool
```

- WebSocket subscriptions need a hyper connection that is served with upgrades
  (axum's is).
- The config file is watched only by `serve` and `listen_and_serve`. With
  `handle`, call `gate.reload().await` yourself.
- `gate.db()` is the connection pool (not subject to RBAC),
  `gate.sign_token(claims)` signs tokens the gateway accepts (HS* only), and
  `gate.tables()` lists the exposed tables.
- The layers below are re-exported as `gqlgate::{auth, config, db, graphql,
  schema, server}`.

## The YAML config

```yaml
version: 1

database:
  host: 127.0.0.1          # default 127.0.0.1
  port: 4000               # default 4000 (TiDB)
  user: root
  password: ""             # see "Environment variables in the file" below
  schema: appdb            # REQUIRED: the schema whose tables are exposed
  # params: "tls=true"     # extra connection parameters, in go-sql-driver form
  max_open_conns: 10       # pool size (default 10)
  max_idle_conns: 5        # connections kept open when idle (default 5)
  query_timeout_seconds: 30  # per-request execution timeout (default 30)
  startup_wait_seconds: 60 # retry startup while the database, its schema or the tables the
                           # config names come up (default 0 = fail at once)

server:
  host: 127.0.0.1
  port: 8080
  path: /graphql
  graphiql: true           # GET <path> serves GraphiQL; keep off in prod
  debug: true              # logs SQL with its arguments (user data); dev only
  expose_db_errors: true   # clients get the database's error messages; dev only (default false)
  introspection: true      # __schema/__type and "Did you mean" (default true; roles.<name>.introspection overrides)
  max_query_depth: 15      # -1 disables
  max_operations: 50       # operation definitions per document (-1 = unlimited)
  max_aliases: 100         # aliased fields of the operation that runs, fragments expanded (-1 = unlimited)
  max_query_cost: 50000    # estimated database work of the operation (see "Request limits"; -1 = unlimited)
  max_response_rows: 10000 # rows one request may return (default 10000; -1 = unlimited)
  max_response_bytes: 10485760  # size cap of the JSON response (default 10 MiB; -1 = unlimited)
  max_parallel_root_fields: 4  # query root fields run at once (default min(4, max_open_conns/2); 1 = serial)
  max_concurrent_requests: 40  # GraphQL requests at once, more get 503 (default 4 x max_open_conns; -1 = unlimited)
  max_connections: 10000   # open client connections, WebSockets included (default 10000; -1 = unlimited; restart to change)
  read_timeout_seconds: 10 # time to send a request body, else 408 (default 10; -1 = unlimited)
  hsts_max_age_seconds: 0  # >0 sends Strict-Transport-Security (default 0: TLS usually ends at the proxy)
  hot_reload: true         # watch this file, rebuild in place (dev only)
  reload_interval_seconds: 2
  cors:
    enabled: true
    allowed_origins: ["*"]   # also the origins allowed to open a WebSocket
  subscriptions:           # live queries over WebSocket (see "Subscriptions")
    enabled: true          # default true; nothing is subscribable until a role grants select.subscribe
    poll_interval_ms: 1000 # default polling interval
    min_poll_interval_ms: 250    # bounds for every interval in the file
    max_poll_interval_ms: 60000
    max_connections: 1000        # initialised sockets per gateway (-1 = unlimited)
    max_pending_connections: 100 # sockets still waiting for connection_init (-1 = unlimited)
    max_connections_per_identity: 25    # initialised sockets per caller (-1 = unlimited)
    max_subscriptions_per_connection: 100
    max_subscriptions_per_identity: 200 # running operations per caller, all sockets (-1 = unlimited)
    max_concurrent_polls: 5      # executions at once (default max(1, max_open_conns/2); -1 = unlimited)
    connection_init_timeout_seconds: 10
    keepalive_seconds: 30        # WebSocket ping interval (-1 = no pings)
    ping_timeout_seconds: 10     # an unanswered ping closes the socket
    reauth_interval_seconds: 10  # re-verify the token / role lookup this often

jwt:
  algorithm: HS256         # HS256/384/512, RS256/384/512, ES256/384/512, exactly one
  secret: ${GQLGATE_JWT_SECRET}   # HS*: min 32 bytes, random: openssl rand -base64 48
  # allow_insecure_secret: true   # accept a placeholder secret: local demo only (default false)
  # public_key_file: jwt.pem      # RS*/ES*: PEM public key or certificate (RSA: 2048 bits or more)
  # issuer: my-auth-service       # optional iss check
  # audience: my-api              # optional aud check
  leeway_seconds: 30       # clock skew allowed for exp, nbf and iat (at most 300)
  max_token_lifetime_seconds: 86400  # refuse tokens valid for longer from now (default 0 = no cap)
  anonymous_role: anonymous # role used when no Authorization header; omit to require auth

  # Role resolution, pick ONE:
  # (a) from your identity table: tokens carry only the user id:
  role_lookup:
    table: users           # setting this enables DB role resolution
    # schema: appdb        # defaults to database.schema; the table may be excluded from GraphQL
    id_claim: sub          # JWT claim (dot path) holding the user id
    id_column: id          # matched against the id claim
    role_column: role      # its value must be one of the roles below
    active_column: is_active   # optional: users whose value is not true are refused (default "": no check)
    username_column: username  # your signup service's columns, verified to
    password_column: password  # exist at startup; set to "" to skip the check
    cache_seconds: 0       # >0 caches id->role; 0 = fresh lookup every request
    # Optional: roles the user may switch to with the role header: ONE of:
    allowed_roles_column: allowed_roles   # JSON array or "a, b" on the identity table
    # allowed_roles_table: {table: user_roles, id_column: user_id, role_column: role}
  # (b) from a token claim:
  # role_claim: role       # dot path; Auth0-style URL keys work too
  # allowed_roles_claim: app_metadata.roles  # claim listing the roles the caller may switch to
  role_header: X-Gqlgate-Role  # request header picking one allowed role (this is the default)

schema_gen:
  default_page_size: 25    # LIMIT when none given
  max_page_size: 200       # hard clamp
  tables:
    include: []            # empty = all base tables
    exclude: [migrations]
  custom_operators:        # extra `where` operators (see "Custom operators")
    - name: _year_eq       # appears in Date_comparison_exp / DateTime_comparison_exp
      argument: Int        # GraphQL scalar of the argument
      applies_to: [Date, DateTime]   # column scalars that get it (default: [argument])
      sql: "YEAR({column}) = {value}"
  count_type: BigInt       # scalar of count/total_count/affected_rows: Int (default) or BigInt (64-bit)
  descriptions_from_comments: false  # true: TiDB table/column COMMENTs become GraphQL descriptions
  mutation_response: per_table  # per_table (default): <t>_mutation_response with returning; shared: the old single type

tables:                    # optional per-table modeling (see "Modeling: views, keys, relationships, names")
  post_stats:              # a view, or a table without a primary key
    primary_key: [post_id] # logical key (not enforced): cursors + _by_pk
    type_name: PostStats   # renames the type and every <type>_… type
    description: "Comment statistics per post."
    root_fields:           # by_pk connection aggregate list insert insert_one update update_by_pk delete delete_by_pk
      connection: postStatsPage
      by_pk: {name: postStats, description: "…", deprecated: "use posts.stats"}
    columns:               # keyed by SQL column name
      comment_count: commentCount            # shorthand: just the new name
      author_id: {description: "…", deprecated: "use post"}
      details: {json_type: StatsDetails}     # a JSON column with a declared shape (see json_types)
    relationships:
      post: {type: object, target: posts, mapping: {post_id: id}}   # no FK needed
  posts:
    relationships:
      writer: {foreign_key: fk_posts_author, description: "The author"}  # names an FK relationship
    subscriptions:         # polling interval of this table's subscription fields
      poll_interval_ms: 2000
      root_fields: {aggregate: 10000}   # per kind: by_pk connection aggregate list unique

json_types:                # optional shapes for JSON columns (see "Typed JSON columns")
  StatsDetails:
    fields:
      top_tags: "[String]"
      last_reader: Reader
  Reader:
    fields:
      name: String
      visits: Int

native_queries:            # optional parameterized SQL root fields (see "Native queries")
  author_post_stats:
    sql: |
      SELECT p.id AS post_id, p.author_id, p.title, COUNT(c.id) AS comment_count
      FROM posts p LEFT JOIN comments c ON c.post_id = p.id
      WHERE p.author_id = :author AND (:min_views IS NULL OR p.views >= :min_views)
      GROUP BY p.id, p.author_id, p.title
    arguments:             # every :name in the sql; "Type!" = required
      author: BigInt!
      min_views: {type: Int, description: "View floor"}   # optional: NULL when omitted
    columns:               # optional, per result column: type (shorthand) or {type, name, description, deprecated}
      comment_count: BigInt!
    key: [post_id]         # optional: adds author_post_stats_connection (keyset cursor)
    relationships:
      author: {type: object, target: users, mapping: {author_id: id}}
    subscriptions: {poll_interval_ms: 5000}   # optional; kinds list and connection

roles:
  <role-name>:
    introspection: false   # overrides server.introspection for this role (optional)
    tables:
      "<table-or-*>":      # "*" is the fallback for tables not named explicitly
        select: true|false|{...}   # same shape for insert/update/delete
        update:
          allow: true
          columns: [a, b]  # writable columns (select: readable). empty = all
          filter: "owner_id = :jwt.sub"   # rows the op may touch (select/update/delete)
          check: "owner_id = :jwt.sub"    # insert/update: every written row must satisfy it
          presets:                        # forced values, hidden from the API
            owner_id: ":jwt.sub"          # from a claim, or a literal string
        # select (object form) also takes the `where` surface, all optional:
        #   filterable_columns:           # default: every readable column
        #     id: all                     # all operators
        #     title: [_eq, _ilike, _starts_with]
        #   filter_operators: [_eq, _in, _is_null, _ilike, _starts_with]  # table-wide allow-list; [] = none
        #   filter_relationships: [author]  # default: every relationship; [] = none
        #   subscribe: true               # live queries on this table (default false)
    native_queries:        # grants by name (no "*"); same shape as select
      author_post_stats:
        allow: true
        columns: [post_id, title, comment_count]  # readable result columns; empty = all
        filter: "comment_count > 0"               # row filter over the result columns
        presets: {author: ":jwt.sub"}             # ARGUMENT presets: hidden from and not overridable by the client

hooks:                     # your compiled-in lifecycle hooks, by name (see "Custom hooks & fields")
  tables:
    posts:                 # or "*" for every table
      before_insert: [validate_post]   # also after_insert, before/after_update, before/after_delete
```

- **Environment variables in the file.** `${NAME}` is replaced by the
  environment variable anywhere in the file, comments included. A variable that
  is not set is an error, so a missing secret can never become an empty one.
- **Unknown keys are errors**, with one exception to watch for: inside entries
  that also have a short form (permissions such as `select: true`, column and
  root field settings, JSON fields, native query arguments and columns) an
  unknown key is ignored, with a warning in the startup log.
  `select: {allow: true, colums: [id]}` therefore grants **every** column: watch
  for that warning.
- **`database.params`** takes the parameters of the Go MySQL driver, for example
  `tls=true` (encrypted and verified), `tls=skip-verify` or `timeout=5s`.

### RBAC semantics

| Piece | Meaning |
|---|---|
| `select.columns` | Only these columns exist in the role's object type, `where`, aggregates and the `order_by` of nested array relationships. |
| `select.filter` | SQL appended to every read, including `_by_pk`, `total_count`, relationship hops, and mutation return values. `:jwt.<path>` binds claim values as parameters; arrays expand for `IN (…)`; an empty array matches nothing; a missing claim is an error, never "no filter". |
| `insert/update.presets` | Server-forced column values. Preset columns are removed from the input types, so clients cannot even attempt to set them. |
| `update/delete.filter` | Rows the role may touch. Everything else reports `affected_rows: 0`. |
| `insert/update.check` | A row condition (same SQL + `:jwt.<path>` syntax as `filter`) that every inserted row, and every row an update leaves behind, must satisfy. One failing row rolls the whole mutation back with `extensions.code: permission_error`. See [Write checks](#write-checks). |
| `"*"` wildcard | Applies to tables without an explicit entry; base tables only: a view is visible to a role only when the role names it. Unknown columns in wildcard rules are skipped per table; in named rules they are startup errors. |
| `select.filterable_columns` | Which readable columns appear in `<table>_bool_exp` (default: all of them). A list (`[id, title]`) or a map of column → `all` / operator list. Non-filterable columns stay selectable. |
| `select.filter_operators` | Table-wide operator allow-list, intersected with any per-column list (default: every operator, custom ones included; `[]` = none, i.e. no column filters on the table, and so no relationship filters either). |
| `select.filter_relationships` | Relationship fields usable in `where` (default: every relationship the role can follow whose local join columns are filterable with `_eq`; `[]` = none). Navigation in the selection set is unaffected. |
| `select.subscribe` | The table's read root fields (`_by_pk`, `_connection`, `_aggregate`, unique-key lookups, `_list`) also appear on the role's `Subscription` root, as live queries running with this same select permission. Default `false`: every subscription is a recurring query. Only valid on `select` (and native query grants). See [Subscriptions](#subscriptions-live-queries). |
| `native_queries.<q>` | Grants a native query to the role (explicit only; no wildcard). `columns`, `filter` and the filter-surface keys work as for `select`, over the query's result columns; `presets` force **argument** values. See [Native queries](#native-queries). |

Notes worth knowing:

- Mutations other than plain `insert_<table>` require `select` on the same
  table (they return rows / take `where` filters built from readable columns).
- `insert_<table>_one` / `update_<table>_by_pk` (and `returning`) re-read the
  row through your select filter, inside the mutation's transaction; if the
  filter hides it, you get `null` back (the write still happened). Use a
  `check` to stop a role from writing rows it could not see.
- Roles are startup-validated against the real schema: a typo'd table or
  column name in the YAML refuses to boot. The same goes for unknown
  operator names, operators that don't apply to a column's type (in named
  rules), unknown `filter_relationships` names, and a named rule whose
  `filter_relationships` lists a relationship whose join column it hides
  from `where` (see below).
- `select.filter` is also applied **inside relationship filters** (the related
  table's filter, for the caller's role and claims). Because there it runs as
  a correlated subquery, every select filter on a table with foreign keys is
  dry-run against its own table at startup; one that references a column the
  table lacks (which SQL would otherwise silently resolve against the *outer*
  query's table) is logged as a warning and relationship filters into that
  table are withheld for the role. Only the database rejecting the filter
  itself (unknown column/table/function, syntax error, missing privilege)
  counts: a timeout or connection error during the dry run fails startup
  (or rejects a hot reload, which keeps the previous schema serving) instead
  of silently publishing a schema with relationship filters missing.

### JWT contract (for your signup service)

Issue tokens signed with the configured algorithm/secret. With `role_lookup`
(recommended) a token only needs the user id and an expiry:

```json
{ "sub": 123, "exp": 1784022060 }
```

Your signup service owns the identity table: it inserts `username /
password(hash) / role` rows and issues the JWTs; gqlgate verifies at startup
that those columns exist (the contract), reads **only** the role column (and
the `active_column`, when set) at request time, and never touches passwords.
A request whose id has no row (a deleted user) is rejected with 403
immediately.

- **Deactivating a user.** With `role_lookup.active_column` (for example
  `is_active`), a user whose column is `0`, `false` or `NULL` is refused
  exactly like a deleted one (403, `no identity found …`), on the next HTTP
  request and on the next WebSocket re-check (`reauth_interval_seconds`
  closes the socket with 4403). With `cache_seconds` the refusal waits for
  the cached lookup to expire. Without an active column a deactivated user
  keeps the access its token gives until the token expires.
- **The user id must fit the id column.** When `id_column` is an integer
  column (checked in the catalog at startup), the id claim must be a JSON
  integer or a string of decimal digits (`7`, `"7"`, `"-7"`); anything else
  (`"7 OR 1=1"`, `"7abc"`, `" 7"`) is answered 401 like a bad token, instead
  of being handed to the database, which would cast it to user 7. The same
  holds for the allowed-roles lookups.
- **Lookup failures say little.** A failed identity query answers
  `role lookup failed` (403); the database's message goes to the log.

With `role_claim` mode instead, the token itself carries the role:

```json
{ "role": "author", "sub": 123, "exp": 1784022060 }
```

In both modes:

- `exp` is **required** (tokens without expiry are rejected). `nbf` and `iat`
  are checked when present (an `iat` in the future, beyond
  `leeway_seconds`, is refused), and `iss` / `aud` when configured.
- `jwt.max_token_lifetime_seconds` (default 0, no cap) refuses tokens whose
  `exp` lies further from now than that (plus the leeway), whatever their
  `iat` says, so that a token minted with a far-away expiry cannot be used for
  ever. Tokens signed by the gateway itself (`-print-token`,
  `Gate::sign_token`) get that lifetime when it is shorter than their default
  of 24 hours.
- `leeway_seconds` may be at most 300.
- An HS* `secret` must be at least 32 bytes and must not look like a
  placeholder: one containing `change-me`, `changeme`, `replace-me` or
  `example`, or with fewer than 10 distinct characters, stops the start with
  a message saying how to generate one (`openssl rand -base64 48`).
  `jwt.allow_insecure_secret: true` accepts it anyway; the demo
  `gqlgate.yaml` sets it because docker compose passes the published
  `dev-secret-change-me-…` value. Never set it elsewhere.
- RS* public keys must have 2048 to 8192 bits.
- The resolved role must be one of the configured roles, or the request is
  rejected with 403.
- All claims are available to filters/presets as `:jwt.<path>`
  (nested paths like `:jwt.app_metadata.tenant_id` work).

### Role selection (allowed roles)

A caller can hold several roles and pick one per request with a header
(`jwt.role_header`, default `X-Gqlgate-Role`). The role from `role_claim` /
`role_lookup` stays the **default**, used when the header is absent, and
is always allowed; any other role must be in the caller's allowed roles,
which come from exactly one of:

```yaml
jwt:
  role_claim: role
  allowed_roles_claim: roles            # (a) a claim: ["editor","admin"] or "editor, admin"
  # role_lookup:
  #   table: users
  #   allowed_roles_column: allowed_roles            # (b) a column of the identity table: JSON array or "a, b"
  #   allowed_roles_table: {table: user_roles}       # (c) one row per (user_id, role); id_column/role_column configurable
```

```http
POST /graphql
Content-Type: application/json
Authorization: Bearer <jwt: {"sub": 1, "role": "author", "roles": ["editor"], "exp": …}>
X-Gqlgate-Role: editor

{ "query": "{ _role posts_connection { nodes { id } } }" }   # served from the editor schema
```

- A requested role that is not allowed, or not configured under `roles:`,
  is rejected with **403**, never silently served as the default role.
  Without any allowed-roles source the header may only name the caller's own
  role. An unauthenticated request can only ever be the `anonymous_role`.
- The default role must itself be valid: a token whose default role is
  unknown, or whose identity row is gone, is rejected even with a header.
- The database sources bind the token's `role_lookup.id_claim` as a parameter,
  are read only when the header asks for another role, honour
  `role_lookup.cache_seconds`, and are checked to exist at startup. They work
  with a [role resolver](#custom-hooks--fields-the-hooks-directory) of your own
  too (it supplies the default).
- With CORS enabled the header is an allowed request header. Changing
  `role_header` needs a restart for CORS; requests pick it up on reload.
- `{ _role }` reports the role a request was served as.
- **Keep the allowed-roles source out of reach of the roles it grants.**
  `allowed_roles_column` sits on the identity table and `allowed_roles_table`
  is a table of the exposed schema, so both are normally reachable through
  the generated API. A role that may write them can grant itself any role:
  `update: {allow: true, filter: "id = :jwt.sub"}` on `users` with no
  `columns:` list lets a user set its own `allowed_roles` to `'["admin"]'`
  and then send `X-Gqlgate-Role: admin`; `insert` on `user_roles` does the
  same. Leave the column out of the `insert`/`update` `columns:` of every
  role that must not escalate, grant writes on the role table only to
  admins (or keep that table outside `database.schema`), and treat an
  `allowed_roles_claim` the same way on the token issuer's side.

## Generated API, per table (role permitting)

```graphql
# queries (collection reads are cursor-only)
posts_connection(first: Int, after: String, where: posts_bool_exp): posts_connection!
  # posts_connection { nodes: [posts!]!  page_info { has_next_page end_cursor }  total_count: Int! }
posts_by_pk(id: BigInt!): posts
posts_aggregate(where: posts_bool_exp): posts_aggregate_result!
  # { count: Int!  sum {..}  avg {..}  min {..}  max {..}  count_columns {..}
  #   count_distinct {..}  approx_count_distinct {..}  stddev {..}  stddev_pop {..}
  #   stddev_samp {..}  variance {..}  var_pop {..}  var_samp {..} }
posts_nearest_by_<vectorcol>(to: Vector!, metric: vector_metric, first: Int, where: posts_bool_exp): [posts_neighbor!]!
  # posts_neighbor { node: posts!  distance: Float! }   (only for VECTOR columns)
users_by_email(email: String!): users          # one per UNIQUE index (see "Lookups by unique key")
event_log_list(limit: Int, where: event_log_bool_exp): [event_log!]!
  # only for a table/view the role has no readable key for (no cursor possible)
author_post_stats(args: author_post_stats_arguments, where: author_post_stats_bool_exp, limit: Int): [author_post_stats!]!
author_post_stats_connection(args: …, where: …, first: Int, after: String): author_post_stats_connection!
  # one pair per native query the role is granted (the connection needs `key`)

# mutations
insert_posts(objects: [posts_insert_input!]!): posts_mutation_response!
insert_posts_one(object: posts_insert_input!): posts
update_posts(where: posts_bool_exp!, _set: posts_set_input!): posts_mutation_response!
update_posts_by_pk(id: BigInt!, _set: posts_set_input!): posts
delete_posts(where: posts_bool_exp!): posts_mutation_response!
delete_posts_by_pk(id: BigInt!): posts
update_users_by_email(email: String!, _set: users_set_input!): users
delete_users_by_email(email: String!): users
  # posts_mutation_response implements mutation_response { affected_rows: Int! }
  #   and adds returning: [posts!]! (see "Mutation results")
  # (count, total_count and affected_rows are BigInt! with schema_gen.count_type: BigInt)

# subscriptions (with select.subscribe: true): the same fields as live queries
subscription { posts_connection(first: Int, after: String, where: posts_bool_exp): posts_connection! }
  # also posts_by_pk, posts_aggregate, users_by_email, <t>_list and native
  # query fields; one root field per subscription (see "Subscriptions")

# on each row type, per array relationship (here users <- posts.author_id)
users { posts(where, order_by, limit, offset): [posts!]!
        posts_aggregate(where: posts_bool_exp): posts_aggregate_result! }
```

`where` supports `_and/_or/_not`, per-column `_eq _neq _gt _gte _lt _lte _in
_nin _is_null` (plus the string operators below on strings, and
`_contains/_has_key` on JSON), any configured custom operators, and one field
per relationship (see [Filtering through
relationships](#filtering-through-relationships)). Comparison types are shared
per scalar (`String_comparison_exp`, …); a column whose operators a role
restricts gets its own `<table>_<column>_comparison_exp` with just the allowed
ones. Type mapping: `BIGINT → BigInt`, `DECIMAL → Decimal` (string, exact),
`TINYINT(1) → Boolean`, `DATETIME/TIMESTAMP → DateTime` (RFC 3339), `DATE →
Date`, `JSON → JSON`, `VECTOR → Vector` (`"[1,2,3]"`), binary → `Bytes`
(base64). `BigInt` serializes as a JSON number, exact on the wire; JavaScript
clients should mind values above 2^53.

Schema-generation details that just work:

- **Generated/computed columns** (STORED/VIRTUAL) are read-only: they never
  appear in insert/update inputs (the database computes them) but are
  selectable like any other column.
- **JSON columns are always nullable** in the output: a `json NOT NULL`
  column can legally hold the JSON literal `null`, which GraphQL can't
  represent under a non-null field.
- **`_by_pk` fields** (`<t>_by_pk`, `update_<t>_by_pk`, `delete_<t>_by_pk`,
  `insert_<t>_one`) are generated only when the whole primary key is readable
  by the role, so hiding the PK via `select.columns` also removes it as a
  lookup argument, not just from output.
- **Descriptions** are generated ("Row of table appdb.posts", "Column title
  (varchar(200))") unless `tables:` sets one; with
  `schema_gen.descriptions_from_comments: true` the TiDB table and column
  `COMMENT`s are used where the config sets none. It is opt-in because a
  comment written for DBAs becomes visible to every role that can read the
  table.
- **Foreign keys are scoped to the exposed schema**: an FK pointing at a
  same-named table in another schema is ignored rather than mis-joined.
- **Name collisions fail at startup** with an actionable message: if two tables
  (or a table and a reserved name) would produce the same GraphQL field or type
  (e.g. `users` + `users_connection`, or a table named `order_by`), the server
  refuses to boot instead of silently dropping an operation. Unique-key and
  `<t>_list` fields are more lenient: a unique-key field whose name is already
  taken (by another generated field, or by a custom field from `hooks/`, which
  keeps it) is left out with a startup warning, and `<t>_mutation_response`
  gets a numeric suffix (with a startup warning) if a table, or a type a
  `hooks/` custom field uses (its result, argument and nested types), already
  owns that name.
- **`AUTO_RANDOM` primary keys** are recognized (TiDB reports them in
  `information_schema.tables`, not as `auto_increment`): they are optional
  on insert, and `insert_<t>_one` / `returning` find the generated rows.

## Modeling: views, keys, relationships, names

The optional top-level `tables:` section shapes individual tables and views,
independently of roles. Everything in it is validated against the
introspected schema at startup and on every hot reload (a table, column or
foreign key that does not exist, an incompatible mapping or a name collision
refuses to boot, or rejects the reload). Names given here are GraphQL names;
the rest of the config (roles, `columns`, `filter`, `check`, `presets`,
mappings) keeps using SQL table and column names.

### Views (read-only)

Views in `database.schema` are introspected when the config **names** them:
in a role rule, a `tables:` entry, a relationship `target`, or
`schema_gen.tables.include`. A view becomes a query-only type for every role
that grants it `select` by name: the `"*"` wildcard never covers a view, and
granting `insert`/`update`/`delete` on one is a startup error (TiDB views are
not updatable). Row filters, column lists, the filter surface, aggregates,
vector search and relationship filters work exactly as on tables.

```yaml
roles:
  author:
    tables:
      post_stats:
        select: {allow: true, filter: "author_id = :jwt.sub"}
```

A view has no primary key or foreign keys, so give it a `primary_key` (below)
for cursors, and `relationships` to join it.

A named view that has become invalid (a table it reads was dropped or
renamed) is listed by TiDB without columns; gqlgate then refuses to boot
(or rejects the reload, keeping the previous schema serving) with
`view "<name>" has no columns (is it invalid? ...)`. Recreate the view, or
stop naming it in the config.

### Logical keys and keyless tables

```yaml
tables:
  post_stats: {primary_key: [post_id]}
  post_tags:  {primary_key: [post_id, tag]}   # composite works too
```

A view or a base table **without** a primary key can declare one. It is used
for `<t>_connection` (keyset cursor on the key, in key order), `<t>_by_pk`,
the window order of nested lists, and as a target of object relationships.
It drives reads only: no `update_<t>_by_pk` / `delete_<t>_by_pk` /
`insert_<t>_one` is generated from it, and `returning` / write checks still
need a real primary key. Caveats:

- **It is not enforced.** If the columns do not really identify one row,
  pages can skip or repeat rows and `_by_pk` returns an arbitrary match.
- Rows whose key has a NULL (TiDB reports every view column as nullable) are
  left out of the connection and its `total_count`; `_aggregate` still counts
  them.
- On a view, `ORDER BY key` with `key > cursor` is a range scan only when TiDB
  can push the predicate into the view; for an aggregating view (`GROUP BY`)
  each page may compute and sort the whole view. Keep `max_page_size` modest
  for such views, or page a base table instead.
- The key columns must be readable by the role (as for a primary key), or the
  role gets the list field below instead. JSON, VECTOR, TEXT, BLOB, BIT and
  spatial columns cannot be key columns, and neither can ENUM or SET: they
  sort by member index rather than by value, so a cursor seeking on the value
  would skip rows. (Cast one in the view, e.g. `CAST(e AS CHAR(10)) AS e`, to key
  on it.)

A table or view a role has **no usable key** for (none at all, or one it
cannot read) gets a bounded list instead of a connection:

```graphql
query { event_log_list(limit: 50, where: {level: {_eq: "error"}}) { ts message } }
```

It returns at most `limit` rows (default `default_page_size`, clamped to
`max_page_size`) **in no particular order**. There is deliberately no `offset`,
`order_by` or cursor: narrow it with `where` (and use `<t>_aggregate` for
counts). When another generated or custom field already has it, the list is
left out with a startup warning; `root_fields.list` names it explicitly.

### Declared relationships

```yaml
tables:
  posts:
    relationships:
      stats: {type: object, target: post_stats, mapping: {id: post_id}}
      tags:  {type: array,  target: post_tags,  mapping: {id: post_id}, description: "Tags of the post"}
  users:
    relationships:
      events: {type: array, target: event_log, mapping: {id: user_id}}
```

Each entry adds one field (named by the key) on the declaring table,
following `mapping` (this table's columns → the target's columns; several
pairs make a composite join). Hasura-style, a declaration is one-directional:
declare the reverse on the target if you want it too. Declared relationships
behave exactly like foreign-key ones: batched by the dataloader, `where` /
`order_by` / `limit` / `offset` on array relationships, a nested
`<rel>_aggregate` on every array relationship, usable in relationship
filters (`posts(where: {stats: {commentCount: {_gt: 1}}})`) subject to
`filter_relationships`, and the target's row filter and column permissions
for the role apply everywhere. A role sees the field only if it can select
the target and read the local join columns.

Validated at startup: the target exists among the exposed tables/views; every
mapped column exists; each pair is join-compatible (same GraphQL scalar, or
`Int`/`BigInt`; `DECIMAL` with the same declared type; character columns with
the same charset **and collation**, as a real foreign key requires:
`utf8mb4_bin` vs `utf8mb4_general_ci` is rejected, since the field and its
`where` filter would compare `'ABC'` and `'abc'` differently; never JSON,
VECTOR, TEXT, BLOB, BIT, ENUM, SET or spatial columns); and an `object`
relationship must map onto the target's primary key, a usable unique key, or
its declared `primary_key` (a declared key is not enforced; at most one
matching row is returned). A usable unique key is a `UNIQUE` index whose
columns are all `NOT NULL` and indexed in full: an index on a nullable column,
or with a prefix (`col(10)`) or expression part, does not count (declare the
relationship as `array`, or make the column `NOT NULL`). The name may not be a
column's field name or another relationship's name (a clash with a generated
foreign-key relationship name is a startup error; rename either one).

`foreign_key:` instead names (and documents / deprecates) a relationship
generated from a foreign key, on either side:

```yaml
tables:
  posts:
    relationships:
      writer: {foreign_key: fk_posts_author}             # posts.author → posts.writer
  users:
    relationships:
      articles: {foreign_key: fk_posts_author}           # users.posts → users.articles
  categories:
    relationships:
      parent:   {foreign_key: fk_cat_parent, type: object}  # self-referencing: say which side
      children: {foreign_key: fk_cat_parent, type: array}
```

Write `<child_table>.<constraint>` if a constraint name alone is ambiguous.

### Custom names, descriptions, deprecation

```yaml
tables:
  posts:
    type_name: Post                     # Post, Post_bool_exp, Post_connection, Post_insert_input, …
    description: "A blog post."
    root_fields:
      connection: allPosts
      by_pk: {name: post, deprecated: "use allPosts"}
      insert_one: createPost
    columns:
      title: headline
      body: {description: "Markdown body", deprecated: "use content"}
```

- `type_name` renames the object type and every type derived from it.
  Root field names do **not** follow it: each keeps its default
  (`posts_by_pk`, `insert_posts`, …) unless `root_fields` renames it. The
  unique-key and nearest-neighbor fields keep their generated names (built
  from the column field names).
- Column renames apply everywhere the column appears: output fields, `where`,
  aggregates, insert/`_set` inputs, `_by_pk` / unique-key arguments.
- `deprecated: "reason"` marks a column field, relationship field (and its
  `<rel>_aggregate`) or root field `@deprecated(reason: …)`; deprecated fields
  keep working. Input fields cannot be deprecated here, so the column stays
  undeprecated in `where` and the insert/`_set` inputs.
- Descriptions: the YAML wins, then (with
  `schema_gen.descriptions_from_comments: true`) the TiDB `COMMENT`, then the
  generated text.
- Collisions are checked on the final names, like the defaults: a custom name
  that clashes with any other generated type or field (or with a built-in
  such as `page_info`) refuses to boot with a message naming both owners.
  A column may not be renamed `_and`, `_or` or `_not` (the logical operators
  of `where`), just as a relationship may not be named so.

### Typed JSON columns

By default a JSON column is the opaque `JSON` scalar. Declare its shape under
the top-level `json_types:` and point the column at it, and the column
becomes a GraphQL object type (or a list of one) whose sub-fields clients
select and introspection shows:

```yaml
json_types:
  UserMetadata:
    description: "Profile data kept in users.metadata."
    fields:
      tier: String                                 # shorthand: just the type
      tags: "[String]"                             # a list
      address: Address                             # another declared type (may nest, even recursively)
      score: {type: Int, description: "Loyalty score", deprecated: "use tier"}
      gift_wrap: {type: Boolean, key: "gift-wrap"} # JSON key that is not a GraphQL name
  Address:
    fields: {city: String, lines: "[String]"}
tables:
  users:
    columns:
      metadata: {json_type: UserMetadata}          # or "[Address]" for an array of objects
```

```graphql
{ users_connection { nodes { id metadata { tier tags address { city } } } } }
```

- Field types: `String`, `Int` (32-bit), `Float`, `Boolean`, `JSON` (an
  opaque sub-document), a declared type, or a list of any of these
  (`"[Address]"`, `"[[Int]]"`). Every field is **nullable**: the database
  does not enforce the shape, so `!` is rejected.
- Stored data that does not fit never breaks the response: a missing key or
  JSON `null` is `null`; a value of the wrong kind (a string where an `Int`
  is declared, an array where an object is) is `null` with an error
  carrying `extensions.code: json_shape_mismatch` and the path, while the
  rest of the row and the response resolve normally. Inside a list only the
  mismatched element is `null` (its error's path ends in the element's
  index): `[{"city": "A"}, "oops", {"city": "B"}]` as `[Address]` returns
  both addresses with `null` between them.
- Column RBAC is unchanged: a role that cannot read the column has neither
  the field nor the declared types in its schema. Shapes are not per-role:
  every role that reads the column sees all of its declared fields.
- Only output changes. Inserts/`_set` keep taking a JSON value, `where`
  keeps the JSON operators (`_contains`, `_has_key`, …), and `min`/`max`
  aggregates of the column stay `JSON`. The document is read whole
  whenever the field is selected (there is no SQL projection per sub-field).
- `json_type` must point at a JSON column (checked at startup and on
  reload); declared type names share the GraphQL type namespace and may not
  collide with generated or hook-provided types. Without `json_type`
  nothing changes.

## Native queries

A **native query** is a read-only SQL statement with named parameters,
declared in YAML and served as a root query field, for reports, CTEs,
window functions and joins the generated per-table API cannot express. The
generated machinery still applies on top of it: typed arguments, `where`
(including relationship filters), per-role columns and row filters, argument
presets from JWT claims, response limits, and a keyset cursor connection
when it declares a key.

```yaml
native_queries:
  author_post_stats:
    description: "Per-post statistics of one author."
    sql: |
      SELECT p.id AS post_id, p.author_id, p.title, p.views, p.published,
             COUNT(c.id) AS comment_count
      FROM posts p LEFT JOIN comments c ON c.post_id = p.id
      WHERE p.author_id = :author AND (:min_views IS NULL OR p.views >= :min_views)
      GROUP BY p.id, p.author_id, p.title, p.views, p.published
    arguments:
      author: BigInt!                                     # shorthand: just the type
      min_views: {type: Int, description: "View floor"}   # optional: NULL when omitted
    columns:
      published: Boolean!                                 # TINYINT(1) arrives as Int: declare Boolean
      comment_count: {type: BigInt!, name: commentCount}
    key: [post_id]                                        # adds author_post_stats_connection
    relationships:
      author:   {type: object, target: users,    mapping: {author_id: id}}
      comments: {type: array,  target: comments, mapping: {post_id: post_id}}
    # type_name: AuthorPostStat                           # default: the query name
    # root_fields: {list: authorStats, connection: {name: authorStatsPage, deprecated: "..."}}

roles:
  admin:
    native_queries:
      author_post_stats: true
  author:
    native_queries:
      author_post_stats:
        allow: true
        columns: [post_id, author_id, title, views, comment_count]   # hides published
        presets: {author: ":jwt.sub"}           # the caller's own posts, always
        filterable_columns: [views, title]
```

```graphql
# admin: every argument is the client's
{ author_post_stats(args: {author: 1, min_views: 100}, where: {commentCount: {_gt: 0}}, limit: 20) {
    post_id title commentCount author { name } comments(limit: 3) { body } comments_aggregate { count } } }

# author: `author` is preset from the token, so args holds min_views only (and is optional)
query ($cursor: String) {
  author_post_stats_connection(first: 10, after: $cursor) {
    nodes { post_id title } page_info { has_next_page end_cursor } total_count } }
```

Each request runs the statement as a derived table, with every `:name`
replaced by a bound `?` (never by text):

```sql
SELECT `post_id`, `title`, … FROM (<sql with ? per :name>) AS `__gqlgate_nq`
WHERE <where> AND (<role filter>) [AND `post_id` > ? ORDER BY `post_id`] LIMIT ?
```

**Generated fields** (for each role granted the query):

- `<name>(args, where, limit): [<T>!]!`: up to `limit` rows (default
  `default_page_size`, clamped to `max_page_size`) in no particular order.
  `root_fields.list` renames it.
- `<name>_connection(args, where, first, after): <T>_connection!`: only
  with `key:`, and only for roles that can read every key column: keyset
  pages in key order, `page_info`, and `total_count` (a `COUNT` only when
  selected). The cursor is bound to the query, the argument values the
  client passed and the filter. Argument presets are deliberately left out
  of it: a cursor is readable by the client, and a hashed literal preset
  could be guessed offline, so a cursor handed to another user only gives
  them a key to seek after: their own presets and row filter still decide
  every row they get. `root_fields.connection` renames it.
- Types: `<T>`, `<T>_bool_exp`, `<T>_arguments`, `<T>_connection`, where
  `<T>` is `type_name` or the query name. Like every generated name they are
  checked for collisions at startup: a native root field or type that any
  table already generates (including a unique-key lookup such as
  `users_by_email` and the default `<t>_list` field) fails startup (or the
  reload) instead of replacing the table's field.
- Not generated: `_aggregate`, `_by_pk`, `order_by`/`offset` (collection
  reads stay cursor-only) and mutations. Count inside the statement, or use
  the connection's `total_count`.

**The statement.** It must be one `SELECT` (or `WITH … SELECT`); a trailing
`;` is dropped. Anything else is rejected when the config is loaded (startup
fails, or the hot reload is rejected): statement separators, literal `?`
placeholders, `:=` assignments, `:jwt.…` references (preset an argument
instead), executable `/*! … */` comments, and the keywords of writes,
locking reads and DDL (`INSERT`, `UPDATE`, `DELETE`, `REPLACE`, `INTO`,
`LOCK`, `FOR SHARE`, `CREATE`, `DROP`, `ALTER`, `GRANT`, `REVOKE`, `CALL`,
`LOAD`, `RENAME`; qualified names such as `t.update` and the string
functions `INSERT(…)` / `REPLACE(…)` are fine). Since it only ever runs as a
derived table, nothing but a query expression could execute anyway. Quoted
strings, quoted identifiers and comments are skipped when looking for
parameters. Comments are removed from the executed statement (TiDB's
`/*T! … */` executable comments with them), except **optimizer hints**:
`/*+ … */` is kept verbatim (it may not contain `;` or `?`), so
`SELECT /*+ USE_INDEX(posts, idx_author) */ …` or `READ_FROM_STORAGE(…)`
reaches TiDB. Hints apply to their own query block, which is now the derived
table: statement-level hints such as `MAX_EXECUTION_TIME` are ignored by
TiDB there; bound the time with `database.query_timeout_seconds` instead.

**Arguments.** Every `:name` must be declared under `arguments` and every
argument used; a name may appear several times (one bound value per use).
Types: `String`, `Int`, `BigInt`, `Float`, `Boolean`, `Decimal`, `Date`,
`DateTime`, with `!` for required. An omitted optional argument is `NULL`,
so write `(:x IS NULL OR col = :x)` for an optional condition. The client
passes them as `args: {…}` (`<T>_arguments`), which is non-null when the
role must pass a required argument and absent when the role passes none.

**Result columns** are read from the database when the API is built (at
startup and on every hot reload) by running the statement with `LIMIT 0`
and sample argument values (`0`, `''`, `2000-01-01`, …). So a statement that
does not run (a typo, a dropped column, two result columns with the same
name) refuses to boot with `native_queries.<name>.sql: the statement does
not run against the database: …`, or rejects the reload while the previous
schema keeps serving. Then:

- Every column is **nullable**: TiDB does not report reliable nullability
  for a derived table. `columns: {c: "Type!"}` makes one non-null (a `NULL`
  in it is then a field error).
- The scalar follows the column type as for tables, except that the wire
  protocol carries no display width, so `TINYINT(1)` arrives as `Int`:
  declare `Boolean`. A type the driver cannot name must be declared.
  `columns:` also renames (`name`), documents and deprecates columns.
- Character columns keep their collation (read from the database), so string
  operators and string joins behave as on the base column.
- Give expressions an alias (`COUNT(*) AS n`); result names that are not
  GraphQL names are sanitized like column names.

**Roles.** A role gets a native query only by naming it under
`roles.<role>.native_queries` (there is no `"*"`). The grant takes the
`select` shape over the result columns:

- `columns`: readable result columns (default all); hidden ones are absent
  from the type and from `where`, as for tables.
- `filter`: a row filter over the result columns (`:jwt.<path>` bound as
  parameters), ANDed to every read, including `total_count`. It is dry-run
  against the statement at build time, so a filter naming a column the
  statement does not return fails startup or the reload.
- `filterable_columns`, `filter_operators`, `filter_relationships`: the
  `where` surface, as for tables.
- `presets`: **argument** values forced by the server: `":jwt.<path>"` or a
  literal, coerced to the argument's type. A preset argument is removed from
  the role's `<T>_arguments`, so the client cannot set or override it (also not
  through variables). A missing claim is an error, never "no preset"; a
  non-scalar claim cannot be bound. A preset **never binds `NULL`**: inside
  native SQL `NULL` often means "no restriction" (`:x IS NULL OR …`), so a
  claim that is JSON `null` fails the request too. Coercion is exact: a claim
  (`"42"` or `42`) that is fractional, out of range for `Int` (32-bit) or of
  the wrong kind (a boolean for `Int`, a number for `Boolean`) fails the
  request instead of being truncated or dropped; a numeric claim bound to a
  `String` is written in full (`1000000`). A literal preset is checked when the
  role is built, so one that does not fit its type fails startup or the reload.
  Use a preset when the value must sit *inside* the statement (before a `GROUP
  BY`, in a CTE); a row filter only sees the result.
- `check` does not apply (native queries are read-only).

**Relationships** go from result rows to tables and views (`type`, `target`,
`mapping`, validated exactly like [declared
relationships](#declared-relationships)): batched by the dataloader, array
relationships with `where`/`order_by`/ `limit`/`offset` and `<rel>_aggregate`,
usable in `where`, and the target's column permissions and row filter apply for
the role. A role sees one only if it can select the target and read the local
join columns (a relationship filter also needs them filterable with `_eq`).
`foreign_key:` does not apply, and relationships *to* a native query are not
supported (they would need its argument values).

Caveats:

- **The statement runs as the gateway's database user.** Table permissions
  do not apply *inside* it: whatever it selects is visible to every role
  granted the query, limited only by that grant's `columns`, `filter` and
  `presets`. Grant it like access to its result, and select only what those
  roles may see.
- **Performance.** TiDB can often push `where`, the row filter and the cursor
  into the derived table, but not through `GROUP BY`, window functions or a
  `LIMIT` inside the statement: then every request (and every page) runs the
  whole statement before filtering. The connection's `ORDER BY key` is a sort
  over the result, not an index range scan. Keep such statements selective
  through their arguments, and `max_page_size` modest.
- `key` is not enforced: duplicate keys make pages skip or repeat rows, and
  rows with a `NULL` key are left out of the connection and `total_count`.
  JSON, VECTOR, TEXT/BLOB, BIT, ENUM and SET columns cannot be key columns.
- An `ORDER BY` inside the statement is not guaranteed to survive the
  wrapping; the list is unordered and the connection is in key order.

## Layout

```
gqlgate.yaml         the config you edit (mounted into the container)
hooks/               YOUR compiled-in hooks and fields: every hooks/src/*.rs file
                     (auth.rs; signup.rs.sample and avatar.rs.sample to rename);
                     hooks/Cargo.toml lists the crates they use
docker-compose.yml   builds and runs the gateway, a demo TiDB and its seeder
.env.example         connection and secret for docker compose; copy it to .env
Dockerfile           builds the gateway with hooks/ into a small non-root image
deploy/kubernetes/   Deployment, Service, autoscaler, disruption budget, Ingress
deploy/kubernetes-demo/  the same on a local cluster, with a demo TiDB and seed Job
example/             the demo schema (seed.sql), the seeder's pinned config and
                     two smaller configs
cmd/gqlgate/         the commands: gqlgate (serve, -print-token, -healthcheck)
                     and gqlgate-seed (loads the demo schema)
crates/
  gqlgate/           the library: Gate (open, reload, serve, startup retry),
                     Registry, prelude, logging; tests/e2e is the end-to-end suite
  server/            HTTP, GraphiQL (embedded), CORS, request limits (depth,
                     cost, aliases, concurrency, timeouts), security headers,
                     WebSocket subscriptions (graphql-transport-ws)
  schema/            per-role GraphQL schema, parameterized SQL, where/filter
                     surface, dataloader, keyset pagination, aggregates, vector
                     search, writes (returning, checks), native queries, typed
                     JSON, hooks, error codes, response limits
  auth/              JWT verification and signing, role header, role lookups
  rbac/              role permissions, row-filter compilation, claim lookup
  catalog/           information_schema: tables, views, columns, keys, comments;
                     result columns of native queries
  db/                TiDB connections: pool, transactions, value decoding
  config/            YAML loading and validation, environment variables
  graphql/           the GraphQL engine: parser, validation, execution
```

## Relationship batching (dataloader)

Relationship fields are batched, so following a relationship over N rows costs
**2 queries, not N+1**. `posts { author { name } }` runs one query for the
posts and one `SELECT … FROM users WHERE id IN (…)` for all their authors
(duplicate keys deduped). The reverse, `users { posts { … } }`, batches the
same way: one query, bounded per parent by a `ROW_NUMBER()` window so each
parent's `limit`/`offset` also caps what the database returns (not just what's
shown), with `where`/`order_by` applied and each group paged in memory.
[Declared relationships](#declared-relationships) batch exactly the same way.
Batching is per-request, multi-round (so recursive/self-referential
relationships like category trees or org charts resolve correctly at every
depth), and applies whenever the join columns are readable by the role;
otherwise it falls back to a per-row query (never a correctness or RBAC
compromise). Nested aggregates (`users { posts_aggregate { count } }`) always
batch into one `GROUP BY` query per wave of parents: the child's FK columns
are only used as the grouping key there, never returned.

String keys follow the column's collation, as SQL equality does: with a
`*_ci` collation a child whose FK holds `'ABC'` belongs to the parent `'abc'`,
and with a PAD SPACE collation (every `*_bin`/`*_ci` one except the
`utf8mb4_0900_*` family) `'def'` belongs to `'def '`. The list, the
`_aggregate` and the object relationship all agree on this: when a join
column is a character column, rows are matched to their parent by the
column's `WEIGHT_STRING()` (one extra small query per batch computes the
parents' weights). Integer, date and binary keys compare by value.

**Mutations with several root fields.** `mutation { a: … b: … }` runs one root
field after another, each to its end: the write, then the relationships and
`<rel>_aggregate` fields selected below it, batched as in a query. The rows
nested under `a` therefore show the database as `a` left it, not after `b`.

## Concurrent root fields

The independent root fields of one **query** run concurrently, each on its
own pooled connection, so a dashboard-style request costs about its slowest
root field instead of the sum of all of them:

```graphql
query Dashboard {
  open: posts_aggregate(where: {published: {_eq: false}}) { count }
  latest: posts_connection(first: 20) { nodes { id title author { name } } }
  people: users_aggregate { count }
}
```

```yaml
server:
  max_parallel_root_fields: 4   # per request; 1 = one after another
```

- The default is `min(4, database.max_open_conns / 2)` (at least 1). Above
  1 the value must be **less than** `max_open_conns`, so one wide request
  always leaves a pooled connection for role lookups and other requests.
- The pool is sized once at startup, so a hot reload that changes
  `max_open_conns` / `max_idle_conns` is rejected (restart instead); the cap
  is therefore always checked against the pool in use.
- **Mutations always run serially**, in document order.
- Relationship batching is not affected: batches even merge across the root
  fields of a request. The response row limit, error codes, timeouts and
  cancellation apply to the request as a whole.
- Root fields read at their own TiDB snapshot, so two root fields of one
  request are not guaranteed to see one consistent state (as two requests
  never were). Put reads that must agree under a single root field.
- Custom query fields from `hooks/` run concurrently too, when they do their
  work in `Resolved::defer`.

## Subscriptions (live queries)

A role can **subscribe** to the tables it is allowed to: the read root fields
of the table appear on the role's `Subscription` root, and the gateway keeps
re-running the subscription and pushes the result whenever it changed.
An error result counts as a result: a subscription whose filter is refused
(for example an unsent filter variable) gets one `next` with the error and
then nothing more, because every poll gives the same error. The socket stays
open; the client should `complete` it and subscribe again with a fixed
request.

```yaml
server:
  subscriptions:
    poll_interval_ms: 1000        # default; bounded by min/max_poll_interval_ms

tables:
  posts:
    subscriptions:                # optional per-table override…
      poll_interval_ms: 2000
      root_fields:                # …and per field kind
        aggregate: 10000          # live counts over a big table: poll less often

roles:
  author:
    tables:
      posts:
        select:
          allow: true
          filter: "author_id = :jwt.sub"
          subscribe: true         # default false
```

```graphql
subscription MyDrafts {
  posts_connection(where: {published: {_eq: false}}, first: 20) {
    nodes { id title author { name } comments_aggregate { count } }
  }
}
subscription { posts_aggregate(where: {published: {_eq: true}}) { count } }
subscription { posts_by_pk(id: 42) { title published } }
```

**What is subscribable.** With `select.subscribe: true`, the table's
`<t>_by_pk`, `<t>_connection`, `<t>_aggregate`, unique-key lookups
(`<t>_by_<cols>`) and, for a table without a readable key, `<t>_list`, under
the same names and with the same arguments as the query fields; for a
native query granted with `subscribe: true`, `<q>` and `<q>_connection`. A
subscription field *is* the query field: the role's columns, row filter,
filter surface, cursor rules and argument presets apply on every poll, so a
subscription can never read more than the same query. `subscribe` gates the
root fields only: relationships and nested aggregates in the selection
follow the related table's `select` permission, exactly as in queries. A
role with no subscribable table has no `Subscription` type at all, and
`server.subscriptions.enabled: false` removes it (and the WebSocket
endpoint) for everyone. Each subscription selects exactly one root field.
Vector search fields and custom fields from `hooks/` are not offered.

**How it runs.** Each subscription re-executes its operation every interval
(TiDB has no change notifications to listen to) with a fresh request
context (query timeout (`database.query_timeout_seconds`), relationship
dataloaders (so `author { name }` stays one batched query per poll, never
N+1), `max_response_rows` / `max_response_bytes`) and pushes a `next`
message only when the JSON result differs from the last one sent (SHA-256
of the encoded result). The first result is always pushed. An execution
error (a timeout, a response limit) is pushed as a result with `errors`, and
polling continues. The interval is the field kind's `root_fields` entry,
else the table's (or native query's) `poll_interval_ms`, else the server
default; every value must lie between `min_poll_interval_ms` and
`max_poll_interval_ms`. Field descriptions in the schema state the
interval.

**Protocol.** WebSocket on the GraphQL path with the subprotocol
`graphql-transport-ws`, the protocol of the
[`graphql-ws`](https://github.com/enisdenjo/graphql-ws) client (Apollo Client's
`GraphQLWsLink`, urql's `subscriptionExchange`, GraphiQL). The legacy
`subscriptions-transport-ws` protocol is not supported. Only a role with a
`Subscription` root (at least one subscribable table or native query) may open
a socket; on it, queries and mutations run once too (`next`, then `complete`),
with the same permissions as over HTTP. (Conversely, a subscription operation
POSTed over HTTP runs once and returns the current result.)

```ts
import { createClient } from "graphql-ws";

const client = createClient({
  url: "ws://localhost:8080/graphql",
  // Browsers cannot set headers on a WebSocket: the token travels in
  // connection_init. {headers: {Authorization: …}} works too, and so does
  // the role header (X-Gqlgate-Role) next to it.
  connectionParams: () => ({ Authorization: `Bearer ${token}` }),
});
const stop = client.subscribe(
  { query: "subscription { posts_aggregate { count } }" },
  { next: (r) => console.log(r.data), error: console.error, complete: () => {} },
);
```

**Authentication.** The `connection_init` payload carries the
`Authorization` header (and optionally the role header), as top-level keys
or under `headers`; nothing else from the payload is used. Non-browser
clients may instead send them on the upgrade request. They are verified
exactly like an HTTP request's (role claim or `role_lookup`, allowed roles);
an anonymous connection gets the anonymous role. A role with nothing to
subscribe to is refused (4403): it has no reason to hold a socket, so an
anonymous role without `subscribe` grants cannot be used to tie up
connections. Afterwards:

- the socket closes with **4401** when the token expires (`exp` plus
  `jwt.leeway_seconds`), even with no poll in flight;
- every `reauth_interval_seconds` (and after every reload) the next poll
  re-verifies the token and re-resolves the role: a role lookup that now
  fails, names an unconfigured role or **a different role** than the socket
  started with, or a token the current config rejects closes it with
  **4403**. The re-check's lookups take a `max_concurrent_polls` slot like a
  poll, so a reload that makes every socket re-authenticate cannot flood
  the database pool. A re-check that merely times out (no slot, or a slow
  lookup, within 10 s) is retried on the next poll, and nothing runs for the
  socket until it succeeds; if it keeps timing out for a minute past its due
  time, or fails in any other way (a database error included), the socket
  is closed with 4403 (fail closed) and clients reconnect.

The browser `Origin` of the upgrade must be the gateway's own (same host),
or (when CORS is enabled) one of `server.cors.allowed_origins` compared as
a whole origin exactly like the CORS headers are: scheme, host and port
(`https://app.example.com` does not let `http://app.example.com` in), no
wildcards except a lone `"*"`. Anything else gets HTTP 403. Clients that
send no `Origin` (non-browser) are not affected.

| Close code | Meaning |
|---|---|
| 4400 | Invalid message (not JSON, unknown type, binary frame, subscribe without id) |
| 4401 | `subscribe` before `connection_ack`, or the token expired |
| 4403 | `connection_init` rejected (bad token, unknown role, a role with no subscriptions), or the re-check no longer accepts the caller |
| 4406 | Subprotocol other than `graphql-transport-ws` |
| 4408 | No `connection_init` received within `connection_init_timeout_seconds` (one that arrived in time but is still authenticating is not cut off) |
| 4409 | An operation id that is already running |
| 4429 | A second `connection_init` |
| 1001 | Server shutting down, or a reload set `server.subscriptions.enabled: false` |
| 1007 | A text message that is not valid UTF-8 |
| 1008 | A WebSocket ping unanswered for `ping_timeout_seconds` |
| 1009 | A message over 1 MiB |
| 1013 | `connection_init` over `max_connections` or the caller's `max_connections_per_identity` (try again later) |

An invalid operation (unknown field, hidden column, more than one root
field, too deep, no subscriptions for the role) gets an `error` message and
ends; the socket stays open.

**Limits.** A socket is *pending* from the upgrade until its
`connection_init` succeeds, and *initialised* after that; the two are
capped separately, so unauthenticated sockets can never crowd out
authenticated ones:

- `max_pending_connections`: sockets that have not completed
  `connection_init` (further upgrades get HTTP 503; each is closed after
  `connection_init_timeout_seconds` at the latest);
- `max_connections`: initialised sockets of the gateway (a
  `connection_init` over it is closed with 1013);
- `max_connections_per_identity` and `max_subscriptions_per_identity`:
  initialised sockets, and operations running over all of them, of one
  caller (1013, resp. an `error` message). The caller is the token's `sub`
  claim; a caller without one (the anonymous role) counts per role and
  client address. Behind a reverse proxy every anonymous client has the
  proxy's address and so shares one budget: raise these (or set `-1`) there;
- `max_subscriptions_per_connection`: operations running on one socket
  (further operations get an `error` message). An operation the client
  completed counts until it has actually stopped (normally at once; longer
  while it waits for a re-check or finishes an execution), so a
  subscribe/complete loop cannot pile up work on one socket;
- `max_concurrent_polls`: executions running at once across the gateway
  (each poll of a subscription, each query or mutation sent over a socket,
  and each re-check's role lookup; a query takes one slot per root field,
  up to `max_parallel_root_fields`). Slots are granted strictly in arrival
  order, so a multi-field query cannot be starved by a stream of polls. A
  poll waits for its slot, so with many subscribers the effective interval
  stretches instead of the polls taking every pooled connection from HTTP
  requests; a wait longer than `database.query_timeout_seconds` skips that
  poll (a query or mutation instead ends with a "server busy" `error`
  message). The default is half of `database.max_open_conns`; above 1 it
  must be less than `max_open_conns`;
- `connection_init_timeout_seconds`, WebSocket pings every
  `keepalive_seconds` with `ping_timeout_seconds` to answer, and the 1 MiB
  message limit of HTTP requests.

**Reload and shutdown.** Subscriptions are re-validated after a hot reload (see
[Hot config reload](#hot-config-reload-dev)); a reload that sets
`server.subscriptions.enabled: false` closes every open socket (1001, idle ones
included, within about a second) and the endpoint. `Gate::close` and the
built-in server's shutdown close every socket with 1001 and wait for the polls
to stop. A client that does not answer the close handshake within the shutdown
deadline (5 s) has its socket cut and its operations cancelled, and shutdown
waits (up to 3 s more) for them to stop before the database pool is closed.
Once the server has processed a client's `complete`, nothing more is sent under
that id, even when the id is reused at once. An application that calls
`gate.server().handle(..)` itself calls `gate.close()` on shutdown, because its
HTTP server does not track WebSockets.

**Cost.** Each subscription is its own poll: subscribers are not multiplexed,
so 1,000 subscribers at 1 s are 1,000 queries per second. Grant `subscribe`
deliberately, prefer `_by_pk` and narrow `where` filters, give aggregates
longer intervals, and use the limits above (`max_concurrent_polls` keeps the
polls from starving HTTP requests of pooled connections; the per-identity caps
keep one caller from opening the gateway's whole budget). Every poll reads the
latest data (no stale or follower reads).

**GraphiQL** runs subscriptions too: it opens a socket lazily with the
Headers tab as the `connection_init` payload.

## Hot config reload (dev)

With `server.hot_reload: true`, the gateway watches the config file and
rebuilds roles, RBAC, hook wiring and the per-role schemas **in place** when it
changes: no restart, no dropped connections. Edit a role's columns, add a role,
or tweak a filter, save, and the next request sees it (poll interval
`reload_interval_seconds`, default 2s). The `tables:` section reloads the same
way (the schema is re-introspected, so a view named for the first time
appears), and so does `native_queries:` (each statement is re-checked against
the database; one that no longer runs rejects the reload). Changing which
`hooks/` files exist still needs a rebuild (they're compiled in). A change of
the CORS settings needs a restart.

```yaml
server:
  hot_reload: true
  reload_interval_seconds: 2
```

Connection settings (including `max_open_conns` / `max_idle_conns`), the
listen host/port/path and `server.max_connections` can't change this way (they
need a new pool or listener);
such a change is rejected and the previous config keeps serving. So is a file
that does not load or does not fit the database. Applications that embed the
gateway can also call `gate.reload().await` (e.g. on SIGHUP). Keep `hot_reload`
off in production.

Open subscriptions are **re-validated**, not frozen: on its next poll each
connection re-authenticates against the new config, and each subscription is
checked against its role's new schema before it runs again (picking up a new
polling interval). One the new permissions reject (a column or table no
longer readable, `subscribe` revoked) ends with an `error` message; a caller
the new config no longer accepts is disconnected (close code 4403), and
`server.subscriptions.enabled: false` disconnects everyone (1001). The
connection limits apply from the next connection or operation.

## Querying it (React or any client)

The API is plain GraphQL over `POST <path>` with a JSON body
(`Content-Type: application/json`, which every GraphQL client sends), so any
client works: `fetch`, Apollo Client, urql, graphql-request. Send the JWT your
signup service issued in the `Authorization` header; the role (and thus the
visible schema) follows from it.

```ts
const res = await fetch("http://localhost:8080/graphql", {
  method: "POST",
  headers: { "Content-Type": "application/json", Authorization: `Bearer ${token}` },
  body: JSON.stringify({
    query: `query Posts($after: String) {
      posts_connection(first: 10, after: $after) {
        nodes { id title  author { name }  comments(limit: 3) { body } }  # author batched
        page_info { has_next_page end_cursor }
      }
    }`,
    variables: { after: null },
  }),
});
const { data } = await res.json();
// next page: variables.after = data.posts_connection.page_info.end_cursor
```

### Pagination: cursor only (keyset)

Collection reads are cursor-paginated; the client never computes offsets or
counts. `<table>_connection(first, after, where)` returns a page plus the
cursor to resume from:

```graphql
query Feed($after: String) {
  posts_connection(first: 10, after: $after, where: {published: {_eq: true}}) {
    nodes { id title author { name } }   # author is batched (no N+1)
    page_info { has_next_page end_cursor }
    total_count                          # optional; runs COUNT only if selected
  }
}
```

To load the next page, pass the previous `page_info.end_cursor` back as
`$after`; that's the whole protocol. `has_next_page` tells you when to stop.
This maps directly onto Apollo's `fetchMore` / infinite scroll.

Why keyset (and why no offset or `order_by`): TiDB stores rows in
clustered-primary-key order, so paging by the PK (`WHERE pk > cursor ORDER BY
pk LIMIT n`) is a **range scan with no sort** and **constant cost per page** no
matter how deep you've paged, the opposite of `OFFSET`, which re-scans and
discards every skipped row and collapses on billions of rows. So the connection
always orders by the PK (there is deliberately no offset list field and no
arbitrary `order_by`). The cursor is opaque, encodes the last row's PK exactly
(`BINARY`/`VARBINARY` key bytes included), and is bound to the query's `where`,
so it can't be replayed against a different filter. `first` is clamped to
`schema_gen.max_page_size`. `first: 0` returns no nodes and a null
`end_cursor`, and `has_next_page` says whether any row matches (one row is
read to tell). `total_count` is a separate field whose `COUNT`
runs only when selected (skip it for the fastest paging on huge tables).
Connections are generated for tables whose primary key (or declared
`primary_key`, for views and keyless tables) the role can read; other readable
tables get a bounded `<t>_list` instead (see "Modeling").

### Aggregates

`<table>_aggregate(where)` computes everything you select in **one** query,
and only the aggregates you actually select are computed (`{ count }` never
runs a `SUM`):

```graphql
query { posts_aggregate(where: {published: {_eq: true}}) {
  count                                   # COUNT(*)
  avg { views }  sum { views }  min { views }  max { published_on }
  count_columns { rating }                # COUNT(rating): non-null values
  count_distinct { author_id }            # COUNT(DISTINCT author_id)
  approx_count_distinct { author_id }     # APPROX_COUNT_DISTINCT(author_id)
  stddev { views }  variance { views }    # sample statistics
  stddev_pop { views }  var_pop { views }  stddev_samp { views }  var_samp { views }
} }
```

The shape is function-first: each function is an object with one field per
column it applies to, typed `<t>_<function>_fields` (`approx_count_distinct`'s
type is `<t>_count_distinct_approx_fields`, so a table named `<t>_approx` can't
clash with it).

| Field | SQL | Columns | Result |
|---|---|---|---|
| `count` | `COUNT(*)` | — | `Int!`, or `BigInt!` (see `count_type`) |
| `sum` | `SUM(c)` | numeric | `Decimal` (exact string) |
| `avg` | `AVG(c)` | numeric | `Float` |
| `min` / `max` | `MIN(c)` / `MAX(c)` | every readable column | the column's scalar |
| `count_columns` | `COUNT(c)` | every readable column | `BigInt!` |
| `count_distinct` | `COUNT(DISTINCT c)` | readable, except JSON, VECTOR, BLOB/TEXT | `BigInt!` |
| `approx_count_distinct` | `APPROX_COUNT_DISTINCT(c)` | same as `count_distinct` | `BigInt!` |
| `stddev` / `stddev_samp` | `STDDEV_SAMP(c)` | numeric, except BIT | `Float` |
| `stddev_pop` | `STDDEV_POP(c)` | numeric, except BIT | `Float` |
| `variance` / `var_samp` | `VAR_SAMP(c)` | numeric, except BIT | `Float` |
| `var_pop` | `VAR_POP(c)` | numeric, except BIT | `Float` |

Notes:

- **`stddev` and `variance` are the sample statistics** (as in Hasura and
  PostgreSQL), unlike TiDB/MySQL's own `STDDEV()`/`VARIANCE()`, which are
  the population ones. Pick `stddev_pop`/`var_pop` explicitly for those. A
  sample statistic over a single row is `null`.
- Over zero matching rows the counts are `0` and every other function `null`.
- **`count_distinct` is exact but expensive** on very large tables (several
  distinct aggregates in one query may not push down to TiKV/TiFlash);
  `approx_count_distinct` uses TiDB's HyperLogLog and stays cheap. Distinct
  counts are not offered on JSON, VECTOR or BLOB/TEXT columns.
- **64-bit counts.** `count`, the connection's `total_count` and mutations'
  `affected_rows` are `Int!` by default; a count above
  2,147,483,647 (GraphQL `Int`'s limit) then fails the field. Set
  `schema_gen.count_type: BigInt` (as the demo `gqlgate.yaml` does; recommended
  for new deployments and large tables) to make them `BigInt!`. `BigInt` is a
  JSON number on the wire, so responses look the same; only the declared type
  changes, which matters to clients generated from the schema (strict-scalar
  codegen needs a `BigInt` mapping). The per-column counts are always
  `BigInt!`. `sum` stays an exact `Decimal` string, so integer sums
  can't overflow or lose precision either (even past the 64-bit range).
  `avg` and the statistics are `Float` (a double); for an exact average of
  DECIMAL money columns divide `sum` by `count` client-side.
- Deliberately not offered: percentiles, `BIT_AND/OR/XOR`, and
  `GROUP_CONCAT`/`JSON_ARRAYAGG` (silently truncated or unbounded output over
  large tables).
- Functions follow the role's **column permissions** (only readable columns
  appear, and a function with no applicable column is left out) and the
  role's **row filter** is always applied. There is no `GROUP BY` beyond the
  relationship form below.

#### Nested aggregates (array relationships)

Every array relationship `<rel>` on a row type gets a sibling
`<rel>_aggregate(where)` with the child table's full aggregate result:

```graphql
query { users_connection { nodes {
  name
  posts_aggregate { count  sum { views }  max { published_on } }
  published: posts_aggregate(where: {published: {_eq: true}}) { count }
  commented: posts_aggregate(where: {comments: {user_id: {_eq: 2}}}) { count }
} } }
```

- One query per batch of parents, never one per parent: `SELECT author_id,
  COUNT(*), SUM(views) … FROM posts WHERE author_id IN (…) AND <where> AND
  <role filter> GROUP BY author_id` (composite foreign keys use
  `(a, b) IN ((?, ?), …)`). Parents without matching rows get `count: 0` and
  `null` sums. String keys group by their collation, like the `IN` (see
  [Relationship batching](#relationship-batching-dataloader)).
- The **child table's** row filter and column permissions apply, exactly as
  for `<child>_aggregate`; `where` is the child's `bool_exp`, including its
  filter surface and relationship filters.
- `where` is the only argument: no `limit`/`offset`/`order_by` (an aggregate
  is over all matching children).
- It exists whenever the array relationship does (the role can select the
  child table and read the parent's referenced columns). Object
  relationships have no aggregate. The name is `<rel>_aggregate`, or gets a
  `_by_<fk columns>` suffix if a column or relationship already uses it.

### Filter operators

On top of `_eq _neq _gt _gte _lt _lte _in _nin _is_null`, string columns get:

| Operator | Meaning | SQL (values always bound) |
|---|---|---|
| `_like` / `_nlike` | LIKE pattern (`%`, `_` wildcards), column collation | `col LIKE ?` |
| `_ilike` / `_nilike` | case-insensitive LIKE pattern | `col LIKE ?` on `*_ci` columns, else `LOWER(col) LIKE LOWER(?)` |
| `_regex` / `_nregex` | regular expression, column collation | `col REGEXP ?` |
| `_iregex` / `_niregex` | case-insensitive regular expression | `REGEXP_LIKE(col, ?, 'i')` |
| `_contains` / `_icontains` | literal substring | `col LIKE '%…%' ESCAPE '!'` |
| `_starts_with` / `_istarts_with` | literal prefix | `col LIKE '…%' ESCAPE '!'` (see below for `*_ci` columns) |
| `_ends_with` / `_iends_with` | literal suffix | `col LIKE '%…' ESCAPE '!'` |

The literal operators take plain text, not a pattern: `%`, `_` and `!` in the
value are escaped, so `{title: {_contains: "50%"}}` matches only titles that
really contain `50%`. The pattern is built by the gateway and bound as one
parameter, so `_starts_with` stays an index range scan. The `_i*` variants
ignore case; the others compare exactly: on a `*_ci` column they force the
charset's `_bin` collation (`_like`, `_regex` and `_eq` keep following the
column's collation). Forcing `_bin` alone would turn a prefix match into a full
index scan, so on a `*_ci` column `_starts_with` renders as `(col LIKE ? ESCAPE
'!' AND col COLLATE utf8mb4_bin LIKE ? ESCAPE '!')` with the pattern bound
twice: the first half keeps the range scan on the column's index, the second
enforces the case. JSON columns keep their own **`_contains`**
(`JSON_CONTAINS`) and **`_has_key`** (a top-level key, compared literally
against `JSON_KEYS`: `"a b"`, `"x.y"` and `"*"` are key names, not JSON
paths).

Case-insensitivity on `*_ci` columns relies on TiDB's new collation
framework (the default since v4.0). On a cluster bootstrapped with
`new_collations_enabled_on_first_bootstrap = false` (typically one upgraded
from an older release), every collation compares as binary. gqlgate checks
this at startup (`SELECT _utf8mb4'A' COLLATE utf8mb4_general_ci LIKE
_utf8mb4'a'`, no privileges needed) and then treats every column as
case-sensitive: the `_i*` operators use `LOWER(col) LIKE LOWER(?)`
everywhere, so they still ignore case, but can no longer use an index.

```graphql
posts_connection(where: {title: {_istarts_with: "notes"}, body: {_icontains: "engine"}}) { nodes { id } }
users_connection(where: {name: {_iregex: "^(ada|grace) "}, metadata: {_has_key: "tier"}}) { nodes { id } }
```

Performance on large tables: only `_starts_with` (on any collation) and
`_istarts_with` / `_ilike 'x%'` (on a `*_ci` column, with the new collation
framework) can use an index range; leading-wildcard operators, `LOWER(col)` and
regexes scan. Restrict them per role with the filter surface below.

### Null values and variables

GraphQL tells a **`null`** (written in the query, or a variable sent as
`null`) apart from a variable **not sent at all**, and so does the gateway:

| In an input object (`where`, `_set`, `object(s)`, `args`) | Variable not sent | `null`, or a variable sent as `null` |
|---|---|---|
| a comparison, e.g. `{id: {_eq: $v}}` | error `where.id._eq: variable $v was not provided; send it or remove the condition` | error `id._eq: null is not a valid comparison value, use _is_null` |
| a filter field, e.g. `{id: $c}`, `{author: $r}`, `{_not: $n}`, `{_and: $l}` | error `where.id: variable $c was not provided; …` | error `id: null is not a valid filter; leave the field out instead` |
| an `_in` / `_nin` item | refused by validation (the item type is non-null, so the variable must be too) | refused by validation (`Expected "BigInt!", found null`) |
| `_set: {body: $v}` | the column is not updated | the column is set to `NULL` |
| `object: {body: $v}` (insert) | the column default | `NULL` (a `NOT NULL` column: `not_null_violation`) |
| a native query argument | `NULL` | `NULL` |
| a field with a default | the default | `null`, not the default |

Both kinds of error have `extensions.code: invalid_filter` and stop the field
before anything runs. A filter refuses them because leaving the condition
out would **widen** it: `delete_posts(where: {id: {_eq: $id}})` with `$id`
null or forgotten would otherwise match, and delete, every row the role can
reach. This holds wherever a filter is: in `where` of reads, aggregates,
connections, lists, vector search, native queries, updates, deletes and
subscriptions, in relationship filters, in `_and` / `_or` / `_not`, and in
the `where` of nested relationship fields and aggregates. The error names the
place (`where._or[1].author.id._eq`). A variable with a default in the
operation (`$id: BigInt = 1`) counts as sent. To match NULLs, use
`_is_null: true`.

An **argument** that is `null` (`where: null`, `first: null`, or a variable
sent as `null`) counts as not given, as in the Go version: a whole `where`
that is null or not sent means "no filter". `delete_<t>` and `update_<t>`
take a non-null `where`, so validation refuses a null one there, and a
required (`!`) argument or input field refuses `null` with
`Expected "Int!", found null.`

### Custom operators

`schema_gen.custom_operators` adds operators to the comparison types of the
scalars they apply to:

```yaml
schema_gen:
  custom_operators:
    - name: _year_eq                 # must start with _; may not reuse a built-in name
      argument: Int                  # scalar of the argument (String, Int, Float, Boolean,
                                     # BigInt, Decimal, DateTime, Date, JSON, Bytes, Vector)
      applies_to: [Date, DateTime]   # column scalars that get it (default: [argument])
      sql: "YEAR({column}) = {value}"
    - name: _len_gt
      argument: Int
      applies_to: [String]
      sql: "CHAR_LENGTH({column}) > {value}"
```

```graphql
posts_connection(where: {published_on: {_year_eq: 2026}, title: {_len_gt: 20}}) { nodes { id } }
```

`{column}` becomes the backtick-quoted (and, inside relationship filters,
alias-qualified) column; every `{value}` becomes a bound `?` carrying the
argument. Templates are validated when the config loads (both placeholders
present and outside quotes (`'{value}'` would not be a string literal but a
bound parameter; build strings with `CONCAT('%', {value})` instead), no other
`{…}`, no literal `?`, no `;` or comments, balanced quotes and parentheses) and
dry-run against the database at startup, so a typo'd function fails the boot,
not the first request. Custom operators obey `filter_operators` /
`filterable_columns` like built-ins.

### Restricting the filter surface

By default a role can filter on every column it can read, with every operator,
and through every relationship it can follow. Narrow it per table under
`select`:

```yaml
roles:
  anonymous:
    tables:
      posts:
        select:
          allow: true
          columns: [id, author_id, title, body, published_on]
          filterable_columns:              # body stays readable, but not filterable
            id: all
            author_id: all
            title: [_eq, _starts_with, _istarts_with]
            published_on: all
          filter_operators: [_eq, _in, _gt, _lt, _starts_with, _istarts_with, _year_eq]  # _year_eq: custom, above
          filter_relationships: [author]   # [] = no relationship filters
```

The role's schema then only contains what is allowed
(`posts_title_comparison_exp { _eq _starts_with _istarts_with }`, no `body` in
`posts_bool_exp`), and the same checks are enforced again when the query runs,
so values passed through variables can't get around them. Restrictions on a
related table apply when it is reached through a relationship too.
`filterable_columns` doesn't affect `_by_pk` lookups or keyset cursors (they
use the primary key directly).

A relationship filter is an equality filter on its join columns
(`author: {id: {_eq: 2}}` is `author_id = 2`; `_not: {author: {}}` is
"`author_id` is null or points at a row the role can't see"), so hiding a join
column from `where` also hides the relationships that join on it: leave
`author_id` out of `filterable_columns` above (or drop `_eq` from its
operators) and `author` disappears from `posts_bool_exp` too, while
`posts { author { … } }` keeps working. Listing such a relationship in a
named rule's `filter_relationships` is a startup error. The same goes for
`filter_operators: []`: no operators means no column filters and no
relationship filters on that table.

### Filtering through relationships

Every relationship the role can follow is also a field of `<table>_bool_exp`,
typed as the related table's `bool_exp`:

```graphql
# object relationship: the related row matches
posts_connection(where: {author: {name: {_eq: "Ada Lovelace"}}}) { nodes { id } }
# array relationship: at least one related row matches; {} = has any
posts_connection(where: {comments: {body: {_icontains: "cobol"}}}) { nodes { id } }
# _not = has none (users with no posts the role can see)
users_connection(where: {_not: {posts: {}}}) { nodes { id } }
# nesting, in aggregates, nested lists and mutations too
users_aggregate(where: {posts: {comments: {user: {name: {_eq: "Grace Hopper"}}}}}) { count }
users_by_pk(id: 1) { posts(where: {comments: {}}) { id } }
delete_comments(where: {post: {author_id: {_eq: 1}}}) { affected_rows }
```

Each relationship predicate compiles to one correlated `EXISTS (SELECT 1 FROM
… AS __gqlgate_rN WHERE <join> AND <predicate>)` (an `_and` inside an array
relationship must hold for the *same* related row), which TiDB runs as a
semi-join (anti-semi-join under `_not`) on the FK index, without changing
row multiplicity, cursors or aggregates. Every nesting level gets its own
alias, so self-referential FKs (`parent: {parent: {…}}`, `categories: {}`)
work, and `UPDATE`/`DELETE` whose `where` reads the same table through a
relationship run fine on TiDB (no MySQL error 1093).

RBAC: a relationship is offered only if the role can select the related table
and read the local join columns (the same rule as for navigating it), and may
filter on those join columns with `_eq` (see above); only the related table's
filterable columns can be used inside it; and the related table's
`select.filter` for the role (JWT claims bound) is applied inside the subquery,
so rows the role can't see can never be matched. Relationship filters nest at
most 8 levels deep.

### Vector search (similarity / "nearest")

TiDB has **no GIS/spatial types** (no `GEOMETRY`/`POINT`/`ST_*`): for lat/lng
geo, store coordinates as columns and filter with a bounding box
(`lat: {_gte, _lte}`, `lng: {_gte, _lte}`). What TiDB *does* have is native
**vector search**, which gqlgate exposes for any `VECTOR` column: a top-K
nearest-neighbor query per column.

```graphql
# in the demo, as admin (token 4)
query { documents_nearest_by_embedding(to: "[1,2,3]", metric: COSINE, first: 5) {
  node { id title }
  distance
} }
```

`metric` is `COSINE` (default), `L2`, `L1`, or `INNER_PRODUCT`. It runs
`ORDER BY VEC_<metric>_DISTANCE(col, :to) ASC LIMIT first` (top-K, honoring the
role filter and any `where`; rows with a `NULL` vector are skipped). `VECTOR`
columns are exposed as a `Vector` scalar (`"[1,2,3]"`).

### Mutation results (`returning`)

`insert_<t>`, `update_<t>` and `delete_<t>` return `<t>_mutation_response`:
the `affected_rows` count plus `returning`, the written rows with any
fields and relationships of the row type:

```graphql
mutation {
  insert_posts(objects: [{title: "a"}, {title: "b"}]) {
    affected_rows
    returning { id title author { name } }
  }
  delete_comments(where: {post_id: {_eq: 7}}) { affected_rows returning { id body } }
}
```

TiDB has no `RETURNING` clause, so the rows are read back inside the
mutation's own transaction, and only when `returning` is selected (otherwise
an update or delete stays a single statement):

- **insert** runs one `INSERT` per object and records each row's primary key:
  the supplied value, or `LAST_INSERT_ID()` for an `AUTO_INCREMENT` /
  `AUTO_RANDOM` key (one row per statement, so non-contiguous `AUTO_RANDOM`
  values are exact). Rows come back in input order. A row whose key a column
  default generates (e.g. `DEFAULT (UUID())`) cannot be found again and is
  left out, as `insert_<t>_one` returns `null` for it; supply such keys
  explicitly.
- **update** locks the matching keys first (`SELECT <pk> … WHERE <where> AND
  <update filter> FOR UPDATE`), updates exactly those rows and re-reads them
  (by their new key if `_set` changed it). Rows come back in key order.
- A supplied or `_set` key is looked up in the form the column **stores**
  it: `DECIMAL`, `DATETIME`/`TIMESTAMP`, `TIME`, `DATE` and `BINARY(n)` key
  values are converted with `CAST` (TiDB converts them exactly like the
  write), so `{id: "1.005"}` into a `DECIMAL(10,2)` key returns the row with
  `id: "1.01"`. A key the database changes in a way no cast predicts (a
  `FLOAT`/`DOUBLE` value that is not exactly representable, a key column with
  `ON UPDATE CURRENT_TIMESTAMP` or generated from other columns) cannot be
  found again: the row is left out of `returning`, and with a write check
  the mutation fails (see below).
- **delete** locks the keys matching `<where> AND <delete filter>`, reads those
  rows, then deletes them. Which rows are deleted depends only on the DELETE
  permission.
- Every mutation runs in a **`READ COMMITTED`** transaction, so each of these
  reads (and the write check below) sees the rows as they are once locked,
  including a change another transaction committed while this one waited for
  the lock, never an older snapshot. (Under TiDB's default `REPEATABLE READ`
  only the locking statements would; with `tidb_txn_mode = optimistic` such a
  concurrent change makes the commit fail instead.)
- `returning` is read before the after-hooks run, so it shows the rows as
  the mutation wrote them; changes an after-hook makes through `ev.tx` are
  not reflected in it.
- **Each mutation root field is its own transaction; a request with several
  is not atomic.** In `mutation { a: insert_posts(…) b: update_users(…) }`
  the fields run one after another and each commits on its own: a field
  that fails does not undo the ones before it. Whether the ones after it
  still run follows GraphQL's null propagation: after a nullable field
  (`insert_<t>_one`, `update_<t>_by_pk`, `delete_<t>_by_pk`, …) fails, it is
  `null` and the next fields run; after a non-null one (`insert_<t>`,
  `update_<t>`, `delete_<t>`) fails, `data` becomes `null` and the rest are
  skipped. When a field fails after another committed, every error of the
  response carries `extensions.mutation_applied: true`, also when `data` is
  `null` (see [Errors](#errors)). Writes that must succeed or fail together
  belong in one root field (one `insert_<t>` with several objects is one
  transaction) or in a custom mutation from `hooks/`.

Each table has its own `<t>_mutation_response` object, and
`mutation_response` is an **interface** they implement. For Apollo Client's
`possibleTypes` / urql Graphcache's schema, list it like any interface. Early
versions of the Go gateway returned one shared `mutation_response` **object**
(`affected_rows` only) from every bulk mutation. To keep that shape for clients
that depend on it (it has no `returning`), set

```yaml
schema_gen:
  mutation_response: shared
```

`returning` shows rows through the role's **select** permission (its columns
and row filter), so a row written (or deleted) that the role cannot read
counts in `affected_rows` but is not returned. `returning` exists when the
role can select the table and the table has a primary key (it need not be
readable); otherwise the type has `affected_rows` only. Each
`<t>_mutation_response` implements the `mutation_response` interface, so
`... on mutation_response { affected_rows }` keeps working. Returned rows
count against `server.max_response_rows`: when the top-level `returning`
rows go over, the mutation is rolled back. Relationship fields inside
`returning` (and inside `insert_<t>_one` / `update_<t>_by_pk` results) are
read after the commit; when they go over, the write stays applied and the
`response_too_large` error says so (see [Response limits](#response-limits)).

### Write checks

`filter` decides which existing rows a role may update or delete. A
**`check`** constrains the rows a write produces: every row an insert writes,
and every row an update leaves behind, must satisfy it.

```yaml
roles:
  author:
    tables:
      comments:
        insert:
          allow: true
          columns: [post_id, body]
          presets: {user_id: ":jwt.sub"}
          # only comment on posts you can see
          check: "post_id IN (SELECT id FROM posts WHERE published = 1 OR author_id = :jwt.sub)"
      posts:
        update:
          allow: true
          columns: [title, body, status, org_id]
          filter: "org_id IN (:jwt.orgs)"   # rows you may touch ...
          check: "org_id IN (:jwt.orgs)"    # ... and may not move out of reach
```

```graphql
mutation { update_posts_by_pk(id: 7, _set: {org_id: 999}) { id } }
# errors: [{ message: "permission check failed: … update check …", extensions: { code: "permission_error" } }]
```

- Same syntax as `filter`: SQL over the table's columns (subqueries allowed),
  `:jwt.<path>` claims bound as parameters.
- It runs inside the mutation's transaction, after the before-hooks and the
  write and before the after-hooks: the rows are counted with
  `SELECT COUNT(*), SUM((<check>) IS NOT TRUE) … WHERE <written keys>`, and
  any failing row (including one where the check comes out `NULL`) rolls
  the **whole** mutation back (all objects of a bulk insert, all rows of a
  bulk update). The check and the `returning` read (with its
  `max_response_rows` accounting) both happen before the after-hooks, so a
  failure in either rolls back before any after-hook ran; only a failing
  commit itself can still follow an after-hook.
- It **fails closed**: every written row must be found again by its key
  (in its stored form, see `returning` above), or the mutation is rolled
  back with `permission_error` ("could not be found again by their key").
  For key types other than integers and character columns, gqlgate also
  makes sure before the write that no existing row already answers to a
  written key, so the check can never be evaluated on a different row. In
  practice: a `FLOAT`/`DOUBLE` key must be sent as an exactly representable
  value, and a checked table should not have a key column that changes on
  its own (`ON UPDATE CURRENT_TIMESTAMP`, a generated column).
- Presets are applied before the check sees the row, as are column defaults
  and generated columns (the check reads the row as stored).
- It applies to `insert_<t>`, `insert_<t>_one`, `update_<t>`,
  `update_<t>_by_pk` and `update_<t>_by_<unique key>`. It is optional and
  never inferred from `filter`.
- The table needs a primary key (the written rows are found again by it);
  a check on a table without one fails at startup. Every check is dry-run
  against its table at startup, so a typo fails the boot (or a hot reload),
  not every write. For an insert, a key generated by a column default (not
  `AUTO_INCREMENT`/`AUTO_RANDOM`) must be supplied explicitly.
- `check` is accepted on insert and update only. **`insert.filter`** is the
  older spelling: it is enforced as the insert check, with a startup warning
  that suggests renaming it; setting both is an error. An `insert.filter` that
  cannot be enforced on a table (the table has no primary key, or the dry run
  fails there (e.g. a `"*"` rule naming a column that table lacks)) is skipped
  for that table with a startup warning, i.e. ignored there. An explicit
  `check` in the same situation still fails the boot. The same applies when an
  inserted row's key may not be known after the `INSERT` (a key column filled
  by a column default (e.g. `DEFAULT (UUID())`) or generated, or one the role
  cannot write (not in its insert `columns`, not preset)), because enforcing
  the filter there would refuse every such insert; only
  `AUTO_INCREMENT`/`AUTO_RANDOM`, preset, or always-supplied keys keep it
  enforced.

  **Upgrade note:** early versions of the Go gateway accepted `insert.filter` but
  ignored it. If your config comes from one, check the startup warnings
  ("insert.filter is enforced as the insert check") and either rename the key to
  `check` (to keep the enforcement) or remove it (to keep inserts unfiltered).

### Lookups by unique key

Every UNIQUE index whose columns are all `NOT NULL` gets a select-one root
field, and point mutations where the role may update/delete:

```graphql
query { users_by_email(email: "ada@example.com") { id name } }
query { tags_by_owner_id_and_slug(owner_id: 1, slug: "go") { id label } }
mutation { update_users_by_email(email: "ada@example.com", _set: {email: "ada@new.example"}) { id email } }
mutation { delete_users_by_username(username: "temp") { id } }
```

- Names are `<t>_by_<col1>_and_<col2>…` (`update_` / `delete_` prefixed for
  mutations), arguments are the key columns (non-null). They behave like the
  `_by_pk` fields: the role's select (and update/delete) row filters apply,
  and they return the row or `null`. An update may change the key itself;
  the row is re-read by its new key.
- A role gets them only if it can **read** every key column and **filter** on
  it with `_eq` (the lookup is that equality filter), so they never probe a
  column the role's permissions hide. Point mutations also need the select
  permission, like `_by_pk`.
- Skipped: nullable unique indexes (they admit many `NULL`s), prefix
  (`col(10)`) and expression indexes, and an index on the primary key's
  columns (`_by_pk` covers it). A name that is already taken is skipped with a
  startup warning (see the schema-generation notes above).

### Errors

Errors follow the GraphQL spec, and every one carries an `extensions.code`,
so a client can react without parsing messages:

| `extensions.code` | Cause |
|---|---|
| `parse_failed` | the query is not valid GraphQL syntax (or too large or too deeply nested to parse); `data` is `null` |
| `validation_failed` | the query does not fit the role's schema (unknown field, wrong argument type, `null` for a required argument, …), names no operation it can run, or its variables do not fit their declared types; nothing ran, `data` is `null` |
| `invalid_filter` | a `where` the gateway refuses: `null` or a variable that was not sent in it (see [Null values](#null-values-and-variables)), a column or operator the role may not filter on, a value that does not fit its column, relationship filters nested too deeply |
| `invalid_cursor` | an `after` cursor that is malformed, or comes from another filter |
| `invalid_input` | any other argument or input value a generated field cannot use: an empty `_set`, a value that does not fit its column, a negative `first` / `limit` / `offset`, a column that may not be written, an unknown `order_by` column, a missing required native query argument |
| `permission_error` | a row failed the role's insert/update `check`, or a written row could not be found again to verify it; or a permission needs a JWT claim the token does not have (row filter, check, preset), or does not allow the operation at all |
| `constraint_violation` | duplicate value for a unique key (TiDB error 1062, 1586) |
| `foreign_key_violation` | referenced row missing (1452) or row still referenced (1451) |
| `not_null_violation` | `NULL` into a `NOT NULL` column (1048, 1364) |
| `data_too_long` | value longer than the column (1406) |
| `data_exception` | value out of range or invalid for the column (1264, 1690, 1265, 1292, 1366) |
| `check_violation` | a table `CHECK` constraint failed (3819; needs `tidb_enable_check_constraint`) |
| `conflict` | lock wait timeout, deadlock, write conflict or schema change during the transaction (1205, 1213, 8002, 8022, 8028, 9007); retry |
| `timeout` | the request ran past `database.query_timeout_seconds` |
| `database_error` | anything else the database reported |
| `response_too_large` | `server.max_response_rows` / `max_response_bytes` exceeded |
| `json_shape_mismatch` | stored JSON does not fit its declared [`json_type`](#typed-json-columns) |
| `hook_error` | a hook (lifecycle hook, custom field, object field) returned an error without a code of its own; a hook's own code (`FieldError::coded`) is kept |
| `internal_error` | a fault of the gateway, not of the request: a panic, a broken invariant (the text is logged) |
| `invalid_credentials`, `too_many_attempts`, `account_disabled` | the sample `signin` hook (`hooks/src/auth.rs`): an unknown username or wrong password, a username locked after repeated failures, a disabled account |
| `bad_request`, `query_too_complex`, `introspection_disabled`, `unauthorized`, `forbidden`, `method_not_allowed`, `request_timeout`, `unsupported_media_type`, `too_many_requests`, `service_unavailable` | a request refused before it runs, with an HTTP status other than 200 (see the table below). A refusal without a more specific code has the status's reason phrase in snake case. Over a WebSocket the same refusals have the same codes, plus `too_many_requests` (subscription limits) and `service_unavailable` (no execution slot in time, re-authentication busy) |

```json
{ "data": { "insert_users_one": null },
  "errors": [{ "message": "unique constraint violated: a row with the same key already exists",
               "path": ["insert_users_one"], "extensions": { "code": "constraint_violation" } }] }
```

Messages are fixed, safe texts: the database's own message (which can quote
the conflicting value, key names or SQL) is logged server-side and only
returned with `server.expose_db_errors: true`, which also adds
`db_error_number` (`server.debug` only logs). The same mapping covers errors
raised at `COMMIT` (e.g. an optimistic-transaction write conflict). Errors
returned by hooks keep their message, and their code if they set one
(`FieldError::coded("payment_declined", "…")`); otherwise they get
`hook_error`.

Two flags in `extensions` tell a client not to repeat a write blindly:

- `mutation_applied: true`: on every error of a request in which a mutation
  field committed nonetheless: an earlier root field of the same mutation
  (see [Mutation results](#mutation-results-returning)), or the failing field
  itself when a timeout or response limit hit after its commit. `data` can be
  `null` (non-null propagation from the failed field), so this flag can be
  the only sign of the write.
- `outcome_unknown: true` (code `database_error`): the connection broke during
  `COMMIT`, so the write may or may not have been applied.

GraphQL errors come with HTTP status 200. A request that never reaches
execution gets another status and `{"errors": [...]}`:

| Status | `extensions.code` | Cause |
|---|---|---|
| 400 | `bad_request` | a malformed body, a JSON array (batched requests are not supported), a missing query |
| 400 | `query_too_complex` | over `max_query_depth`, `max_operations`, `max_aliases` or `max_query_cost` ([Request limits](#request-limits)) |
| 400 | `introspection_disabled` | `__schema` or `__type` for a role without introspection |
| 401 | `unauthorized` | a missing or invalid token |
| 403 | `forbidden` | a role that is not allowed |
| 405 | `method_not_allowed` | a method other than POST (a GET that accepts HTML gets GraphiQL, if it is on) |
| 408 | `request_timeout` | the body did not arrive within `read_timeout_seconds` |
| 415 | `unsupported_media_type` | a POST whose `Content-Type` is not `application/json` |
| 503 | `too_many_requests` | `max_concurrent_requests` are running; comes with `Retry-After: 1` |

### Request limits

Before a request runs, the operation it asks for is measured, fragments
expanded, and refused with 400 and `extensions.code: query_too_complex` (the
message names the limit and the value) when it is over one of these:

```yaml
server:
  max_query_depth: 15     # nesting of selections, in every operation of the document
  max_operations: 50      # operation definitions in the document
  max_aliases: 100        # aliased fields of the operation that runs
  max_query_cost: 50000   # estimated database work of the operation that runs
```

**The cost model.** Every field that reads the database costs 1 for each
object it is resolved on, and a field that reads a page of rows multiplies
what it selects by the page size. So a field costs the product of the page
sizes of the lists above it:

| Field | Costs | Multiplies its selections by |
|---|---|---|
| root `<t>_connection`, `<t>_list`, native queries and their connections, `<t>_nearest_by_<col>` | 1 | its `first` / `limit` |
| array relationship (`posts`) | 1 per parent | its `limit` |
| `_by_pk`, unique-key lookups, object relationships, `<t>_aggregate` (root and nested), mutations | 1 (per parent) | 1 |
| columns, `nodes`, `page_info`, `total_count`, aggregate values, `__typename`, introspection, custom (hook) fields | 0 | 1 |

A page size is the field's `first` or `limit` (a literal, or a variable's
value or default), else `schema_gen.default_page_size`, never more than
`max_page_size`, just as the resolvers use them. `@skip` and `@include` are
not taken into account: the estimate is an upper bound. Examples with the
defaults (pages of 25, at most 200):

| Query | Cost |
|---|---|
| `{ posts_by_pk(id: 1) { title author { name } } }` | 2 |
| `{ posts_connection(first: 10) { nodes { title author { name } comments_aggregate { count } } } }` | 1 + 10 x 2 = 21 |
| `{ users_connection { nodes { posts { comments { body } } } } }` | 1 + 25 x (1 + 25 x 1) = 651 |
| `{ users_connection(first: 200) { nodes { posts(limit: 200) { comments(limit: 200) { body } } } } }` | 1 + 200 x (1 + 200 x 1) = 40201 |
| the same with `author { name }` next to `comments` | 1 + 200 x (1 + 200 x 2) = 80201: refused |

Typical application queries cost well under 1000; the default of 50000 lets
a full page of 200 carry a nested page of 200 (40201) and stops anything
much larger. Aliases are counted on their own (`max_aliases`): twenty aliased
copies of an aggregate cost only 20, yet each is a full table scan. All four
limits are read per request, so a hot reload changes them; -1 turns one off.

Besides what a request asks for, the gateway bounds how many it serves and
how long a client may take:

- **`max_concurrent_requests`** (default 4 x `database.max_open_conns`):
  GraphQL requests over HTTP being validated or run at once. One more is
  answered at once with 503, `too_many_requests` and `Retry-After: 1`, rather
  than queued behind the pool. `/healthz` and WebSockets (which have their own
  limits, see Subscriptions) do not count.
- **`read_timeout_seconds`** (default 10): the time a client has to send a
  request body, after the 10 seconds it has for the header. A slower one is
  answered 408 and disconnected.
- **`max_connections`** (default 10000): open client connections, WebSockets
  included. At the limit the gateway stops accepting, and new connections
  wait in the listen backlog until one ends. Fixed at startup: a reload that
  changes it is rejected.
- Idle HTTP/2 connections are pinged every 30 seconds and closed when a ping
  is not answered within 10.

### Response limits

List arguments are clamped one by one (`max_page_size`), but aliases and
nested relationships multiply them. Two server settings bound a whole
request:

```yaml
server:
  max_response_rows: 10000     # rows one request may return (the default; -1 = unlimited)
  max_response_bytes: 8388608  # size of the encoded JSON response (default 10485760; -1 = unlimited)
```

- **Rows** counts every row a request returns: connection nodes, `_by_pk` and
  unique-key lookups, relationship rows (each time they appear), vector
  search results and mutation `returning` rows (aggregates are one row). The
  request fails with `extensions.code: response_too_large` and `data: null`
  as soon as it goes over. A mutation whose top-level `returning` rows go
  over is rolled back. Once a mutation has committed and a later field of the
  same request, or relationship rows nested in its `returning`, go over,
  its partial result is kept, and the `response_too_large` error says
  "the mutation itself was applied" and carries
  `extensions.mutation_applied: true`. `data` can still be `null` then
  (null propagation from the failed nested field), so check that flag
  before retrying a write.
- **Bytes** replaces a larger response with a single `response_too_large`
  error (with the same message and `mutation_applied` flag when a mutation
  was nonetheless applied).
- Without the key, rows default to 10000 and bytes to 10 MiB (10485760).
  `-1` turns a limit off; so does `0`, which is how a config said
  "unlimited" when that was the default. They are read per request, so a hot
  reload changes them.

## Custom hooks & fields (the `hooks/` directory)

You can extend the gateway with your own Rust code, for custom sign-up and
sign-in or business logic. It is compiled in, so it is type-checked against the
gateway and may use any crate.

Drop `.rs` files into **`hooks/src/`**: they become part of the gateway with the
next `docker compose up --build`, without any other wiring. Every file has a
function `register` that registers its code (`hooks/build.rs` finds the files
and calls them all):

```rust
// hooks/src/posts.rs
use gqlgate::prelude::*;

pub fn register(r: &mut Registry) {
    // Runs in the mutation's transaction; an error rolls it back.
    r.mutation_hook("validate_post", hook_fn(|ev| Box::pin(async move {
        if ev.values.iter().any(|row| row.get("title").and_then(Value::as_str) == Some("")) {
            return Err("post title must not be empty".into());
        }
        Ok(())
    })));

    // An extra root query, for two roles.
    r.custom_field(CustomField {
        name: "word_count".into(),
        operation: Operation::Query,
        allowed_roles: vec!["admin".into(), "author".into()],
        field: FieldDef::new(
            TypeRef::named("Int"),
            Resolver::new(|p| Resolved::defer(word_count(p.ctx.clone(), p.args.clone()))),
        )
        .describe("Number of words in a published post.")
        .arg("post_id", InputValueDef::new(TypeRef::named("Int").non_null())),
        types: vec![], // definitions of your own types the field uses
    });
}

async fn word_count(ctx: ExecContext, args: Arc<Map>) -> FieldResult {
    let gate = Gate::from_context(&ctx).ok_or("gateway unavailable")?;
    let id = args.get("post_id").cloned().unwrap_or_default();
    let sql = "SELECT body FROM posts WHERE id = ? AND published = 1"; // not subject to RBAC
    let found = gate.db().query(sql, &[id]).await.map_err(|e| e.to_string())?;
    let body = found.rows.first().and_then(|row| row.first()).and_then(Value::as_str);
    Ok(body.map(|text| text.split_whitespace().count()).into())
}
```

What a resolver gets, and the type definitions it can bring along, follow
graphql-go: `p.info.path()` is the response path of the field (graphql-go's
`ResolveInfo.Path`), an interface or union without `resolve_type` asks each
possible object's `is_type_of` (graphql-go's `IsTypeOf`), and two different
types with one name fail the build. `Registry::mutation_hooks()`,
`custom_fields()`, `object_fields()` and `registered_role_resolver()` list what
the files registered (graphql-go's `register.Registered`).

Mutation hooks are then referenced by name in `gqlgate.yaml`; custom fields are
mounted automatically:

```yaml
hooks:
  tables:
    posts:                 # or "*" for every table; its hooks run first
      before_insert: [validate_post]
      # also after_insert, before_update, after_update, before_delete, after_delete
```

A name no file registers is a startup error, and so are two hooks or two custom
fields with the same name (for the fields: in the same role).

If a file needs another crate, add it to [`hooks/Cargo.toml`](hooks/Cargo.toml)
(`cargo add -p gqlgate-hooks <crate>`) and rebuild; `Cargo.lock` is completed by
the build. Two complete examples are there to rename:

- [`hooks/src/signup.rs.sample`](hooks/src/signup.rs.sample) → `signup.rs`: a
  `signup_author` mutation that hashes the password with bcrypt, and the
  `validate_post` hook. The demo's `signup` and `signin` are already active, in
  [`hooks/src/auth.rs`](hooks/src/auth.rs). **Delete that file if your users
  sign in elsewhere**: it writes to a `users` table like the demo's, and every
  gateway with an `anonymous` role offers its two mutations. (Without a role
  of that name the gateway does not start until you remove the file or change
  its `allowed_roles`.)
- [`hooks/src/avatar.rs.sample`](hooks/src/avatar.rs.sample) → `avatar.rs`: a
  computed field per row and a batched one.

What hook files can do:

- **`r.mutation_hook(name, hook)`**: lifecycle hooks around the generated
  writes, wired per table in YAML. They run **inside the mutation's
  transaction**: return an error to roll the write back, and use `ev.tx` to
  read or write atomically with it (audit rows, for example). `ev` carries `op`,
  `table`, `role`, `claims`, `values`, `affected`, `tx` and `ctx`. `hook_fn`
  wraps a closure; you can also implement the trait `MutationHook`. After-hooks
  run last, once the role's write `check` has passed and `returning` has been
  read, so only a failing commit (or another after-hook's error) can still roll
  the write back after them. Side effects outside `ev.tx` (e-mails, webhooks)
  are best sent after the commit, for example from a queue the hook writes to
  through `ev.tx`.
- **`r.custom_field(field)`**: extra root queries and mutations with your own
  arguments, types and resolver, mounted for the roles in `allowed_roles` (empty
  = all). Object, input and enum types of your own go into `types`. In a
  resolver, `Gate::from_context(&ctx)` reaches the connection pool
  (`gate.db()`) and token signing (`gate.sign_token(claims)`).
- **`r.object_field(field)`**: a computed field on a generated table type (see
  below).
- **`r.role_resolver(resolver)`**: your own mapping from token to role. It
  implements the async trait `RoleResolver` (`async fn resolve(&self, claims:
  &Map) -> Result<String, String>`; an error is a 403) and takes precedence
  over `role_claim` and `role_lookup`. The allowed roles for the role header
  still apply. It gets the claims only, not the gate, and there can be only
  one.

Resolvers are asynchronous: wrap the work in `Resolved::defer(async move { … })`
so that several can run at once, and move slow computation (password hashing)
to `tokio::task::spawn_blocking`, as `auth.rs` does. A panic in a resolver
becomes an "internal error" of that field (`extensions.code:
internal_error`); its text goes to the log only. An error a hook returns
reaches the client with its message and, if it was made with
`FieldError::coded(code, message)`, its code; otherwise its code is
`hook_error`.

### Computed fields on table types (`object_field`)

An object field adds computed data to a table's type, so it appears wherever
the type does: connection nodes, `_by_pk`, relationships, unique lookups and
mutation `returning`.

```rust
r.object_field(ObjectField {
    table: "users".into(),
    name: "avatar_url".into(),
    requires: vec!["email".into()],   // parent columns the resolver reads
    allowed_roles: vec![],            // empty = every role (that can read `requires`)
    ty: TypeRef::named("String"),
    args: Args::from([("size".into(), InputValueDef::new(TypeRef::named("Int")).default(80))]),
    description: "Avatar of the user.".into(),
    deprecation_reason: String::new(),
    types: vec![],
    resolver: ObjectFieldResolver::Row(Arc::new(|p| Box::pin(async move {
        // p.row (the `requires` columns only), p.args, p.role, p.claims, p.db, p.ctx
        let email = p.row.get("email").and_then(Value::as_str).unwrap_or_default();
        let size = p.args.get("size").and_then(Value::as_i64).unwrap_or(80);
        Ok(avatar_url(email, size).into())
    }))),
});
```

```graphql
{ users_connection { nodes { name avatar_url(size: 120) } } }
```

- **Visibility per role**: the field exists only for the roles in
  `allowed_roles` (all if empty) that can `select` the table **and read every
  `requires` column**, so it cannot leak a column the role's permissions hide.
  Elsewhere it is absent (`Cannot query field`).
- **Batching**: `ObjectFieldResolver::Batch` gets every parent row of a wave in
  one call (`Vec<ObjectFieldParams>`) and returns one result per row, in order:
  the same protection against N+1 queries that relationships have. Use it
  whenever the field queries the database or a service.
- `p.db` is the gateway's pool and is **not** subject to RBAC. The resolver's
  own query decides what it reveals, so restrict it to what every role that
  sees the field may know (`p.role` and `p.claims` help to decide).
- Startup rejects a field whose name collides with a column, relationship or
  nested aggregate field (`<rel>_aggregate`, or the name it was given when that
  was taken, e.g. `posts_aggregate_by_author_id`), a `requires` column the table
  lacks, an unknown role, or the same table and name twice. A field for a table
  the schema does not expose is skipped with a warning.
- Applications that embed the gateway register the same things on the
  `Registry` they pass in `GateOptions`. There is no global registry.

## Deployment

### Docker image

The [`Dockerfile`](Dockerfile) compiles the workspace, hooks included, and
copies the gateway and the demo seeder into a distroless image: no shell, no package manager,
user 65532. The layers are ordered so that a changed hook recompiles only
`hooks/` and the command, not the gateway or its dependencies.

```sh
docker build -t gqlgate .
docker run --rm -p 8080:8080 --add-host host.docker.internal:host-gateway \
  -v "$PWD/gqlgate.yaml:/etc/gqlgate/gqlgate.yaml:ro" \
  -e GQLGATE_DB_HOST=host.docker.internal \
  -e GQLGATE_JWT_SECRET="$(openssl rand -base64 48)" gqlgate
```

The root `gqlgate.yaml` names the compose service `tidb` as its host;
`GQLGATE_DB_HOST` points it at a TiDB on your machine instead (or give your
TiDB's address).

On a machine short of memory, limit the compile jobs with
`--build-arg CARGO_BUILD_JOBS=2`. The config is not baked in: mount it at
`/etc/gqlgate/gqlgate.yaml`. The image has a `HEALTHCHECK`
(`gqlgate -healthcheck`), and `docker-compose.yml` runs it with a read-only
file system and no capabilities.

The gateway speaks plain HTTP (HTTP/1.1, and HTTP/2 without TLS). Terminate TLS
in front of it. It stops on ctrl-c or SIGTERM: it stops accepting, closes
subscriptions, and gives open requests 5 seconds.

Before going to production, turn off `server.graphiql`, `server.debug`,
`server.expose_db_errors` and `server.hot_reload`, remove
`jwt.allow_insecure_secret`, set your own `GQLGATE_JWT_SECRET`, review
`server.max_response_rows` / `max_response_bytes`, and use a database user
with only the rights the roles need. At startup the gateway logs one warning
per development setting that is still on (those, CORS allowing `*`, and an
unencrypted connection to a database that is not on the same machine).

### Kubernetes

**Try it on a local cluster** (Docker Desktop, kind or minikube):
[`deploy/kubernetes-demo/`](deploy/kubernetes-demo/kustomization.yaml) runs a
TiDB, loads the demo schema with a Job, and runs the gateway, in the namespace
`gqlgate-demo`:

```sh
docker build -t gqlgate:local .
kind load docker-image gqlgate:local   # kind only (minikube: minikube image load gqlgate:local)
kubectl apply -k deploy/kubernetes-demo
kubectl -n gqlgate-demo port-forward svc/gqlgate 8080:80
```

GraphiQL is then on http://localhost:8080/graphql. `kubectl delete namespace
gqlgate-demo` removes it.

**For production**:

[`deploy/kubernetes/`](deploy/kubernetes/kustomization.yaml) holds a
Deployment (probes on `/healthz`, non-root, read-only file system), a Service, a
HorizontalPodAutoscaler (2 to 10 pods), a PodDisruptionBudget and an optional
Ingress.

1. Build the image (your hooks are in it), push it, and set its name and tag in
   [`kustomization.yaml`](deploy/kubernetes/kustomization.yaml).
2. Edit [`deploy/kubernetes/gqlgate.yaml`](deploy/kubernetes/gqlgate.yaml), a
   starting point with production settings: your tables and roles.
3. Create the Secret (see
   [`secret.example.yaml`](deploy/kubernetes/secret.example.yaml)):

   ```sh
   kubectl create secret generic gqlgate-secrets \
     --from-literal=GQLGATE_JWT_SECRET="$(openssl rand -hex 32)" \
     --from-literal=GQLGATE_DB_USER=svc_gql \
     --from-literal=GQLGATE_DB_PASSWORD='...'
   ```

4. `kubectl apply -k deploy/kubernetes`

Good to know:

- The config becomes a ConfigMap whose name contains a hash of its content, so
  a changed config rolls the pods. A config that does not start never replaces
  the running ones.
- Every pod has its own pool: check pods × `database.max_open_conns` against
  what the database allows. The limits under `server.subscriptions` count per
  pod as well.
- The autoscaler needs the metrics server, and the Deployment's `preStop` sleep
  needs Kubernetes 1.30.
- For subscriptions through an Ingress, raise its idle timeout; the
  [example](deploy/kubernetes/ingress.yaml) does so for ingress-nginx. The
  Ingress is commented out in `kustomization.yaml` until you set your host.

## Performance

Against the Go gateway on the same TiDB, config and container limits, with
50 concurrent clients over 100k posts and 300k comments, the Rust gateway uses
2.3 to 7 times less CPU per request (170 times less for introspection, which
it answers from a cache) and serves 3 to 16 times the requests per second on
gateway-bound queries, with far lower tail latency. Queries the database
dominates run at what TiDB delivers. The numbers, the method and the scripts
are in [`bench/gateway/`](bench/gateway/README.md).

What makes it fast, besides what the sections above describe (keyset pages,
batched relationships and nested aggregates through the foreign-key index,
only the selected columns read, prepared statements kept per connection,
parsed queries kept per role):

- the mimalloc allocator and foldhash for the maps hashed on every row;
- whole-program optimization in the image (fat LTO; `--build-arg
  RELEASE_LTO=thin` for faster builds while iterating on hooks);
- introspection answered from encoded responses kept per role schema.

It costs some space. The gateway binary is 15.0 MB against Go's 13.4 MB, and
the image is 70.9 MB on distroless glibc against Go's 48.4 MB on Alpine. An
idle gateway holds about 13.5 MiB against Go's 5 MiB, because mimalloc keeps
memory for reuse. Under load the two are close: 18 to 53 MiB for Rust against
12 to 65 MiB for Go. Both are ready about 0.7 s after start.

Two settings matter most on your side: `jwt.role_lookup.cache_seconds`
(otherwise every request looks the role up in the database), and indexes on
the columns your role filters and `where` clauses use.

The hand-written GraphQL engine and YAML reader were also measured against
standard crates ([`bench/RESULTS.md`](bench/RESULTS.md)). The GraphQL engine
parses and validates 2.4 to 9 times faster than apollo-parser,
apollo-compiler and async-graphql-parser. The YAML reader accepts and rejects
exactly what Go's yaml.v3 does on all 402 cases of the YAML test suite. Both
are kept because they give Go-identical behaviour and error messages.


## Testing

```sh
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
# or without a local Rust toolchain (the named volumes cache crates and builds):
docker run --rm -v "$PWD:/src" -v gqlgate-cargo:/usr/local/cargo/registry -v gqlgate-target:/target \
  -e CARGO_TARGET_DIR=/target -w /src rust:1-bookworm cargo test --workspace
```

Tests that need a database are skipped unless `GQLGATE_E2E_DSN` names a TiDB
server, as `user:password@tcp(host:port)/` (no database name needed).

<!-- TESTS -->

### End-to-end suite

[`crates/gqlgate/tests/e2e/`](crates/gqlgate/tests/e2e/main.rs) runs the real
gateway in-process against a live TiDB and drives it over HTTP and WebSocket as
different roles. It includes the negative RBAC cases: hidden columns, tables,
operators and relationships must be rejected, and row filters must hold on
every read and write path.

```sh
GQLGATE_E2E_DSN='root@tcp(127.0.0.1:4000)/' cargo test -p gqlgate --test e2e
```

(From a container, reach a TiDB on your machine with `--add-host
host.docker.internal:host-gateway` and `-e
"GQLGATE_E2E_DSN=root@tcp(host.docker.internal:4000)/"`.) Unset any
`GQLGATE_DB_*` variables first; the harness refuses to run if they would
redirect the gateway.

| File in `tests/e2e/` | Covers |
|---|---|
| `smoke.rs` | row filters, presets, cursor pagination, auth rejections |
| `harness_unit.rs` | the harness only ever creates and drops its own `gqlgate_e2e_*` databases |
| `integrity.rs` | same-named FKs, binary-key cursors, locked reads in mutations, hook ordering |
| `filter.rs`, `filter_joincols.rs` | string and custom operators, filter surface, relationship filters |
| `aggregate.rs` | aggregate functions, nested aggregates, 64-bit counts |
| `mutations.rs`, `mutations_keys.rs` | `returning`, write checks, error codes, response limits, unique keys |
| `modeling.rs`, `modeling_keys.rs` | views, logical keys, keyless tables, declared relationships, names, descriptions |
| `relkeys.rs` | collation-aware relationship keys, nested reads in multi-mutation requests |
| `runtime.rs` | role header, concurrent root fields, object fields, typed JSON |
| `native.rs` | native queries, argument presets, connections |
| `subscriptions.rs` | subscriptions over a real WebSocket, re-authentication, limits |

Isolation: each test gets its own database named
`gqlgate_e2e_<unix>_<rand>_<test>`, loaded from `testdata/blog.sql` (the demo
blog schema: FKs, JSON, `VECTOR`, UNIQUE email) and dropped at the end, so tests
run in parallel (at most 6 at a time) and never touch `appdb` or any other
database. Fixture SQL may not contain `USE` or `CREATE/DROP/ALTER DATABASE`.
Leftover `gqlgate_e2e_*` databases from killed runs are swept after 6 hours.
The database tests of the other crates use databases named `gqlgate_ut_*` in
the same way.

Writing a test:

```rust
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_posts_visibility() {
    // A fresh database and gateway; None without GQLGATE_E2E_DSN.
    let Some(env) = Env::new(Setup::default()).await else { return };
    let author = env.token("author", 2);  // HS256 token {role: author, sub: 2}
    let r = env.must_gql(&author, "{ posts_aggregate { count } }", json!({})).await;
    assert_eq!(r.int("posts_aggregate.count"), 4);
    // "" = anonymous. A hidden column: the negative RBAC case.
    env.gql("", "{ posts_connection { nodes { published } } }", json!({})).await.must_fail("published");
}
```

The default config mirrors the demo `gqlgate.yaml` roles (admin, author,
anonymous), with the role taken from the token's `role` claim. `Setup` adjusts
it: `roles_yaml`, `extra_yaml` (e.g. a `hooks:` block), `config_template`,
`fixtures`, `sql`, `config` (a closure over the parsed config), `registry`
(hooks and fields) and `debug`. `env.reload(roles)` rewrites the config file and
reloads it, and `env.reload_extra(yaml)` does the same for the extra block, e.g.
a `tables:` section. `env.db`, `env.exec` and `env.query_int` reach the private
database directly, to verify what actually happened. For subscriptions,
`env.dial_ws(auth_payload(&token))` connects and waits for the ack; then
`ws.subscribe(id, query, vars)`, `ws.next(id, within)`, `ws.quiet(duration)`
(asserts that nothing is pushed) and `ws.wait_close(within)` (close code and
reason).

## Limitations (deliberate, v1)

- Collection reads are cursor-only and ordered by the primary key; there's no
  arbitrary `order_by` on connections (that's the point: PK order is free on
  TiDB, arbitrary sorts aren't). Sort application-side, or add a covering index
  and query by it via `where`.
- Connections require a role-readable primary key or declared `primary_key`;
  otherwise only the bounded, unordered `<t>_list` (no paging) is offered.
  Declared keys and declared object relationships are not enforced by the
  database.
- No arbitrary `GROUP BY`/grouped aggregates yet (aggregates are whole-filter,
  or per parent row via `<rel>_aggregate`), no aggregate predicates in
  `where` (e.g. "authors with more than 5 posts"). Views are
  read-only and must be named in the config to be exposed.
- Subscriptions are live queries by polling (TiDB has no LISTEN/NOTIFY or
  triggers): each subscription runs its own query every interval, with no
  sharing between identical subscriptions, so N subscribers cost N queries per
  interval; size `max_connections`, `max_subscriptions_per_connection`,
  `max_concurrent_polls` and the intervals accordingly (aggregates over big
  tables deserve long ones). Changes between two polls that cancel out are
  never seen; there are no streaming (`_stream`) subscriptions, no custom
  subscription fields from `hooks/`, and only `graphql-transport-ws` (not the
  legacy `subscriptions-transport-ws` "graphql-ws" protocol).
- TiDB has no spatial/GIS types; use lat/lng columns + bounding-box filters, or
  `VECTOR` columns for similarity search.
- Schema is introspected once at startup (or on hot reload); restart after DDL
  changes that aren't picked up by a reload.
- GraphiQL loads its code (GraphiQL 6, React and the `graphql-ws` client it
  uses for subscriptions) from esm.sh, so it needs internet access in dev.
- Relationship filters nest at most 8 levels; custom operators take a single
  scalar argument (no list arguments).
- A role's select filter that doesn't resolve against its own table (see RBAC
  notes) disables relationship filters into that table for the role rather
  than failing startup; watch the startup log for the warning.
- `returning` and write checks need a primary key on the table; `returning`
  leaves out inserted rows whose key a column default (not `AUTO_INCREMENT`
  / `AUTO_RANDOM`) generates, and a check refuses such inserts unless the key
  is supplied. With `returning` or a check, an update/delete holds the keys
  of all matching rows in memory (written in chunks of 1000).
- Unique-key fields cover plain UNIQUE indexes on `NOT NULL` columns only (no
  nullable, prefix or expression indexes); their names (and the
  nearest-neighbor fields') follow the column field names but cannot be set
  individually.
- `SELECT … FOR UPDATE` only blocks in pessimistic transactions (TiDB's
  default); in optimistic mode a concurrent write to the same rows makes the
  commit fail with `extensions.code: conflict` instead.
- Typed JSON columns shape the output only: writes and `where` take plain
  JSON, the whole document is read, nested fields are not
  per-role, and an `Int` field is 32-bit (declare larger integers as `Float`
  or `JSON`).
- Concurrent root fields of one query are not snapshot-consistent with each
  other.
- Native queries are read-only, have no `_aggregate`/`_by_pk`, cannot be
  relationship targets, and their result columns are nullable unless
  declared (`TINYINT(1)` reads as `Int` unless declared `Boolean`). An
  aggregating statement is evaluated in full on every request and page.

## Differences from the Go version

The config file, the generated schema, the permissions, the error codes and the
cursors are meant to be the same, so that a gateway can be replaced without
changing its clients. These things differ on purpose.

**Corrections** (behaviour that changes on purpose: the Go version was wrong)

- **Security defaults.** A placeholder JWT secret stops the start (unless
  `jwt.allow_insecure_secret`), `leeway_seconds` is at most 300, an `iat` in
  the future is refused, RS* keys need 2048 bits, an integer identity id
  column takes only integer user ids, and response limits default to 10000
  rows and 10 MiB. `server.debug` no longer sends database messages to
  clients (that is `server.expose_db_errors`), and a failed role lookup no
  longer answers with the database's message. New, off by default:
  `jwt.max_token_lifetime_seconds` and `jwt.role_lookup.active_column`. See
  [JWT contract](#jwt-contract-for-your-signup-service) and
  [Response limits](#response-limits).

- **A null in a filter no longer matches every row.** The Go version dropped
  input-object fields whose variable was `null`, so `{id: {_eq: $id}}` with
  `$id = null` lost its comparison: queries returned every row, and
  `update_<t>` / `delete_<t>` changed or deleted every row the role could
  reach. Measured on the demo data, one such update rewrote all 100,005 posts.
  Now each of these is an error that names the field and changes nothing:
  - a `null` comparison value: `_eq _neq _gt _gte _lt _lte`, the string
    operators, JSON `_contains` and custom operators;
  - a `null` filter field: a column, a relationship, `_and`, `_or`, `_not`;
  - the same inside a variable that holds the whole `where`, in relationship
    filters, nested aggregates, subscriptions and mutations.
- **A column can be set to NULL.** `_set: {body: $v}` with `$v = null` sets
  `NULL`. The Go version dropped the column and, with nothing left, refused
  the `_set`. An insert with a `null` field now inserts `NULL` instead of the
  column default.
- **"Not sent" and "sent as null" differ, as GraphQL specifies.** A variable
  that is not sent leaves its input field out, so the field's default
  applies. A variable sent as `null` is `null` and does not take the
  default. The Go version treated both as "not sent". Sending `null` for a
  non-null variable now says `Variable "$v" of non-null type "Int!" must not
  be null.` instead of `... was not provided.`

- **A filter variable that was not sent no longer widens the filter.**
  `update_posts(where: {id: {_eq: $id}}, …)` or `delete_posts(where: {id:
  {_eq: $id}})` with `$id` forgotten dropped the condition and changed every
  row the role could reach (in Go, as in the GraphQL spec, an absent input
  field is left out). In a `where` it is now an error that names it
  (`where.id._eq: variable $id was not provided; …`); outside filters
  (`_set`, insert objects, arguments) an unsent variable is still left out.
- **`null` can be written in the query** (`_set: {body: null}`), as the
  GraphQL spec allows. graphql-go v0.8.1, and so the Go version, refused it
  as a syntax error (`Unexpected Name "null"`). It behaves like a variable
  sent as `null`: `NULL` in `_set` and inserts, an error in filters and for
  required (`!`) arguments and fields.
- **`first: 0` tells whether there is a next page.** The Go version always
  said `has_next_page: false`; now it is true when a row matches.
- **`_has_key` takes any key name.** The Go version spliced the key into a
  JSON path (`CONCAT('$.', ?)`): a key with a space failed with
  `database_error`, `"x.y"` looked up `y` inside `x`, and `"*"` matched any
  key. Keys are now compared literally.
- **Every error has an `extensions.code`.** The Go version coded database,
  permission, limit and timeout errors only. Parse and validation errors,
  filter, cursor and input errors, hook errors and requests refused with an
  HTTP status (`{"errors": [{"message": …, "extensions": {"code":
  "unauthorized"}}]}`) now have one too; the messages are unchanged. See
  [Errors](#errors).
- **`mutation_applied` marks partial failures.** A request whose second
  mutation field failed after the first committed answered like a plain
  failure (with `data: null` when the failed field was non-null). Now every
  error then carries `extensions.mutation_applied: true`.

See [Null values and variables](#null-values-and-variables).

**Improvements**

- **Only needed columns are read.** The Go version selects every column the
  role can read. This one selects the columns the query uses, plus the keys and
  join columns it needs itself.
- **Mutations with several root fields keep batching.** Each root field runs to
  the end, relationships included, before the next one starts. The Go version
  falls back to one query per parent row there.
- **Abandoned statements are stopped.** When a request times out or the client
  goes away, the statement still running in the database is ended with
  `KILL QUERY`.
- **Clear results for uncertain writes.** A timeout has
  `extensions.code: timeout`, and says so if a mutation was already applied. A
  connection that breaks during `COMMIT` gives `outcome_unknown: true`.
- **Stricter at startup.** A key that cannot work with the configured algorithm
  (wrong EC curve, too small RSA key) stops the start instead of failing every
  token later.
- **Integer claims beyond 2^53 are exact**, in row filters, checks, presets and
  role lookups. The Go version rounds them, so a filter on a large id
  (`AUTO_RANDOM` keys normally are) could match another user's row.
- **A misspelled key in a permission** (`colums:`) is reported in the startup
  log. The Go version ignores it silently.
- **Large and hostile queries** are bounded: nesting of 500 levels and the
  work spent on validation, besides `max_query_depth`, and the new
  `max_operations`, `max_aliases` and `max_query_cost`
  ([Request limits](#request-limits)). With their defaults, a document of
  more than 50 operations, an operation of more than 100 aliases or one that
  would read pages of 200 rows three levels deep is refused where the Go
  version ran it.
- **Request limits and response headers.** At most
  `max_concurrent_requests` GraphQL requests run at once (503 beyond),
  request bodies must arrive within `read_timeout_seconds` (408),
  connections are capped by `max_connections`, every response carries
  `Cache-Control: no-store`, `Referrer-Policy: no-referrer`,
  `X-Frame-Options: DENY` and a Content-Security-Policy, and introspection
  can be turned off (`server.introspection`, per role).
- **Panics in your code** answer "internal error"; the text is only logged.
- **Hot reload** also applies a changed `server.debug` to the log level and a
  changed secret to `sign_token`, and does not miss an edit made while the
  gateway starts or reloads.
- **The demo seeder keeps your data.** Like the Go version, `docker compose up`
  starts a demo TiDB and seeds it, but the seeder loads only an empty schema,
  so a restart keeps what you changed (`GQLGATE_SEED_FORCE=1` reloads). It
  also splits the SQL correctly around semicolons in strings and comments.
- **Operations**: `-healthcheck`, JSON logs, `RUST_LOG`, HTTP/2 without TLS, a
  distroless image and Kubernetes manifests.
- **Predictable output**: response fields come in the order they were
  requested, and of several config errors always the same one is reported
  first.

**Other differences**

- **Hooks are Rust.** Go hook files have to be rewritten. Each file fills a
  `Registry` passed to it instead of a global one, definitions of custom types
  are listed in `types`, new crates are added to `hooks/Cargo.toml` by hand, and
  a role resolver gets only the claims, not the request context.
- **Tokens must be strict base64url.** A token whose last character carries
  stray bits is rejected; Go accepts it.
- **RSA keys** above 8192 bits, and keys below 2048 bits (Go takes 1024 bits
  with RS256 and RS512), are not supported.
- **JSON**: `<`, `>` and `&` are not escaped as `\u003c` and so on in GraphQL
  responses (the decoded value is the same), and request JSON may nest at most
  512 levels.
- **`database.params`**: custom TLS config names and `serverPubKey` are
  rejected.
- **WebSocket**: operations are cancelled as soon as the socket starts closing,
  and text that is not UTF-8 closes the socket with 1007.
- **A request that contains SDL** (`type X { … }` and the like) is refused
  with `GraphQL cannot execute a request containing a …` also when that SDL
  uses an unknown directive; the Go version named the directive instead.
- **A POST needs `Content-Type: application/json`** (with or without a
  charset); anything else gets 415 `unsupported_media_type`. The Go version
  read any body as JSON, so a cross-site form or `text/plain` request (which a
  browser sends without a CORS preflight) could run a query or mutation.
- **Request errors carry codes.** The 400 answers to a malformed body or a
  missing query have `extensions.code: bad_request`, and the one to too deep
  a query `query_too_complex`; the messages are the same.
- **A batched request** (a JSON array) is answered `batched requests are not
  supported: send one operation per request` (400, `bad_request`), not with
  the Go type name `json: cannot unmarshal array into Go value of type
  server.graphqlRequest`.
- **Message texts** that quote the Go database driver or Go type names differ in
  a few places. Match on `extensions.code`, not on texts.

## Hardening notes

### Security defaults

- POST bodies are read only when declared `application/json` (no
  cross-site form or `text/plain` requests), up to 1 MiB, within 10 seconds
  (`read_timeout_seconds`); request headers within 10 seconds.
- A request is refused before it runs when it nests deeper than 15, has more
  than 50 operations, more than 100 aliases or costs more than 50000
  ([Request limits](#request-limits)).
- At most 4 x `max_open_conns` GraphQL requests run at once (503 beyond), at
  most 10000 connections are open, and dead HTTP/2 connections are found by
  pings.
- Every response carries `X-Content-Type-Options: nosniff`,
  `Cache-Control: no-store`, `Referrer-Policy: no-referrer`,
  `X-Frame-Options: DENY` and `Content-Security-Policy: frame-ancestors
  'none'`; the GraphiQL page gets a policy that allows only its CDN
  (esm.sh) and this host. `Strict-Transport-Security` is off until
  `hsts_max_age_seconds` is set (set it, or have the TLS proxy set it).
- GraphiQL is off unless `server.graphiql: true`. Introspection is on by
  default for compatibility: set `server.introspection: false` (or per role,
  `roles.<name>.introspection`) to refuse `__schema` and `__type` and leave
  "Did you mean …" out of validation errors. The schema is then no longer
  handed out, though a persistent caller can still probe for names.
- Responses are capped at 10000 rows and 10 MiB by default
  (`max_response_rows`, `max_response_bytes`); lower them for public APIs, and
  set -1 only where a client really needs unlimited responses.

### What else the gateway takes care of

All client input and JWT claim values are bound
as SQL parameters (never interpolated, not even keyset cursor keys, which TiDB
compares exactly against BIGINT PKs); the query-depth check measures each
fragment once, so a small fan-out fragment document can't cause exponential
CPU; hidden columns can't be probed through `where`, `_by_pk`, cursors, or
variables; the RBAC row filter is applied on every read path (connections,
aggregates, nested relationship aggregates, relationships, vector search, and
inside relationship filters, where each role filter is verified at startup to
bind only to its own table); LIKE wildcards in literal string operators are
escaped; aggregate and relationship selections are computed correctly even when
the client wraps them in fragments; vector search skips NULL-vector rows; DB
errors are masked from clients unless `server.expose_db_errors` is on; and identifier/name
collisions are rejected at startup rather than silently dropping an operation.
Native query arguments are bound per use (a `:name` is never spliced into the
SQL), the statement must be a single `SELECT`/`WITH` and only ever runs as a
derived table, and preset arguments cannot be set by the client. Writes are
checked inside their transaction (`insert/update.check`, NULL counts as a
failure), a delete's rows depend only on the delete permission even when
`returning` reads them through the select permission, unique-key lookups exist
only for columns the role may read and `_eq`-filter, expected database errors
carry codes without leaking the database's message, and response row/byte
limits bound alias and relationship fan-out. A role header can only select a
configured role from the caller's allowed list (403 otherwise, and never for
unauthenticated requests); keep `allowed_roles_column` and
`allowed_roles_table` out of the insert/update permissions of every role that
must not escalate (see "Role selection"), since a role that writes them grants
itself roles; hook object fields exist only for roles that can read the columns
they consume; mistyped stored JSON yields a coded field error, never a crash;
concurrent root fields are capped per request below the pool size; and a
subscription is an ordinary query of the role re-run per poll, validated and
depth-checked like a request, re-validated after a reload, with a fresh
timeout, dataloader and row budget each time, on a socket that only accepts the
configured origins (whole origins, scheme included), authenticates before any
operation, is only kept for a role that can subscribe, counts against
per-caller and gateway-wide caps (unauthenticated sockets against a separate
pending cap), shares a bounded number of pooled connections with the other
polls, and closes when its token expires, a periodic re-check of the token and
role lookup fails, or a reload disables subscriptions.

Authentication is hardened too: placeholder and low-variety HS* secrets stop
the start, RSA keys need 2048 bits, `leeway_seconds` is capped at 300 and
future `iat` values are refused, `jwt.max_token_lifetime_seconds` can cap how
long a token stays valid, `jwt.role_lookup.active_column` locks deactivated
users out on their next request and WebSocket re-check, an integer identity
id column only matches integer user ids (no `"1 OR 1=1"` cast to user 1), and
identity lookup failures do not reveal the database's message. The demo's
`signin` hook answers an unknown user and a wrong password alike and in the
same time, says "account is disabled" only after a correct password, and
refuses a username for 5 minutes after 5 failures (per process; put a rate
limit per client address in front of the gateway too); the codes
`invalid_credentials`, `account_disabled` and `too_many_attempts` tell
these apart without the message. The demo
`gqlgate.yaml` is for development: it turns on GraphiQL, `debug`,
`expose_db_errors`, hot reload, CORS `*` and `allow_insecure_secret`, and the
gateway warns about each of them at startup.
