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
  trunk. Pages: Graphe, Réseaux, Chemins de flux, Ports et protocoles,
  Alertes, Paramètres, and a page per host.
- **Shared crates**: `netmap-types` (API types used by both sides),
  `netmap-layout` (force and Sankey layouts, tested natively), `nmx-ds`
  (the Netmetrix design system as Leptos components).
- **Tools**: `tools/evegen` generates synthetic EVE data for load tests.

The design specs are
`docs/superpowers/specs/2026-12-08-network-map-viewer-design.md` and, for
the baseline alerts, `docs/superpowers/specs/2026-12-10-netmap-baseline-alerts-design.md`
at the repository root.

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
| `NETMAP_COLD_AFTER_DAYS` | `7` | Live archive days older than this are packed into zstd cold files, unpacked only when an API query needs them. `0` disables packing; 1 to 6 is refused at startup. |
| `NETMAP_MEMORY_LIMIT` | `512MB` | DuckDB `memory_limit` (set by the nmxstamusctl template from `netmap.memoryLimit`). |
| `NETMAP_DUCKDB_MEMORY_LIMIT` | unset | Same, outside the template; wins over `NETMAP_MEMORY_LIMIT`. |
| `NETMAP_GRAPH_MAX_EDGES` | `2500` | Edge cap of the Graphe page. |
| `NETMAP_BACKFILL` | `false` | On the very first start, read the rotated files and `eve.json` from the beginning instead of from the end. |
| `NETMAP_LISTEN` | `0.0.0.0:8080` | Listen address. |
| `NETMAP_BATCH_MAX_BYTES` | 32 MiB | Largest ingestion batch. |
| `NETMAP_LOG_FORMAT` | `text` | `json` for JSON log lines. Verbosity follows `RUST_LOG` (default `info`). |
| `NETMAP_BASELINE_MIN_LEARNING_HOURS` | `72` | Baseline alerts: hours with live traffic to learn before any alert, globally and for each new host (24–720). |
| `NETMAP_BASELINE_SPIKE_FACTOR` | `3` | A volume spike is above this factor times the largest usual value (1.5–20). |
| `NETMAP_BASELINE_SPIKE_FLOOR_BYTES` | `50000000` | A byte spike must also exceed this many bytes in the hour (≥ 0). |
| `NETMAP_BASELINE_SPIKE_FLOOR_FLOWS` | `500` | A flow spike must also exceed this many flows in the hour (≥ 0). |
| `NETMAP_BASELINE_SILENCE_MIN_FLOWS` | `20` | A silence is reported only when every usual value is at least this many flows (≥ 1). |
| `NETMAP_BASELINE_SCAN_MIN_PORTS` | `25` | Distinct ports tried in 5 minutes for a port scan (5–10000). |
| `NETMAP_BASELINE_ALERT_RETENTION_DAYS` | `90` | Alert retention (7–3650). |
| `NETMAP_BASELINE_FORGET_DAYS` | `90` | Baseline entries unseen this long are forgotten (7–3650). |
| `NETMAP_BASELINE_NEW_HOST_IPV6` | `false` | Alert on new IPv6 hosts too (`true`/`false`). |
| `NETMAP_BASELINE_ENABLED` | all enabled | `kind=true\|false,…` (e.g. `port_scan=false`); kinds left out stay enabled. |

The `NETMAP_BASELINE_*` values are defaults: a value saved from the
Paramètres page wins, and "Rétablir les valeurs par défaut" goes back to
them. An invalid value (unknown kind, out of range) stops the server at
start with a French message naming the variable. The kinds are listed under
"Baseline alerts" below.

The authoritative list, with the memory caveats, is the module doc of
`crates/netmap-server/src/config.rs`. In ClearNDR, netmap is enabled
through nmxstamusctl (`netmap.*` keys); see the README of the templates
repository.

## Baseline alerts

Netmap learns what is usual on the live sensor and raises an alert when
the traffic departs from it. Only the live dataset ("Direct") is learned
and alerted on; replays never are.

**Kinds** (wire value, UI label):

