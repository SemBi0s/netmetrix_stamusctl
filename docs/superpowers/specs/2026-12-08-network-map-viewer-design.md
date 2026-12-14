# Netmetrix Network Map Viewer — design

Date: 2026-12-08 · Status: draft for approval · Codename: `netmap`

## 1. Intent

Netmetrix is building an extension for ClearNDR Community (deployed with stamusctl) that turns the network metadata Suricata already produces into a fast, interactive picture of the network:

- **who talks to whom**, from source to destination, over which service;
- a **map of the network**, with the **top talkers** highlighted;
- a **page per host** showing everything seen from or to that host.

It must feel smooth and very fast, and have **very low storage and resource impact**, because it runs on the same machine as an already heavy stack (OpenSearch, Scirius, Arkime…).

The user's decisions, as stated:

- Read the data **from Suricata** and store it in a more optimized, compressed form ("a db or any faster tool").
- The app runs **in parallel with OpenSearch** and must **never query OpenSearch**: it is too slow and not suited to this use.
- Storage approach **A**: embedded DuckDB inside one Rust service (see §4).
- **Ports and protocols are first-class** (added 2026-12-09): every flow keeps source port, destination port, transport protocol and application protocol, and a **dedicated "Ports et protocoles" dashboard** shows what happened on the network by port and protocol (§5.6).
- Three map layouts, **each its own dashboard**: Graph (A), Networks (B), Flow paths (C) — mockups in `~/nmxstamusctl/.superpowers/brainstorm/mockups/map-layout.html`.
- The host page exactly as mocked up in `.../mockups/host-page.html`, **including** the extra details that need non-flow Suricata events (names, MAC, domains contacted, alerts, files).
- The web app uses the **Netmetrix Design System** (claude.ai artifact `KocF6vRKhr2xoyKDsJy3Qf`), **rebuilt in Rust** where needed.
- The **web app is written in Rust too** (no React, no JavaScript build).
- Fonts: **Aptos** (text) and **Aptos Display** (titles), replacing the design system's Manrope and Sora.
- Template changes go into the fork `netmetrix_stamusctl-templates`, never upstream.
- PCAP replays (`stamusctl compose readpcap`) are **stored at their real time (A) and kept as their own dataset, selectable in the UI (C)** — see §5.3.

## 2. Goals, non-goals, anti-goals

**Goals**

1. Ingest Suricata EVE events continuously, with no loss and no duplicates across restarts and log rotations.
2. Store them compactly: target ≤ 10 % of the size of the JSON they come from.
3. Answer every dashboard query for a 24 h window in < 300 ms (p95) on a sensor seeing ~1 M flows/day; host page in < 500 ms; 7-day windows in < 1 s.
4. Three interactive dashboards plus a host page, all sharing a time range, search and a top-talkers panel; every host is clickable everywhere.
5. One small container, off by default, switched on with one config value, behind the existing ClearNDR login.

**Non-goals (for this version)**

- Querying or writing to OpenSearch, Scirius' database, or Suricata's configuration.
- Alert triage or rule management (the host page lists alerts and links to ClearNDR for details).
- PCAP retrieval (Arkime already does it).
- Multiple sensors / multiple `eve.json` sources.
- GeoIP / ASN enrichment.
- Its own user accounts.

**Anti-goals (failure even if it works)**

- A noticeable load on the sensor: Suricata dropping packets or OpenSearch slowing down because of netmap.
- A sluggish UI: dashboards that stutter while panning/zooming, or spinners longer than a second on common ranges.
- Silent data gaps or double counting after a restart or a daily rotation.
- Any page reachable without being logged in to ClearNDR.

## 3. Constraints and facts found

