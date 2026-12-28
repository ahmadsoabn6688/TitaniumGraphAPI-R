# Engine benchmarks

Speed and conformance of the gateway's hand-written GraphQL engine
(`crates/graphql`) and YAML reader (`crates/config/src/yaml`) against
standard crates: apollo-parser / apollo-compiler and async-graphql-parser for
GraphQL; serde-saphyr, saphyr and yaml-rust2 for YAML. Results and verdicts:
[RESULTS.md](RESULTS.md).

This crate is not part of the gateway workspace (the root `Cargo.toml`
excludes it) and has its own `Cargo.lock`, so none of its dependencies reach
the gateway build. It reaches the YAML reader through the opt-in
`bench-internals` feature of `gqlgate-config`, which the gateway never
enables.

## Rerun

Windows has no MSVC linker here, so everything runs in Docker. From Git Bash,
in the repository root (a separate target volume keeps it from blocking other
builds):

```sh
in_docker() {
  MSYS_NO_PATHCONV=1 docker run --rm -v "$(pwd -W):/src" \
    -v gqlgate-cargo:/usr/local/cargo/registry -v gqlgate-bench-target:/target \
    -e CARGO_TARGET_DIR=/target -w /src/bench rust:1-bookworm "$@"
}

# Speed (criterion)
in_docker cargo bench --bench graphql
in_docker cargo bench --bench yaml

# GraphQL conformance: graphql-go's validation cases and the spec probes
in_docker cargo run --release --bin graphql_conformance

# YAML conformance: fetch the official test suite into the ignored data/
mkdir -p bench/data/yaml-test-suite
curl -sSL https://github.com/yaml/yaml-test-suite/archive/refs/heads/data.tar.gz \
  | tar xz -C bench/data/yaml-test-suite

# yaml.v3's own verdicts on the suite (the Go gateway's YAML library)
MSYS_NO_PATHCONV=1 docker run --rm -v "$(pwd -W)/bench:/src" -w /src/yamlv3 golang:1-bookworm \
  sh -c 'go run . ../data/yaml-test-suite/yaml-test-suite-data > ../data/yamlv3.txt'

in_docker cargo run --release --bin yaml_conformance -- \
  data/yaml-test-suite/yaml-test-suite-data data/yamlv3.txt
```

On Linux or macOS, run the same `cargo` commands in `bench/`.

## What is where

| Path | Content |
|---|---|
| `src/graphql.rs` | The GraphQL documents (small, README demo, introspection, ~100 KB generated) and graphql-go's two test schemas, as SDL and with the engine's API |
| `src/yaml.rs` | The shipped configs and a ~200 KB generated one |
| `build.rs` | Takes the validation cases from `crates/graphql/src/validation/tests/cases.rs` (not copied) |
| `benches/graphql.rs`, `benches/yaml.rs` | The criterion benchmarks |
| `src/bin/graphql_conformance.rs` | apollo-compiler on graphql-go's cases; feature probes |
| `src/bin/yaml_conformance.rs` | The YAML test suite through every reader, and agreement with yaml.v3 |
| `yamlv3/` | A Go program: yaml.v3 v3.0.1's accept/reject verdict per suite case |