| Kind | Label | Raised when |
|---|---|---|
| `new_host` | Nouvelle machine | an internal host is seen for the first time |
| `new_service` | Nouveau port en écoute | an internal host serves a port it never served |
| `new_dst_port` | Nouveau port contacté | an internal host contacts a server port it never used (one open alert per host, listing its new ports) |
| `new_protocol` | Nouveau protocole | an internal host uses an application protocol it never used |
| `first_internet_out` | Premier accès Internet | an internal host reaches the Internet for the first time |
| `first_internet_in` | Première connexion depuis Internet | an internal host is reached from the Internet for the first time |
| `port_scan` | Balayage de ports | a host has failed TCP connections to at least `SCAN_MIN_PORTS` distinct ports within 5 minutes |
| `volume_spike` | Pic de trafic | an hour's bytes or flows of a host, or of one of its served ports, exceed the factor times the usual values for that hour of day, and the floor |
| `volume_silence` | Silence inhabituel | a host (or a served port of an active host) has no flow in an hour that always has at least `SILENCE_MIN_FLOWS` |

"Internal" is `NETMAP_HOMENET`. Novelties count successful flows only
(TCP: handshake done and data back from the server), and ephemeral ports
(49152–65535) are not keys. A volume profile keeps the last 14 values of
each hour of day (UTC); a spike or a silence needs at least 3 of them.
Volume hours are evaluated in event time, 10 minutes after the hour ends.
An outage hour is skipped (no silence, nothing learned): an hour with no
live flow at all, one during which `eve.json` was missing, or one with
live flows in fewer than 50 of its minutes while the same hour of the day
before had them in at least 50 (Suricata stopped or restarted with
`eve.json` left in place). And when more than 10 % of the regular hosts
(at least 3) would be silent in the same hour, the sensor lost part of
the traffic: that hour raises no silence and stays out of the profiles.

**Learning.** No alert is raised before global learning has seen
`NETMAP_BASELINE_MIN_LEARNING_HOURS` hours (default **72**) that hold at
least one live flow. A new host then learns for the same number of hours
before its own novelties and volume alerts (its `new_host` alert and port
scans are not held back). Events more than 24 h old when they are read
only learn, so the back-fill of `NETMAP_BACKFILL=true` never alerts, even
across a restart in the middle of it. The Alertes page shows the learning
progress until it is done.

