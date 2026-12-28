"""CPU cost per request of gateway containers: the container's cgroup CPU
time over a fixed load divided by the requests served. Unlike requests per
second it hardly moves when the host is busy with other work.

    python cpubench.py 10s 20 rust-bench rust-opt     (ONLY=q1,q2 to filter)
"""

import json
import os
import statistics
import subprocess
import sys

sys.argv, ARGS = sys.argv[:1], sys.argv[1:]
import run  # noqa: E402

DURATION, CONC, TARGETS = ARGS[0], ARGS[1], ARGS[2:]
ROUNDS = int(os.environ.get("ROUNDS", "2"))
NET = "titaniumgraphapi-r_default"
ONLY = os.environ.get("ONLY", "").split(",") if os.environ.get("ONLY") else None
ENV = {**os.environ, "MSYS_NO_PATHCONV": "1"}


def sh(*a):
    return subprocess.run(a, capture_output=True, text=True, check=True, env=ENV).stdout


IDS = {t: sh("docker", "inspect", "-f", "{{.Id}}", t).strip() for t in TARGETS}


def cpu_usec(target):
    out = sh("docker", "run", "--rm", "-v", "/sys/fs/cgroup:/cg:ro", "alpine",
             "cat", f"/cg/docker/{IDS[target]}/cpu.stat")
    return int(out.split()[1])


def load(target, tok, query, duration):
    body = json.dumps({"query": query})
    j = json.loads(sh("docker", "run", "--rm", "--network", NET, "ghcr.io/hatoo/oha:latest", "-z", duration, "-c", CONC,
                      "--no-tui", "--output-format", "json", "-m", "POST", "-T", "application/json",
                      "-H", f"Authorization: Bearer {tok}", "-d", body, f"http://{target}:8080/graphql"))
    return sum(j["statusCodeDistribution"].values()), j["summary"]["requestsPerSec"]


rows = []
for i, (name, tok, q) in enumerate(run.QUERIES):
    if name == "update_mutation" or (ONLY and name not in ONLY):
        continue
    per = {t: [] for t in TARGETS}
    rps = {t: [] for t in TARGETS}
    for r in range(ROUNDS):
        order = TARGETS if (i + r) % 2 == 0 else list(reversed(TARGETS))
        for t in order:
            load(t, tok, q, "3s")
            before = cpu_usec(t)
            n, x = load(t, tok, q, DURATION)
            used = cpu_usec(t) - before
            per[t].append(used / max(n, 1))
            rps[t].append(x)
    med = {t: statistics.median(per[t]) for t in TARGETS}
    rows.append((name, med, {t: statistics.median(rps[t]) for t in TARGETS}))
    base = med[TARGETS[0]]
    print(name, " ".join(f"{t}: {med[t]:.0f} us/req ({base / med[t]:.2f}x)" for t in TARGETS), flush=True)

print("\n| Query | " + " | ".join(f"{t} CPU µs per request" for t in TARGETS) + " |")
print("|---|" + "---:|" * len(TARGETS))
for name, med, _ in rows:
    base = med[TARGETS[0]]
    print(f"| {name} | " + " | ".join(f"{med[t]:.0f} ({base / med[t]:.2f}×)" for t in TARGETS) + " |")
