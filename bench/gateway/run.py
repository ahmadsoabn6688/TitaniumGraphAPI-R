"""Compares the Rust and Go gqlgate gateways: same TiDB, same config, same
container limits. For every query: checks both answer identically, then
load-tests each with oha (sequentially) and samples CPU/memory.

Usage: python run.py [duration] [concurrency]
"""

import json
import subprocess
import sys
import threading
import time
import urllib.request

DURATION = sys.argv[1] if len(sys.argv) > 1 else "20s"
CONC = sys.argv[2] if len(sys.argv) > 2 else "50"
NET = "titaniumgraphapi-r_default"
PARITY_ONLY = DURATION == "parity"
TARGETS = {"rust": "rust-bench", "go": "go-bench"}
HOST_PORT = {}


def sh(*args, check=True):
    return subprocess.run(args, capture_output=True, text=True, check=check,
                          env={**__import__("os").environ, "MSYS_NO_PATHCONV": "1"})


def token(user):
    return sh("docker", "exec", "rust-bench", "gqlgate", "-config", "/etc/gqlgate/gqlgate.yaml",
              "-print-token", str(user)).stdout.strip()


ADMIN, AUTHOR = token(4), token(150)

QUERIES = [
    ("pk_lookup", ADMIN, "{ posts_by_pk(id: 5000) { id title views published_on } }"),
    ("page_50_with_relations", ADMIN,
     "{ posts_connection(first: 50, after: null) { nodes { id title views author { name email } "
     "comments_aggregate { count } } page_info { has_next_page end_cursor } } }".replace(", after: null", "")),
    ("nested_lists_3_levels", ADMIN,
     "{ users_connection(first: 20) { nodes { name posts(limit: 10) { title comments(limit: 5) { body } } } } }"),
    ("rbac_author_rows", AUTHOR,
     "{ posts_connection(first: 50) { nodes { id title published } total_count } }"),
    ("relationship_filter", ADMIN,
     "{ posts_connection(first: 20, where: {author: {name: {_eq: \"User 50\"}}}) { nodes { id title } } }"),
    ("aggregate_100k_rows", ADMIN,
     "{ posts_aggregate(where: {published: {_eq: true}}) { count avg { views } max { rating } } }"),
    ("native_query_typed_json", ADMIN,
     "{ author_activity(args: {since: \"2026-01-01\"}) { name posts view_rank author { email } } "
     "users_by_email(email: \"ada@example.com\") { name metadata { tier tags } } }"),
    ("introspection", ADMIN,
     "query IntrospectionQuery { __schema { queryType { name } mutationType { name } types { ...FullType } "
     "directives { name description locations args { ...InputValue } } } } "
     "fragment FullType on __Type { kind name description fields(includeDeprecated: true) { name description "
     "args { ...InputValue } type { ...TypeRef } isDeprecated deprecationReason } inputFields { ...InputValue } "
     "interfaces { ...TypeRef } enumValues(includeDeprecated: true) { name description isDeprecated deprecationReason } "
     "possibleTypes { ...TypeRef } } fragment InputValue on __InputValue { name description type { ...TypeRef } defaultValue } "
     "fragment TypeRef on __Type { kind name ofType { kind name ofType { kind name ofType { kind name ofType { kind name } } } } }"),
    ("update_mutation", ADMIN,
     "mutation { update_posts_by_pk(id: 5000, _set: {views: 4242}) { id views } }"),
]


def post(target, tok, query):
    body = json.dumps({"query": query}).encode()
    out = sh("docker", "run", "--rm", "--network", NET, "curlimages/curl:8.11.1", "-s",
             f"http://{target}:8080/graphql", "-H", "Content-Type: application/json",
             "-H", f"Authorization: Bearer {tok}", "--data-binary", body.decode()).stdout
    return json.loads(out)


def sample_stats(name, stop, out):
    while not stop.is_set():
        r = sh("docker", "stats", "--no-stream", "--format", "{{.CPUPerc}} {{.MemUsage}}", name, check=False)
        parts = r.stdout.split()
        if parts:
            cpu = float(parts[0].rstrip("%"))
            mem = parts[1]
            val = float(mem[:-3]) * (1024 if mem.endswith("GiB") else 1) if mem.endswith("iB") else 0
            out.append((cpu, val))


def load(target, tok, query, duration=None):
    body = json.dumps({"query": query})
    stop, stats = threading.Event(), []
    t = threading.Thread(target=sample_stats, args=(target, stop, stats))
    t.start()
    r = sh("docker", "run", "--rm", "--network", NET, "ghcr.io/hatoo/oha:latest", "-z", duration or DURATION, "-c", CONC,
           "--no-tui", "--output-format", "json", "-m", "POST", "-T", "application/json",
           "-H", f"Authorization: Bearer {tok}", "-d", body, f"http://{target}:8080/graphql")
    stop.set()
    t.join()
    j = json.loads(r.stdout)
    s, p = j["summary"], j["latencyPercentiles"]
    codes = j.get("statusCodeDistribution", {})
    cpu = max((c for c, _ in stats), default=0)
    mem = max((m for _, m in stats), default=0)
    return {
        "rps": s["requestsPerSec"] if s["successRate"] else 0.0,
        "p50_ms": p["p50"] and p["p50"] * 1000, "p99_ms": p["p99"] and p["p99"] * 1000,
        "success": s["successRate"], "codes": codes, "peak_cpu_pct": cpu, "peak_mem_mib": mem,
    }


def main():
    results = []
    for name, tok, q in QUERIES:
        a, b = post("rust-bench", tok, q), post("go-bench", tok, q)
        same = a == b
        if "errors" in a or "errors" in b:
            print(f"!! {name}: errors\n rust={json.dumps(a)[:300]}\n go={json.dumps(b)[:300]}")
        row = {"query": name, "identical_response": same}
        if PARITY_ONLY:
            print(name, "identical" if same else f"DIFFERENT\n rust={json.dumps(a)[:400]}\n go={json.dumps(b)[:400]}")
            continue
        for impl, target in TARGETS.items():
            load(target, tok, q, "5s")  # warm-up
            row[impl] = load(target, tok, q)
            time.sleep(2)
        print(json.dumps(row))
        results.append(row)
    with open("results.json", "w") as f:
        json.dump({"duration": DURATION, "concurrency": CONC, "results": results}, f, indent=2)


if __name__ == "__main__":
    main()
