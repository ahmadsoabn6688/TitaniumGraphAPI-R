# Deploying GQL Gate

This runbook deploys the GQL Gate gateway (a Rust GraphQL gateway over TiDB)
with Docker Compose or Kubernetes. Follow it from top to bottom, or jump to the
part you need. Every step gives the command, what it prints, and how to check
that it worked.

The [README](../README.md) is the reference for the config file and the API.
This file covers getting the gateway running and keeping it running.

Contents:

1. [Prerequisites](#1-prerequisites)
2. [Demo in one command (Docker Compose)](#2-demo-in-one-command-docker-compose)
3. [Against your own TiDB](#3-against-your-own-tidb)
4. [Hooks and rebuilds](#4-hooks-and-rebuilds)
5. [Build, push and run the image](#5-build-push-and-run-the-image)
6. [Kubernetes](#6-kubernetes)
7. [Configuration that matters in production](#7-configuration-that-matters-in-production)
8. [Operations](#8-operations)
9. [Troubleshooting](#9-troubleshooting)
10. [Production checklist](#10-production-checklist)

## Conventions

- Run every command from the root of this repository (the folder that holds
  `docker-compose.yml`), unless a step says otherwise.
- Commands are for a POSIX shell: bash or zsh on Linux and macOS, Git Bash or
  WSL on Windows.
- **Git Bash on Windows:** run `export MSYS_NO_PATHCONV=1` once per shell
  before any `docker` or `kubectl` command that names a path inside a
  container. Without it, Git Bash rewrites `/etc/gqlgate/gqlgate.yaml` to
  `C:/Program Files/Git/etc/gqlgate/gqlgate.yaml` and the command fails (see
  [Troubleshooting](#9-troubleshooting)).
- "Expect" shows real output. Timestamps, ids, tokens and sizes differ on your
  machine.
- The demo JWT secret `dev-secret-change-me-0123456789abcdef` is public. Use it
  only for the demo. The gateway accepts it only because the demo
  `gqlgate.yaml` sets `jwt.allow_insecure_secret: true`; any config without
  that line refuses it at startup ([3.2](#32-the-jwt-secret)).

## 1. Prerequisites

| You want | You need |
|---|---|
| The demo, or the gateway with Docker | Docker with the Compose plugin |
| Kubernetes | `kubectl` and a cluster. For a local try: Docker Desktop's Kubernetes, kind or minikube. The production manifests need Kubernetes 1.30 or later (the `preStop` sleep action) and, for autoscaling, the metrics server |
| Generating a secret | `openssl` (any tool that prints 32 random bytes works) |
| Querying from the shell | `curl` |

You do **not** need a Rust toolchain: the `Dockerfile` compiles the gateway
inside the build.

Check:

```sh
docker version --format '{{.Server.Version}}'
docker compose version
```

Expect a server version (for example `29.9.2`) and
`Docker Compose version v2.x` or later. An error such as
`Cannot connect to the Docker daemon` means Docker is not running: start it and
run the check again.

For Kubernetes:

```sh
kubectl version
kubectl config current-context
```

Expect a `Server Version:` line and the name of the cluster you mean to use.

## 2. Demo in one command (Docker Compose)

### 2.1 Start

```sh
docker compose up --build -d --wait
```

`up --build` alone works too: it stays in the foreground and streams the logs
(stop it with ctrl-c). `-d --wait` returns when the gateway is healthy, which
suits scripts and agents.

Expect (after the build output):

```
 Container <project>-tidb-1 Healthy
 Container <project>-seed-1 Exited
 Container <project>-gqlgate-1 Healthy
```

and exit code 0. `<project>` is the folder name in lower case, for example
`titaniumgraphapi-r`.

**Build time.** The first build compiles the whole workspace with
whole-program optimization (fat LTO). It took 6 to 13 minutes on a developer
laptop. Later builds reuse the cached layers: with unchanged sources,
`up --build` finishes in about 15 seconds. On a machine short of memory see
[4.3](#43-build-arguments).

### 2.2 What runs

| Service | Image | What it does | Host port |
|---|---|---|---|
| `tidb` | `pingcap/tidb:v8.5.6` | A single TiDB (user `root`, no password). Its data lives in the volume `<project>_tidb-data` | `127.0.0.1:4000` (SQL), `127.0.0.1:10080` (status): this machine only, not the network |
| `seed` | `gqlgate:local` | Runs `gqlgate-seed` once: waits for TiDB, then loads [`example/seed.sql`](../example/seed.sql) (schema `appdb`, a small blog). Leaves a schema that already has tables alone. Exits with code 0 | none |
| `gqlgate` | `gqlgate:local` | The gateway. Starts after `seed` exits successfully, reads [`gqlgate.yaml`](../gqlgate.yaml) (mounted read-only at `/etc/gqlgate/gqlgate.yaml`), introspects `appdb`, serves `http://localhost:8080/graphql` | `8080` |

`seed` and `gqlgate` share one image, built from the `Dockerfile`. The gateway
runs with a read-only file system, no capabilities and `no-new-privileges`.

### 2.3 Verify

Containers:

```sh
docker compose ps -a --format '{{.Service}} {{.Status}}'
```

Expect:

```
gqlgate Up 2 seconds (healthy)
seed Exited (0) 2 seconds ago
tidb Up 8 seconds
```

`seed` must show `Exited (0)`. `gqlgate` must show `(healthy)`.

Health:

```sh
curl -s localhost:8080/healthz; echo
```

Expect `ok`. The gateway listens only after it reached the database and read
its schema, so `ok` means it can serve.

Seeder log:

```sh
docker compose logs seed
```

Expect, on the first start:

```
seed-1  | seed: waiting for database...
seed-1  | executed 16 statements from /etc/gqlgate/seed.sql
```

and on later starts:

```
seed-1  | seed: schema "appdb" already has tables; left as is (GQLGATE_SEED_FORCE=1 reloads it)
```

Gateway log:

```sh
docker compose logs gqlgate | head -9
```

Expect:

```
gqlgate-1  | ... WARN development setting on: server.graphiql (GET serves the GraphiQL IDE)
gqlgate-1  | ... WARN development setting on: server.debug (SQL statements are logged with their arguments, which are user data)
gqlgate-1  | ... WARN development setting on: server.expose_db_errors (clients see the database's own error messages)
gqlgate-1  | ... WARN development setting on: server.hot_reload (edits of the config file take effect while serving)
gqlgate-1  | ... WARN development setting on: server.cors.allowed_origins "*" (any web site may call the API from a browser)
gqlgate-1  | ... WARN development setting on: jwt.allow_insecure_secret (the token secret may be a published placeholder)
gqlgate-1  | ... WARN development setting on: database TLS off for a remote host (add tls=true to database.params)
gqlgate-1  | ... INFO gqlgate listening addr=http://0.0.0.0:8080/graphql schema=appdb tables=7 roles=3 graphiql=true hot_reload=true
gqlgate-1  | ... INFO watching config for changes path=/etc/gqlgate/gqlgate.yaml interval=2s
```

The seven `WARN development setting on:` lines are expected for the demo: the
gateway logs one for every development setting that is on. A production
config should start without them ([8.2](#82-logs)).

A GraphQL query without a token (the `anonymous` role):

```sh
curl -s localhost:8080/graphql -H 'Content-Type: application/json' \
  -d '{"query":"{ _role posts_connection(first: 2) { nodes { id title } } }"}'; echo
```

Expect, on fresh demo data:

```json
{"data":{"_role":"anonymous","posts_connection":{"nodes":[{"id":1,"title":"Notes on the Analytical Engine"},{"id":3,"title":"Compilers for humans"}]}}}
```

GraphiQL: open http://localhost:8080/graphql in a browser. From the shell:

```sh
curl -s -o /dev/null -w '%{http_code} %{content_type}\n' -H 'Accept: text/html' localhost:8080/graphql
```

Expect `200 text/html; charset=utf-8`. GraphiQL loads its scripts from
esm.sh, so the browser needs internet access.

### 2.4 Mint a development token

The demo config resolves the role from the `users` table (`jwt.role_lookup`),
so `-print-token` takes a **user id**. In the demo, user `1` is an author and
user `4` an admin.

```sh
TOKEN=$(docker compose exec -T gqlgate gqlgate -config /etc/gqlgate/gqlgate.yaml -print-token 1)
echo "$TOKEN"
```

Expect one line of the form `eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJ...`
(about 140 characters). Its payload is `{"exp":...,"iat":...,"sub":1}`. It is
valid for 24 hours; `-ttl 1h30m` changes that.

Use it:

```sh
curl -s localhost:8080/graphql -H 'Content-Type: application/json' \
  -H "Authorization: Bearer $TOKEN" \
  -d '{"query":"{ _role posts_connection(first: 2) { nodes { id title } } }"}'; echo
```

Expect:

```json
{"data":{"_role":"author","posts_connection":{"nodes":[{"id":1,"title":"Notes on the Analytical Engine"},{"id":2,"title":"Draft: poetry and math"}]}}}
```

The author sees published posts and their own drafts (post 2 is Ada's
draft). As admin (user 4):

```sh
ADMIN=$(docker compose exec -T gqlgate gqlgate -config /etc/gqlgate/gqlgate.yaml -print-token 4)
curl -s localhost:8080/graphql -H 'Content-Type: application/json' \
  -H "Authorization: Bearer $ADMIN" \
  -d '{"query":"{ _role users_by_email(email: \"ada@example.com\") { name metadata { tier tags } } }"}'; echo
```

Expect:

```json
{"data":{"_role":"admin","users_by_email":{"name":"Ada Lovelace","metadata":{"tier":"gold","tags":["founder"]}}}}
```

In GraphiQL, paste `{"Authorization": "Bearer <token>"}` into the Headers tab.
The README's [Quickstart](../README.md#quickstart) lists more queries to try.

Every POST must send `Content-Type: application/json`. Without it the gateway
answers HTTP 415:

```sh
curl -s localhost:8080/graphql -d '{"query":"{ _role }"}'; echo
```

```json
{"errors":[{"message":"Content-Type must be application/json","extensions":{"code":"unsupported_media_type"}}]}
```

`-print-token 3` prints a token too, but user 3 (`alan`) is inactive
(`users.is_active = 0`), so the gateway refuses that token with HTTP 403
`no identity found for token sub "3"`.

### 2.5 Stop, reset, remove

| Goal | Command | Check |
|---|---|---|
| Stop, keep the data | `docker compose stop` | `docker compose ps` lists nothing running |
| Start again | `docker compose up -d --wait` | `curl -s localhost:8080/healthz` prints `ok` |
| Reload the demo data (drops and recreates `appdb`) | `docker compose run --rm -e GQLGATE_SEED_FORCE=1 seed` | prints `executed 16 statements from /etc/gqlgate/seed.sql` |
| Remove containers and network, keep the data | `docker compose down` | `docker volume ls` still lists `<project>_tidb-data` |
| Remove everything, data included | `docker compose down -v` | prints `Volume <project>_tidb-data Removed`; `docker volume ls` no longer lists it |

`down -v` deletes the demo database for good.

### 2.6 Run on other host ports

If ports 8080 or 4000 are taken (by another stack or another copy of this
demo), add an override file instead of editing `docker-compose.yml`. Save this
as `compose.ports.yaml`:

```yaml
services:
  tidb:
    ports: !override
      - "127.0.0.1:14000:4000"
  gqlgate:
    ports: !override
      - "18080:8080"
```

`!override` replaces the port list; without it Compose adds the new ports to
the old ones and still binds 8080. Older Compose versions do not know the tag
and reject the file; this was tested with Compose v5.6.0. Start a separate
project with it:

```sh
docker compose -p gqlgate-alt -f docker-compose.yml -f compose.ports.yaml up --build -d --wait
curl -s localhost:18080/healthz; echo
```

Expect `ok`. Every later command for this copy needs the same `-p gqlgate-alt`
(and, for `up` and `run`, the same `-f` options). Remove it with
`docker compose -p gqlgate-alt down -v`.

Both projects build the image `gqlgate:local`. When two checkouts with
different `hooks/` share one Docker, also set `image:` for `seed` and `gqlgate`
in the override file (for example `image: gqlgate-alt:local`), so that one
build does not retag the other's image.

## 3. Against your own TiDB

### 3.1 Where the connection comes from

Two places, and the environment wins:

| Setting | YAML (`gqlgate.yaml`) | Environment (wins) |
|---|---|---|
| Host | `database.host` | `GQLGATE_DB_HOST` |
| Port | `database.port` | `GQLGATE_DB_PORT` |
| User | `database.user` | `GQLGATE_DB_USER` |
| Password | `database.password` | `GQLGATE_DB_PASSWORD` (an empty value counts: it sets an empty password) |
| Schema | `database.schema` | `GQLGATE_DB_SCHEMA` |
| Startup retry window (seconds) | `database.startup_wait_seconds` | `GQLGATE_WAIT_DB` |
| TLS and driver options | `database.params`, for example `tls=true` | none |

The other variables: `GQLGATE_JWT_SECRET` (read by the shipped configs as
`${GQLGATE_JWT_SECRET}`), `GQLGATE_LOG_FORMAT=json` and `RUST_LOG`. The full
table is in the README,
[Command line and environment](../README.md#command-line-and-environment).

`${NAME}` works anywhere in the YAML. A variable the file names but the
environment does not set stops the gateway (it never becomes an empty string).

### 3.2 The JWT secret

`jwt.secret` with HS256/384/512 must be at least 32 bytes and random.
Generate one:

```sh
openssl rand -base64 48
```

Expect 64 characters. (`openssl rand -hex 32`, 64 hex characters, works
too.) Anyone who knows the secret can sign tokens the gateway accepts, with
any user id or role.

The gateway refuses to start with a secret that looks like a placeholder
(it contains `change-me`, `changeme`, `replace-me` or `example`) or has fewer
than 10 distinct characters:

```
gqlgate: jwt.secret looks like a placeholder (it contains "change-me"): anyone who knows it can sign tokens for any user. Generate a secret with `openssl rand -base64 48` (jwt.allow_insecure_secret: true accepts it anyway, for a local demo only)
```

`jwt.allow_insecure_secret: true` turns that check off. The demo
`gqlgate.yaml` sets it because Compose passes the public demo secret. Remove
that line from any config you deploy. Keep it out of git and out of the
image; pass it through the environment, `.env` or a secret store. Your sign-in
service signs tokens with the same secret (see the README,
[JWT contract](../README.md#jwt-contract-for-your-signup-service)). For RS* or
ES* keys, set `jwt.public_key_file` instead (see
[The YAML config](../README.md#the-yaml-config)). RSA keys must have 2048 to
8192 bits; a smaller one stops the start
(`gqlgate: jwt.public_key_file holds a 1024-bit RSA key but RS256 needs one of 2048 to 8192 bits`).

### 3.3 Connect the Compose gateway to your TiDB

1. Create `.env` next to `docker-compose.yml` (it is git-ignored):

   ```sh
   cp .env.example .env
   ```

2. Edit `.env`. Set your secret and uncomment the `GQLGATE_DB_*` lines:

   ```sh
   GQLGATE_JWT_SECRET=<output of openssl rand -hex 32>
   GQLGATE_DB_HOST=my-tidb.internal
   GQLGATE_DB_PORT=4000
   GQLGATE_DB_USER=svc_gql
   GQLGATE_DB_PASSWORD=<password>
   GQLGATE_DB_SCHEMA=mydb
   ```

   A TiDB on the same machine is `host.docker.internal` from inside the
   container.

3. Replace the `tables:`, `native_queries:` and `roles:` sections of
   `gqlgate.yaml` with your own (see [3.4](#34-a-minimal-config)). The gateway
   checks every table and column it names against the real schema and refuses
   to start when one is missing. Delete the line
   `allow_insecure_secret: true`, so that a placeholder secret cannot slip
   through.

4. Unless your schema has the demo's `users` table and you want the demo's
   `signup` and `signin` mutations, delete `hooks/src/auth.rs` (see
   [3.5](#35-the-demo-auth-hook)).

5. Start only the gateway. `--no-deps` leaves out the demo `tidb` and `seed`:

   ```sh
   docker compose up --build -d --no-deps gqlgate
   ```

   One-off instead of `.env`: put the variables in front of the command,

   ```sh
   GQLGATE_DB_HOST=my-tidb.internal GQLGATE_DB_PORT=4000 GQLGATE_DB_USER=svc_gql GQLGATE_DB_PASSWORD=... GQLGATE_DB_SCHEMA=mydb docker compose up --build -d --no-deps gqlgate
   ```

6. Check:

   ```sh
   docker compose ps --format '{{.Service}} {{.Status}}'
   docker compose logs gqlgate | head -3
   curl -s localhost:8080/healthz; echo
   ```

   Expect `gqlgate Up ... (healthy)`, the line
   `INFO gqlgate listening addr=http://0.0.0.0:8080/graphql schema=mydb tables=<n> roles=<n> ...`,
   and `ok`.

The demo seeder never touches your database. Its own config
([`example/gqlgate.demo-seed.yaml`](../example/gqlgate.demo-seed.yaml)) is
pinned to the host `tidb`, Compose passes it no `GQLGATE_DB_*` variables, and
it refuses any host that is not local (see [8.7](#87-the-seeders-safety-switches)).

### 3.4 A minimal config

This is the README's minimal config (from
[Point it at your own TiDB](../README.md#point-it-at-your-own-tidb)): the token
carries the role, and one `admin` role reads every table.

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

`server.host: 0.0.0.0` is required in a container; the default `127.0.0.1`
is not reachable through a published port.

Without `role_lookup`, `-print-token` takes the role, and the user id goes in
`-claims`:

```sh
TOKEN=$(docker compose exec -T gqlgate gqlgate -config /etc/gqlgate/gqlgate.yaml -print-token admin -claims '{"sub": 1}')
curl -s localhost:8080/graphql -H 'Content-Type: application/json' \
  -H "Authorization: Bearer $TOKEN" -d '{"query":"{ _role }"}'; echo
```

Expect `{"data":{"_role":"admin"}}`. Without a token this config answers
HTTP 401 `{"errors":[{"message":"missing Authorization header","extensions":{"code":"unauthorized"}}]}`,
because it has no `jwt.anonymous_role`.

For production values on top of this, start from
[`deploy/kubernetes/gqlgate.yaml`](../deploy/kubernetes/gqlgate.yaml) and see
[section 7](#7-configuration-that-matters-in-production).

### 3.5 The demo auth hook

`hooks/src/auth.rs` is compiled into the image by default. It adds `signup` and
`signin` mutations for the demo's `users` table and grants them to a role named
`anonymous`. With a config that has no `anonymous` role (such as the minimal
config above), the gateway does not start:

```
gqlgate: custom field "signup" allows role "anonymous", which is not defined under roles:
```

Fix: delete `hooks/src/auth.rs` and rebuild (`docker compose up --build -d --no-deps gqlgate`).
Keep it only if your schema matches the demo's `users` table and you want those
mutations.

### 3.6 A database user with least privilege

The gateway needs to read the schema and run the statements your roles allow.
A user with `SELECT, INSERT, UPDATE, DELETE` on the schema is enough to start
and serve the demo config, native queries included:

```sql
CREATE USER 'svc_gql'@'%' IDENTIFIED BY '<password>';
GRANT SELECT, INSERT, UPDATE, DELETE ON mydb.* TO 'svc_gql'@'%';
```

Give it only `SELECT` if no role writes. For TLS (TiDB Cloud, for example), set
`database.params: "tls=true"` in the YAML.

## 4. Hooks and rebuilds

### 4.1 When to rebuild

| You changed | Do |
|---|---|
| `gqlgate.yaml` (roles, tables, filters, limits) | Nothing, while `server.hot_reload: true`: the gateway reloads it within `reload_interval_seconds` (default 2). Some keys need a restart, see [8.3](#83-hot-reload) |
| A file in `hooks/src/` (added, edited, removed) | `docker compose up --build -d gqlgate` |
| Rust sources, `Cargo.toml`, `Cargo.lock` | `docker compose up --build -d gqlgate` |
| A crate added to `hooks/Cargo.toml` | `docker compose up --build -d gqlgate` (see below) |
| `example/seed.sql` | `docker compose up --build -d`, then `docker compose run --rm -e GQLGATE_SEED_FORCE=1 seed` |

A crate you add to `hooks/Cargo.toml` is added to `Cargo.lock` by the build;
every version `Cargo.lock` already pins stays. Commit `Cargo.lock` with the
change so that later builds use the same versions.

Each `.rs` file in `hooks/src/` (except `lib.rs`) is compiled in. The samples
`hooks/src/avatar.rs.sample` and `hooks/src/signup.rs.sample` are not, until
you rename them to `.rs`. How to write hooks: README,
[Custom hooks & fields](../README.md#custom-hooks--fields-the-hooks-directory).

Check after a rebuild:

```sh
docker compose ps --format '{{.Service}} {{.Status}}'
curl -s localhost:8080/healthz; echo
```

Expect `gqlgate Up ... (healthy)` and `ok`.

### 4.2 Faster builds while iterating

The image uses fat LTO: the fastest gateway, but a slow final link. While you
work on hooks, build with thin LTO:

```sh
docker compose build --build-arg RELEASE_LTO=thin gqlgate
docker compose up -d --no-build gqlgate
```

Expect the build to end with `Image gqlgate:local Built`, then the gateway to
start as in [2.3](#23-verify).

The first thin build rebuilds the dependencies too (the LTO setting is part of
every layer): 7.6 minutes on the test machine. After that, a change in
`hooks/` recompiles only `hooks/` and the command: 2.4 minutes on the same
machine. Build release images with the default (`fat`): leave the argument
out.

### 4.3 Build arguments

| Argument | Default | Use |
|---|---|---|
| `RELEASE_LTO` | `fat` | `thin` for faster builds while iterating |
| `CARGO_BUILD_JOBS` | `default` | `2` on a machine short of memory |

Both go to `docker compose build --build-arg NAME=value` or
`docker build --build-arg NAME=value`.

## 5. Build, push and run the image

### 5.1 Build

```sh
docker build -t gqlgate:1.0.0 .
```

Expect the build to end with `naming to docker.io/library/gqlgate:1.0.0`.
Check:

```sh
docker image ls gqlgate:1.0.0
```

Expect a size of about 71 MB (`70.9MB`). The image is distroless (glibc and
CA certificates, no shell, no package manager) and runs as user 65532. It holds:

| Path | What |
|---|---|
| `/usr/local/bin/gqlgate` | the gateway (the entrypoint) |
| `/usr/local/bin/gqlgate-seed` | the demo seeder |
| `/usr/share/gqlgate/demo/` | `seed.sql`, `gqlgate.demo-seed.yaml`, `gqlgate.yaml`: the demo, used by Compose and `deploy/kubernetes-demo` |

The default command is `-config /etc/gqlgate/gqlgate.yaml`. Your config is
**not** baked in: mount it there. The image's `HEALTHCHECK` runs
`gqlgate -healthcheck -config /etc/gqlgate/gqlgate.yaml`.

### 5.2 Push to a registry

```sh
docker tag gqlgate:1.0.0 registry.example.com/gqlgate:1.0.0
docker push registry.example.com/gqlgate:1.0.0
```

Replace `registry.example.com` with your registry (log in first with
`docker login <registry>`). Expect the push to end with
`1.0.0: digest: sha256:... size: ...`. Check that the registry has it:

```sh
docker pull registry.example.com/gqlgate:1.0.0
```

Expect `registry.example.com/gqlgate:1.0.0` as the last line. Use a new tag
for every build; do not reuse `latest`, so that you can roll back by tag.

### 5.3 Run with plain docker run

Against a TiDB whose port 4000 is published on this machine:

```sh
docker run -d --name gqlgate -p 8080:8080 \
  --add-host host.docker.internal:host-gateway \
  -v "$PWD/gqlgate.yaml:/etc/gqlgate/gqlgate.yaml:ro" \
  -e GQLGATE_JWT_SECRET="$(openssl rand -base64 48)" \
  -e GQLGATE_DB_HOST=host.docker.internal \
  -e GQLGATE_DB_PORT=4000 \
  --read-only --cap-drop ALL --security-opt no-new-privileges:true \
  gqlgate:1.0.0
```

The root `gqlgate.yaml` names the host `tidb`, which exists only inside the
Compose network; `GQLGATE_DB_HOST` points it elsewhere. Alternatively mount
[`example/gqlgate.docker.yaml`](../example/gqlgate.docker.yaml), which already
uses `host.docker.internal`. That file does not set
`jwt.allow_insecure_secret`, so it refuses the demo secret: pass a generated
one, as above.

Check:

```sh
sleep 5
docker ps --filter name=gqlgate --format '{{.Status}}'
curl -s localhost:8080/healthz; echo
```

Expect `Up ... (healthy)` and `ok`. Remove it with `docker rm -f gqlgate`.

## 6. Kubernetes

Two sets of manifests, both for `kubectl apply -k` (kustomize is built into
`kubectl`):

| Directory | For | Contents |
|---|---|---|
| [`deploy/kubernetes/`](../deploy/kubernetes/kustomization.yaml) | production | `deployment.yaml`, `service.yaml`, `hpa.yaml`, `pdb.yaml`, `ingress.yaml` and `networkpolicy.yaml` (both optional, commented out in `kustomization.yaml`), `gqlgate.yaml` (the config, turned into a ConfigMap), `secret.example.yaml` (an example only, not applied) |
| [`deploy/kubernetes-demo/`](../deploy/kubernetes-demo/kustomization.yaml) | a local try | the production set plus a namespace `gqlgate-demo`, a TiDB (`tidb.yaml`, data in an `emptyDir`), a seed Job (`seed-job.yaml`) and a generated demo Secret; one gateway pod, no autoscaler |

### 6.1 The demo on a local cluster

1. Build the image under the name the demo expects:

   ```sh
   docker build -t gqlgate:local .
   ```

2. Make the image visible to the cluster:

   | Cluster | Command |
   |---|---|
   | kind | `kind load docker-image gqlgate:local` (add `--name <cluster>` if it is not called `kind`) |
   | minikube | `minikube image load gqlgate:local` |
   | Docker Desktop | none listed in the README (not tested here) |

   The manifests use `imagePullPolicy: IfNotPresent`, so the cluster uses the
   loaded image and never pulls `gqlgate:local`.

3. Apply:

   ```sh
   kubectl apply -k deploy/kubernetes-demo
   ```

   Expect:

   ```
   namespace/gqlgate-demo created
   configmap/gqlgate-config-<hash> created
   secret/gqlgate-secrets-<hash> created
   service/gqlgate created
   service/tidb created
   deployment.apps/gqlgate created
   deployment.apps/tidb created
   poddisruptionbudget.policy/gqlgate created
   job.batch/gqlgate-seed created
   ```

4. Wait:

   ```sh
   kubectl -n gqlgate-demo wait --for=condition=complete job/gqlgate-seed --timeout=180s
   kubectl -n gqlgate-demo rollout status deploy/gqlgate --timeout=300s
   kubectl -n gqlgate-demo get pods
   ```

   Expect `job.batch/gqlgate-seed condition met`,
   `deployment "gqlgate" successfully rolled out`, and:

   ```
   NAME                       READY   STATUS      RESTARTS   AGE
   gqlgate-<hash>             1/1     Running     0          23s
   gqlgate-seed-<id>          0/1     Completed   0          22s
   tidb-<hash>                1/1     Running     0          23s
   ```

   The gateway pod can start while the seed Job is still creating tables. It
   does not exit then: it retries for up to `startup_wait_seconds` (60), and
   its log shows
   `WARN database/schema not ready (attempt N), retrying in 2s: tables.post_stats: "post_stats" is not among the exposed tables/views of schema "appdb"`
   until the tables exist. So `RESTARTS` stays `0`. (Earlier versions exited
   on that error and restarted once.)

5. Reach it:

   ```sh
   kubectl -n gqlgate-demo port-forward svc/gqlgate 8080:80
   ```

   This blocks; run the checks in a second shell (or append `&`). If port 8080
   is taken, use another local port, for example `18090:80`, and change the
   URLs below to match.

6. Check:

   ```sh
   curl -s localhost:8080/healthz; echo
   TOKEN=$(kubectl -n gqlgate-demo exec deploy/gqlgate -- gqlgate -config /usr/share/gqlgate/demo/gqlgate.yaml -print-token 1)
   curl -s localhost:8080/graphql -H 'Content-Type: application/json' \
     -H "Authorization: Bearer $TOKEN" \
     -d '{"query":"{ _role posts_connection(first: 2) { nodes { id title } } }"}'; echo
   ```

   Expect `ok`, then:

   ```json
   {"data":{"_role":"author","posts_connection":{"nodes":[{"id":1,"title":"Notes on the Analytical Engine"},{"id":2,"title":"Draft: poetry and math"}]}}}
   ```

   The demo pod runs the config baked into the image
   (`/usr/share/gqlgate/demo/gqlgate.yaml`, GraphiQL on, the public demo
   secret allowed), not the ConfigMap. Its logs are JSON lines
   (`GQLGATE_LOG_FORMAT=json` from the Deployment) and start with the
   `development setting on` warnings of [2.3](#23-verify). GraphiQL is on
   http://localhost:8080/graphql.

7. Remove it:

   ```sh
   kubectl delete namespace gqlgate-demo
   ```

   Expect `namespace "gqlgate-demo" deleted`. The demo TiDB keeps its data in
   the pod, so it is gone with the namespace.

### 6.2 Production: how the pieces fit

- **Image.** `deployment.yaml` names the image `gqlgate`; `kustomization.yaml`
  rewrites it to `registry.example.com/gqlgate:1.0.0`. Set your registry and
  tag there (or in an overlay, [6.3](#63-production-deploy)).
- **Config.** `deploy/kubernetes/gqlgate.yaml` becomes the ConfigMap
  `gqlgate-config-<hash>`, mounted read-only at `/etc/gqlgate`. The hash
  changes with the content, so a changed config rolls the pods. It ships with
  production settings: `graphiql: false`, `debug: false`,
  `expose_db_errors: false`, `hot_reload: false`, no `allow_insecure_secret`,
  limits set (`max_query_depth: 15`, `max_response_rows: 10000`,
  `max_response_bytes: 10485760`), `role_lookup` on the `users` table with
  `active_column: is_active` (deactivated users are refused) and
  `cache_seconds: 30` (one role lookup per user per 30 s; a role change or a
  deactivation takes effect within 30 s). Replace its `roles:` with yours, and
  `active_column` with your column (or remove it).
- **Secret.** The pods load every key of the Secret `gqlgate-secrets` as
  environment variables (`envFrom`): `GQLGATE_JWT_SECRET`, `GQLGATE_DB_USER`,
  `GQLGATE_DB_PASSWORD`, and optionally `GQLGATE_DB_HOST`, `_PORT`, `_SCHEMA`.
  They win over the ConfigMap. Pods read them at start only.
- **Probes.** All three call `GET /healthz` on port `http` (8080). The gateway
  listens only after it reached the database and read the schema, so a ready
  pod can serve. The startup probe allows 2 s × 60 = 120 s, which covers
  `startup_wait_seconds: 60`.
- **Shutdown.** `preStop` sleeps 5 s (needs Kubernetes 1.30), then the gateway
  stops accepting, closes subscriptions and gives open requests 5 s.
  `terminationGracePeriodSeconds` is 30.
- **Scaling.** The HorizontalPodAutoscaler keeps 2 to 10 pods at 70 % CPU. It
  needs the metrics server; without it the HPA still holds the minimum of 2
  pods but never scales up. The PodDisruptionBudget lets drains take one pod at
  a time. Rolling updates add one pod before removing one
  (`maxSurge: 1`, `maxUnavailable: 0`).
- **Security.** Non-root (65532), read-only root file system, all capabilities
  dropped, `seccompProfile: RuntimeDefault`, no service account token.
- **Resources.** Requests `cpu: 250m`, `memory: 64Mi`; limit `memory: 512Mi`.
- **Service.** `gqlgate`, port 80 to the pod's 8080, plain HTTP with WebSocket
  upgrades. Terminate TLS in front of it (Ingress or load balancer).
- **NetworkPolicy** (optional, `networkpolicy.yaml`). Lets traffic reach the
  pods on 8080 only from the namespace `ingress-nginx`, and lets the pods
  reach only DNS (port 53 in `kube-system`) and TCP port 4000 (TiDB)
  anywhere. It takes effect only where the network plugin enforces
  NetworkPolicy (Calico, Cilium, most managed clusters). Before enabling it,
  set your ingress controller's namespace and TiDB port, or narrow the TiDB
  rule to its namespace or CIDR. With it on, other pods in the cluster can no
  longer call the gateway directly; kubelet health probes are not affected
  on common network plugins (the manifest's own note).

### 6.3 Production deploy

1. Build and push the image ([5.1](#51-build), [5.2](#52-push-to-a-registry)).

2. Pick a namespace and create it:

   ```sh
   kubectl create namespace gqlgate
   ```

   Expect `namespace/gqlgate created`.

3. Create the Secret. Generate a strong JWT secret, or reuse the one your
   sign-in service signs with:

   ```sh
   kubectl -n gqlgate create secret generic gqlgate-secrets \
     --from-literal=GQLGATE_JWT_SECRET="$(openssl rand -hex 32)" \
     --from-literal=GQLGATE_DB_HOST=my-tidb.internal \
     --from-literal=GQLGATE_DB_USER=svc_gql \
     --from-literal=GQLGATE_DB_PASSWORD='<password>'
   ```

   Expect `secret/gqlgate-secrets created`. Leave out `GQLGATE_DB_HOST` if
   `database.host` in the config is right. A secret manager (External Secrets,
   Sealed Secrets, ...) that produces a Secret named `gqlgate-secrets` with
   these keys works the same way.

4. Point the manifests at your image, namespace and config. An overlay keeps
   your values out of the shipped files. Create `deploy/overlays/production/`
   with two files:

   `deploy/overlays/production/kustomization.yaml`:

   ```yaml
   apiVersion: kustomize.config.k8s.io/v1beta1
   kind: Kustomization
   namespace: gqlgate
   resources:
     - ../../kubernetes
   images:
     - name: registry.example.com/gqlgate
       newName: registry.example.com/gqlgate   # your registry and repository
       newTag: "1.0.0"                         # the tag you pushed
   configMapGenerator:
     - name: gqlgate-config
       behavior: replace
       files:
         - gqlgate.yaml
   ```

   `deploy/overlays/production/gqlgate.yaml`: copy
   `deploy/kubernetes/gqlgate.yaml` and put in your `database.schema`,
   `jwt` settings and `roles:`.

   ```sh
   cp deploy/kubernetes/gqlgate.yaml deploy/overlays/production/gqlgate.yaml
   ```

   (The README's way, editing `deploy/kubernetes/kustomization.yaml` and
   `deploy/kubernetes/gqlgate.yaml` in place and applying
   `kubectl -n gqlgate apply -k deploy/kubernetes`, works too.)

5. Check what will be applied:

   ```sh
   kubectl kustomize deploy/overlays/production | grep -E 'image:|namespace:|gqlgate-config-'
   kubectl apply -k deploy/overlays/production --dry-run=server
   ```

   Expect your image and namespace in the first output, and every resource
   followed by `(server dry run)` in the second, with no error.

6. Apply and wait:

   ```sh
   kubectl apply -k deploy/overlays/production
   kubectl -n gqlgate rollout status deploy/gqlgate --timeout=300s
   kubectl -n gqlgate get deploy,pods,hpa
   ```

   Expect `deployment "gqlgate" successfully rolled out`, two pods
   `1/1 Running`, and the HPA with `MINPODS 2  MAXPODS 10  REPLICAS 2`
   (`TARGETS cpu: <unknown>/70%` until the metrics server reports).

7. Check from inside the cluster's view:

   ```sh
   kubectl -n gqlgate port-forward svc/gqlgate 18091:80 &
   sleep 3
   curl -s localhost:18091/healthz; echo
   curl -s -o /dev/null -w '%{http_code}\n' -H 'Accept: text/html' localhost:18091/graphql
   kubectl -n gqlgate logs deploy/gqlgate | head -2
   ```

   Expect `ok`, then `405` (GraphiQL is off), then a JSON log line with
   `"message":"gqlgate listening"` and your schema. A query with a token:

   ```sh
   TOKEN=$(kubectl -n gqlgate exec deploy/gqlgate -- gqlgate -config /etc/gqlgate/gqlgate.yaml -print-token <user id>)
   curl -s localhost:18091/graphql -H 'Content-Type: application/json' \
     -H "Authorization: Bearer $TOKEN" -d '{"query":"{ _role }"}'; echo
   ```

   Expect `{"data":{"_role":"<that user's role>"}}`. `-print-token` signs with
   the secret from the Secret, so treat its output as a real credential. Stop
   the port-forward with `kill %1`.

8. Optional, Ingress: set your host name, TLS secret and ingress class in
   `deploy/kubernetes/ingress.yaml` (or a copy in your overlay) and add it to
   `resources:`. Its ingress-nginx annotations:

   | Annotation | Value | Why |
   |---|---|---|
   | `proxy-read-timeout`, `proxy-send-timeout` | `3600` | subscriptions (WebSockets) are not closed after 60 s idle |
   | `proxy-body-size` | `1m` | refuses bodies over 1 MiB at the edge (the gateway's own limit) |
   | `limit-rps` | `50` | requests per second per client address |
   | `limit-burst-multiplier` | `4` | bursts up to 4 × `limit-rps` |

   Tune `limit-rps` to your traffic. Behind it, the gateway answers HTTP 503
   `too_many_requests` once `server.max_concurrent_requests` requests run at
   once (default 4 × `database.max_open_conns`, so 80 per pod with the
   production config). Other controllers have settings of their own.

9. Optional, NetworkPolicy: check the ingress namespace and the TiDB port in
   `deploy/kubernetes/networkpolicy.yaml` (see [6.2](#62-production-how-the-pieces-fit)),
   then add it to `resources:` and apply again. Check that requests through
   the Ingress still answer, and that the pods still reach TiDB
   (`kubectl -n gqlgate logs deploy/gqlgate` shows no `not ready` retries
   after a rollout).

### 6.4 Pointing at an existing TiDB

- In the same cluster: use the TiDB Service's DNS name, for example
  `tidb.tidb-cluster.svc` (the placeholder in `deploy/kubernetes/gqlgate.yaml`)
  or `<service>.<namespace>.svc`. Set it in `database.host` or as
  `GQLGATE_DB_HOST` in the Secret.
- Outside the cluster (TiDB Cloud, a VM): its host name, `database.port`, and
  `database.params: "tls=true"` when the server requires TLS.
- Without `tls=true`, every start logs
  `WARN development setting on: database TLS off for a remote host (add tls=true to database.params)`
  for any host that is not on the same machine, an in-cluster
  `tidb.<namespace>.svc` included. On a network you trust it is only a
  reminder; elsewhere set `tls=true`.
- Size the pool: every pod opens up to `database.max_open_conns` connections
  (20 in the production config). Check `maxReplicas` (10) × `max_open_conns`
  against what TiDB allows.

Tested: the production manifests with a Secret whose `GQLGATE_DB_HOST` was
another namespace's TiDB (`tidb.<namespace>.svc`) came up with two pods and
served queries.

## 7. Configuration that matters in production

The full reference is [The YAML config](../README.md#the-yaml-config). The
settings below change safety or capacity. `deploy/kubernetes/gqlgate.yaml`
already sets most of them.

| Setting | Production value | Why |
|---|---|---|
| `server.graphiql` | `false` | GraphiQL is a development IDE. Off, a browser GET answers 405 |
| `server.debug` | `false` | On, it logs every SQL statement with its arguments (user data) at DEBUG. It no longer changes what clients see |
| `server.expose_db_errors` | `false` (the default) | On, clients get the database's own error messages (they can quote values, key names and SQL) and `db_error_number`. Off, they get a fixed text such as `unique constraint violated: a row with the same key already exists`, with the same `extensions.code` |
| `server.hot_reload` | `false` | Roll the pods (or restart the container) to change config; see [8.3](#83-hot-reload) |
| `server.host` | `0.0.0.0` in a container | The default `127.0.0.1` is unreachable from outside the container |
| `server.introspection`, `roles.<role>.introspection` | your choice; `false` for roles whose clients need no schema (default `true`) | Off, `__schema` and `__type` answer HTTP 400 `introspection_disabled` and validation errors leave out "Did you mean ...". GraphiQL and code generators then need a development gateway |
| `server.hsts_max_age_seconds` | above 0 (for example `31536000`) if the TLS proxy does not send HSTS itself | Sends `Strict-Transport-Security`. Default 0: off |
| `jwt.secret` | at least 32 random bytes, from the environment (`openssl rand -base64 48`) | Anyone with it can mint any identity. HS* below 32 bytes, a placeholder (`change-me`, `replace-me`, `example`, ...) or fewer than 10 distinct characters is refused at startup |
| `jwt.allow_insecure_secret` | absent (default `false`) | `true` accepts placeholder secrets. The demo `gqlgate.yaml` sets it; never deploy it |
| `jwt.public_key_file` (RS*) | a key of 2048 to 8192 bits | Smaller RSA keys are refused at startup |
| `jwt.issuer`, `jwt.audience` | set them if your tokens carry `iss` and `aud` | Rejects tokens minted for another service |
| `jwt.max_token_lifetime_seconds` | your issuer's token lifetime, for example `86400` (default 0 = no cap) | Refuses tokens whose `exp` is further away than that (HTTP 401 `token expires too late`). `-print-token` shortens its tokens to it |
| `jwt.leeway_seconds` | `30` | Clock skew allowed for `exp`, `nbf` and `iat`; at most 300 (more is refused at startup). An `iat` in the future beyond it is refused |
| `jwt.anonymous_role` | only if unauthenticated access is intended | Without it, requests need a token (401 otherwise) |
| `jwt.role_lookup.active_column` | your "is active" column, for example `is_active` (the production config sets it) | Users whose value is not true get HTTP 403 on their next request and their WebSocket is closed at the next re-check. Without it, a deactivated user keeps access until the token expires |
| `jwt.role_lookup.cache_seconds` | above 0, for example `30` (the production config sets 30) | At 0 (the default) every request looks the role up in the database. A role change or deactivation takes effect after at most this many seconds |
| `server.cors` | `enabled: true` with your exact origins; leave it out when no browser calls from another origin | `allowed_origins: ["*"]` (the demo's) lets any site call the API from a browser. The list also limits which origins may open a WebSocket (clients without an `Origin` header and pages from the gateway's own host are always allowed) |
| `server.max_query_depth` | `15` (the default) | Bounds nesting; `-1` disables it. A deeper query answers HTTP 400 `query_too_complex` (`query depth 18 exceeds the configured maximum of 15`) |
| `server.max_aliases`, `max_operations`, `max_query_cost` | the defaults `100`, `50`, `50000` | Refuse alias fan-out, documents with many operations, and queries that would read too many rows (HTTP 400 `query_too_complex`); see [Request limits](../README.md#request-limits). `-1` disables one |
| `server.max_response_rows` | `10000` (the default) | Bounds alias and relationship fan-out; `-1` = unlimited. See [Response limits](../README.md#response-limits) |
| `server.max_response_bytes` | `10485760` (the default, 10 MiB) | `-1` = unlimited |
| `server.max_concurrent_requests` | the default, 4 × `database.max_open_conns` (80 with the production config) | More GraphQL requests at once answer HTTP 503 `too_many_requests` with `Retry-After: 1` instead of queuing |
| `server.read_timeout_seconds` | `10` (the default) | A client that does not finish sending its body in time gets HTTP 408 `request_timeout` |
| `server.max_connections` | `10000` (the default) | Open client connections, WebSockets included, per process. Restart to change |
| Request body | fixed at 1 MiB, `Content-Type: application/json` only | Larger bodies answer HTTP 400 `invalid request body: http: request body too large`; another content type 415. Not configurable |
| `database.max_open_conns`, `max_idle_conns` | sized per pod | Defaults 10 and 5; production config 20 and 10. Pods × `max_open_conns` must fit the database |
| `database.query_timeout_seconds` | `30` (default) or lower | Per-request execution limit; errors with `extensions.code: timeout` |
| `database.startup_wait_seconds` | `60` | How long startup retries while the database comes up; see [9](#9-troubleshooting) for what it also delays |
| `server.subscriptions.*` | sized to your clients | Live queries poll the database: N subscribers cost N queries per interval. Limits count per pod. See [Subscriptions](../README.md#subscriptions-live-queries) |
| Indexes | on every column used in role `filter`s and frequent `where` clauses | Filters run on every request; see [Performance](../README.md#performance) |
| Database user | only the rights the roles need ([3.6](#36-a-database-user-with-least-privilege)) | The gateway never needs DDL rights |

Every response carries `Cache-Control: no-store`, `Referrer-Policy:
no-referrer`, `X-Frame-Options: DENY`, `X-Content-Type-Options: nosniff` and
`Content-Security-Policy: frame-ancestors 'none'` (the GraphiQL page has its
own policy, which allows esm.sh). Proxies in front need not add them; HSTS is
the one to add, here or at the proxy.

Also read [Hardening notes](../README.md#hardening-notes) and
[Limitations](../README.md#limitations-deliberate-v1) once before going live.
Two points from them that affect deployment: the schema is read at startup
(restart after DDL that a reload does not pick up), and a role that may write
`allowed_roles_column` or `allowed_roles_table` can grant itself roles.

## 8. Operations

### 8.1 Health check

| Where | Command | Healthy |
|---|---|---|
| HTTP | `curl -s localhost:8080/healthz` | prints `ok` (HTTP 200) |
| In the container (no shell or curl needed) | `docker compose exec -T gqlgate gqlgate -healthcheck -config /etc/gqlgate/gqlgate.yaml; echo $?` | prints `0` |
| Kubernetes | `kubectl -n <ns> get pods` | `1/1 Running` |

`-healthcheck` reads the config only to find the port; it asks
`/healthz` and exits 0 when healthy. The image's `HEALTHCHECK` runs it every
10 s with a 90 s start period.

### 8.2 Logs

```sh
docker compose logs -f gqlgate          # Compose
kubectl -n <ns> logs -f deploy/gqlgate  # Kubernetes
```

Logs go to stderr. `GQLGATE_LOG_FORMAT=json` writes one JSON object per line
(the Kubernetes Deployment sets it). `RUST_LOG` overrides the level, for
example `RUST_LOG=warn,gqlgate=info`; without it, `server.debug: true` logs at
DEBUG (every SQL statement) and `false` at INFO. Lines to know:

| Line | Meaning |
|---|---|
| `WARN development setting on: <setting> (<why>)` | logged once at startup for each development setting that is on: `server.graphiql`, `server.debug`, `server.expose_db_errors`, `server.hot_reload`, `server.cors.allowed_origins "*"`, `jwt.allow_insecure_secret`, and `database TLS off for a remote host` (no `tls=true` for a database not on the same machine). Normal for the demo; in production, turn each one off (the TLS one may stay on a private network) |
| `INFO gqlgate listening addr=... schema=... tables=N roles=N` | started and serving |
| `WARN database/schema not ready (attempt N), retrying in 2s: <error>` | startup is retrying, within `startup_wait_seconds`; `<error>` is the real cause |
| `INFO config reloaded roles=N tables=N` | a hot reload took effect |
| `ERROR hot reload failed; keeping previous config err=<reason>` | a hot reload was rejected; the old config keeps serving |

### 8.3 Hot reload

With `server.hot_reload: true` the gateway re-reads the config file every
`reload_interval_seconds` (default 2) and rebuilds roles, permissions, `tables:`
and `native_queries:` in place, without dropping connections. Edit
`gqlgate.yaml`, save, and check:

```sh
sleep 3; docker compose logs --since 10s gqlgate | grep -E 'config reloaded|hot reload failed'
```

Expect `INFO config reloaded roles=3 tables=7`.

It cannot change these; the reload is rejected and the old config keeps
serving until you restart (`docker compose restart gqlgate`, or a rollout in
Kubernetes):

| Change | Log |
|---|---|
| `database` connection or schema | `reload rejected: database connection/schema changed — restart required` |
| `database.max_open_conns` / `max_idle_conns` | `reload rejected: database.max_open_conns/max_idle_conns changed — restart required` |
| `server.host` / `port` / `path` | `reload rejected: server host/port/path changed — restart required` |
| A file that does not parse | `reload: parse config: yaml: unmarshal errors: ...` |

A changed `server.cors` also needs a restart, and new or removed `hooks/` files
need a rebuild. Environment variables (including `GQLGATE_DB_*` and the JWT
secret) are read at start only. In Kubernetes, keep `hot_reload: false`: a
changed ConfigMap rolls the pods instead.

### 8.4 Upgrades and rollback

**Compose:**

```sh
docker tag gqlgate:local gqlgate:previous   # keep the running image for a rollback
git pull
docker compose up --build -d --wait --no-deps gqlgate
curl -s localhost:8080/healthz; echo
```

Expect `Container <project>-gqlgate-1 Healthy` and `ok`. `--no-deps`
restarts only the gateway (and keeps the demo TiDB from starting when you use
your own). Roll back:

```sh
docker tag gqlgate:previous gqlgate:local
docker compose up -d --no-build --no-deps --force-recreate --wait gqlgate
```

Expect `Container <project>-gqlgate-1 Healthy`.

**Kubernetes:** push the new image tag, set `newTag` in your kustomization, and:

```sh
kubectl apply -k deploy/overlays/production
kubectl -n gqlgate rollout status deploy/gqlgate --timeout=300s
```

A new pod replaces an old one only after its startup and readiness probes
pass (`maxUnavailable: 0`). A config or image that does not start therefore
never replaces the running pods: `rollout status` times out, the old pods keep
serving, and the new pod shows `0/1 Running` and then restarts. Roll back:

```sh
kubectl -n gqlgate rollout undo deploy/gqlgate
kubectl -n gqlgate rollout status deploy/gqlgate
```

Expect `deployment.apps/gqlgate rolled back` and
`deployment "gqlgate" successfully rolled out`. `rollout undo` warns that the
`last-applied-configuration` annotation is not updated; fix the overlay (the
tag or the config) and `kubectl apply -k` it again so the files and the
cluster agree. Each config change leaves the previous `gqlgate-config-<hash>`
ConfigMap behind, which is what `rollout undo` uses; delete old ones only when
you no longer need to roll back to them.

After a Secret change, restart the pods:
`kubectl -n gqlgate rollout restart deployment/gqlgate`.

### 8.5 Resource sizing

Measured with the demo config (`bench/gateway/README.md`, and the README's
[Performance](../README.md#performance) section):

| Metric | Value |
|---|---|
| Image | 70.9 MB (distroless glibc) |
| Gateway binary | 15.0 MB |
| Ready after start | about 0.7 s (mostly connecting to TiDB and reading the schema) |
| Memory, idle | about 13.5 MiB (mimalloc keeps freed memory for reuse) |
| Memory, under load (50 connections) | 18 to 53 MiB peak |

The Kubernetes requests (`250m` CPU, `64Mi`) and limit (`512Mi`) leave ample
room. CPU scales with request rate; the HPA adds pods at 70 % CPU. The
database usually limits throughput before the gateway does.

### 8.6 Scaling

- Kubernetes: the HPA does it (2 to 10 pods); change `minReplicas` and
  `maxReplicas` in `hpa.yaml`. For a fixed count instead, leave the HPA out
  (in an overlay, with the same `$patch: delete` patch that
  `deploy/kubernetes-demo/kustomization.yaml` uses) and add `replicas: 2` (or
  more) to the Deployment, as the comment in `deployment.yaml` says.
- Every pod has its own pool and its own subscription limits. Check
  pods × `database.max_open_conns` against the database.
- Compose runs one gateway. For more, use Kubernetes or put several
  `docker run` instances behind a load balancer.

### 8.7 The seeder's safety switches

`gqlgate-seed` runs `example/seed.sql`, which starts with
`DROP DATABASE IF EXISTS appdb`. It is for the demo only. Two guards:

| Guard | Default | Override |
|---|---|---|
| Runs only against hosts `tidb`, `127.0.0.1`, `localhost`, `::1`, `host.docker.internal` | refuses others: `seed: refusing to seed non-local host "my-tidb.internal" (this drops and recreates the schema); set GQLGATE_SEED_ALLOW_ANY_HOST=1 to override` | `GQLGATE_SEED_ALLOW_ANY_HOST=1` |
| Leaves a schema that already has tables alone | `seed: schema "appdb" already has tables; left as is (GQLGATE_SEED_FORCE=1 reloads it)` | `GQLGATE_SEED_FORCE=1` drops and reloads it |

Do not set `GQLGATE_SEED_ALLOW_ANY_HOST` unless you mean to wipe that schema.
The seeder also reads `GQLGATE_DB_*` (they override its config like the
gateway's) and waits up to `GQLGATE_WAIT_DB` seconds (default 90) for the
database.

## 9. Troubleshooting

Every message below was produced on a real run. Startup errors print one line,
`gqlgate: <message>`, and the process exits with code 1. With
`startup_wait_seconds` above 0 (60 in the shipped configs), errors that look
like "database not ready" (connection refused, access denied, unknown
database, `does not exist`) are retried for that long first, as
`WARN database/schema not ready (attempt N), retrying in 2s: <message>`. To see
the error at once, set `GQLGATE_WAIT_DB=0`.

| Message | Cause | Fix |
|---|---|---|
| `gqlgate: cannot reach database at 127.0.0.1:4000: dial tcp 127.0.0.1:4000: connect: connection refused` | Nothing listens at that host and port. Inside a container, `127.0.0.1` is the container itself | Use the database's host name; a TiDB on the Docker host is `host.docker.internal` (add `--add-host host.docker.internal:host-gateway` on Linux with `docker run`) |
| `gqlgate: cannot reach database at tidb:4000: dial tcp tidb:4000: failed to lookup address information: Name or service not known` | The host name does not resolve. `tidb` exists only inside the Compose network | Set `GQLGATE_DB_HOST`, or use `example/gqlgate.docker.yaml` for `docker run` |
| `gqlgate: cannot reach database at tidb:4000: Error 1045 (28000): Access denied for user 'root'@'172.22.0.4' (using password: YES)` | Wrong user or password | Check `GQLGATE_DB_USER` / `GQLGATE_DB_PASSWORD` (they win over the YAML) |
| `gqlgate: cannot reach database at tidb:4000: Error 1049 (42000): Unknown database 'nosuchdb'` | The schema does not exist | Fix `database.schema` / `GQLGATE_DB_SCHEMA`, or create the schema |
| `gqlgate: environment variable(s) referenced in config but not set: GQLGATE_JWT_SECRET` | The config uses `${GQLGATE_JWT_SECRET}` and it is not set | Set it (`.env`, `-e`, or the Kubernetes Secret) |
| `gqlgate: jwt.secret must be at least 32 bytes for HS256 (got 5)` | Secret too short | `openssl rand -base64 48` |
| ``gqlgate: jwt.secret looks like a placeholder (it contains "change-me"): anyone who knows it can sign tokens for any user. Generate a secret with `openssl rand -base64 48` (jwt.allow_insecure_secret: true accepts it anyway, for a local demo only)`` | The secret is the demo's, or an unchanged example (`secret.example.yaml`'s `replace-me-...` gives the same with `"replace-me"`) | Generate one: `openssl rand -base64 48`. Do not set `jwt.allow_insecure_secret` outside the local demo |
| `gqlgate: jwt.secret has only 1 distinct characters (a repeated pattern, not random bytes): anyone who knows it can sign tokens for any user. Generate a secret with ...` | A secret with fewer than 10 distinct characters | `openssl rand -base64 48` |
| `gqlgate: jwt.leeway_seconds must be at most 300 (got 600)` | Leeway too large | 300 or less (30 is usual) |
| `gqlgate: jwt.public_key_file holds a 1024-bit RSA key but RS256 needs one of 2048 to 8192 bits` | RSA key too small. Checked after the database connection, so a database error shows first | A key of 2048 bits or more |
| `gqlgate: read config: open /etc/gqlgate/gqlgate.yaml: no such file or directory` | No config mounted | Mount it: `-v "$PWD/gqlgate.yaml:/etc/gqlgate/gqlgate.yaml:ro"` |
| `gqlgate: read config: open C:/Program Files/Git/etc/gqlgate/gqlgate.yaml: no such file or directory` | Git Bash rewrote the container path | `export MSYS_NO_PATHCONV=1` and run it again |
| `gqlgate: parse config: yaml: unmarshal errors:` / `line 28: field graphiqll not found in type config.Server` | A misspelled key | Fix the key on that line |
| `gqlgate: role "anonymous", table "users", select: column "nickname" does not exist` | A role names a column the table does not have | Fix the column list, or add the column |
| `gqlgate: role "anonymous" grants permissions on table "nosuchtable", which is not among the exposed tables of schema "appdb"` | A role names a table that does not exist (or is excluded) | Fix the name, or check `schema_gen.tables` |
| `gqlgate: tables.post_stats: "post_stats" is not among the exposed tables/views of schema "appdb"` | `tables:` names a table or view that does not exist. It is retried for `startup_wait_seconds` first (as `WARN database/schema not ready ...`), because a seeder or migration may still be creating it; the Kubernetes demo shows a few of these warnings while the seed Job runs | Fix the name, or create the table. In the demo, nothing: the gateway comes up once the Job is done |
| `gqlgate: custom field "signup" allows role "anonymous", which is not defined under roles:` | `hooks/src/auth.rs` is compiled in, but the config has no `anonymous` role | Delete `hooks/src/auth.rs` and rebuild, or add the role ([3.5](#35-the-demo-auth-hook)) |
| `gqlgate: listen tcp 0.0.0.0:8080: bind: address already in use` | Another process has the gateway's port (same host or same network namespace) | Stop it, or change `server.port` |
| `Bind for 0.0.0.0:8080 failed: port is already allocated` (from Docker or Compose) | Another container publishes that host port | Stop it, or map another host port ([2.6](#26-run-on-other-host-ports), or `-p 18080:8080`) |
| `flag provided but not defined: -port` followed by the usage | Not a flag of `gqlgate` | `gqlgate -h` lists the flags: `-config`, `-print-token`, `-claims`, `-ttl`, `-healthcheck` |
| HTTP 415 `{"errors":[{"message":"Content-Type must be application/json","extensions":{"code":"unsupported_media_type"}}]}` | The POST has no `Content-Type: application/json` header (curl `-d` sends `application/x-www-form-urlencoded`) | Add `-H 'Content-Type: application/json'` |
| HTTP 400 `{"errors":[{"message":"batched requests are not supported: send one operation per request","extensions":{"code":"bad_request"}}]}` | The body is a JSON array | Send one operation per request |
| HTTP 400 `{"errors":[{"message":"query cost 80201 exceeds server.max_query_cost (50000); ask for smaller pages (first, limit) or nest fewer lists","extensions":{"code":"query_too_complex"}}]}` (also for depth, aliases, operations) | The query is over a [request limit](../README.md#request-limits) | Smaller pages or a split query; or raise the limit if the query is legitimate |
| HTTP 400 `{"errors":[{"message":"introspection (__schema, __type) is disabled for this role","extensions":{"code":"introspection_disabled"}}]}` | `server.introspection` or `roles.<role>.introspection` is `false` (GraphiQL and code generators get this) | Intended; use a development gateway for the schema |
| HTTP 408 `{"errors":[{"message":"the request body did not arrive within 10s (server.read_timeout_seconds)","extensions":{"code":"request_timeout"}}]}` | The client sent its body too slowly | Check the client or network; raise `read_timeout_seconds` only for slow links |
| HTTP 503 `{"errors":[{"message":"too many requests at once (server.max_concurrent_requests); retry shortly","extensions":{"code":"too_many_requests"}}]}`, header `Retry-After: 1` | `max_concurrent_requests` requests were already running | Clients retry after a second. If it is frequent, add pods (and database connections), or raise the limit |
| HTTP 401 `{"errors":[{"message":"invalid token: token signature is invalid: signature is invalid","extensions":{"code":"unauthorized"}}]}` | The token was signed with another secret | Mint it with the gateway's secret; check both sides use the same `GQLGATE_JWT_SECRET` |
| HTTP 401 `{"errors":[{"message":"invalid token: token has invalid claims: token is expired","extensions":{"code":"unauthorized"}}]}` | `exp` is in the past (beyond `leeway_seconds`) | Mint a new token |
| HTTP 401 `{"errors":[{"message":"invalid token: token has invalid claims: token expires too late (more than jwt.max_token_lifetime_seconds = 3600 from now)","extensions":{"code":"unauthorized"}}]}` | The token is valid for longer than `jwt.max_token_lifetime_seconds` allows | Issue shorter tokens, or raise the cap to your issuer's lifetime |
| HTTP 401 `{"errors":[{"message":"invalid token: token has invalid claims: token used before issued","extensions":{"code":"unauthorized"}}]}` | `iat` is in the future (beyond `leeway_seconds`): the issuer's clock is ahead | Fix the clock (NTP) on the issuer or the gateway host |
| HTTP 401 `{"errors":[{"message":"invalid token: token claim \"sub\" must be an integer user id","extensions":{"code":"unauthorized"}}]}` | `role_lookup.id_column` is an integer column and the token's `sub` is not an integer (or a string of digits) | Put the numeric user id in `sub` |
| HTTP 401 `{"errors":[{"message":"invalid token: token is malformed: ...","extensions":{"code":"unauthorized"}}]}` | Not a JWT | Send `Authorization: Bearer <jwt>` |
| HTTP 401 `{"errors":[{"message":"Authorization header is not a Bearer token","extensions":{"code":"unauthorized"}}]}` | The header is not `Bearer <token>`, often because the token variable was empty | Check `echo "$TOKEN"` prints a token; see the Git Bash row above |
| HTTP 401 `{"errors":[{"message":"missing Authorization header","extensions":{"code":"unauthorized"}}]}` | No token, and the config has no `jwt.anonymous_role` | Send a token, or configure an anonymous role |
| HTTP 403 `{"errors":[{"message":"no identity found for token sub \"99999\"","extensions":{"code":"forbidden"}}]}` | `role_lookup` found no row for that user id, or the user is deactivated (`active_column`; demo user 3) | Use an existing, active user; deleted and deactivated users are refused |
| HTTP 403 `{"errors":[{"message":"role \"admin\" is not among the caller's allowed roles","extensions":{"code":"forbidden"}}]}` | The `X-Gqlgate-Role` header asks for a role the user may not take | Leave the header out, or grant the role (see [Role selection](../README.md#role-selection-allowed-roles)) |
| `signin` answers `too many attempts, try again later` (`too_many_attempts`) | The demo `signin` hook locks a username for 5 minutes after 5 failed sign-ins, per gateway process | Wait 5 minutes, or restart the gateway. Put a rate limit per client address in front too (the Ingress has one) |
| `seed: refusing to seed non-local host "my-tidb.internal" ...` | The seeder protects non-local databases | Intended. See [8.7](#87-the-seeders-safety-switches) |
| `Cannot query field "name" on type "users".` | The caller's role cannot read that field, or a reload just removed it | Check the role's `columns` and the token's role (`{ _role }`) |
| `ERROR hot reload failed; keeping previous config err=reload rejected: ... — restart required` | The change needs a restart ([8.3](#83-hot-reload)) | Restart the gateway |
| Kubernetes: `Startup probe failed: Get "http://<ip>:8080/healthz": dial tcp <ip>:8080: connect: connection refused` | The gateway is still connecting or retrying | `kubectl -n <ns> logs <pod>`: the `WARN ... retrying` line names the cause. A few of these during startup are normal |
| `WARN development setting on: ...` at startup | A development setting is on ([8.2](#82-logs)) | Turn it off for production. `database TLS off for a remote host` may stay on a private network |
| Kubernetes HPA `TARGETS cpu: <unknown>/70%`, event `FailedGetResourceMetric` | No metrics server | Install the metrics server, or scale by hand ([8.6](#86-scaling)) |

## 10. Production checklist

Before the first production deploy, confirm each line:

- [ ] The image is built from your repository (your `hooks/` are compiled in),
      with the default `RELEASE_LTO` (fat), pushed with a unique tag.
- [ ] `hooks/src/auth.rs` is deleted unless you use its `signup`/`signin`.
- [ ] `server.graphiql: false`, `server.debug: false`,
      `server.expose_db_errors: false`, `server.hot_reload: false`.
- [ ] The config has no `jwt.allow_insecure_secret`.
- [ ] The startup log shows no `WARN development setting on:` line, except
      `database TLS off for a remote host` if the database network is
      private.
- [ ] `server.host: 0.0.0.0` (in a container) and the port matches the probes
      and the Service (8080).
- [ ] `GQLGATE_JWT_SECRET` is at least 32 random bytes
      (`openssl rand -base64 48`), comes from a secret store, and is shared
      only with your token issuer. Not the demo secret, not a `replace-me`
      value (the gateway refuses both). RSA keys have 2048 bits or more.
- [ ] `jwt.issuer` / `jwt.audience` are set if your tokens carry them.
- [ ] `jwt.max_token_lifetime_seconds` matches your issuer's token lifetime.
- [ ] `jwt.anonymous_role` is set only if anonymous access is intended, and that
      role grants only public data.
- [ ] With `role_lookup`: `cache_seconds` is above 0, and `active_column`
      names your "is active" column so that deactivated users are locked out.
- [ ] CORS lists your exact origins, or is off; no `"*"`.
- [ ] No request or response limit is `-1` (`max_query_depth`,
      `max_aliases`, `max_operations`, `max_query_cost`, `max_response_rows`,
      `max_response_bytes`, `max_concurrent_requests`), unless you mean it.
- [ ] Introspection is off (`server.introspection: false` or per role) for
      roles whose clients need no schema; codegen runs against a development
      gateway.
- [ ] HSTS is sent, by the TLS proxy or with `server.hsts_max_age_seconds`.
- [ ] The database user has only `SELECT` (and, where roles write, `INSERT`,
      `UPDATE`, `DELETE`) on the schema; TLS (`database.params`) if the network
      is not private.
- [ ] Pods × `database.max_open_conns` fits the database's connection limit.
- [ ] Indexes exist for the columns in role filters and common `where`s.
- [ ] TLS terminates in front of the gateway; for subscriptions, the proxy's
      idle timeout is raised; the proxy limits body size and requests per
      client address (the Ingress annotations do both).
- [ ] Where the cluster enforces it, `networkpolicy.yaml` is enabled with
      your ingress namespace and TiDB port.
- [ ] Kubernetes 1.30 or later; the metrics server is installed (or the HPA is
      removed and replicas are set).
- [ ] `kubectl apply -k <overlay> --dry-run=server` is clean, and after the
      apply `rollout status` succeeds and `/healthz` answers `ok`.
- [ ] A token from your real issuer works: `{ _role }` returns the expected
      role.
- [ ] You know the rollback: `kubectl -n <ns> rollout undo deploy/gqlgate`.
- [ ] The demo pieces are not deployed: no `seed` service or Job, no
      `deploy/kubernetes-demo`, no `GQLGATE_SEED_*` variables.
