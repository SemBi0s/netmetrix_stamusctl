# Netmetrix Network Map Viewer Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Build `netmap`, a single Rust container that tails Suricata's `eve.json`, stores events compactly (DuckDB + daily Parquet), and serves a Rust/WASM web app with three map dashboards and a page per host, plugged into ClearNDR behind its login.

**Architecture:** One Cargo workspace in `netmetrix_stamusctl/netmap/`: a server crate (collector → batcher → DuckDB/Parquet store → axum JSON API + embedded static web app), a Leptos CSR web crate compiled to WASM with trunk, a pure-Rust layout crate (force graph, Sankey) shared by the web app and tested natively, a shared API-types crate, and `nmx-ds`, the Netmetrix Design System ported to Leptos. The templates fork gets a `netmap/` service folder modelled on Grafana.

**Tech Stack:** Rust 1.100 (edition 2024), tokio 1, axum 0.8, duckdb 1 (features `bundled`, `parquet`), serde/serde_json 1, chrono 0.4, rust-embed 8, Leptos 0.8 (CSR) + leptos_router 0.8, trunk 0.22, web-sys/wasm-bindgen 0.2, gloo-net 0.6+, Docker multi-stage, GitHub Actions, stamusctl Go templates.

**Spec:** `docs/superpowers/specs/2026-12-08-network-map-viewer-design.md` (read it before any task; section numbers below refer to it).

## Global Constraints

- Never query OpenSearch, Scirius' DB, or modify Suricata config. Input is `eve.json` only (§1).
- Base path `/netmap/`; API under `/netmap/api/`. Container listens on `8080`.
- Live dataset id is `live` (shown "Direct"); replay dataset id = EVE `host` value (§5.3). Live sensor name from env `NETMAP_LIVE_SENSOR`, default `suricata`.
- IPs stored as `UHUGEINT`, IPv4 mapped into `::ffff:0:0/96`; rendered back as dotted IPv4 (§5.2).
- Retention defaults: raw 30 d, minute rollups 7 d, hour rollups 365 d, replays 30 d after import, hosts/names unseen 365 d (§5.2, §5.3).
- DuckDB defaults: `memory_limit='512MB'`, `threads=2` (§5.2).
- Config env vars (set by the template): `NETMAP_EVE_PATH` (`/var/log/suricata/eve.json`), `NETMAP_DATA_DIR` (`/data`), `NETMAP_HOMENET`, `NETMAP_NETWORKS` (`"CIDR=Nom,…"`), `NETMAP_LIVE_SENSOR`, `NETMAP_RETENTION_RAW_DAYS`, `NETMAP_RETENTION_MINUTE_DAYS`, `NETMAP_RETENTION_HOUR_DAYS`, `NETMAP_RETENTION_REPLAY_DAYS`, `NETMAP_MEMORY_LIMIT`, `NETMAP_BACKFILL`, `NETMAP_LISTEN` (`0.0.0.0:8080`).
- UI copy in French, "vous", infinitive buttons, numbers in mono, no emoji. Light theme default, dark via `data-theme="dark"`.
- Fonts: `--font-display: 'Aptos Display','Aptos','Segoe UI',system-ui,sans-serif`; `--font-body: 'Aptos','Segoe UI',system-ui,sans-serif`; `--font-mono: 'Aptos Mono','JetBrains Mono',ui-monospace,monospace`. Ship only JetBrains Mono woff2; never ship Aptos, Sora or Manrope files.
- Colour rules: nodes/links in `ink` ramp; top-10 talkers `nmx-green-700`→`nmx-green-400` by rank with a rank label; selection `accent`; alerted hosts `status-crit` ring **plus** a label. Status colour never alone.
- Times stored and sent in UTC (RFC 3339); the UI displays the browser's local time.
- Budgets (§6): ingest lag < 5 s p95; RAM < 150 MB idle / < 600 MB peak; API 24 h < 300 ms p95, host page < 500 ms, 7 d < 1 s; web WASM+JS < 600 KB gzip; 60 fps pan/zoom at 2 000 nodes.
- Image: `ghcr.io/sembi0s/netmetrix_stamusctl/netmap`. Config keys under `netmap.*` exactly as §5.7.
- Rust tooling is in `~/.cargo/bin` (not on `PATH`): prefix commands with `export PATH=$HOME/.cargo/bin:$PATH`.
- Spec refinement: layout algorithms (force, Sankey) live in the pure-Rust `netmap-layout` crate and are tested natively with `cargo test` instead of `wasm-bindgen-test` (no browser/Node runner needed); `nmx-ds` is tested by native SSR rendering.
- Ports & protocols (user requirement 2026-12-09): every flow keeps `src_port`, `dst_port`, `proto`, `app_proto`; rollups keep `src_port` only when ≤ 1023 (else NULL); dedicated dashboard `/ports` (Task 21, executed after Task 16).
- Branches: `feat/netmap` in both `netmetrix_stamusctl` and `netmetrix_stamusctl-templates`. Do not commit the pending `stamusctl-templates` rename files (`README.md`, `internal/app/app.go`, three `*_test.go`) as part of this work.

## Review Focus