**Upgrade seeding.** When this version starts on a store that already holds
traffic, it seeds the baseline from that history before alerting: raw flows
where they are still kept (`NETMAP_RETENTION_RAW_DAYS`), hour rollups
beyond. Seeding runs one day per step, oldest first, in the background; it
never raises an alert, and a restart resumes at the next day. Ingestion
goes on meanwhile (each day's write holds the store for about 0.1–0.5 s);
novelties seen during seeding are learned, not alerted, and volume alerts
wait for it. The Alertes and Paramètres pages show "Initialisation de la
ligne de base… n / N jours". Seeded hours count as learned, so a store
with 3 days of history alerts as soon as seeding ends (7 days at 1 M
flows/day: about 10 s, see `LOADTEST.md`). A fresh install has nothing to
seed and starts learning at once. Hosts are not forgotten
(`NETMAP_BASELINE_FORGET_DAYS`) while seeding runs.

**Statuses.** One open alert per host, kind and key: a repeat increments its
count and updates its latest evidence (the first and the latest event are
kept). `new_dst_port` is grouped per host: while a host has an open
(Nouvelle or Vue) `new_dst_port` alert, each new port it contacts is added
to that alert's port list (its key, comma-separated on the API) instead of
opening another, and a Vue alert becomes Nouvelle again; once it is Traitée or Acceptée, the next new port opens a
new one. Accepting it accepts every listed port.

| Status (wire) | Meaning |
|---|---|
| Nouvelle (`nouvelle`) | not looked at yet; counted in the nav badge |
| Vue (`vue`) | looked at, still open |
| Traitée (`traitee`) | handled. A novelty's key becomes known (no new alert for it); a scan, spike or silence that happens again opens a new alert. |
| Acceptée (`acceptee`) | "this is normal": the key is learned for good. For a spike or a silence, its values enter the profile and the host's level is relearned for 24 h without alerting. |

Traitée and Acceptée are final, except that a Traitée alert can still be
accepted. Alerts are kept `NETMAP_BASELINE_ALERT_RETENTION_DAYS` days;
baseline entries not seen for `NETMAP_BASELINE_FORGET_DAYS` days are
forgotten (seen again, they count as new). New alerts appear in the UI within
about 30 s of their flow being read.

**Pages.**

- **Alertes** (`/netmap/alertes`, badge = new alerts): counts (Nouvelles,
  Vues, Traitées 7 j, Acceptées 7 j), filters by status, kind and host, the
  table, bulk actions on a selection, and a detail panel
  (`/netmap/alertes/<id>`, deep-linkable) with the evidence, the usual
  range for volume alerts and the actions "Marquer comme vue", "Marquer
  comme traitée" and "Accepter comme normal" (confirmed). It always shows
  the live dataset, whatever dataset the other pages use.
- **Paramètres** (`/netmap/parametres`): the thresholds and retentions
  above, one switch per kind and the IPv6 switch, with a dot on every value
  that differs from its default. "Enregistrer" saves the changed values
  (they apply at once); "Rétablir les valeurs par défaut" (confirmed)
  forgets every saved value. Also shown: the learning state and the data
  retentions, read-only.
- The host page lists the host's open alerts, each linking to its panel.

**API** (under `/netmap/api/`): `GET /alerts` (filters `status`, `kind`,
`host`, `from`, `to`; comma-separated lists), `GET /alerts/summary`,
`GET|PATCH /alerts/{id}`, `POST /alerts/{id}/accept`, `POST /alerts/bulk`,
`GET|PUT|DELETE /settings`. Every write needs
`Content-Type: application/json`, even without a body. In ClearNDR, the
nginx login check covers all of them.

No nmxstamusctl template key is needed: the defaults above suit a sensor, and
the Paramètres page changes them per installation. To set other defaults
outside the UI, add `NETMAP_BASELINE_*` variables to the container.

## Cold storage

Live archive days older than `NETMAP_COLD_AFTER_DAYS` (default `7`) are
packed by the maintenance task, a few table-days per minute: the day's
Parquet parts of each raw and hour table are merged into one file, wrapped
in zstd and stored under `<data_dir>/cold/`. `0` disables packing; `1` to
`6` is refused at startup (the baseline reads the last 7 days). Replays and
minute rollups are never packed.

A cold day stays readable. An API query that reaches it unpacks the files
it needs into `<data_dir>/thaw/` (the first answer waits for it; the UI
says so) and reuses them afterwards. These unpacked copies are temporary
and uncompressed: each is deleted one hour after its last use, and while
present they can take more room than the same days did when warm. Leave
room for them when sizing the volume. Setting `NETMAP_COLD_AFTER_DAYS=0`
later stops new packing only: the days already packed stay cold, readable
the same way; they are not unpacked back.

`GET /netmap/api/health` reports `cold_bytes` (size of the cold files),
`thaw_bytes` (size of the unpacked copies in `thaw/`) and `cold_after_days`
(the configured value, `0` when packing is off).

The saving is modest: about 10 % of the archive on the measured traffic.
Most of the flow columns (flow IDs, community IDs) are hashes, which no
compressor shrinks.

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
  `BASE_URL=http://127.0.0.1:18080 REPLAY=<replay name> e2e/run.sh`
  (screenshots in `e2e/screenshots/`, or `SHOTS=<absolute dir>`).
  The Alertes tests need open alerts: CI back-fills 96 h of evegen traffic
  (learning completes), then appends 6 h made with
  `evegen --behaviour-change-after 0` and waits for the first alert
  (`.github/workflows/netmap.yml`, job `e2e`, against the built image).
- Baseline end to end on the host binary: `scripts/baseline-e2e.sh` (all 9
  kinds raised, fewer than 30 alerts; see its header).
- Load test and performance budgets: `LOADTEST.md`.

## Known limitations

- The host page's alerts have no "Ouvrir dans ClearNDR" link yet: there is
  no stable Scirius URL for a signature or a host (`TODO(ClearNDR URL)` in
  `crates/netmap-web/src/pages/host/extras.rs`).
- Unix-socket EVE output is not supported: Suricata must write `eve.json`.
- Known performance misses are listed in `LOADTEST.md` (7-day graph cold
  load, cache misses on the 24 h graph, memory after a large back-fill).
