# Netmap: network map viewer

Netmap draws the hosts seen by a ClearNDR sensor and the flows between them.
It reads Suricata's `eve.json`, and nothing else: no OpenSearch, no Scirius
database, no change to the Suricata configuration. Its UI is in French and
is served under `/netmap/`, behind the ClearNDR nginx and its Scirius login.

- **Server** (`crates/netmap-server`): Rust, axum and DuckDB. It tails
  `eve.json` into a DuckDB store (`/data/netmap.duckdb`), archives finished
  days to Parquet, applies the retention, and answers the JSON API under
  `/netmap/api/`. The web assets are embedded in the binary.
- **Web** (`crates/netmap-web`): Leptos compiled to WebAssembly, built with
  trunk. Pages: Graphe, Réseaux, Chemins de flux, Ports et protocoles, and
  a page per host.
- **Shared crates**: `netmap-types` (API types used by both sides),
  `netmap-layout` (force and Sankey layouts, tested natively), `nmx-ds`
  (the Netmetrix design system as Leptos components).
- **Tools**: `tools/evegen` generates synthetic EVE data for load tests.

The design spec is
`docs/superpowers/specs/2026-12-08-network-map-viewer-design.md` at the
repository root.

## Configuration

Netmap reads environment variables only. An empty variable counts as unset.

