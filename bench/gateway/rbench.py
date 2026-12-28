"""Load-tests gateway containers one after another on the bench queries.

    python rbench.py 15s 50 rust-base rust-opt   (container names on the compose network)

Each container is warmed up for 5 s per query, then measured; the order of
containers alternates per query so drift on the machine hits both alike.
"""

import json
import os
import subprocess
import sys

sys.argv, ARGS = sys.argv[:1], sys.argv[1:]
import run  # noqa: E402  (the shared query list and tokens)

DURATION, CONC, TARGETS = ARGS[0], ARGS[1], ARGS[2:]
NET = "titaniumgraphapi-r_default"
ONLY = os.environ.get("ONLY", "").split(",") if os.environ.get("ONLY") else None


def load(target, tok, query, duration):
    body = json.dumps({"query": query})
    r = subprocess.run(
        ["docker", "run", "--rm", "--network", NET, "ghcr.io/hatoo/oha:latest", "-z", duration, "-c", CONC,
         "--no-tui", "--output-format", "json", "-m", "POST", "-T", "application/json",
         "-H", f"Authorization: Bearer {tok}", "-d", body, f"http://{target}:8080/graphql"],
        capture_output=True, text=True, check=True, env={**os.environ, "MSYS_NO_PATHCONV": "1"})
    j = json.loads(r.stdout)
    s, p = j["summary"], j["latencyPercentiles"]
    return round(s["requestsPerSec"]), p["p50"] and round(p["p50"] * 1000, 1), p["p99"] and round(p["p99"] * 1000, 1)


rows = []
for i, (name, tok, q) in enumerate(run.QUERIES):
    if name == "update_mutation" or (ONLY and name not in ONLY):
        continue
    order = TARGETS if i % 2 == 0 else list(reversed(TARGETS))
    res = {}
    for t in order:
        load(t, tok, q, "5s")
        res[t] = load(t, tok, q, DURATION)
    rows.append((name, res))
    print(name, " ".join(f"{t}: {res[t][0]} req/s p50 {res[t][1]} p99 {res[t][2]}" for t in TARGETS), flush=True)

print("\n| Query | " + " | ".join(f"{t} req/s (p50 / p99 ms)" for t in TARGETS) + " |")
print("|---|" + "---:|" * len(TARGETS))
for name, res in rows:
    print(f"| {name} | " + " | ".join(f"{res[t][0]:,} ({res[t][1]} / {res[t][2]})" for t in TARGETS) + " |")
