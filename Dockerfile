# Builds the gqlgate gateway WITH the files in hooks/src/ compiled in.
#
# Rebuild (`docker compose up --build`) only when hooks/ or the source changes;
# gqlgate.yaml is mounted at run time and hot-reloaded. The layers below are
# ordered so that a changed hook recompiles only hooks/ and the binary, not
# the gateway or its dependencies.

FROM rust:1-bookworm AS base
WORKDIR /src
# Passed on to cargo; e.g. 2 on a machine short of memory.
ARG CARGO_BUILD_JOBS=default

# The workspace with empty sources: it changes only when a Cargo.toml or
# Cargo.lock does, so the dependencies stay cached otherwise.
FROM base AS manifests
COPY . .
RUN find crates hooks cmd -type f ! -name Cargo.toml -delete \
 && for m in crates/*/ hooks/; do mkdir -p "$m/src" && : > "$m/src/lib.rs"; done \
 && for m in hooks/build.rs cmd/gqlgate/src/main.rs; do mkdir -p "$(dirname "$m")" && echo 'fn main() {}' > "$m"; done

# Every step builds the same package, so that cargo resolves the same features.
# A hook that needs a new crate changes hooks/Cargo.toml only; Cargo.lock is
# completed here (no --locked) and keeps every version it already pins.
# `touch`: cargo compares times, and a copied file may be older than the
# placeholder built before it.
FROM base AS build
COPY --from=manifests /src .
RUN --mount=type=cache,id=gqlgate-cargo,target=/usr/local/cargo/registry \
    cargo build --release -p gqlgate-cmd
COPY crates crates
RUN --mount=type=cache,id=gqlgate-cargo,target=/usr/local/cargo/registry \
    find crates -type f -exec touch {} + && cargo build --release -p gqlgate-cmd
COPY hooks hooks
COPY cmd cmd
RUN --mount=type=cache,id=gqlgate-cargo,target=/usr/local/cargo/registry \
    find hooks cmd -type f -exec touch {} + && cargo build --release -p gqlgate-cmd

# glibc, CA certificates and nothing else: no shell, no package manager.
FROM gcr.io/distroless/cc-debian12:nonroot
COPY --from=build /src/target/release/gqlgate /usr/local/bin/gqlgate
EXPOSE 8080
# The start period covers database.startup_wait_seconds.
HEALTHCHECK --interval=10s --timeout=5s --start-period=90s --start-interval=1s \
  CMD ["gqlgate", "-healthcheck", "-config", "/etc/gqlgate/gqlgate.yaml"]
ENTRYPOINT ["gqlgate"]
CMD ["-config", "/etc/gqlgate/gqlgate.yaml"]