- Suricata 8.0 writes everything to one file, `eve.json`, on the host at `<release location>/containers-data/suricata/logs/` (mounted at `/var/log/suricata` in the Suricata container). The file is world-readable.
- Event types present on the reference sensor: `flow`, `dns`, `tls`, `http`, `fileinfo`, `arp`, `alert` (when rules fire), `stats`, plus others depending on traffic (`smtp`, `mdns`, `anomaly`, `frame`…).
- Rotation (`suricata/suricata-logrotate`): daily, `rotate 3`, **rename** (`eve.json` → `eve.json.1`), `nocompress`, then `suricatasc -c reopen-log-files`. The collector must finish the renamed file before following the new one.
- `flow` events carry: `timestamp`, `flow_id`, `src_ip`, `src_port`, `dest_ip`, `dest_port`, `proto`, `app_proto`, `flow.{pkts,bytes}_{toserver,toclient}`, `flow.start`, `flow.end`, `flow.age`, `flow.state`, `flow.reason`, `flow.alerted`, `community_id`, `ether.{src,dest}_macs`, `in_iface`. IPv6 appears in full expanded form.
- The ClearNDR templates already have the pattern to copy: Grafana is an optional service (`grafana.enabled`, default false) with its own folder, compose file and `*.config.yaml`, proxied by nginx at `/grafana/` behind `auth_request /scirius-auth-check` (redirects to `/accounts/login/?next=…` on 401/403).
- The Netmetrix Design System ships tokens (`tokens.css`, light + dark), fonts (Sora, Manrope, JetBrains Mono, OFL), and 8 **React 18** components (`Button`, `Badge`, `Card`, `MetricStat`, `StatusDot`, `Input`, `Switch`, `Tabs`) exposed on `window.NetmetrixDesignSystem_955cc8`. React is not bundled with it.
- Build machine: Rust 1.100 (in `~/.cargo/bin`, not on `PATH`), Docker 29; no Node.js (not needed: the front-end is Rust). The `wasm32-unknown-unknown` target and `trunk` are not installed yet; the Docker build stage installs them, and local dev adds them with `rustup target add` / `cargo install trunk`.
- The design system's `components/bundle.css` only holds page-wide basics; the 8 components' markup and styles live inside the React `bundle.js` (~20 KB). A Rust port must copy them from there and from each component's card (`api/components/<Comp>.md`). `tokens.css` is reused as is (font families changed, see §5.6).
- **Aptos / Aptos Display / Aptos Mono** are Microsoft fonts shipped with Windows 11 and Microsoft 365; their license does not allow redistributing the files in a published app. They are therefore referenced **by name only** (used when installed on the viewer's machine), with fallbacks; no Aptos file is embedded unless Netmetrix provides a web-font license.

## 4. Approaches considered

| | Approach | Trade-off | Verdict |
|---|---|---|---|
| **A** | **Embedded DuckDB in a single Rust binary** that tails `eve.json`, stores raw events + per-minute rollups, and serves the web app. | Columnar + compressed (≈10–20× smaller than JSON), millisecond aggregations, SQL for new questions. Costs a few hundred MB of RAM under heavy queries (capped) and ~30 MB of binary. | **Chosen by the user.** |
| B | Custom storage engine (compressed hourly segments + in-memory aggregates). | Smallest footprint, most predictable; several times the code (indexing, compaction, query layer), every new question needs code. | Rejected: cost; A can move to B later without touching the UI. |
| C | ClickHouse as an extra container. | Best analytics engine; 500 MB–1 GB idle RAM, a second heavy service. | Rejected: violates the low-resource goal. |

## 5. Architecture

```
 Suricata ──► eve.json (host dir, read-only mount)
                 │
        ┌────────▼─────────────────────────── netmap container ─┐
        │ Collector (tail, rotation-aware, checkpointed)         │
        │   → parser (flow, dns, tls, http, fileinfo, arp, alert)│
        │   → batcher (≤1 s or 10k events)                       │
        │ Storage: DuckDB (hot, today) + Parquet zstd (per day)  │
        │   + per-minute conversation rollups                    │
        │ HTTP API (axum) + embedded web app (Rust → WASM)       │
        └────────▲───────────────────────────────────────────────┘
                 │  /netmap/  (nginx, auth_request → Scirius)
              Browser
```

One process, one container, one data volume.

### 5.1 Collector

- Follows `/var/log/suricata/eve.json` (configurable path). Detects rotation by inode change: keeps reading the old file descriptor to EOF, then opens the new file from offset 0. Detects truncation (size < offset) and restarts at 0.
- On first start, starts at the **end** of the current file (no back-fill of history) unless `netmap.backfill=true`, in which case it reads `eve.json.3` … `eve.json` in order. *(Builder's call on how far back-fill goes; default off.)*
- Checkpoint `(inode, offset)` is written **in the same DuckDB transaction** as the batch it covers → exactly-once ingestion across crashes and restarts.
- Skips malformed or partial lines (a partial last line is retried on the next read). Counts skipped lines in `/api/health`.
- Ignores event types not listed in §5.2 (`stats`, `anomaly`, `frame`, …).
- **Unix-socket mode is not supported in v1.** When `suricata.unixSocket.enabled=true`, Suricata writes no `eve.json`. The template `fail`s with a clear message if both `netmap.enabled` and `suricata.unixSocket.enabled` are true, and `/api/health` reports "aucun eve.json" if the file never appears. *(Builder-check finding; my call.)*

### 5.2 Storage model

**Hot/cold split.** The current UTC day lives in DuckDB tables. At day rollover (plus a 10-min grace for late flows), each raw table's previous day is exported to `data/<table>/day=YYYY-MM-DD.parquet` (zstd, sorted by time then src) and deleted from DuckDB. Query views `UNION ALL` the hot table and the Parquet glob, with partition pruning on the day. Retention is then just deleting old Parquet files. *(This keeps the DuckDB file small and avoids DuckDB's "deleted space is not returned to the OS" behaviour.)*

**IP representation.** All IPs stored as `UHUGEINT` (IPv4 mapped into IPv6 `::ffff:a.b.c.d`), converted in Rust. Gives 16-byte fixed width, good compression, and CIDR matching as integer ranges. Rendering back to text happens in the API.

**Tables** (raw = hot table + daily Parquet):

| Table | Source | Key columns |
|---|---|---|
| `flows` (raw) | `flow` | `ts_start, ts_end, src_ip, src_port, dst_ip, dst_port, proto, app_proto, pkts_ts, pkts_tc, bytes_ts, bytes_tc, state, reason, alerted, flow_id, community_id` |
| `dns` (raw) | `dns` | `ts, src_ip, dst_ip, flow_id, type (query/answer), rrname, rrtype, rcode, answers (list<varchar>)` |
| `tls` (raw) | `tls` | `ts, src_ip, dst_ip, dst_port, flow_id, sni, version, ja3/ja4 if present, subject, issuer` |
| `http` (raw) | `http` | `ts, src_ip, dst_ip, dst_port, flow_id, hostname, method, url, status, length, user_agent` |
| `files` (raw) | `fileinfo` | `ts, src_ip, dst_ip, flow_id, app_proto, filename, size, magic, sha256 if present, direction` |
| `alerts` (raw) | `alert` | `ts, src_ip, dst_ip, src_port, dst_port, proto, flow_id, signature_id, signature, category, severity, action` |
| `conv_1m` / `conv_1h` (rollups) | `flow` | `bucket, src_ip, dst_ip, proto, src_port, dst_port, app_proto, bytes_ts, bytes_tc, pkts, flows` — `src_port` kept only when ≤ 1023 (well-known), else NULL ("éphémère"), so ephemeral client ports don't explode rollup size |
| `host_1m` / `host_1h` (rollups) | `flow` | `bucket, ip, bytes_out, bytes_in, flows_out, flows_in` |
| `hosts` | all | `ip, first_seen, last_seen, mac, mac_vendor, internal, network_id` |
| `host_names` | dns answers (A/AAAA → ip), tls sni (dst), http hostname (dst) | `ip, name, source, first_seen, last_seen, count` |
| `ingest_state` | — | `path, inode, offset, updated_at` |

- **Rollups follow the same hot/cold split** as raw tables: today's buckets live in DuckDB; at rollover each day is written to daily Parquet files at both granularities. Per-minute rollups are kept **7 days**, hourly rollups **365 days**. Queries pick the granularity from the range (≤ 2 days → minutes, beyond → hours), so long ranges stay fast and the DuckDB file stays small. *(Builder-check finding; my call.)*
- Rollups are aggregated in memory in Rust and flushed each batch (upsert into the current buckets). They power the three dashboards and the host page's totals, time series, peers and services; raw tables are only touched for the host page's lists (flows, names, alerts, files) and CSV export.
- A flow is attributed to the minute of its `ts_end` (when Suricata reports it). Long flows are therefore counted when they end. *(Known limitation, stated in the UI as "flux terminés".)*
- `hosts` and `host_names` are kept in memory as maps and flushed every batch; they are small.
- MAC vendor: a compact OUI table embedded in the binary. *(Builder's call on the source; must be license-compatible.)*

**Retention defaults** (configurable): raw tables 30 days, per-minute rollups 7 days, hourly rollups 365 days, `hosts`/`host_names` entries not seen for 365 days dropped. Nightly job applies retention.

**Resource defaults** (configurable): DuckDB `memory_limit=512MB`, `threads=2`; collector single-threaded parse with batched appends (DuckDB Appender).

### 5.3 Datasets: live traffic and PCAP replays

`stamusctl compose readpcap <file>` runs a second Suricata with `--set sensor-name=<file name>` writing into the same `eve.json`, with the capture's original timestamps, possibly while live capture runs.

- Every event gets a **`dataset`** column taken from the EVE `host` field. The live sensor's name (`suricata` by default, passed by the template as `NETMAP_LIVE_SENSOR`) is the **"Direct"** dataset; any other value is a **replay dataset** named after the capture file. Re-running the same file name appends to the same dataset.
- All tables (raw and rollups) carry `dataset`; Parquet paths become `data/<table>/dataset=<id>/day=YYYY-MM-DD.parquet`. Events are stored **at their own timestamp** in the right day, whatever day that is (A).
- Hot/cold: live data rolls over at the end of each UTC day as before. A replay dataset is **sealed** to Parquet once no new event has arrived for it for 10 minutes; later events for it reopen a new file for the affected days (several files per day partition are allowed).
- A `datasets` table records id, kind (live/replay), first/last event time, imported-at, event and flow counts.
- Retention: "Direct" follows the normal retention by event time. Replay datasets are kept `netmap.retentionReplayDays` (default 30) **after their import**, regardless of how old their traffic is, and can be deleted earlier from the UI (`Supprimer`).
- UI (C): a dataset selector in the top bar, default **Direct**. Choosing a replay sets the time range to that capture's span automatically. Each dashboard and the host page show only the selected dataset, so replays never distort live top talkers, deltas or "dernière activité". A small `Badge` "Rejeu : <fichier>" stays visible while a replay is selected.
- API: every endpoint takes `dataset` (default `live`); `GET /datasets` lists them; `DELETE /datasets/{id}` removes a replay.
- *(Choice A + C by the user; mechanics are my calls.)*

### 5.4 Internal vs external, and networks

- **Internal = Suricata's own `suricata.homenet`** (same setting ClearNDR already uses; default `192.168.0.0/16,10.0.0.0/8,172.16.0.0/12`), passed to the container, plus loopback and link-local which are always internal. One definition of "internal" across ClearNDR and netmap. *(Builder-check finding; my call.)*
- `netmap.networks` only **names** networks; it is a single string, since stamusctl settings have no list type: `"10.0.1.0/24=Serveurs,10.0.2.0/24=Postes"`. The most specific match wins. No Go change in stamusctl is needed.
- Networks dashboard grouping: listed networks by name; other internal IPv4 by /24, internal IPv6 by /64; all external hosts in one **Internet** group.

### 5.5 HTTP API (JSON, under `/netmap/api/`)

All endpoints take `from`, `to` (RFC 3339 or relative like `-24h`) and optional filters (`proto`, `port`, `q`). Responses are small: the server does the aggregation, the browser only draws.

| Endpoint | Returns |
|---|---|
| `GET /graph?limit=300` | nodes (ip, label, bytes, rank, internal, alerted) and edges (src, dst, bytes, flows, top services) for the top-N hosts by bytes; the rest folded into one "Autres" node per side (internal/external). |
| `GET /networks` | groups (id, name, cidr, host count, bytes), inter-group edges, and on `?group=id` the hosts inside one group with intra-group edges. |
| `GET /paths?limit=20` | top-N source → service → destination paths with bytes and flows. |
| `GET /top-talkers?limit=10` | ranked hosts with bytes in/out. |
| `GET /search?q=` | hosts by IP prefix, CIDR, hostname or MAC (max 20). |
| `GET /hosts/{ip}` | header + KPIs (sent, received, flows in/out, peers internal/external, deltas vs previous equal window, rank). |
| `GET /hosts/{ip}/timeline?step=auto` | bytes in/out per bucket (auto step: 1 min ≤ 2 h, 5 min ≤ 24 h, 1 h ≤ 7 d, 1 day beyond). |
| `GET /hosts/{ip}/peers`, `/services` | top peers with direction and services; services used as client / answered as server. |
| `GET /hosts/{ip}/neighbours` | ego-graph data for the small neighbour graph. |
| `GET /hosts/{ip}/names`, `/alerts`, `/files` | lists for the extra-details cards. |
| `GET /hosts/{ip}/flows?cursor=&dir=&peer=&port=&proto=` | paginated flows, newest first (keyset pagination, 200 per page); `format=csv` streams the whole filtered list. |
| `GET /ports?by=dst\|src&limit=50` | top ports with proto, service label, flows, bytes, distinct clients, distinct servers, and `new` = not seen in the previous window of equal length (max 7 days back). `by=src` lists well-known source ports; ephemeral ones are grouped as one "éphémère" row. |
| `GET /protocols` | breakdown by transport protocol (TCP, UDP, ICMP, IPv6-ICMP, …) and by application protocol (dns, tls, http, smb, …): flows, bytes, hosts. |
| `GET /ports/{proto}/{port}/talkers?limit=20` | top client → server pairs for one port, with bytes, flows, first/last seen. |
| `GET /ports/heatmap?limit=12` | flows per time bucket for the top N destination ports (same auto step as the host timeline). |
| `GET /health` | `eve_present`; `caught_up` (the collector reached the end of `eve.json` within the last 2 s); `ingest_lag_secs` = 0 when caught up, else now − newest event ts; `last_event_age_secs` = now − newest event ts (any type, `stats` included; informational: an idle link writes `stats` every 8 s); events/s, skipped lines, DB size, Parquet size, memory use. The web shows a top-bar chip: « À jour », « Retard d'ingestion : N s » (only above 10 s) or « Aucun eve.json trouvé ». *(Final-review ruling.)* |

Dashboards auto-refresh every 30 s when the time range is relative ("dernière heure"); fixed ranges never refresh.

### 5.6 Web app

**Stack.** Rust compiled to WebAssembly: **Leptos 0.8** (client-side rendering; 0.9 is still a release candidate), built with **trunk** in a Docker stage, output embedded into the server binary (`rust-embed`) and served under `/netmap/`. One Cargo workspace for everything, sharing the API types (`serde` structs) between server and browser. No CDN at runtime (sensors are often offline).

**Design system in Rust** — new crate `netmap/crates/nmx-ds`:

- `tokens.css` vendored from the artifact (version recorded in `VERSION`), with the font families overridden:
  - `--font-display: 'Aptos Display', 'Aptos', 'Segoe UI', system-ui, sans-serif`
  - `--font-body: 'Aptos', 'Segoe UI', system-ui, sans-serif`
  - `--font-mono: 'Aptos Mono', 'JetBrains Mono', ui-monospace, monospace`. No font file is shipped (font ruling): JetBrains Mono is used when installed, else the system monospace font, so numbers stay monospaced everywhere.
  - Sora and Manrope files are not shipped.
- The 8 components re-implemented as Leptos components with the same names, props and look as the React originals: `Button`, `Badge`, `Card`, `MetricStat`, `StatusDot`, `Input`, `Switch`, `Tabs`, each with its CSS in `nmx-ds/styles/` built on the tokens.
- A visual check page (`/netmap/_ds`, dev builds only) shows every component and variant, to compare side by side with the artifact's previews.

**Rendering** (all Rust, my call):

- Graph dashboard: **Canvas 2D** via `web-sys` (WebGL only if profiling shows Canvas can't hold 60 fps at 2 000 nodes). Force-directed layout (Barnes–Hut, ForceAtlas2-style) in Rust running in a **Web Worker**, so the page never freezes; positions cached in `localStorage` per time range so the map doesn't jump between visits. Pan, zoom, hover, drag, click-to-open.
- Networks dashboard: Canvas 2D; group boxes in a stable deterministic layout, hosts inside with the same force code, clustered.
- Flow paths dashboard: Sankey layout written in Rust, drawn as SVG by Leptos (≤ 50 links ever drawn).
- Host page charts: SVG from Leptos (timeline bars); neighbour graph reuses the Graph canvas component.

**Screens.** Exactly as the approved mockups, re-skinned with the design system:

- Top bar: Netmetrix logo (mark), `Tabs` for **Graphe · Réseaux · Chemins de flux · Ports et protocoles**, a search `Input`, the shared time range (15 min, 1 h, 24 h, 7 j, personnalisé up to 365 days), a light/dark `Switch`. Beyond the 30-day raw window the host page's lists show "Détail conservé 30 jours" instead of an empty table.
- Each dashboard: the canvas plus a side panel (`Card`) with top talkers and, on hover/selection, the details of a link or path.
- **Ports et protocoles** (`/netmap/ports`): KPIs (ports de destination vus, protocoles applicatifs, nouveaux ports, part du trafic chiffré TLS); "Protocoles" — horizontal bars by transport protocol and by application protocol; "Ports les plus utilisés" — table (port, protocole, service, flux, octets, clients, serveurs, `Badge` "Nouveau") with a toggle **Port de destination / Port source**; clicking a port opens its detail (top client → serveur pairs, each host clickable); "Activité par port" — heatmap time × top 12 ports; protocol filter chips shared with the other dashboards.
- Host page (`/netmap/hosts/<ip>`): header (IP, names, MAC + vendor, network, first/last seen, rank `Badge`), 4 `MetricStat` KPIs, timeline, neighbour graph, top peers, services as client / as server, names contacted, alerts, files, and the full flow table with filters and CSV export.
- State lives in the URL (route + time range + filters) so any view can be bookmarked or shared.

**Design-system rules applied** (from its README):

- UI copy in **French**, short and factual, "vous" for the user; buttons in the infinitive ("Exporter", "Réinitialiser"); numbers in `font-mono`; no emoji.
- **Light theme by default**, dark available (tokens provide both).
- Green is rare: map nodes and links in the neutral `ink` ramp, size/thickness by volume; **top 10 talkers** use the green ramp (`nmx-green-700`…`-400` by rank) with a rank label; selection uses `accent`. Hosts involved in alerts get a `status-crit` ring **and** a label/badge (never colour alone).
- Components from `nmx-ds` wherever one exists (`Tabs`, `Card`, `MetricStat`, `Badge`, `StatusDot`, `Input`, `Switch`, `Button`); tables and charts are built on the tokens. Icons: a few simple monochrome stroke SVGs in `text-muted` (none are provided by the system).

### 5.7 Packaging and integration

**In `netmetrix_stamusctl`** (this repo):

- Cargo workspace `netmap/`: crates `netmap-server` (collector, storage, API; binary `netmap`), `netmap-web` (Leptos app), `netmap-types` (shared API types), `nmx-ds` (design system).
- `netmap/Dockerfile`: stage 1 Rust + `wasm32-unknown-unknown` + trunk (build web, `wasm-opt -Oz`), stage 2 Rust (build server with the web embedded), stage 3 `debian:stable-slim` (or distroless cc) with the binary only; runs as an unprivileged user.
- GitHub workflow `.github/workflows/netmap.yml`: build, test, push `ghcr.io/sembi0s/netmetrix_stamusctl/netmap:<tag>` on tags and `:main` on main.

**In `netmetrix_stamusctl-templates`** (`data/clearndr/`), mirroring Grafana:

- `netmap/netmap.compose.yaml`: service `netmap`, `{{ if .Values.netmap.enabled }}`, image above, mounts `{{ .Release.location }}/containers-data/suricata/logs:/var/log/suricata:ro` and a named volume `netmap-data-{{ .Release.seed }}:/data`, on the `clearndr` network, `mem_limit` from config, restart policy from globals.
- `netmap/netmap.config.yaml`: `netmap.enabled` (bool, default false), `netmap.retentionRawDays` (30), `netmap.retentionMinuteDays` (7), `netmap.retentionHourDays` (365), `netmap.memoryLimit` ("512MB"), `netmap.networks` (string, `"CIDR=Nom,…"`, default empty), `netmap.backfill` (false), `netmap.retentionReplayDays` (30). The compose file also passes the live sensor name and `suricata.homenet` to the container. `netmap.memoryLimit` drives both the container's `NETMAP_MEMORY_LIMIT` (DuckDB `memory_limit`) and its memory cap (`memoryLimit` + 256m), so deployments change memory there; the server's `NETMAP_DUCKDB_MEMORY_LIMIT` (which wins over `NETMAP_MEMORY_LIMIT`) is for running the image outside the template, since setting it in a templated container would bypass the cap sizing.
- `compose.yml`: include `netmap/netmap.compose.yaml`; `config.yaml`: include the new config file.
- `nginx/conf.d/selks6.conf`: extend the `scirius-auth-check` condition to `netmap.enabled`; add `location = /netmap` → 301 `/netmap/` and `location /netmap/` with `auth_request /scirius-auth-check`, the same `error_page` redirect to the login, and `proxy_pass http://netmap:8080/netmap/`.
- Proxy-mode (`globals.proxy.enabled`) handled the same way Grafana is.

## 6. Performance and resource budget (acceptance targets)

| Measure | Target, on a sensor with ~1 M flows/day (~12 flows/s average, 1 k/s bursts) |
|---|---|
| Ingest lag | < 5 s p95 |
| CPU | < 5 % of one core average; < 50 % of one core during bursts |
| RAM | < 150 MB idle; < 600 MB peak (DuckDB capped at 512 MB) |
| Disk | ≤ 10 % of the JSON volume of the stored event types; ≤ 3 GB for 30 days raw + 1 year rollups at that rate |
| API | dashboards 24 h < 300 ms p95; host page < 500 ms; 7 d < 1 s |
| Front-end | first view < 1 s on LAN; 60 fps pan/zoom with 2 000 nodes; WASM + JS glue < 600 KB gzip |

A synthetic EVE generator (part of the test tooling) produces a 1 M-flows/day workload with realistic DNS/TLS/HTTP mix to verify these numbers.

## 7. Testing

- Rust unit tests: EVE parsing per event type (fixtures copied from the reference sensor, anonymised), IP encoding, CIDR/network matching, rollup arithmetic.
- Collector tests: rotation by rename, truncation, partial last line, crash between batch and checkpoint (no loss, no duplicate), interleaved live + replay events landing in the right datasets and days.
- Storage tests: hot→Parquet rollover, views across hot + cold, retention deletion.
- API tests: each endpoint against a fixture database.
- Front-end: `wasm-bindgen-test` for layout code (force, Sankey) and `nmx-ds` components; one Playwright smoke test per screen in CI (in Docker).
- Load test with the synthetic generator against §6 targets.
- End-to-end on the reference sensor: enable via `stamusctl config set netmap.enabled=true`, check `/netmap/` requires login and shows live data.

## 8. Left to the builder

- Exact DuckDB column types beyond those fixed above, indexes/sort keys, batch sizes.
- How far back-fill reads and whether it's throttled.
- OUI table source (license-compatible).
- The ClearNDR/Scirius URL format for "Ouvrir dans ClearNDR" links from alerts (fall back to no link if none is stable).
- Exact thresholds for folding small hosts into "Autres", and whether IPv6 link-local is hidden by default (suggested: hidden, toggle to show).
- Icon drawings, empty states and loading states, within the design-system rules.
- Rust crate choices beyond DuckDB (`duckdb` crate, bundled), axum, Leptos 0.8 and trunk.
