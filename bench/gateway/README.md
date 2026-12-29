# Rust vs Go gateway benchmark

Runs the Rust gateway and the Go gateway it replaces side by side. Both use the same TiDB, the same config and the same container limits. For every query the script first checks that both answer identically, then load-tests each in turn with [oha](https://github.com/hatoo/oha).

## After the optimization round (2026-12-28)

What changed, each measured on its own (see below):
- **mimalloc** as the global allocator. Allocation was 15–29% of the CPU in profiles.
- **foldhash** for the maps hashed on every row: column names and relationship keys. It is several times faster than SipHash on short keys, and its random seed keeps hash values unpredictable.
- **Whole-program optimization** in the image: fat LTO and one codegen unit. `--build-arg RELEASE_LTO=thin` builds faster while iterating on hooks.
- **Introspection responses are cached** per role schema. An operation that only selects `__schema`, `__type` and `__typename` is answered from its encoded bytes, keyed by document, operation and variables; a reload drops them.
- **Batched relationship loads name the foreign-key index**, because TiDB's cost model chose full scans for narrow projections.

**CPU time per request** is the main measure. It is the container's cgroup CPU time over a fixed load divided by the requests served. Unlike requests per second, it hardly moves when the rest of the machine is busy. The table uses [`cpubench.py`](cpubench.py), 20 connections, with the median of 2–3 alternating rounds.

| Query | Before, CPU µs | After, CPU µs | After ÷ before | Go, CPU µs | Go ÷ Rust after |
|---|---:|---:|---:|---:|---:|
| `posts_by_pk` | 716 | 594 | 1.21× less | 2,289 | 3.9× |
| page of 50 with author and nested count | 4,515 | 3,813 | 1.18× less | 17,834 | 4.7× |
| nested lists, 3 levels | 8,481 | 4,227 | 2.0× less | 30,682 | 7.3× |
| author role, row filter on 100k rows | 3,874 | 3,695 | 1.05× less | 8,380 | 2.3× |
| relationship filter | 2,469 | 2,390 | 1.03× less | 11,806 | 4.9× |
| aggregate over 100k rows | 2,117 | 1,737 | 1.22× less | 4,642 | 2.7× |
| native query and typed JSON | 5,597 | 4,700 | 1.19× less | 11,655 | 2.5× |
| full introspection query | 3,581 | 417 | 8.6× less | 71,096 | 170× |

**Throughput** comes from [`rbench.py`](rbench.py) with 50 connections and 15 s per gateway, on the same machine while it was otherwise in use.

| Query | Before req/s | After req/s | Go req/s | After p99 ms | Go p99 ms |
|---|---:|---:|---:|---:|---:|
| `posts_by_pk` | 4,129 | 4,367 | 1,218 | 33 | 130 |
| page of 50 with author and nested count | 566 | 764 | 233 | 154 | 504 |
| nested lists, 3 levels | 245 | 306 | 19 | 386 | 6,272 |
| author role, row filter on 100k rows | 54 | 52 | 50 | 1,442 | 2,497 |
| relationship filter | 43 | 42 | 20 | 1,802 | 6,786 |
| aggregate over 100k rows | 47 | 46 | 45 | 1,719 | 3,706 |
| native query and typed JSON | 35 | 31 | 32 | 3,857 | 4,162 |
| full introspection query | 594 | 4,843 | 36 | 22 | 3,634 |

Queries over 100k unindexed rows run at what TiDB delivers. The gateway spends less CPU on them, but it cannot make them faster.

**Space and startup** of the final images, with the same limits as above. Peak memory is the container's high-water mark, read after each query of the sequence `posts_by_pk` → page → nested → introspection ran at 50 connections for 12 s, so each value includes the queries before it.

| | Rust | Go |
|---|---:|---:|
| gateway binary | 15.0 MB (17.7 MB before fat LTO) | 13.4 MB |
| seeder binary | 9.4 MB | 8.4 MB |
| image | 70.9 MB, distroless glibc | 48.4 MB, Alpine |
| ready after start | 0.70–0.81 s | 0.71–0.74 s |
| memory at idle | 13.1–13.8 MiB | 4.8–5.5 MiB |
| peak after `posts_by_pk` | 18 MiB | 12 MiB |
| peak after page of 50 | 27 MiB | 31 MiB |
| peak after nested lists | 50 MiB | 32 MiB |
| peak after introspection | 53 MiB | 65 MiB |

**Trade-off.** mimalloc keeps freed memory for reuse, so an idle gateway holds about 13.5 MiB instead of about 4 MiB, and a busy one keeps its high-water mark. Startup time is mostly connecting to TiDB and reading its schema, so it is the same for both.

**Tips for your deployment**
- **Role lookups:** `jwt.role_lookup.cache_seconds` caches the user → role lookup. Without it, every request makes one extra round trip to the database: a primary-key read takes two instead of one, and the profile shows the lookup at about 9% of the gateway's CPU. Set it when a role change may take that many seconds to apply.
- **Indexes:** index the columns your roles filter on. The row-filter and relationship-filter rows above scan 100k rows because the demo has no index on `views`, `published` or `users.name`.

## Results before the optimization round (2026-12-28)

**Setup**
- Docker Desktop on Windows 11, 8 cores; TiDB v8.5.6 from `docker compose`.
- Each gateway: 2 CPUs, 512 MiB, the demo `gqlgate.yaml` with `debug`, `graphiql` and `hot_reload` off.
- Data: the demo schema plus [`scale.sql`](scale.sql), which loads 1,005 users, 100,005 posts and 300,005 comments.
- Load: 50 concurrent connections, a 5 s warm-up, then 20 s per gateway.
- Rust is commit `b771cd1`. Go is `TitaniumGraphAPI` at `f796081`.

| Query | Rust req/s | Go req/s | Rust ÷ Go | Rust p50 ms | Go p50 ms | Rust p99 ms | Go p99 ms | Rust peak MiB | Go peak MiB |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `posts_by_pk` | 4,025 | 1,229 | 3.3× | 10.9 | 34.0 | 40 | 138 | 10 | 13 |
| page of 50 with author and nested count | 541 | 162 | 3.3× | 82 | 275 | 205 | 808 | 16 | 31 |
| nested lists, 3 levels | 232 | 71 | 3.3× | 198 | 620 | 539 | 1,986 | 22 | 39 |
| author role, row filter on 100k rows | 37 | 38 | 1.0× | 1,312 | 1,265 | 2,237 | 3,426 | 25 | 17 |
| relationship filter | 36 | 18 | 2.0× | 1,441 | 2,541 | 1,868 | 7,753 | 22 | 15 |
| aggregate over 100k rows | 41 | 23 | 1.8× | 1,260 | 1,963 | 1,671 | 7,132 | 23 | 14 |
| native query and typed JSON | 22 | 21 | 1.0× | 2,438 | 2,299 | 5,100 | 6,365 | 24 | 17 |
| full introspection query | 295 | 34 | 8.7× | 152 | 1,324 | 391 | 4,129 | 25 | 64 |
| update of one hot row ¹ | 442 | 49 | 9.0× | 111 | 139 | 232 | 17,212 | 23 | 15 |

The geometric mean of Rust ÷ Go throughput across the nine queries is **2.8×**. Every response is identical between the two. The one exception is the order of the introspection lists: Go's order changes from call to call, Rust's never does.

¹ Fifty clients updating the same row is dominated by row-lock waits in TiDB. The row is the median of three alternating 20 s rounds; single rounds varied from 118 to 444 req/s for Rust and from 0 to 56 for Go. Go's 99th percentile stayed at about 17 s in every round. Each Go update waits for a second pooled connection while it holds a row lock and a connection, so requests wait for the lock timeout.

**What the numbers say**
- **Gateway work is about 3× faster.** Parsing, validation, planning, JSON and introspection are where Rust wins on every query.
- **Database-bound queries tie or win.** Filters and aggregates over 100k unindexed rows depend on TiDB. Rust still wins on the tail latency, because it reads only the columns it needs and has a fairer pool.
- **Memory stays low under load.** Peak memory is below 25 MiB under load for Rust. Both use about 4 MiB when idle.
- **Rust is larger on disk.** The gateway binary is 17.7 MB, against 13.4 MB for Go. The image is 76 MB on distroless glibc, against 48 MB for Go on Alpine.

## Run it

From the repository root, with the compose demo running (`docker compose up --build -d`):

```sh
# a larger dataset (into the demo appdb)
docker run --rm -i --network titaniumgraphapi-r_default mysql:8.4 mysql -h tidb -P 4000 -u root < bench/gateway/scale.sql

# the two gateways, same limits and config (build the Go image from its repository);
# the Go gateway does not know the Rust-only keys, so they go, the demo secret with them
sed -e 's/^\(  graphiql:\) true/\1 false/' -e 's/^\(  debug:\) true/\1 false/' \
    -e 's/^\(  hot_reload:\) true/\1 false/' \
    -e '/^ *\(expose_db_errors\|allow_insecure_secret\|active_column\):/d' gqlgate.yaml > /tmp/bench.yaml
secret="$(openssl rand -base64 48)"
for n in "rust-bench gqlgate:local" "go-bench gqlgate-go:bench"; do set -- $n
  docker run -d --name $1 --network titaniumgraphapi-r_default --cpus 2 --memory 512m \
    -e GQLGATE_JWT_SECRET="$secret" -e GQLGATE_DB_HOST=tidb \
    -v /tmp/bench.yaml:/etc/gqlgate/gqlgate.yaml:ro $2 -config /etc/gqlgate/gqlgate.yaml
done

python bench/gateway/run.py parity    # identical answers only
python bench/gateway/run.py 20s 50    # the load test, writes results.json
python bench/gateway/report.py results.json

# two or more builds or gateways by name: CPU per request, then throughput
python bench/gateway/cpubench.py 8s 20 rust-bench go-bench
python bench/gateway/rbench.py 15s 50 rust-bench go-bench
```

Run the scripts from `bench/gateway/` itself: they import `run.py`, which mints its tokens through the container named `rust-bench`. `ONLY=pk_lookup,introspection` limits the queries, and `ROUNDS=3` sets the rounds for `cpubench.py`.

Keep the machine otherwise idle while it runs. A compile or a busy TiDB changes the numbers.
