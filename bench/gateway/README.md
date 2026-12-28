# Rust vs Go gateway benchmark

Runs the Rust gateway and the Go gateway it replaces side by side. Both use the same TiDB, the same config and the same container limits. For every query the script first checks that both answer identically, then load-tests each in turn with [oha](https://github.com/hatoo/oha).

## Results (2026-12-28)

**Setup**
- Docker Desktop on Windows 11, 8 cores; TiDB v8.5.6 from `docker compose`.
- Each gateway: 2 CPUs, 512 MiB, the demo `gqlgate.yaml` with `debug`, `graphiql` and `hot_reload` off.
- Data: the demo schema plus [`scale.sql`](scale.sql), which loads 1,005 users, 100,005 posts and 300,005 comments.
- Load: 50 concurrent connections, a 5 s warm-up, then 20 s per gateway.
- Rust is commit `607f28c`. Go is `TitaniumGraphAPI` at `f796081`.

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

# the two gateways, same limits and config (build the Go image from its repository)
sed -e 's/^\(  graphiql:\) true/\1 false/' -e 's/^\(  debug:\) true/\1 false/' \
    -e 's/^\(  hot_reload:\) true/\1 false/' gqlgate.yaml > /tmp/bench.yaml
for n in "rust-bench gqlgate:local" "go-bench gqlgate-go:bench"; do set -- $n
  docker run -d --name $1 --network titaniumgraphapi-r_default --cpus 2 --memory 512m \
    -e GQLGATE_JWT_SECRET=dev-secret-change-me-0123456789abcdef -e GQLGATE_DB_HOST=tidb \
    -v /tmp/bench.yaml:/etc/gqlgate/gqlgate.yaml:ro $2 -config /etc/gqlgate/gqlgate.yaml
done

python bench/gateway/run.py parity    # identical answers only
python bench/gateway/run.py 20s 50    # the load test, writes results.json
python bench/gateway/report.py results.json
```

Keep the machine otherwise idle while it runs. A compile or a busy TiDB changes the numbers.