| Variable | Default | Meaning |
|---|---|---|
| `NETMAP_EVE_PATH` | `/var/log/suricata/eve.json` | The file to tail (rotated files `.1`–`.3` too, for back-fill). |
| `NETMAP_DATA_DIR` | `/data` | DuckDB store and Parquet archive. |
| `NETMAP_HOMENET` | `192.168.0.0/16,10.0.0.0/8,172.16.0.0/12` | Internal networks (Suricata's `HOME_NET` default). |
| `NETMAP_NETWORKS` | empty | Named networks, `CIDR=Nom,CIDR=Nom`. |
| `NETMAP_LIVE_SENSOR` | `suricata` | EVE `host` value of the live sensor (dataset "Direct"); other values are replays. |
| `NETMAP_RETENTION_RAW_DAYS` | `30` | Raw flows and events. |
| `NETMAP_RETENTION_MINUTE_DAYS` | `7` | Minute rollups. |
| `NETMAP_RETENTION_HOUR_DAYS` | `365` | Hour rollups. |
| `NETMAP_RETENTION_REPLAY_DAYS` | `30` | Replays, counted from their last import. |
| `NETMAP_MEMORY_LIMIT` | `512MB` | DuckDB `memory_limit` (set by the stamusctl template from `netmap.memoryLimit`). |
| `NETMAP_DUCKDB_MEMORY_LIMIT` | unset | Same, outside the template; wins over `NETMAP_MEMORY_LIMIT`. |
| `NETMAP_GRAPH_MAX_EDGES` | `2500` | Edge cap of the Graphe page. |
| `NETMAP_BACKFILL` | `false` | On the very first start, read the rotated files and `eve.json` from the beginning instead of from the end. |
| `NETMAP_LISTEN` | `0.0.0.0:8080` | Listen address. |
| `NETMAP_BATCH_MAX_BYTES` | 32 MiB | Largest ingestion batch. |
| `NETMAP_LOG_FORMAT` | `text` | `json` for JSON log lines. Verbosity follows `RUST_LOG` (default `info`). |
| `NETMAP_BASELINE_MIN_LEARNING_HOURS` | `72` | Baseline alerts: learning hours before any alert (24–720). |
| `NETMAP_BASELINE_SPIKE_FACTOR` | `3` | Volume spike factor over the hourly median (1.5–20). |
| `NETMAP_BASELINE_SPIKE_FLOOR_BYTES` | `50000000` | Minimum bytes for a volume spike. |
| `NETMAP_BASELINE_SPIKE_FLOOR_FLOWS` | `500` | Minimum flows for a volume spike. |
| `NETMAP_BASELINE_SILENCE_MIN_FLOWS` | `20` | Usual flows per hour below which silence is not reported (≥ 1). |
| `NETMAP_BASELINE_SCAN_MIN_PORTS` | `25` | Distinct ports in 5 minutes for a port scan (5–10000). |
| `NETMAP_BASELINE_ALERT_RETENTION_DAYS` | `90` | Alert retention (7–3650). |
| `NETMAP_BASELINE_FORGET_DAYS` | `90` | Baseline entries unseen this long are forgotten (7–3650). |
| `NETMAP_BASELINE_NEW_HOST_IPV6` | `false` | Alert on new IPv6 hosts. |
| `NETMAP_BASELINE_ENABLED` | all enabled | `kind=true\|false,…` (e.g. `port_scan=false`). |

The `NETMAP_BASELINE_*` values are defaults: a value saved from the UI wins.

The authoritative list, with the memory caveats, is the module doc of
`crates/netmap-server/src/config.rs`. In ClearNDR, netmap is enabled
through stamusctl (`netmap.*` keys); see the README of the templates
repository.

## Build

Rust is pinned by `rust-toolchain.toml` (1.100, with the
`wasm32-unknown-unknown` target). `trunk` and `wasm-bindgen-cli` must match
the versions in the `Dockerfile`. The bundled DuckDB is a large C++ build:
cap the parallelism (`CARGO_BUILD_JOBS=2` or `4`) on small machines.

```sh
# Web (writes crates/netmap-web/dist, embedded by the server build)
cd crates/netmap-web && trunk build --release --public-url /netmap/ && cd ../..
# Server
cargo build --release -p netmap-server        # target/release/netmap
# Image (multi-stage; builds both)
docker build -t netmap:dev .
```

Without `crates/netmap-web/dist`, the server build creates a placeholder
page. The optional IEEE OUI table (`crates/netmap-server/data/oui.csv`,
not committed) adds MAC vendor names; the build works without it.

## Run

```sh
docker run --rm -p 127.0.0.1:8080:8080 \
  -v /path/to/suricata/logs:/var/log/suricata:ro \
  -v netmap-data:/data \
  -e NETMAP_NETWORKS='10.0.0.0/24=Serveurs,10.0.4.0/22=Postes' \
  netmap:dev
```

Then open `http://127.0.0.1:8080/netmap/`. Outside ClearNDR there is no
login in front of it: bind it to the loopback, as above. The image runs as
uid 10001 and has a `HEALTHCHECK` (`netmap --healthcheck`). With a host
directory instead of a named volume, `/data` must be writable by uid 10001
and `eve.json` readable by it (Suricata logs are often `0640 root`), or run
the container with `--user` set to a uid that has those rights.
`GET /netmap/api/health` reports whether `eve.json` was found, whether the
collector is caught up, the ingestion lag and the store size.

To replay a capture, run Suricata on the pcap with a sensor name other
than the live one (EVE `host`), and append its EVE lines to the watched
file: the capture becomes a dataset in the picker.

## Test

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo clippy -p netmap-web --target wasm32-unknown-unknown -- -D warnings
cargo test --workspace
```

- Front-end budget: gzip -9 of the `.wasm`, `.js` and `.css` files in
  `crates/netmap-web/dist` must stay under 700 000 B (checked in CI; raised
  from 600 000 B for the baseline alerts pages: Alertes, Paramètres and the
  host page's alerts card).
- Browser smoke tests: `e2e/` (Playwright in its official image, pinned by
  digest in `e2e/run.sh`), against a running netmap:
  `BASE_URL=http://127.0.0.1:18080 REPLAY=<replay name> e2e/run.sh`.
  CI runs them against the built image (`.github/workflows/netmap.yml`,
  job `e2e`).
- Load test and performance budgets: `LOADTEST.md`.

## Known limitations

- The host page's alerts have no "Ouvrir dans ClearNDR" link yet: there is
  no stable Scirius URL for a signature or a host (`TODO(ClearNDR URL)` in
  `crates/netmap-web/src/pages/host/extras.rs`).
- Unix-socket EVE output is not supported: Suricata must write `eve.json`.
- Known performance misses are listed in `LOADTEST.md` (7-day graph cold
  load, cache misses on the 24 h graph, memory after a large back-fill).
