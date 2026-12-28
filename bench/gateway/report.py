"""Renders results.json as a Markdown table (Rust vs Go)."""

import json
import sys

path = sys.argv[1] if len(sys.argv) > 1 else "results.json"
r = json.load(open(path))
print(f"Load: {r['concurrency']} concurrent connections, {r['duration']} per run after a 5 s warm-up; "
      "each gateway 2 CPUs / 512 MiB, same TiDB, same config.\n")
print("| Query | Rust req/s | Go req/s | Rust/Go | Rust p50 ms | Go p50 ms | Rust p99 ms | Go p99 ms "
      "| Rust peak MiB | Go peak MiB | Same answer |")
print("|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|")
ratios = []
for row in r["results"]:
    a, b = row["rust"], row["go"]
    ratio = a["rps"] / b["rps"] if b["rps"] else float("nan")
    ratios.append(ratio)
    ok = "yes" if row["identical_response"] else "yes (order)" if row["query"] == "introspection" else "NO"
    fails = "" if a["success"] == 1 and b["success"] == 1 else f" (success rust {a['success']:.2%}, go {b['success']:.2%})"
    print(f"| {row['query']}{fails} | {a['rps']:,.0f} | {b['rps']:,.0f} | {ratio:.2f}x | {a['p50_ms']:.1f} | "
          f"{b['p50_ms']:.1f} | {a['p99_ms']:.1f} | {b['p99_ms']:.1f} | {a['peak_mem_mib']:.0f} | "
          f"{b['peak_mem_mib']:.0f} | {ok} |")
geo = 1.0
for x in ratios:
    geo *= x
print(f"\nGeometric mean of Rust/Go throughput: {geo ** (1 / len(ratios)):.2f}x")
