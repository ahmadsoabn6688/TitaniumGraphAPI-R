# Notes for AI agents and new developers

GQL Gate serves a role-aware GraphQL API over the tables of one **TiDB**
schema, configured by one YAML file (`gqlgate.yaml`). It is the Rust version
of the Go gateway `gqlgate`; `README.md` is the full reference.

## Pick the guide for your task

| Task | Read |
|---|---|
| Deploy it (Docker Compose, plain Docker, Kubernetes), run it, troubleshoot it | [docs/DEPLOYMENT.md](docs/DEPLOYMENT.md) |
| Build a UI or client against the API (queries, filters, pages, bulk mutations, errors, subscriptions) | [docs/API-GUIDE.md](docs/API-GUIDE.md) |
| Configure roles, JWTs, relationships, native queries, limits | `README.md`, section "The YAML config" and the sections after it |
| Add custom logic | `README.md`, "Custom hooks & fields": hooks are Rust files in `hooks/src/`, compiled into the image |

## Ground rules

- TiDB only. Hooks are Rust only.
- Change behaviour through `gqlgate.yaml` and `hooks/` before changing the
  gateway's code.
- Keep `server.graphiql`, `server.debug` and `server.hot_reload` off outside
  development, and never deploy with the demo JWT secret (the gateway refuses
  the known placeholders unless `jwt.allow_insecure_secret: true`).
- Every behaviour change needs a test, and the README section that describes
  the behaviour must stay true.

## Build and test

You do not need a local Rust toolchain: the Dockerfile compiles everything.

```sh
docker compose up --build          # demo TiDB + seed + gateway on :8080
```

With a Rust toolchain (or inside the `rust:1-bookworm` image), from the
repository root:

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
GQLGATE_E2E_DSN='root@tcp(127.0.0.1:4000)/' cargo test --workspace
```

The end-to-end tests need a TiDB they may create and drop databases in
(the compose demo's TiDB works). Each test uses its own randomly named
database, so test runs can share one TiDB. Without `GQLGATE_E2E_DSN` the
tests that need TiDB are skipped.

## Layout

```
cmd/gqlgate/      the gqlgate and gqlgate-seed binaries
crates/gqlgate/   the library: open, reload, serve; end-to-end tests in tests/e2e
crates/server/    HTTP, WebSocket, GraphiQL page (src/graphiql.html), limits
crates/schema/    per-role GraphQL schema and the SQL it runs
crates/graphql/   the GraphQL engine: parser, validation, execution
crates/auth/      JWTs, role header, role lookup
crates/rbac/      permissions and row filters
crates/catalog/   reads TiDB's information_schema
crates/db/        TiDB connection pool
crates/config/    YAML loading and validation
hooks/            your Rust hooks, compiled in
deploy/           Kubernetes manifests (production set and a demo)
bench/            Go/Rust parity test and benchmarks
```
