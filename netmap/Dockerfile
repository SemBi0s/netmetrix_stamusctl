# syntax=docker/dockerfile:1
# Netmap Network Map Viewer image. Build context: netmap/ (cd netmap && docker build -t netmap:dev .)

ARG TRUNK_VERSION=0.22.2

# ---- web: Leptos WASM app (trunk) --------------------------------------------------------
FROM rust:1.100-slim AS web
ARG TRUNK_VERSION
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl binaryen brotli \
 && rm -rf /var/lib/apt/lists/*
# Run from / so rustup uses the image toolchain and not a project file.
RUN rustup target add wasm32-unknown-unknown
RUN set -eux; \
    case "$(uname -m)" in x86_64) t=x86_64-unknown-linux-gnu;; aarch64) t=aarch64-unknown-linux-gnu;; *) exit 1;; esac; \
    curl -fsSL --retry 3 "https://github.com/trunk-rs/trunk/releases/download/v${TRUNK_VERSION}/trunk-${t}.tar.gz" \
      | tar -xz -C /usr/local/bin trunk; \
    trunk --version
WORKDIR /src
COPY . .
# Leptos type erasure (smaller wasm). Setting RUSTFLAGS overrides .cargo/config.toml, so repeat the cfg here.
# No `dev-gallery` feature: it is not enabled by default and must stay off in the image.
ENV RUSTFLAGS="--cfg erase_components"
WORKDIR /src/crates/netmap-web
# --no-sri: wasm-opt rewrites the wasm after trunk computed its integrity hashes.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    trunk build --release --public-url /netmap/ --no-sri
# Second wasm-opt pass (same feature set as index.html), then precompress for the server.
RUN set -eux; \
    for f in dist/*.wasm; do \
      wasm-opt -Oz --enable-bulk-memory --enable-nontrapping-float-to-int --enable-sign-ext \
        --enable-reference-types --enable-mutable-globals "$f" -o "$f.opt" && mv "$f.opt" "$f"; \
    done; \
    find dist -type f \( -name '*.wasm' -o -name '*.js' -o -name '*.css' -o -name '*.html' -o -name '*.svg' \) \
      | while read -r f; do gzip -9 -k -f "$f"; brotli -q 11 -k -f "$f"; done; \
    ls -l dist

# Only the built assets, so CI can check the size budget without building the server.
FROM scratch AS web-dist
COPY --from=web /src/crates/netmap-web/dist /

# ---- server: netmap binary with the web assets embedded -----------------------------------
FROM rust:1.100-slim AS server
RUN apt-get update \
 && apt-get install -y --no-install-recommends g++ make pkg-config \
 && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY . .
# crates/netmap-server/data/ (optional oui.csv) is copied as is; the build works without it.
COPY --from=web /src/crates/netmap-web/dist crates/netmap-web/dist
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p netmap-server \
 && install -D target/release/netmap /out/netmap

# ---- runtime ---------------------------------------------------------------------------------
FROM debian:stable-slim AS runtime
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates \
 && rm -rf /var/lib/apt/lists/* \
 && groupadd --gid 10001 netmap \
 && useradd --uid 10001 --gid 10001 --no-create-home --shell /usr/sbin/nologin netmap \
 && install -d -o 10001 -g 10001 /data
COPY --from=server /out/netmap /usr/local/bin/netmap
ENV NETMAP_LISTEN=0.0.0.0:8080 \
    NETMAP_DATA_DIR=/data \
    NETMAP_EVE_PATH=/var/log/suricata/eve.json
USER 10001:10001
VOLUME /data
EXPOSE 8080
# No curl in the image: plain HTTP/1.0 request over bash's /dev/tcp.
HEALTHCHECK --interval=30s --timeout=5s --start-period=20s --retries=3 \
  CMD ["bash", "-c", "exec 3<>/dev/tcp/127.0.0.1/8080 && printf 'GET /netmap/api/health HTTP/1.0\\r\\nHost: localhost\\r\\n\\r\\n' >&3 && head -n1 <&3 | grep -q ' 200 '"]
ENTRYPOINT ["/usr/local/bin/netmap"]
