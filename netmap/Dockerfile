# syntax=docker/dockerfile:1
# Netmap Network Map Viewer image. Build context: netmap/ (cd netmap && docker build -t netmap:dev .)
#
# Base images are pinned by tag and digest (the multi-arch index digest, resolved on 2026-12-10 with
# `docker buildx imagetools inspect <image:tag>`); the tag is for readers. Dependabot (docker ecosystem)
# keeps both current.
# rust:*-trixie and distroless cc-debian13 share glibc 2.41 and libstdc++, so the binary links the same libraries at run time.

# Build tool versions. WASM_BINDGEN_VERSION must equal the `wasm-bindgen` version in Cargo.lock
# (the `web` stage fails the build otherwise).
ARG TRUNK_VERSION=0.22.2
ARG WASM_BINDGEN_VERSION=0.2.130

# ---- tools: trunk + wasm-bindgen-cli, compiled from crates.io with --locked ----------------------
# Chosen over downloading release tarballs: crates.io checksums are verified through each tool's own
# Cargo.lock, so there is no hash to maintain per architecture. The layer is cached until a version changes.
# One cargo registry cache per branch of the build: the stages run in parallel,
# and two cargo processes unpacking into the same cache fail ("File exists").
# sharing=locked makes separate builds on one machine take turns as well.
FROM rust:1.100-slim-trixie@sha256:391b75c3f92c9be38199a8c5b93a4e05394f1b33e288aac99f327706f918a578 AS tools
# Cap build parallelism: DuckDB C++ units need 1-2 GB each (a 16-way
# build exhausted a 16 GB WSL VM). Override with --build-arg CARGO_BUILD_JOBS=n.
ARG CARGO_BUILD_JOBS=4
ENV CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS} NUM_JOBS=${CARGO_BUILD_JOBS}
ARG TRUNK_VERSION
ARG WASM_BINDGEN_VERSION
RUN apt-get update \
 && apt-get install -y --no-install-recommends g++ make pkg-config \
 && rm -rf /var/lib/apt/lists/*
RUN --mount=type=cache,id=cargo-registry-tools,sharing=locked,target=/usr/local/cargo/registry \
    cargo install --locked --version "${TRUNK_VERSION}" trunk \
 && cargo install --locked --version "${WASM_BINDGEN_VERSION}" wasm-bindgen-cli

# ---- deps-base: workspace manifests and empty stub sources --------------------------------------
# Only manifests are copied here, so the dependency layers below are rebuilt only when
# Cargo.toml/Cargo.lock/a manifest changes, not when sources change.
FROM rust:1.100-slim-trixie@sha256:391b75c3f92c9be38199a8c5b93a4e05394f1b33e288aac99f327706f918a578 AS deps-base
# Cap build parallelism: DuckDB C++ units need 1-2 GB each (a 16-way
# build exhausted a 16 GB WSL VM). Override with --build-arg CARGO_BUILD_JOBS=n.
ARG CARGO_BUILD_JOBS=4
ENV CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS} NUM_JOBS=${CARGO_BUILD_JOBS}
RUN apt-get update \
 && apt-get install -y --no-install-recommends g++ make pkg-config \
 && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY .cargo .cargo
COPY crates/netmap-types/Cargo.toml crates/netmap-types/Cargo.toml
COPY crates/netmap-layout/Cargo.toml crates/netmap-layout/Cargo.toml
COPY crates/nmx-ds/Cargo.toml crates/nmx-ds/Cargo.toml
COPY crates/netmap-web/Cargo.toml crates/netmap-web/Cargo.toml
COPY crates/netmap-server/Cargo.toml crates/netmap-server/Cargo.toml
COPY tools/evegen/Cargo.toml tools/evegen/Cargo.toml
# Every member gets an empty lib and bin (and netmap-web its worker bin) so cargo can resolve the workspace.
RUN set -eux; \
    for d in crates/netmap-types crates/netmap-layout crates/nmx-ds crates/netmap-web crates/netmap-server tools/evegen; do \
      mkdir -p "$d/src"; : > "$d/src/lib.rs"; echo 'fn main() {}' > "$d/src/main.rs"; \
    done; \
    mkdir -p crates/netmap-web/src/bin; echo 'fn main() {}' > crates/netmap-web/src/bin/layout_worker.rs

# ---- web-deps: third-party crates for wasm32 (cached layer) --------------------------------------
FROM deps-base AS web-deps
RUN rustup target add wasm32-unknown-unknown
# Leptos type erasure (smaller wasm). Set per target, not as a global RUSTFLAGS, so host build scripts and
# proc macros are unaffected (this is the same value as .cargo/config.toml). No `dev-gallery` feature.
ENV CARGO_TARGET_WASM32_UNKNOWN_UNKNOWN_RUSTFLAGS="--cfg erase_components"
RUN --mount=type=cache,id=cargo-registry-web,sharing=locked,target=/usr/local/cargo/registry \
    cargo build --locked --profile wasm-release --target wasm32-unknown-unknown -p netmap-web --bins

# ---- web: Leptos WASM app (trunk) -----------------------------------------------------------------
FROM web-deps AS web
ARG WASM_BINDGEN_VERSION
# binaryen provides the wasm-opt that trunk runs (data-wasm-opt="z" in index.html, before SRI hashes are computed).
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates binaryen brotli \
 && rm -rf /var/lib/apt/lists/*
COPY --from=tools /usr/local/cargo/bin/trunk /usr/local/cargo/bin/wasm-bindgen /usr/local/cargo/bin/
# Keep the pinned wasm-bindgen-cli in step with the lockfile (trunk would otherwise download its own copy).
RUN grep -A1 '^name = "wasm-bindgen"$' Cargo.lock | grep -q "^version = \"${WASM_BINDGEN_VERSION}\"$" \
 || { echo "WASM_BINDGEN_VERSION=${WASM_BINDGEN_VERSION} does not match Cargo.lock"; exit 1; }
# Only the crates the web build depends on (netmap-web -> netmap-types, netmap-layout, nmx-ds).
COPY crates/netmap-types crates/netmap-types
COPY crates/netmap-layout crates/netmap-layout
COPY crates/nmx-ds crates/nmx-ds
COPY crates/netmap-web crates/netmap-web
# Stub sources are newer than the copied ones: touch so cargo rebuilds the workspace crates.
RUN find crates/netmap-types crates/netmap-layout crates/nmx-ds crates/netmap-web -name '*.rs' -exec touch {} +
WORKDIR /src/crates/netmap-web
# SRI stays on: trunk optimises both wasm files (wasm-opt -Oz via index.html) before hashing them.
# Fail loudly if the verified apt wasm-opt is missing: trunk would otherwise
# silently download its own unverified copy.
RUN command -v wasm-opt && wasm-opt --version
RUN trunk build --release --public-url /netmap/
# Precompress for the server.
RUN set -eux; \
    find dist -type f \( -name '*.wasm' -o -name '*.js' -o -name '*.css' -o -name '*.html' -o -name '*.svg' \) \
      | while read -r f; do gzip -9 -k -f "$f"; brotli -q 11 -k -f "$f"; done; \
    ls -l dist

# Only the built assets, so CI can check the size budget without building the server.
FROM scratch AS web-dist
COPY --from=web /src/crates/netmap-web/dist /

# ---- server-deps: third-party crates for the server (cached layer; duckdb bundled is slow) -------
FROM deps-base AS server-deps
RUN --mount=type=cache,id=cargo-registry-server,sharing=locked,target=/usr/local/cargo/registry \
    cargo build --release --locked -p netmap-server

# ---- server: netmap binary with the web assets embedded -----------------------------------------
FROM server-deps AS server
COPY crates crates
# crates/netmap-server/data/ (optional oui.csv) is copied as is; the build works without it.
COPY --from=web /src/crates/netmap-web/dist crates/netmap-web/dist
RUN find crates -name '*.rs' -exec touch {} + \
 && cargo build --release --locked -p netmap-server \
 && install -D target/release/netmap /out/netmap \
 && install -d /out/data

# ---- runtime ---------------------------------------------------------------------------------------
# distroless cc (debian13/trixie, same glibc as the build stage): glibc, libgcc, libstdc++ (the bundled DuckDB is
# C++), ca-certificates. No shell, no package manager; only the binary is added.
FROM gcr.io/distroless/cc-debian13:nonroot@sha256:147226966a55b5d45e282d5c504872f2b0abcc2ef2a3a7eba44f8e175f872bdd AS runtime
COPY --from=server /out/netmap /usr/local/bin/netmap
# Empty /data owned by uid 10001 (created in the server stage; distroless has no shell to mkdir/chown).
COPY --from=server --chown=10001:10001 /out/data /data
ENV NETMAP_LISTEN=0.0.0.0:8080 \
    NETMAP_DATA_DIR=/data \
    NETMAP_EVE_PATH=/var/log/suricata/eve.json
USER 10001:10001
VOLUME /data
EXPOSE 8080
# The binary probes its own /netmap/api/health on NETMAP_LISTEN (exit 0 on HTTP 200); no shell or curl.
HEALTHCHECK --interval=30s --timeout=5s --start-period=20s --retries=3 \
  CMD ["/usr/local/bin/netmap", "--healthcheck"]
ENTRYPOINT ["/usr/local/bin/netmap"]