1. **IPv6 written differently in URLs and events** (`fe80::1` vs Suricata's expanded `fe80:0000:…:0001`, `::ffff:10.0.0.1`): the host page and search must find the same host. → Task 2 test `parse_ip_forms_normalise`, Task 9 test `host_route_accepts_compressed_ipv6`.
2. **A scanner talking to tens of thousands of peers/ports**: graph, paths and host peers must stay capped and fast, never return 50 k edges. → Task 7 test `graph_caps_nodes_and_folds_rest`, Task 8 test `peers_limit_applies`.
3. **Port-less flows (ICMP, IPv6-ICMP, ARP) and missing `app_proto`**: no crash, service label falls back to the protocol name. → Task 3 test `icmp_flow_has_no_ports`, Task 7 test `service_label_fallbacks`.
4. **Flows crossing midnight UTC and events far in the past or future** (clock skew, replays): stored in the day of `ts_end`; future events (> 5 min ahead) clamped to now for "last seen" but stored at their timestamp. → Task 4 test `flow_crossing_midnight_lands_in_end_day`, Task 6 test `old_replay_lands_in_its_day`.
5. **Fresh install / no data / missing `eve.json`**: every endpoint returns empty arrays (not 500), health says `eve_present=false`, UI shows an empty state. → Task 9 test `empty_store_endpoints_return_empty`, Task 11 step for empty states.

---

## File Structure

```
netmetrix_stamusctl/netmap/
  Cargo.toml                       workspace (members below), shared deps, release profile
  rust-toolchain.toml              channel = "1.100", targets = ["wasm32-unknown-unknown"]
  Dockerfile                       3 stages: web (trunk) → server (cargo) → runtime
  crates/netmap-types/src/lib.rs   API request/response structs (serde), shared server↔web
  crates/netmap-layout/src/
    force.rs                       Barnes–Hut force layout (native + wasm)
    sankey.rs                      3-column Sankey layout
    lib.rs
  crates/netmap-server/
    src/main.rs                    startup, tasks wiring
    src/config.rs                  env → Config
    src/net.rs                     IP encoding, homenet, network names, grouping
    src/eve.rs                     EVE line → Event
    src/rollup.rs                  in-memory rollup aggregator
    src/store/mod.rs               Store: open, schema, write_batch, checkpoints, views
    src/store/schema.sql           CREATE TABLE statements
    src/store/archive.rs           roll-over to Parquet, replay sealing, retention, delete dataset
    src/collector.rs               Tailer (rotation/truncation) + collector loop
    src/query/mod.rs               Params, time-range/granularity helpers
    src/query/dashboards.rs        graph, networks, paths, top talkers, search
    src/query/host.rs              host endpoints, flows pagination, CSV
    src/api.rs                     axum router, handlers, static files
    src/health.rs                  counters + health snapshot
    tests/fixtures/*.jsonl         anonymised EVE lines per event type
    tests/*.rs                     integration tests per area
  crates/nmx-ds/
    src/lib.rs, src/components/{button,badge,card,metric_stat,status_dot,input,switch,tabs}.rs
    styles/tokens.css              vendored, fonts overridden
    styles/components.css          ported component styles
    fonts/JetBrainsMono-Variable-latin.woff2
    assets/netmetrix-mark.png
    VERSION                        artifact slug + version vendored
  crates/netmap-web/
    index.html, Trunk.toml
    src/main.rs, src/app.rs        router, shell
    src/state.rs                   URL-backed state (dataset, range, filters)
    src/api.rs                     typed fetch client
    src/shell/{topbar,time_range,dataset_picker,search}.rs
    src/canvas/{graph_view,worker_bridge}.rs, src/bin/layout_worker.rs
    src/pages/{graph,networks,paths,host,ds_gallery}.rs
  tools/evegen/src/main.rs         synthetic EVE generator (load tests)
  e2e/                             Playwright smoke tests (run in Docker)
.github/workflows/netmap.yml

netmetrix_stamusctl-templates/data/clearndr/
  netmap/netmap.compose.yaml, netmap/netmap.config.yaml
  compose.yml, config.yaml, nginx/conf.d/selks6.conf   (modified)
```

---

## Milestone 1 — Server

### Task 1: Workspace scaffold and shared API types

**Files:**
- Create: `netmap/Cargo.toml`, `netmap/rust-toolchain.toml`, `netmap/.gitignore` (`target/`, `dist/`), `netmap/crates/netmap-types/{Cargo.toml,src/lib.rs}`, empty-lib stubs for `netmap-layout`, `netmap-server` (bin `netmap`), `nmx-ds`, `netmap-web`.
- Test: `netmap/crates/netmap-types/src/lib.rs` (`#[cfg(test)]`)

**Interfaces:**
- Produces (in `netmap_types`, all `#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]`, `#[serde(rename_all = "snake_case")]`; timestamps `DateTime<Utc>`; byte/flow counters `u64`):
  - `Dir { Out, In, Both }`; `DatasetKind { Live, Replay }`
  - `Dataset { id: String, kind: DatasetKind, name: String, first_event: Option<DateTime<Utc>>, last_event: Option<DateTime<Utc>>, imported_at: DateTime<Utc>, flows: u64 }`
  - `GraphNode { id: String, label: String, bytes: u64, rank: Option<u32>, internal: bool, alerted: bool }` — `id` is the IP text, or `"autres-internes"` / `"autres-externes"`
  - `GraphEdge { src: String, dst: String, bytes: u64, flows: u64, services: Vec<String> }`
  - `GraphResponse { nodes: Vec<GraphNode>, edges: Vec<GraphEdge> }`
  - `NetGroup { id: String, name: String, cidr: Option<String>, internal: bool, host_count: u64, bytes: u64 }`, `GroupEdge { src: String, dst: String, bytes: u64, flows: u64 }`
  - `NetworksResponse { groups: Vec<NetGroup>, edges: Vec<GroupEdge>, hosts: Vec<GraphNode>, host_edges: Vec<GraphEdge> }` (hosts empty unless `group=` given)
  - `FlowPath { src: String, service: String, dst: String, bytes: u64, flows: u64, first: DateTime<Utc>, last: DateTime<Utc> }`, `PathsResponse { paths: Vec<FlowPath> }`
  - `TopTalker { ip: String, label: String, rank: u32, bytes_out: u64, bytes_in: u64 }`
  - `SearchHit { ip: String, label: String, matched: String, kind: String }` (`kind`: `ip|cidr|name|mac`)
  - `HostSummary { ip, label, names: Vec<String>, mac: Option<String>, mac_vendor: Option<String>, network: Option<String>, internal: bool, first_seen, last_seen, rank: Option<u32>, bytes_out, bytes_in, flows_out, flows_in, peers_internal: u64, peers_external: u64, delta_out_pct: Option<f64>, delta_in_pct: Option<f64> }`
  - `TimelinePoint { t: DateTime<Utc>, bytes_out: u64, bytes_in: u64 }`, `TimelineResponse { step_secs: u32, points: Vec<TimelinePoint> }`
  - `Peer { ip: String, label: String, dir: Dir, services: Vec<String>, bytes: u64, flows: u64 }`
  - `ServiceUse { service: String, bytes: u64, flows: u64 }`, `HostServices { as_client: Vec<ServiceUse>, as_server: Vec<ServiceUse> }`
  - `NameSeen { name: String, source: String, count: u64, last: DateTime<Utc> }` (`source`: `dns|tls|http`)
  - `AlertSeen { signature_id: u64, signature: String, severity: u8, count: u64, last: DateTime<Utc> }`
  - `FileSeen { ts: DateTime<Utc>, filename: String, app_proto: String, peer: String, dir: Dir, size: u64 }`
  - `FlowRow { ts_start, ts_end, src_ip: String, src_port: Option<u16>, dst_ip: String, dst_port: Option<u16>, proto: String, app_proto: Option<String>, pkts_ts: u64, pkts_tc: u64, bytes_ts: u64, bytes_tc: u64, state: Option<String> }`
  - `FlowPage { rows: Vec<FlowRow>, next_cursor: Option<String>, total: u64 }`
  - `Health { eve_present: bool, ingest_lag_secs: Option<f64>, events_per_sec: f64, skipped_lines: u64, db_bytes: u64, parquet_bytes: u64, rss_bytes: u64 }`
  - `RawNotice { retained_days: u32 }` — returned as `{"notice": …}` by list endpoints when the range is beyond raw retention

- [ ] **Step 1:** Write `netmap/Cargo.toml` as a workspace (`resolver = "3"`, members `crates/*`, `tools/evegen`), `[workspace.dependencies]` pinning the versions in Tech Stack, and `[profile.release] lto = true, codegen-units = 1, strip = true`; plus `[profile.wasm-release] inherits = "release", opt-level = "z"`.
- [ ] **Step 2:** Write test `types_roundtrip_json`: serialise a `HostSummary` with `mac: None` and `delta_out_pct: Some(38.0)`, deserialise, assert equal; and `dir_serialises_snake_case`: `serde_json::to_string(&Dir::Both) == "\"both\""`.
- [ ] **Step 3:** Run `cd netmap && cargo test -p netmap-types` → FAIL (types missing).
- [ ] **Step 4:** Implement the types above in `crates/netmap-types/src/lib.rs`.
- [ ] **Step 5:** Run `cargo test -p netmap-types` → PASS; `cargo check --workspace` → OK.
- [ ] **Step 6:** Commit `feat(netmap): workspace scaffold and shared API types`.

### Task 2: IP encoding and networks

**Files:**
- Create: `netmap/crates/netmap-server/src/net.rs`
- Test: `netmap/crates/netmap-server/tests/net.rs`

**Interfaces:**
- Produces:
  - `pub fn ip_to_u128(ip: IpAddr) -> u128` (v4 → `::ffff:a.b.c.d`)
  - `pub fn u128_to_ip(v: u128) -> IpAddr` (v4-mapped → `IpAddr::V4`)
  - `pub fn parse_ip(s: &str) -> Option<u128>` (accepts expanded/compressed v6, v4, v4-mapped)
  - `pub fn ip_text(v: u128) -> String` (canonical: dotted v4, RFC 5952 v6)
  - `pub struct Cidr { pub start: u128, pub end: u128, pub prefix_v6: u8 }`, `Cidr::parse(&str) -> Result<Cidr>`, `contains(u128) -> bool`
  - `pub struct Networks` with `Networks::parse(homenet: &str, names: &str) -> anyhow::Result<Networks>`, `is_internal(u128) -> bool`, `name_for(u128) -> Option<&str>` (most specific), `group_for(u128) -> GroupKey`
  - `pub enum GroupKey { Named { name: String, cidr: String }, Subnet(String), Internet }` with `id(&self) -> String` and `label(&self) -> String` (`"Internet"` for `Internet`)

- [ ] **Step 1:** Write tests:
  - `parse_ip_forms_normalise`: `parse_ip("fe80:0000:0000:0000:0200:00ff:fe00:0100") == parse_ip("fe80::200:ff:fe00:100")`; `parse_ip("::ffff:10.0.0.1") == parse_ip("10.0.0.1")`; `ip_text(parse_ip("10.0.0.1").unwrap()) == "10.0.0.1"`.
  - `homenet_defines_internal`: with homenet `"192.168.0.0/16,10.0.0.0/8,172.16.0.0/12"`, `10.1.2.3` internal, `8.8.8.8` not, `127.0.0.1` and `fe80::1` internal (always).
  - `most_specific_name_wins`: names `"10.0.0.0/8=Siège,10.0.1.0/24=Serveurs"` → `name_for(10.0.1.5) == Some("Serveurs")`, `name_for(10.2.0.1) == Some("Siège")`.
  - `grouping`: named → `Named`; unnamed internal v4 `10.9.8.7` → `Subnet("10.9.8.0/24")`; unnamed internal v6 `fd00:1:2:3::9` → `Subnet("fd00:1:2:3::/64")`; external → `Internet`.
  - `bad_networks_string_is_error`: `Networks::parse("", "10.0.0.0/33=X")` is `Err`; whitespace around `=` and `,` is accepted.
- [ ] **Step 2:** Run `cargo test -p netmap-server --test net` → FAIL.
- [ ] **Step 3:** Implement `net.rs` (std only; no external IP crate needed). Store names sorted by descending prefix length for most-specific lookup.
- [ ] **Step 4:** Run tests → PASS.
- [ ] **Step 5:** Commit `feat(netmap): IP encoding, homenet and network names`.

### Task 3: EVE parsing

**Files:**
- Create: `netmap/crates/netmap-server/src/eve.rs`, `tests/fixtures/{flow,flow_icmp,dns,tls,http,fileinfo,arp,alert,stats,replay_flow}.jsonl`
- Test: `netmap/crates/netmap-server/tests/eve.rs`

**Interfaces:**
- Consumes: `net::parse_ip`.
- Produces:
  - `pub fn parse_line(line: &[u8], live_sensor: &str) -> Result<Option<Event>, ParseError>` — `Ok(None)` for ignored types (`stats`, `anomaly`, `frame`, others); `Err` for invalid JSON or missing required fields.
  - `pub enum Event { Flow(FlowEv), Dns(DnsEv), Tls(TlsEv), Http(HttpEv), File(FileEv), Arp(ArpEv), Alert(AlertEv) }` with `fn dataset(&self) -> &str` and `fn ts(&self) -> DateTime<Utc>`.
  - Each struct has `dataset: String` (`"live"` if `host` missing or equals `live_sensor`, else the `host` value), `ts`, `src_ip: u128`, `dst_ip: u128`, `flow_id: Option<u64>`, plus the spec §5.2 columns. `FlowEv` additionally: `ts_start, ts_end, src_port: Option<u16>, dst_port: Option<u16>, proto: String, app_proto: Option<String>, pkts_ts, pkts_tc, bytes_ts, bytes_tc: u64, state, reason: Option<String>, alerted: bool, community_id: Option<String>, src_mac: Option<String>, dst_mac: Option<String>`. `DnsEv.answers: Vec<String>` (rdata of A/AAAA/CNAME answers; supports Suricata 8 `answers`/`grouped` formats). `ArpEv { ts, dataset, ip: u128, mac: String }` from `src_ip`/`src_mac` of replies and requests.

- [ ] **Step 1:** Create fixtures by copying one real line per type from `~/config/containers-data/suricata/logs/eve.json` (use `grep '"event_type":"dns"' | head -1` etc.), replacing public IPs with documentation ranges (`192.0.2.x`, `198.51.100.x`, `2001:db8::/32`) and hostnames with `example.org`. For `alert`, if none exists in the live file, run `go run ./cmd compose readpcap ~/nmxstamusctl/netmetrix_stamusctl-templates/tests/fixtures/eternalblue.pcap` against the running stack and take one. `replay_flow.jsonl`: a flow whose `host` is `eternalblue.pcap`.
- [ ] **Step 2:** Write tests:
  - `flow_fields_parsed`: from `flow.jsonl`, assert every `FlowEv` field against the fixture values, `dataset == "live"`.
  - `icmp_flow_has_no_ports`: `flow_icmp.jsonl` → `src_port == None && dst_port == None`, `proto == "IPv6-ICMP"`.
  - `replay_dataset_from_host`: `replay_flow.jsonl` → `dataset == "eternalblue.pcap"`.
  - `dns_answers_extracted`, `tls_sni_extracted`, `http_hostname_extracted`, `fileinfo_filename_size`, `arp_ip_mac`, `alert_signature_fields` — one assertion block each on fixture values.
  - `stats_ignored`: `Ok(None)`. `garbage_is_error`: `parse_line(b"{not json", "suricata").is_err()`. `partial_line_is_error`: first 40 bytes of a flow line → `Err`.
- [ ] **Step 3:** Run `cargo test -p netmap-server --test eve` → FAIL.
- [ ] **Step 4:** Implement with `serde_json::from_slice` into borrowed `#[derive(Deserialize)]` structs (`&str` fields, `#[serde(borrow)]`), dispatching on `event_type`. Parse Suricata timestamps (`2026-12-08T18:58:30.469363+0000`) with `chrono::DateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.f%z")`.
- [ ] **Step 5:** Run tests → PASS.
- [ ] **Step 6:** Commit `feat(netmap): parse Suricata EVE events`.

### Task 4: Store, schema, rollups, transactional batches

**Files:**
- Create: `src/store/mod.rs`, `src/store/schema.sql`, `src/rollup.rs`, `src/oui.rs`, `src/oui.csv.zst`
- Test: `tests/store.rs`

**Interfaces:**
- Consumes: `eve::Event`, `net::Networks`.
- Produces:
  - `pub struct StoreConfig { pub data_dir: PathBuf, pub memory_limit: String, pub threads: u32 }`
  - `pub struct Store` with `Store::open(cfg: &StoreConfig) -> anyhow::Result<Store>` (creates `data_dir/netmap.duckdb`, applies schema idempotently, sets `memory_limit`/`threads`), `Store::reader(&self) -> anyhow::Result<duckdb::Connection>` (a `try_clone` for queries), `Store::write_batch(&mut self, batch: &Batch) -> anyhow::Result<()>`, `Store::checkpoint(&self, path: &str) -> anyhow::Result<Option<Checkpoint>>`.
  - `pub struct Checkpoint { pub path: String, pub inode: u64, pub offset: u64 }`
  - `pub struct Batch { pub events: Vec<Event>, pub rollups: RollupDelta, pub checkpoint: Checkpoint }`
  - `rollup::Aggregator::new(networks: Arc<Networks>)`, `add(&mut self, ev: &Event)`, `drain(&mut self) -> RollupDelta`
  - `oui::vendor_for(mac: &str) -> Option<&'static str>` — from the IEEE public MA-L registry (`oui.csv`, public data), embedded zstd-compressed, loaded lazily into a sorted `Vec<(u32, &str)>`; fills `hosts.mac_vendor`.
  - `pub struct RollupDelta { conv_1m, conv_1h: Vec<ConvRow>, host_1m, host_1h: Vec<HostRow>, hosts: Vec<HostUpsert>, names: Vec<NameUpsert>, datasets: Vec<DatasetUpsert> }`
- Schema (`schema.sql`; every table has `dataset VARCHAR NOT NULL` first): raw tables `flows`, `dns`, `tls`, `http`, `files`, `alerts` with the §5.2 columns (IPs `UHUGEINT`, ports `USMALLINT` nullable, counters `UBIGINT`, times `TIMESTAMPTZ`, plus `day DATE` = UTC date of `ts_end` for flows / `ts` otherwise); rollups `conv_1m`, `conv_1h` (`bucket TIMESTAMPTZ, day DATE, src_ip, dst_ip, proto, src_port (NULL unless ≤ 1023), dst_port, app_proto, bytes_ts, bytes_tc, pkts, flows`), `host_1m`, `host_1h` (`bucket, day, ip, bytes_out, bytes_in, flows_out, flows_in`); `hosts (dataset, ip, first_seen, last_seen, mac, mac_vendor, PRIMARY KEY(dataset, ip))`; `host_names (dataset, ip, name, source, first_seen, last_seen, count, PRIMARY KEY(dataset, ip, name, source))`; `datasets (id PRIMARY KEY, kind, first_event, last_event, imported_at, flows, sealed_at)`; `ingest_state (path PRIMARY KEY, inode UBIGINT, offset UBIGINT, updated_at)`.
- Rollup rows are **deltas** appended each batch (no upsert); queries `SUM` them, archive compacts them (Task 6). Flows are attributed to the minute/hour of `ts_end`. `hosts`/`host_names`/`datasets` use `INSERT … ON CONFLICT DO UPDATE` (min first_seen, max last_seen, count +=). A `last_seen` more than 5 minutes in the future is clamped to the batch's wall-clock time.

- [ ] **Step 1:** Write tests (each opens a `Store` in a `tempfile::TempDir`):
  - `batch_and_checkpoint_are_atomic`: write a batch with 3 flows + checkpoint offset 300; reopen store; `checkpoint("/eve.json")` is `Some(offset 300)` and `SELECT count(*) FROM flows == 3`. Then simulate a failing batch (an event whose insert violates a constraint, e.g. duplicate `datasets.id` with `kind` NULL) → `write_batch` returns `Err`, and both the row count and the checkpoint are unchanged.
  - `rollups_sum_per_minute_and_hour`: two flows `10.0.0.1→10.0.0.2:445` ending 10:00:10 and 10:00:50 (1 000 and 2 000 bytes to server) → `SELECT sum(bytes_ts) FROM conv_1m WHERE bucket = '…10:00:00Z'` == 3 000; same in `conv_1h` for 10:00.
  - `flow_crossing_midnight_lands_in_end_day`: `ts_start` 23:59:50, `ts_end` 00:00:20 next day → `flows.day` and `conv_1m.day` = next day.
  - `hosts_first_last_seen_and_names`: DNS answer `example.org → 192.0.2.10` creates `host_names` row `(192.0.2.10, example.org, dns, count 1)`; a second batch makes count 2; ARP sets `hosts.mac`.
  - `mac_vendor_lookup`: `vendor_for("52:54:00:3a:91:0c")` is `Some(..)` containing `"QEMU"` or the registry's entry for `525400` if present, and `vendor_for("zz")` is `None`; an ARP event sets `hosts.mac_vendor`.
  - `future_last_seen_clamped`: event 1 day in the future → `hosts.last_seen` ≤ now + 5 min.
- [ ] **Step 2:** Run `cargo test -p netmap-server --test store` → FAIL.
- [ ] **Step 3:** Implement. Use `duckdb::Appender` per raw/rollup table inside one `conn.transaction()`; the checkpoint upsert is the last statement before `commit()`.
- [ ] **Step 4:** Run tests → PASS.
- [ ] **Step 5:** Commit `feat(netmap): DuckDB store with rollups and atomic checkpoints`.

### Task 5: Collector (tailing with rotation)

**Files:**
- Create: `src/collector.rs`, `src/health.rs`
- Test: `tests/collector.rs`

**Interfaces:**
- Consumes: `Store`, `Checkpoint`, `eve::parse_line`, `rollup::Aggregator`.
- Produces:
  - `pub enum StartAt { End, Beginning, Checkpoint(Checkpoint) }`
  - `pub struct Tailer` with `Tailer::open(path: &Path, start: StartAt) -> io::Result<Tailer>` and `read_available(&mut self, max_lines: usize) -> io::Result<Chunk>`; `pub struct Chunk { pub lines: Vec<Vec<u8>>, pub checkpoint: Checkpoint }`. A trailing line without `\n` is held back until completed.
  - `pub async fn run_collector(cfg: CollectorConfig, store: Arc<Mutex<Store>>, health: Arc<HealthCounters>)` — loop: read up to 10 000 lines or until 1 s elapsed → parse → aggregate → `write_batch`; sleep 250 ms when idle.
  - `pub struct HealthCounters` (atomics): `eve_present`, `last_event_ts`, `events_total`, `skipped_lines`; `snapshot(&self, store: &Store) -> netmap_types::Health`.
- Rotation: keep the open fd; when the path's inode differs from the fd's inode **and** the fd is at EOF, switch to the new path at offset 0. Truncation: `metadata.len() < offset` → offset 0. Missing file: `eve_present=false`, retry every 2 s. Backfill (`NETMAP_BACKFILL=true`, first start only): read `eve.json.3`, `.2`, `.1` (existing ones) then `eve.json` from 0.

- [ ] **Step 1:** Write tests (temp dir, real files):
  - `reads_complete_lines_only`: write `a\nb\npart`; `read_available` returns `[a, b]`; append `ial\n`; next call returns `[partial]`.
  - `follows_rename_rotation`: write 2 lines, read; append 1 line, rename to `eve.json.1`, create new `eve.json` with 2 lines; next reads return the 1 old line then the 2 new ones, checkpoint inode = new file's.
  - `handles_truncation`: read 3 lines, truncate file and write 1 line → returns that line.
  - `resume_from_checkpoint_no_dup_no_loss`: run collector loop on a 1 000-flow file, stop after first batch commit, restart with `StartAt::Checkpoint(store.checkpoint(..))`, finish → `count(*) FROM flows == 1000`.
  - `missing_file_reports_absent`: path doesn't exist → after one loop tick, `health.snapshot().eve_present == false`; create file → becomes `true` and lines are read.
  - `skipped_lines_counted`: a file with 1 garbage line among 3 flows → 3 rows, `skipped_lines == 1`.
- [ ] **Step 2:** Run `cargo test -p netmap-server --test collector` → FAIL.
- [ ] **Step 3:** Implement (`std::os::unix::fs::MetadataExt::ino` for inodes; blocking file I/O inside `tokio::task::spawn_blocking`).
- [ ] **Step 4:** Run tests → PASS.
- [ ] **Step 5:** Commit `feat(netmap): rotation-aware EVE collector`.

### Task 6: Hot/cold archive, datasets, retention

**Files:**
- Create: `src/store/archive.rs`
- Modify: `src/store/mod.rs` (views)
- Test: `tests/archive.rs`

**Interfaces:**
- Consumes: `Store`.
- Produces (methods on `Store`):
  - `roll_over(&mut self, now: DateTime<Utc>) -> Result<()>` — for dataset `live`, every `day < today(now - 10 min)`: `COPY (SELECT … ORDER BY ts, src_ip) TO 'data/<table>/dataset=live/day=<D>/part-<unix_ms>.parquet' (FORMAT parquet, COMPRESSION zstd)` for each raw table; rollups are compacted with `GROUP BY` before export; then delete those rows. `conv_1m`/`host_1m` and `conv_1h`/`host_1h` exported likewise.
  - `seal_idle_replays(&mut self, now) -> Result<()>` — replay datasets whose `last ingest` is > 10 min old: same export for all their days, set `datasets.sealed_at`. New events for a sealed replay go to hot tables again and are exported as an extra `part-*.parquet` next time.
  - `apply_retention(&mut self, now, r: &Retention) -> Result<()>` with `pub struct Retention { raw_days, minute_days, hour_days, replay_days: u32 }` — deletes `day=` directories for `live` older than the window, replay datasets imported more than `replay_days` ago, and `hosts`/`host_names` rows unseen for 365 days.
  - `delete_dataset(&mut self, id: &str) -> Result<()>` — refuses `live`.
  - `refresh_views(&self) -> Result<()>` — (re)creates `v_<table>` = hot table `UNION ALL BY NAME read_parquet('data/<table>/*/*/*.parquet', hive_partitioning = true)`; when no file exists for a table, the view is hot-only. Called at open and after every archive operation. All queries (Tasks 7–8) read `v_*` only.

- [ ] **Step 1:** Write tests:
  - `rollover_moves_yesterday_to_parquet`: insert live flows for yesterday and today; `roll_over(now)`; hot `flows` holds only today; a `.parquet` exists under `flows/dataset=live/day=<yesterday>/`; `SELECT count(*) FROM v_flows` unchanged.
  - `old_replay_lands_in_its_day`: replay events dated 2025-03-01 → after `seal_idle_replays(now + 11 min)`, file under `dataset=eternalblue.pcap/day=2025-03-01/`, `v_flows` filter on that day returns them.
  - `retention_respects_windows`: live day 31 days old raw deleted but its `conv_1h` kept; `conv_1m` 8 days old deleted; replay imported 31 days ago deleted entirely; replay imported yesterday with traffic from 2025 kept.
  - `delete_dataset_refuses_live` and `delete_dataset_removes_replay` (files + rows + `datasets` row).
  - `rollup_compaction_preserves_sums`: 100 delta rows for one minute → one Parquet row with the same sums.
- [ ] **Step 2:** Run `cargo test -p netmap-server --test archive` → FAIL.
- [ ] **Step 3:** Implement. Write each Parquet file to `*.tmp` then rename, so a crash never leaves a half file; delete hot rows in the same transaction after the rename.
- [ ] **Step 4:** Run tests → PASS.
- [ ] **Step 5:** Commit `feat(netmap): daily Parquet archive, replay datasets and retention`.

### Task 7: Dashboard queries

**Files:**
- Create: `src/query/mod.rs`, `src/query/dashboards.rs`
- Test: `tests/query_dashboards.rs` (+ helper `tests/common/mod.rs` that builds a fixture store)

**Interfaces:**
- Consumes: `Store::reader`, views `v_*`, `Networks`.
- Produces:
  - `pub struct Params { pub dataset: String, pub from: DateTime<Utc>, pub to: DateTime<Utc>, pub proto: Option<String>, pub port: Option<u16> }`; `pub fn parse_range(from: &str, to: Option<&str>, now) -> Result<(DateTime<Utc>, DateTime<Utc>)>` (accepts RFC 3339 and `-15m|-1h|-24h|-7d|-<n>d`; max span 365 d).
  - `pub enum Grain { Minute, Hour }`; `pub fn grain_for(from, to) -> Grain` (≤ 2 days → Minute).
  - `pub fn service_label(proto: &str, port: Option<u16>, app_proto: Option<&str>) -> String` — `"SMB/445"` style: app_proto upper-cased if known (`smb→SMB`, `tls→HTTPS` when port 443, `dns→DNS`…), else well-known port name, else `"TCP/8443"`; port-less → proto name (`"ICMP"`).
  - `graph(c: &Connection, p: &Params, nets: &Networks, limit: usize) -> Result<GraphResponse>` — top `limit` hosts by bytes (in+out); edges among them aggregated by pair with top-3 services; every other host folded into `autres-internes`/`autres-externes`; top 10 get `rank`; `alerted` = host appears in `v_alerts` in range.
  - `networks(c, p, nets, group: Option<&str>) -> Result<NetworksResponse>`
  - `paths(c, p, nets, limit: usize) -> Result<PathsResponse>` (top by bytes, grouped by src, service, dst)
  - `top_talkers(c, p, nets, limit: usize) -> Result<Vec<TopTalker>>`
  - `search(c, p, q: &str) -> Result<Vec<SearchHit>>` (IP prefix, CIDR, name substring from `host_names`, MAC prefix; max 20)
  - `label_for(ip: u128, names: &…, nets) -> String` — best name (most-counted `host_names`), else IP text.
- All read rollups (`v_conv_1m` or `v_conv_1h` per `grain_for`), never raw flows.

- [ ] **Step 1:** Write the fixture builder (`common::fixture_store()`): ~50 hosts, a fileserver `10.0.1.10` as #1, `10.0.1.42` #2 sending SMB, external `198.51.100.7` HTTPS, ICMP pings, one alert on `10.0.1.42`, and a scanner `10.0.2.99` touching 5 000 distinct external IPs. Then tests:
  - `graph_ranks_top_talkers`: `rank` 1 = `10.0.1.10`, 2 = `10.0.1.42`; `10.0.1.42.alerted == true`.
  - `graph_caps_nodes_and_folds_rest`: `limit = 30` → `nodes.len() <= 32`, both `autres-*` present, total bytes of nodes == total bytes in range.
  - `service_label_fallbacks`: `("TCP",Some(445),Some("smb")) → "SMB/445"`, `("UDP",Some(53),None) → "DNS/53"`, `("TCP",Some(8443),None) → "TCP/8443"`, `("ICMP",None,None) → "ICMP"`.
  - `networks_groups_and_drilldown`: with names `10.0.1.0/24=Serveurs` → a `Serveurs` group, `Internet` group, an edge `Serveurs→Internet`; `group=Some("Serveurs")` returns its hosts.
  - `paths_top_n_sorted`: `limit 20` → ≤ 20, sorted desc by bytes, first is `10.0.1.42 → SMB/445 → 10.0.1.10`.
  - `search_by_ip_cidr_name_mac`: `"10.0.1."` hits `10.0.1.10`; `"10.0.1.0/24"` hits; `"example"` hits named host; MAC prefix hits.
  - `dataset_isolation`: replay rows never appear with `dataset = "live"`.
  - `parse_range_relative_and_limits`: `-24h` → 24 h span; 400-day span → `Err`.
  - `grain_selection`: 2 days → Minute; 3 days → Hour.
- [ ] **Step 2:** Run `cargo test -p netmap-server --test query_dashboards` → FAIL.
- [ ] **Step 3:** Implement with parameterised SQL (`?` binds; never string-format user input); IP filters as integer ranges.
- [ ] **Step 4:** Run tests → PASS. Add `#[ignore]`d bench `graph_24h_1m_flows_under_300ms` (used in Task 19).
- [ ] **Step 5:** Commit `feat(netmap): dashboard queries`.

### Task 8: Host queries

**Files:**
- Create: `src/query/host.rs`
- Test: `tests/query_host.rs`

**Interfaces:**
- Consumes: Task 7 `Params`, `service_label`, `label_for`, `grain_for`.
- Produces:
  - `host_summary(c, p, nets, ip: u128) -> Result<Option<HostSummary>>` (None if never seen in dataset; deltas vs the previous window of equal length, `None` when previous is 0)
  - `host_timeline(c, p, ip) -> Result<TimelineResponse>` (step: 60 s ≤ 2 h, 300 s ≤ 24 h, 3 600 s ≤ 7 d, 86 400 s beyond; empty buckets filled with zeros)
  - `host_peers(c, p, nets, ip, limit: usize) -> Result<Vec<Peer>>`, `host_services(c, p, ip) -> Result<HostServices>`, `host_neighbours(c, p, nets, ip, limit) -> Result<GraphResponse>`
  - `host_names(c, p, ip) -> Result<Vec<NameSeen>>` (names *contacted*: DNS queries by this host, TLS SNI and HTTP hostnames where this host is the client), `host_alerts`, `host_files`
  - `host_flows(c, p, ip, f: &FlowFilter, cursor: Option<&str>, page: usize) -> Result<FlowPage>` with `pub struct FlowFilter { dir: Option<Dir>, peer: Option<u128>, port: Option<u16>, proto: Option<String> }`; keyset cursor = base64 of `(ts_end, flow_id)`, newest first, `page = 200`
  - `host_flows_csv(c, p, ip, f, out: impl Write) -> Result<()>` streaming all rows; header in French (`Début;Fin;Source;Port src;Destination;Port dst;Proto;App;Paquets →;Paquets ←;Octets →;Octets ←;État`), `;` separator.
  - Raw-backed lists (`names`, `alerts`, `files`, `flows`) return `RawNotice { retained_days }` alongside an empty list when `p.from` is older than raw retention.

- [ ] **Step 1:** Tests on the Task 7 fixture:
  - `summary_kpis_and_rank`: `10.0.1.42` → `rank == Some(2)`, bytes/flows equal fixture sums, `peers_internal`/`peers_external` counts, `names` contains its DNS name, `mac` from ARP.
  - `summary_unknown_host_is_none`.
  - `timeline_steps_and_zero_fill`: 1 h range → 60 points, step 60; 24 h → 288, step 300.
  - `peers_limit_applies`: scanner `10.0.2.99` with `limit 50` → exactly 50 peers, sorted by bytes.
  - `services_client_vs_server`: `10.0.1.10` serves `SMB/445`; `10.0.1.42` uses it as client.
  - `flows_pagination_is_stable`: 450 flows → pages of 200/200/50, no duplicates, newest first; filter `dir=In` returns only flows where host is destination.
  - `csv_has_french_header_and_all_rows`.
  - `beyond_raw_retention_returns_notice`.
- [ ] **Step 2:** Run `cargo test -p netmap-server --test query_host` → FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Run tests → PASS.
- [ ] **Step 5:** Commit `feat(netmap): host page queries`.

### Task 9: HTTP API, config and startup

**Files:**
- Create: `src/config.rs`, `src/api.rs`; Modify: `src/main.rs`
- Test: `tests/api.rs` (axum `Router` driven with `tower::ServiceExt::oneshot`)

**Interfaces:**
- Consumes: everything above.
- Produces:
  - `Config::from_env() -> anyhow::Result<Config>` with the env vars and defaults in Global Constraints.
  - `pub fn router(state: AppState) -> axum::Router` where `AppState { store: Arc<Mutex<Store>>, reader_pool, nets: Arc<Networks>, health: Arc<HealthCounters>, retention: Retention }`.
  - Routes (all `GET` unless noted, under `/netmap/api`, query params `dataset` (default `live`), `from` (default `-1h`), `to`, `proto`, `port`): `/datasets`, `DELETE /datasets/{id}`, `/graph?limit=300`, `/networks?group=`, `/paths?limit=20`, `/top-talkers?limit=10`, `/search?q=`, `/hosts/{ip}`, and under `/hosts/{ip}/`: `timeline`, `peers?limit=50`, `services`, `neighbours?limit=30`, `names`, `alerts`, `files`, `flows?cursor=&dir=&peer=&port=&proto=&format=csv`; plus `/health`. Errors: 400 `{"error": "<message en français>"}` for bad params, 404 for unknown host.
  - Static: everything else under `/netmap/` served from `rust_embed` folder `../netmap-web/dist` with SPA fallback to `index.html`; `/` → 302 `/netmap/`. Until Task 17 the folder holds a placeholder `index.html`.
  - `main`: build config → open store → spawn collector, a 60 s maintenance task (`roll_over`, `seal_idle_replays`, `apply_retention` once a day at 03:00 UTC), and the HTTP server; graceful shutdown on SIGTERM (finish current batch).
  - Reader pool: a small pool (size 4) of `Connection::try_clone` behind a `tokio::sync::Semaphore`; queries run in `spawn_blocking`.

- [ ] **Step 1:** Tests:
  - `empty_store_endpoints_return_empty`: fresh store → every list endpoint 200 with `[]`/empty structures; `/hosts/10.0.0.1` 404; `/health` `eve_present` reflects absence.
  - `host_route_accepts_compressed_ipv6`: fixture host stored from expanded form; `GET /netmap/api/hosts/fe80::200:ff:fe00:100` → 200.
  - `bad_range_is_400_in_french`: `from=-400d` → 400, body `error` non-empty.
  - `delete_live_dataset_is_400`.
  - `csv_content_type_and_disposition`: `text/csv; charset=utf-8`, `attachment; filename="netmap-<ip>-flux.csv"`.
  - `spa_fallback_serves_index`: `GET /netmap/hosts/10.0.1.10` → 200 `text/html`.
  - `config_defaults_and_overrides`: with no env → defaults; with `NETMAP_NETWORKS="10.0.1.0/24=Serveurs"` → parsed.
- [ ] **Step 2:** Run `cargo test -p netmap-server --test api` → FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Run tests → PASS; then a manual smoke run against the live sensor: `NETMAP_EVE_PATH=$HOME/config/containers-data/suricata/logs/eve.json NETMAP_DATA_DIR=$(mktemp -d) cargo run -p netmap-server` and `curl -s localhost:8080/netmap/api/health` shows `eve_present: true` and lag < 5 s after a minute; `curl -s 'localhost:8080/netmap/api/top-talkers?from=-15m'` returns hosts.
- [ ] **Step 5:** Commit `feat(netmap): HTTP API and server startup`.

---

## Milestone 2 — Design system and web app

### Task 10: `nmx-ds` — the design system in Leptos

**Files:**
- Create: `crates/nmx-ds/{Cargo.toml,VERSION,src/lib.rs,src/components/*.rs,styles/tokens.css,styles/components.css,fonts/JetBrainsMono-Variable-latin.woff2,assets/netmetrix-mark.png}`
- Test: `crates/nmx-ds/tests/render.rs` (Leptos `ssr` feature in dev-dependencies; render components to HTML strings natively)

**Interfaces:**
- Produces Leptos components (props mirror the React `index.d.ts`; `children: Children` where React takes `children`; icons as `Option<AnyView>` props `icon_left`/`icon_right`/`icon`):
  - `Button(variant: ButtonVariant = Primary, size: Size = Md, full_width: bool, disabled: Signal<bool>, on_click: Option<Callback<MouseEvent>>, icon_left, icon_right, children)`; `ButtonVariant { Primary, Secondary, Outline, Ghost, Danger }`, `Size { Sm, Md, Lg }`
  - `Badge(tone: Tone = Neutral, variant: BadgeVariant = Soft, dot: bool, children)`; `Tone { Neutral, Accent, Ok, Warn, Crit, Info }`, `BadgeVariant { Soft, Solid, Outline }`
  - `Card(elevation: Elevation = Sm, padding: Option<String>, accent: bool, interactive: bool, children)`
  - `MetricStat(label, value, unit: Option, delta: Option, trend: Trend = Flat, good_when: GoodWhen = Up, icon: Option)`
  - `StatusDot(status: Status = Ok, label: Option, pulse: bool, size: u32 = 9)`
  - `Input(label, placeholder, value: RwSignal<String>, icon_left, helper, error: Signal<Option<String>>, disabled, id)`
  - `Switch(checked: RwSignal<bool>, label: Option, disabled, id)`
  - `Tabs(items: Vec<TabItem>, value: RwSignal<String>)` with `TabItem { id: String, label: String, count: Option<u32> }`
  - `pub fn stylesheet_paths() -> [&'static str; 2]` (used by netmap-web's Trunk config)
- Class names: `nmx-btn nmx-btn--primary nmx-btn--md`, `nmx-badge nmx-badge--ok nmx-badge--soft`, etc. (BEM, `nmx-` prefix).

- [ ] **Step 1:** Vendor the design system from artifact `98466dbc-692a-4de7-bee1-e62a05bfafb4` with the artifacts `read_file` tool (`paths` mode saves files to disk): `project/tokens.css`, `project/components/bundle.css`, `project/components/bundle.js` (reference only — **not** committed), `project/components/index.d.ts` (reference only), `project/api/components/*.md`, `project/components/*/README.md`, `project/fonts/JetBrainsMono-Variable-latin.woff2`, and the mark image listed in `project/api/assets/Logos.md` (`netmetrix-mark.png`). Write the artifact slug and version to `VERSION`.
- [ ] **Step 2:** In `styles/tokens.css`: replace the three `--font-*` values with the Global Constraints stacks, delete the Sora and Manrope `@font-face` rules, point the JetBrains Mono `@font-face` at `../fonts/JetBrainsMono-Variable-latin.woff2`. Append `bundle.css`'s page-wide rules.
- [ ] **Step 3:** Write render tests: `button_variants_classes` (each variant/size → expected classes; `disabled` → `disabled` attr), `badge_tone_and_dot`, `metric_stat_delta_colour` (`trend Up, good_when Down` → class `nmx-metric__delta--crit`; `trend Up, good_when Up` → `--ok`; delta text inside a `.nmx-mono` element), `status_dot_has_label_text`, `input_error_replaces_helper` (error shown, helper absent, `aria-invalid="true"`), `switch_role_and_state` (`role="switch"`, `aria-checked`), `tabs_active_and_count` (active tab `aria-selected="true"`, count pill rendered).
- [ ] **Step 4:** Run `cargo test -p nmx-ds` → FAIL.
- [ ] **Step 5:** Implement each component, porting markup, inline styles and state styles (hover, focus-visible, pressed, disabled) from `bundle.js` into `styles/components.css` using only token variables. Keyboard: Tabs arrow-key navigation, Switch toggles on Space/Enter.
- [ ] **Step 6:** Run tests → PASS.
- [ ] **Step 7:** Commit `feat(nmx-ds): Netmetrix design system components in Leptos` (do not add `bundle.js`/`index.d.ts`; add them to `.gitignore` under `crates/nmx-ds/reference/`).

### Task 11: Web app shell, routing, state, API client

**Files:**
- Create: `crates/netmap-web/{Cargo.toml,Trunk.toml,index.html,src/main.rs,src/app.rs,src/state.rs,src/api.rs,src/shell/*.rs,src/pages/ds_gallery.rs,src/i18n.rs}`
- Test: `crates/netmap-web/src/state.rs` (`#[cfg(test)]`, native — keep `state.rs` free of web-sys)

**Interfaces:**
- Consumes: `netmap-types`, `nmx-ds`.
- Produces:
  - Routes (`leptos_router`, base `/netmap`): `/graphe` (default, `/` redirects), `/reseaux`, `/chemins`, `/ports`, `/hotes/:ip`, `/_ds` (only with cargo feature `dev-gallery`).
  - `pub struct ViewState { dataset: String, range: RangeSel, proto: Option<String>, port: Option<u16>, selected: Option<String> }`, `pub enum RangeSel { Last(Dur), Custom { from: DateTime<Utc>, to: DateTime<Utc> } }`, `Dur { M15, H1, H24, D7 }`; `ViewState::from_query(&str) -> ViewState` and `to_query(&self) -> String` (query keys `ds`, `de`, `a`, `proto`, `port`, `sel`); defaults dataset `live`, range `H1`.
  - `api::get<T: DeserializeOwned>(path: &str, st: &ViewState) -> Result<T, ApiError>` using `gloo-net`, base `/netmap/api`; `ApiError` carries the French `error` text.
  - Top bar: mark + "Netmetrix · Carte réseau", `Tabs` (`Graphe`, `Réseaux`, `Chemins de flux`, `Ports et protocoles`), search `Input` with dropdown of `SearchHit`s (Enter on an IP opens its host page), time range chips `15 min · 1 h · 24 h · 7 j · Personnalisé…`, dataset picker (`Direct` + replays from `/datasets`, each replay with `Badge` "Rejeu" and a `Supprimer` action with confirmation), theme `Switch` ("Thème sombre", persisted in `localStorage`, sets `data-theme` on `<html>`).
  - Selecting a replay sets range to `Custom { first_event, last_event }` of that dataset; a `Badge tone=Info` "Rejeu : <fichier>" stays visible.
  - Auto-refresh every 30 s when `range` is `Last(_)`; never for `Custom`.
  - Shared components: `EmptyState(title, text)` ("Aucune donnée sur cette période", "Vérifiez la période ou le jeu de données sélectionné."), `LoadingBar`, `ErrorBanner`.
  - `i18n.rs`: `fmt_bytes(u64) -> String` (`"1,72 Go"`, French decimal comma, binary units Ko/Mo/Go/To), `fmt_count(u64) -> String` (`"18 420"` thin-space groups), `fmt_time_local(DateTime<Utc>) -> String`.

- [ ] **Step 1:** Write native tests: `query_roundtrip` (state → query → state equal), `defaults_when_query_empty`, `invalid_query_values_fall_back` (`a=banana` → `H1`, `port=99999` → `None`), `fmt_bytes_french` (`1_847_000_000 → "1,72 Go"`, `0 → "0 o"`), `fmt_count_groups` (`18420 → "18 420"` with U+202F).
- [ ] **Step 2:** Run `cargo test -p netmap-web --lib` → FAIL.
- [ ] **Step 3:** Implement the shell; pages other than the gallery render a placeholder `Card` for now. `index.html` links `nmx-ds` styles via Trunk `<link data-trunk rel="css">` and copies `fonts/` and `assets/`.
- [ ] **Step 4:** Run tests → PASS. Build: `rustup target add wasm32-unknown-unknown && cargo install trunk --version 0.22.2 --locked` (once), then `cd crates/netmap-web && trunk build --release --public-url /netmap/` → `dist/` produced. Run the server (Task 9 smoke command) with `dist` embedded via `cargo run -p netmap-server`, open `http://localhost:8080/netmap/` and check: tabs switch routes, range chips change the URL, theme switch toggles dark, `/_ds` gallery (with `--features dev-gallery`) shows all 8 components in light and dark.
- [ ] **Step 5:** Commit `feat(netmap-web): app shell, routing, URL state and API client`.

### Task 12: Graph engine (layout + canvas)

**Files:**
- Create: `crates/netmap-layout/src/{lib.rs,force.rs}`, `crates/netmap-web/src/canvas/{graph_view.rs,worker_bridge.rs}`, `crates/netmap-web/src/bin/layout_worker.rs`
- Test: `crates/netmap-layout/tests/force.rs` (native)

**Interfaces:**
- Produces:
  - `netmap_layout::force::Layout::new(nodes: &[(String, f32 /*weight*/)], edges: &[(usize, usize, f32)], seed: u64, pinned: &HashMap<String, (f32, f32)>) -> Layout`; `step(&mut self, iterations: u32) -> f32` (returns total movement); `positions(&self) -> &[(f32, f32)]`; `group_bias(&mut self, groups: &[usize])` (used by Networks). Barnes–Hut quadtree, θ = 0.9, ForceAtlas2-style linlog attraction and degree-scaled repulsion, gravity toward centre; deterministic for a given seed.
  - Worker protocol (`serde_json` messages): `Start { nodes, edges, seed, pinned }` → repeated `Positions { xy: Vec<f32>, energy: f32 }` every 16 ms of work → `Done`. `worker_bridge::LayoutHandle::start(...)` / `stop()`.
  - `GraphView` Leptos component: `GraphView(data: Signal<GraphResponse>, cache_key: Signal<String>, on_select: Callback<String>, on_hover: Callback<Option<HoverInfo>>, compact: bool)`; `HoverInfo { kind: Node|Edge, id: String, x: f64, y: f64 }`. Canvas 2D, device-pixel-ratio aware, pan (drag background), zoom (wheel/pinch, 0.1×–8×), drag node (pins it), hover hit-testing via a uniform grid, click → `on_select`. Node radius `4 + 22 * sqrt(bytes/max)`; edge width `0.5 + 7 * sqrt(bytes/max)`. Colours per Global Constraints (read token values once from `getComputedStyle` so the theme switch applies). Positions saved to `localStorage["netmap:pos:<cache_key>"]` after layout settles and used as `pinned` initial positions next time.

- [ ] **Step 1:** Native tests: `deterministic_with_seed` (same input+seed → same positions after 200 steps), `converges` (energy after 500 steps < 5 % of step-1 energy on a 500-node random graph), `connected_nodes_closer_than_unconnected` (mean edge length < mean distance of random non-adjacent pairs), `pinned_start_positions_respected` (step 0 positions equal pinned values), `scales_2000_nodes` (`#[ignore]`d timing: 300 steps of 2 000 nodes / 4 000 edges < 1.5 s native release).
- [ ] **Step 2:** Run `cargo test -p netmap-layout` → FAIL.
- [ ] **Step 3:** Implement `force.rs`.
- [ ] **Step 4:** Run tests → PASS.
- [ ] **Step 5:** Implement worker (Trunk `<link data-trunk rel="rust" data-type="worker" data-bin="layout_worker">`), bridge and `GraphView`. Manual check with the `/_ds` gallery extended by a "graphe de test" of 2 000 random nodes: Chrome DevTools performance panel shows ≥ 55 fps while panning/zooming; the page stays responsive during layout.
- [ ] **Step 6:** Commit `feat(netmap): force layout worker and canvas graph view`.

### Task 13: Graph dashboard (`/graphe`)

**Files:**
- Create: `crates/netmap-web/src/pages/graph.rs`, `crates/netmap-web/src/shell/side_panel.rs`

**Interfaces:**
- Consumes: `GraphView`, `api::get::<GraphResponse>("/graph?limit=300")`, `/top-talkers?limit=10`.
- Produces: `SidePanel(top: Signal<Vec<TopTalker>>, detail: Signal<Option<AnyView>>)` reused by Tasks 14–15: eyebrow "Top talkers · <période>", ranked rows (rank `Badge`, label, mono bytes), click → host page; below, eyebrow "Détail" with hover/selection info (for an edge: `src → dst`, services, bytes, flows).
- Layout: canvas fills the main area; side panel 280 px `Card`; filter chips `TCP · UDP · ICMP` (set `proto`); legend "Taille = volume · Vert = top 10 · Cercle rouge = alerte".
- Clicking a node opens `/hotes/<ip>` keeping `ds`/`de`/`a` query.

- [ ] **Step 1:** Implement the page.
- [ ] **Step 2:** Manual check against the live sensor (server + `trunk build`): top talkers match `curl /netmap/api/top-talkers`, ranks coloured green with labels, alerted host has red ring + "Alerte" label, hover on an edge shows services, click opens the host route, empty dataset shows `EmptyState`.
- [ ] **Step 3:** Commit `feat(netmap-web): graph dashboard`.

### Task 14: Networks dashboard (`/reseaux`)

**Files:**
- Create: `crates/netmap-web/src/pages/networks.rs`, `crates/netmap-web/src/canvas/networks_view.rs`

**Interfaces:**
- Consumes: `/networks`, `/networks?group=<id>`, `Layout::group_bias`, `SidePanel`.
- Produces: group boxes on a canvas laid out deterministically (internal groups in a grid on the left sorted by bytes, `Internet` on the right), dashed `border-default` outlines with "<nom> · <cidr> (<n> hôtes)" labels; inter-group links as curves with width by bytes and a mono label; clicking a box loads its hosts and lays them out inside the box (force with `group_bias`); a breadcrumb `Réseaux › <groupe>` returns to the overview; side panel shows top talkers plus "Couples de réseaux" (top group pairs).
- Group-by control: `Regroupement : /24` (read-only label; grouping comes from `NETMAP_NETWORKS` and §5.4 rules).

- [ ] **Step 1:** Implement.
- [ ] **Step 2:** Manual check on live sensor with `NETMAP_NETWORKS` set to two named subnets: names appear, unnamed private hosts grouped by /24, Internet box present, drill-down and breadcrumb work, positions stable across reloads.
- [ ] **Step 3:** Commit `feat(netmap-web): networks dashboard`.

### Task 15: Flow paths dashboard (`/chemins`)

**Files:**
- Create: `crates/netmap-layout/src/sankey.rs`, `crates/netmap-web/src/pages/paths.rs`
- Test: `crates/netmap-layout/tests/sankey.rs`

**Interfaces:**
- Produces: `netmap_layout::sankey::layout(paths: &[(String, String, String, f64)], height: f32, node_gap: f32) -> SankeyLayout` with `SankeyLayout { columns: [Vec<SNode>; 3], links: Vec<SLink> }`, `SNode { id: String, y0: f32, y1: f32, value: f64 }`, `SLink { col: u8, from: usize, to: usize, y_from: f32, y_to: f32, width: f32 }`. Nodes in each column sorted by value desc; link widths proportional to value; node heights = max(in, out).
- Page: three columns titled "SOURCE · SERVICE · DESTINATION" drawn as SVG (`path` curves), hover highlights the full source→service→destination path and fills the side panel ("<src> → <service> → <dst>", bytes, flows, première/dernière vue); a `Top 20 chemins` selector (10/20/50).

- [ ] **Step 1:** Tests: `heights_conserve_value` (each middle node's height equals sum of incoming widths and sum of outgoing widths), `no_overlap_within_column`, `sorted_desc`, `fits_height` (all nodes within `[0, height]`).
- [ ] **Step 2:** Run `cargo test -p netmap-layout --test sankey` → FAIL.
- [ ] **Step 3:** Implement `sankey.rs`.
- [ ] **Step 4:** Run → PASS.
- [ ] **Step 5:** Implement the page; manual check on live sensor that the top path equals `/paths` first row.
- [ ] **Step 6:** Commit `feat(netmap): flow paths dashboard`.

### Task 16: Host page (`/hotes/:ip`)

**Files:**
- Create: `crates/netmap-web/src/pages/host.rs`, `crates/netmap-web/src/pages/host/{header,kpis,timeline,peers,services,extras,flows}.rs`

**Interfaces:**
- Consumes: all `/hosts/{ip}/*` endpoints, `GraphView` (with `compact: true`), `nmx-ds`.
- Produces the approved mockup (`~/nmxstamusctl/.superpowers/brainstorm/mockups/host-page.html`) re-skinned:
  - Header: IP (display font h2), `Badge`s: "Interne"/"Externe", network name, "Top talker n°N"; line "Noms : …" and "MAC … (<fabricant>)"; right: "Première vue … · Dernière vue …" (local time).
  - 4 `MetricStat`s: "Envoyé", "Reçu", "Flux" (unit "sortants/entrants" detail), "Pairs" (internes/externes); deltas `↑ 38 %` vs previous period.
  - "Trafic dans le temps": SVG bars, sent up (`ink` strong) / received down (`nmx-green-600`), hover tooltip with local time and values.
  - "Voisins": compact `GraphView` of `/neighbours`, click → that host.
  - "Principaux pairs" table, "Services utilisés (client)", "Services rendus (serveur)".
  - "Noms contactés" (source `Badge` DNS/TLS/HTTP), "Alertes impliquant cet hôte" (severity `Badge` crit=1, warn=2, info=3 with text "Sévérité 1"; an "Ouvrir dans ClearNDR" link only if a stable Scirius URL for the signature/host exists, otherwise none), "Fichiers transférés".
  - "Tous les flux de ou vers cet hôte": filter chips `Tous · Sortants · Entrants`, peer/port/proto `Input`s, "Charger plus" button (keyset), "Exporter CSV" `Button variant=Outline` linking to `format=csv`. Long flows note: "Flux terminés uniquement".
  - When a list returns `RawNotice`: text "Détail conservé <n> jours" instead of the table.
  - Unknown host: `EmptyState` "Hôte jamais vu dans ce jeu de données".
- Each card fetches independently (one slow list never blocks the KPIs).

- [ ] **Step 1:** Implement.
- [ ] **Step 2:** Manual check on live sensor for the busiest host: every card filled, numbers match API, CSV downloads, "Charger plus" appends without duplicates, compressed IPv6 URL works, dark theme readable.
- [ ] **Step 3:** Commit `feat(netmap-web): host page`.

---

## Milestone 3 — Packaging, integration, verification

### Task 17: Container image and CI

**Files:**
- Create: `netmap/Dockerfile`, `netmap/.dockerignore`, `.github/workflows/netmap.yml`
- Modify: `crates/netmap-server/src/api.rs` (embed path `../netmap-web/dist` confirmed), root `.dockerignore` if needed

**Interfaces:**
- Produces image `ghcr.io/sembi0s/netmetrix_stamusctl/netmap` with tags `main`, `sha-<short>`, and `<version>` on `netmap-v*` tags; entrypoint `/usr/local/bin/netmap`, user `10001:10001`, `EXPOSE 8080`, `HEALTHCHECK` hitting `/netmap/api/health`.
- Dockerfile stages: `web` (`rust:1.100-slim` + `wasm32-unknown-unknown` + `trunk 0.22.2` + `binaryen` → `trunk build --release --public-url /netmap/`, then `wasm-opt -Oz`), `server` (`rust:1.100-slim`, copy `dist`, `cargo build --release -p netmap-server`), `runtime` (`debian:stable-slim` + `ca-certificates`, binary only).
- Workflow: on PR/push touching `netmap/**` → `cargo fmt --check`, `cargo clippy --workspace -- -D warnings`, `cargo test --workspace`, docker build; on push to `main` and tags → push image (login with `GITHUB_TOKEN`, `packages: write`).

- [ ] **Step 1:** Write Dockerfile and workflow.
- [ ] **Step 2:** `cd netmap && docker build -t netmap:dev .` → succeeds; `docker run --rm -v $HOME/config/containers-data/suricata/logs:/var/log/suricata:ro -p 8080:8080 netmap:dev` serves `/netmap/` and `/netmap/api/health` shows `eve_present: true`.
- [ ] **Step 3:** Check sizes: `docker image ls netmap:dev` < 120 MB; `gzip -c dist/*.wasm | wc -c` + JS < 600 KB; `docker stats` shows < 150 MB RSS idle after 5 min.
- [ ] **Step 4:** Commit `build(netmap): container image and GitHub workflow`.

### Task 18: Templates integration (fork)

**Files (repo `netmetrix_stamusctl-templates`, branch `feat/netmap` from `main`):**
- Create: `data/clearndr/netmap/netmap.compose.yaml`, `data/clearndr/netmap/netmap.config.yaml`
- Modify: `data/clearndr/compose.yml` (include), `data/clearndr/config.yaml` (includes), `data/clearndr/nginx/conf.d/selks6.conf`, `data/clearndr/README.md` (short section)

**Interfaces:**
- `netmap.config.yaml` keys (types per stamusctl: `bool|string|int`): `enabled` bool false; `image` string `ghcr.io/sembi0s/netmetrix_stamusctl/netmap:main`; `retentionRawDays` int 30; `retentionMinuteDays` int 7; `retentionHourDays` int 365; `retentionReplayDays` int 30; `memoryLimit` string `"512MB"`; `networks` string `""`; `backfill` bool false. Usage strings in English like the other config files.
- Compose: `{{- if .Values.netmap.enabled }}`; `{{- if .Values.suricata.unixSocket.enabled }}{{ fail "netmap needs eve.json: disable suricata.unixSocket.enabled or netmap.enabled" }}{{ end }}`; service `netmap`, `container_name: {{template "base-name" .}}-netmap-{{ .Release.seed }}`, restart from globals, `networks: [network]`, volumes `{{ .Release.location }}/containers-data/suricata/logs:/var/log/suricata:ro` and `netmap-data-{{ .Release.seed }}:/data`, env vars from Global Constraints (`NETMAP_HOMENET={{ .Values.suricata.homenet }}`, `NETMAP_LIVE_SENSOR=suricata`), `mem_limit` = DuckDB limit + 256 MB headroom, proxy env as Grafana does.
- nginx: auth-check block condition becomes `or .Values.grafana.enabled .Values.aichat.enabled .Values.netmap.enabled`; add `location = /netmap { return 301 /netmap/; }` and `location /netmap/ { auth_request /scirius-auth-check; auth_request_set $auth_status $upstream_status; error_page 401 403 = /accounts/login/?next=$request_uri; proxy_pass http://netmap:8080/netmap/; … }` mirroring the Grafana block, inside `{{- if .Values.netmap.enabled }}`.

- [ ] **Step 1:** Implement the files.
- [ ] **Step 2:** Render check: copy `data/clearndr` to `$T/clearndr/latest/` and run stamusctl from this branch with `STAMUS_TEMPLATES_FOLDER=$T/ go run ./cmd compose init clearndr -d -c $T/cfg netmap.enabled=true` (if init still fetches from the registry, use the embedded-template path the init code selects — see `internal/handlers/common/init.go:90`). Expected: rendered compose contains a `netmap` service with the read-only mount; nginx conf contains `location /netmap/` with `auth_request`; `docker compose -f $T/cfg/compose.yml config -q` exits 0.
- [ ] **Step 3:** Negative checks: with `netmap.enabled=false` no `netmap` service and no `/netmap/` location; with `netmap.enabled=true suricata.unixSocket.enabled=true` init fails with the message above.
- [ ] **Step 4:** Commit in the templates repo `feat(clearndr): optional netmap network map service`.

### Task 19: Load test and browser smoke tests

**Files:**
- Create: `netmap/tools/evegen/{Cargo.toml,src/main.rs}`, `netmap/e2e/{package.json,playwright.config.ts,smoke.spec.ts,Dockerfile}`, `netmap/LOADTEST.md` (results table)

**Interfaces:**
- `evegen --flows-per-day 1000000 --hosts 2000 --days 1 --out <file> [--rate <lines/s>]`: realistic mix (per flow: 0.8 DNS, 0.3 TLS, 0.05 HTTP, 0.01 fileinfo; 20 alerts/day), Zipf-distributed talkers, homenet `10.0.0.0/8`, a scanner host; `--rate` writes live at that rate for lag measurement.
- Playwright (run with `docker run --rm --network host -v $PWD/e2e:/e2e mcr.microsoft.com/playwright:<current> …`): for each route (`/netmap/graphe`, `/reseaux`, `/chemins`, `/ports`, `/hotes/<top ip>`) page loads without console errors, the main canvas/SVG is non-empty, and the French title text is present; theme switch sets `data-theme="dark"`.

- [ ] **Step 1:** Implement `evegen`; generate one day; ingest with `NETMAP_BACKFILL=true`.
- [ ] **Step 2:** Measure and record in `LOADTEST.md`: disk (DuckDB + Parquet) vs generator JSON size (target ≤ 10 %), API p95 for 24 h graph/networks/paths/top-talkers (≤ 300 ms, 50 requests each), host page endpoints (≤ 500 ms), 7-day graph (≤ 1 s with 7 generated days), ingest lag at 1 000 lines/s burst (≤ 5 s p95), CPU and RSS (`docker stats`). Run the `#[ignore]`d benches from Tasks 7 and 12. Any miss: fix before continuing (profile first).
- [ ] **Step 3:** Write and run the Playwright smoke tests against `netmap:dev` → all pass.
- [ ] **Step 4:** Commit `test(netmap): synthetic load test and browser smoke tests`.

### Task 20: End-to-end on the reference sensor

**Files:** none new (fix-ups only).

- [ ] **Step 1:** On this machine, with the stack running from `~/config`: point stamusctl at the fork's `feat/netmap` templates (as in Task 18 Step 2), run `stamusctl config set netmap.enabled=true netmap.networks="<two local subnets>"` then `stamusctl compose up` (or the update path the CLI uses), with the locally built `netmap:dev` image tagged as the configured image.
- [ ] **Step 2:** Verify: `https://localhost/netmap/` redirects to the ClearNDR login when logged out; after login, all three dashboards and a host page show live data; `/netmap/api/health` lag < 5 s; Suricata `stats.log` shows no increase in `capture.kernel_drops` after 30 min; `docker stats` netmap within budget.
- [ ] **Step 3:** Replay: `stamusctl compose readpcap ~/nmxstamusctl/netmetrix_stamusctl-templates/tests/fixtures/eternalblue.pcap` → a "eternalblue.pcap" dataset appears in the picker; selecting it jumps to the capture's dates and shows its hosts and the alert; "Direct" views unchanged; `Supprimer` removes it.
- [ ] **Step 4:** Rotation: `docker exec <suricata container> logrotate -f /etc/logrotate.d/suricata` (or the file the template installs) → no gap and no duplicate in the minute rollups around the rotation (compare flow counts with Suricata's `flow` events in both files).
- [ ] **Step 5:** Commit any fixes; open PRs for `feat/netmap` in both repos (only when the user asks).

---

## Added task (user requirement 2026-12-09) — execute after Task 16, before Task 17

### Task 21: Ports and protocols dashboard (`/ports`)

**Files:**
- Modify: `crates/netmap-types/src/lib.rs` (new types), `crates/netmap-server/src/api.rs` (routes)
- Create: `crates/netmap-server/src/query/ports.rs`, `crates/netmap-server/tests/query_ports.rs`, `crates/netmap-web/src/pages/ports.rs`, `crates/netmap-web/src/pages/ports/{protocols,top_ports,port_detail,heatmap}.rs`

**Interfaces:**
- Consumes: Task 7 `Params`, `service_label`, `label_for`, `grain_for`; Task 8 timeline step rule; rollups with `src_port` (Task 4); `SidePanel`, `nmx-ds`.
- Produces (types, same derives as Task 1):
  - `PortStat { port: Option<u16>, proto: String, service: String, flows: u64, bytes: u64, clients: u64, servers: u64, is_new: bool }` (`port: None` = the "éphémère" source-port row)
  - `ProtoStat { name: String, layer: String, flows: u64, bytes: u64, hosts: u64 }` (`layer`: `transport|application`)
  - `PortTalker { client: String, client_label: String, server: String, server_label: String, bytes: u64, flows: u64, first: DateTime<Utc>, last: DateTime<Utc> }`
  - `PortHeatmap { step_secs: u32, ports: Vec<String> /*service labels*/, buckets: Vec<DateTime<Utc>>, flows: Vec<Vec<u64>> /*[port][bucket]*/ }`
  - `PortsKpis { dst_ports: u64, app_protocols: u64, new_ports: u64, tls_share_pct: f64 }`
  - Query fns in `query/ports.rs`: `ports(c, p, nets, by: PortSide, limit) -> Result<Vec<PortStat>>` with `PortSide { Dst, Src }`; `protocols(c, p) -> Result<Vec<ProtoStat>>`; `port_talkers(c, p, nets, proto: &str, port: u16, limit) -> Result<Vec<PortTalker>>`; `port_heatmap(c, p, limit) -> Result<PortHeatmap>`; `ports_kpis(c, p) -> Result<PortsKpis>`. All read rollups only. `is_new` = port/proto absent from rollups in `[from - min(to-from, 7 d), from)`.
  - Routes: `/ports?by=dst|src&limit=50`, `/ports/kpis`, `/protocols`, `/ports/{proto}/{port}/talkers?limit=20`, `/ports/heatmap?limit=12`.
- Page `/ports`: 4 `MetricStat` ("Ports de destination", "Protocoles applicatifs", "Nouveaux ports", "Trafic chiffré (TLS)"); "Protocoles" card with two horizontal bar lists (transport / applicatif, bars in `ink` ramp, mono values); "Ports les plus utilisés" table with `Tabs` toggle "Port de destination · Port source", `Badge tone=Info` "Nouveau", row click opens "Détail du port <service>" listing talkers (hosts link to their page); "Activité par port" heatmap (SVG cells, intensity on the `nmx-green` ramp 50→700 with a legend, tooltip with local time and flow count); shared proto filter chips; `EmptyState` when no flows.

- [ ] **Step 1:** Tests in `tests/query_ports.rs` on the Task 7 fixture (extend the fixture with a DNS server answering from source port 53 and a first-time port `4444` seen only in the current window):
  - `top_dst_ports_sorted_with_counts`: first row SMB/445 with `clients`/`servers` equal fixture distinct counts.
  - `src_side_keeps_well_known_groups_ephemeral`: `by Src` contains `DNS/53` and exactly one row with `port == None`.
  - `new_port_flagged`: `4444` has `is_new == true`, `445` false.
  - `protocols_both_layers`: transport `TCP`, `UDP`, `ICMP` and application `smb`, `dns`, `tls` present; flows sum per layer == total flows.
  - `port_talkers_for_445`: top pair `10.0.1.42 → 10.0.1.10`.
  - `heatmap_shape`: `flows.len() == ports.len()`, each row `len == buckets.len()`; 1 h range → 60 buckets.
  - `kpis_values`: `tls_share_pct` equals fixture TLS bytes / total bytes × 100 (±0.01).
  - API test in `tests/api.rs`: `ports_routes_respond` (each route 200 on fixture, 200 + empty on fresh store).
- [ ] **Step 2:** Run `cargo test -p netmap-server --test query_ports` → FAIL.
- [ ] **Step 3:** Implement types, queries, routes.
- [ ] **Step 4:** Run `cargo test --workspace` → PASS.
- [ ] **Step 5:** Implement the page; manual check on the live sensor: top ports match `curl /netmap/api/ports`, toggle to source ports shows DNS/53 and "éphémère", port detail lists talkers and links to host pages, heatmap readable in light and dark.
- [ ] **Step 6:** Commit `feat(netmap): ports and protocols dashboard`.

