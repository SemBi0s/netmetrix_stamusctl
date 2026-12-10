# Netmap baseline and anomaly alerts — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Netmap learns normal behaviour of every internal host from live traffic, raises grouped alerts carrying the triggering event when traffic leaves it, and lets the analyst triage them in a new Alertes page and tune detection in a new Paramètres page.

**Architecture:** A new `baseline` module in `netmap-server`: pure rules (`rules.rs`), an in-memory novelty set fed by the collector inside the existing batch transaction (`state.rs`), an hourly volume evaluator driven by event time from the maintenance loop (`volume.rs`), a one-off resumable seeding job (`seed.rs`) and a settings store (`settings.rs`), all in DuckDB tables. New `/alerts*` and `/settings` API routes. Two new Leptos pages plus a nav badge.

**Tech Stack:** Rust (axum, duckdb-rs, tokio), Leptos 0.8 CSR/WASM, nmx-ds, Playwright smoke, evegen.

**Spec:** `docs/superpowers/specs/2026-12-10-netmap-baseline-alerts-design.md` (read it with this plan; § numbers below refer to it). Main spec and its rulings still apply: `docs/superpowers/specs/2026-12-08-network-map-viewer-design.md`, `.superpowers/sdd/2026-12-09-network-map-viewer/global-constraints.md`.

## Global Constraints

- Only dataset `live` feeds the baseline and produces baseline alerts; replays never do (§2.6).
- No alert before global learning reaches `min_learning_hours` (default **72**, range 24–720) hours containing ≥ 1 live flow; per-host learning of the same length after `new_host` (§6.1).
- Novelties alert only for events **< 24 h old** at ingest; older events learn only (§6.2). Volume hours older than 24 h when evaluable learn only (§6.3).
- Internal = `Networks::is_internal`; IPv6 link-local (`fe80::/10`) ignored entirely (§5).
- Port keys: server port per the rollup rule; dynamic range **49152–65535** never a key unless `kept_src_port` names it; volume per port only for served ports (§5).
- Successful flow (§5, made precise here): TCP `pkts_ts >= 3 && pkts_tc >= 2` (handshake completed and the server sent something after its SYN-ACK; half-open and connect scans have `pkts_tc == 1`); any other protocol `pkts_tc >= 1`.
- Defaults: `spike_factor` 3 (1.5–20), `spike_floor_bytes` 50 000 000, `spike_floor_flows` 500, `silence_min_flows` 20 (≥ 1), `scan_min_ports` 25 (5–10000, window 5 min), `alert_retention_days` 90 (7–3650), `baseline_forget_days` 90 (7–3650); volume history **14** values per hour of day; spike/silence need ≥ **3** values (§6.3, §7).
- One open alert per (host, kind, key); evidence keeps first + latest event (max 2) (§6.4). Statuses `nouvelle | vue | traitee | acceptee` (wire values ASCII, labels "Nouvelle", "Vue", "Traitée", "Acceptée").
- Settings: DuckDB table, env gives defaults, UI value wins; writes require `Content-Type: application/json`; writes use the store write connection, never the reader pool (§7, §8).
- Ingest gate: backfill throughput and live lag within **5 %** of LOADTEST.md numbers (§6.2).
- Web bundle gate raised to **650 000 B** gzip (wasm+js+css) (§9). UI French ("vous", infinitive buttons), nmx-ds components, CSP unchanged (no inline script).
- Build hygiene on this machine: `nice -n 19`, `CARGO_BUILD_JOBS=4` (2 if the ClearNDR stack is running), never two DuckDB compiles at once, no docker build while another build runs.
- Commits: identity SemBi0s <alexandre.daumard@gmail.com>, trailer `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`. No push.

## Review Focus

1. **Collector restart in the middle of a batch** — a novelty must be recorded and alerted exactly once (seen rows and alert upserts are in the batch transaction). Test in Task 3: commit failure then retry produces one alert with `count = 1`.
2. **Clock skew / future timestamps** in EVE — the 24 h age rule and hour evaluation must not alert for, or evaluate, hours in the future. Test in Task 4: an event 2 h in the future is learned, its hour is not evaluated until wall clock passes it.
3. **Settings changed while alerts are open** (e.g. a kind disabled, learning raised) — existing open alerts stay, no new ones of a disabled kind, raising `min_learning_hours` above elapsed learning pauses new alerts. Test in Task 3 and Task 6.
4. **Huge alert lists** — 50 000 alerts must page by keyset cursor with stable order and the summary must not scan evidence JSON. Test in Task 6 (insert 50 k rows, two pages, no duplicates).
5. **Concurrent triage** — two browsers accepting/marking the same alert; last write wins, `acceptee` is terminal (a later `vue` is refused with 409 "Alerte déjà acceptée"). Test in Task 6.

---

## File Structure

Server (`netmap/crates/netmap-server/src/`):
- `baseline/mod.rs` — module root, `Baseline` façade shared by collector, maintenance and API.
- `baseline/settings.rs` — `BaselineSettings` (defaults from env, validation, load/save/reset).
- `baseline/rules.rs` — pure functions: flow → observations, success test, port-key filter, spike/silence, learning windows, scan window.
- `baseline/state.rs` — in-memory seen set + per-host learning + scan windows; produces `BaselineDelta`.
- `baseline/volume.rs` — hourly evaluator, profiles, outage skip, hours-done.
- `baseline/seed.rs` — one-off resumable seeding job.
- `baseline/store.rs` — SQL for baseline tables (apply delta in a transaction, alerts queries, triage writes).
- `store/schema.sql` — new tables. `store/mod.rs` — `Batch.baseline`, apply in `write_batch`. `collector.rs` — call `observe`. `server.rs` — maintenance hooks, seeding task, retention. `config.rs` — new env defaults. `api/mod.rs`, `api/handlers.rs`, `api/alerts.rs` (new) — routes.
Types: `netmap/crates/netmap-types/src/lib.rs` — wire types.
Web (`netmap/crates/netmap-web/src/`): `pages/alertes.rs`, `pages/alertes_vm.rs`, `pages/parametres.rs`, `pages/parametres_vm.rs`, `app.rs` (routes), `shell/topbar.rs` (tabs, badge, gear), `api.rs` (PATCH/POST/PUT/DELETE helpers), `pages/host.rs` (card).
Tools/tests: `tools/evegen` (behaviour-change profile), `e2e/smoke.spec.ts`, `.github/workflows/netmap.yml` (650 000), `LOADTEST.md`, `README.md`.

---

### Task 1: Wire types, schema and settings store

**Files:**
- Modify: `netmap/crates/netmap-types/src/lib.rs`
- Modify: `netmap/crates/netmap-server/src/store/schema.sql`, `src/config.rs`, `src/lib.rs`
- Create: `src/baseline/mod.rs`, `src/baseline/settings.rs`, `src/baseline/store.rs`
- Test: `tests/baseline_settings.rs`

**Interfaces — Produces:**
- `netmap_types`: `enum AlertKind { NewHost, NewService, NewDstPort, NewProtocol, FirstInternetOut, FirstInternetIn, PortScan, VolumeSpike, VolumeSilence }` serde `snake_case` (`new_host`, …, `first_internet_out`, `first_internet_in`, `port_scan`, `volume_spike`, `volume_silence`); `enum AlertStatus { Nouvelle, Vue, Traitee, Acceptee }` serde lowercase; `struct BaselineSettings { min_learning_hours: u32, spike_factor: f64, spike_floor_bytes: u64, spike_floor_flows: u64, silence_min_flows: u64, scan_min_ports: u32, alert_retention_days: u32, baseline_forget_days: u32, enabled: BTreeMap<AlertKind, bool>, new_host_ipv6: bool }`; `struct SettingsView { values: BaselineSettings, defaults: BaselineSettings, saved: Vec<String> /* keys saved in UI */ }`.
- Schema tables: `settings(key TEXT PRIMARY KEY, value TEXT, updated_at TIMESTAMPTZ)`; `baseline_seen(host UHUGEINT, kind TEXT, key TEXT, first_seen TIMESTAMPTZ, last_seen TIMESTAMPTZ, origin TEXT, PRIMARY KEY(host, kind, key))` (host-level rows use kind `host`, key `''`); `baseline_volume(host UHUGEINT, key TEXT, hour UTINYINT, bytes UBIGINT[], flows UBIGINT[], PRIMARY KEY(host,key,hour))`; `baseline_alerts(id BIGINT PRIMARY KEY, host UHUGEINT, kind TEXT, key TEXT, status TEXT, first_ts TIMESTAMPTZ, last_ts TIMESTAMPTZ, count UBIGINT, evidence JSON, expected TEXT, updated_at TIMESTAMPTZ)` + index `(status, last_ts)` and `(host)`; sequence `baseline_alert_id`; `baseline_hours_done(hour TIMESTAMPTZ PRIMARY KEY)`; `baseline_meta(key TEXT PRIMARY KEY, value TEXT)` (learning hours, seed progress).
- `baseline::settings`: `fn env_defaults(env: &impl Fn(&str)->Option<String>) -> Result<BaselineSettings>` (env names `NETMAP_BASELINE_MIN_LEARNING_HOURS`, `NETMAP_BASELINE_SPIKE_FACTOR`, … one per field, documented in README); `fn validate(s: &BaselineSettings) -> Result<(), String /* French */>`; `fn load(conn: &Connection, defaults: &BaselineSettings) -> Result<SettingsView>`; `fn save(conn: &Connection, patch: &serde_json::Value, defaults: &BaselineSettings) -> Result<SettingsView, SettingsError>`; `fn reset(conn: &Connection) -> Result<()>`.

- [ ] **Step 1: Failing tests** in `tests/baseline_settings.rs`: `defaults_match_spec` (72, 3.0, 50_000_000, 500, 20, 25, 90, 90, all kinds enabled, `new_host_ipv6 == false`); `env_overrides_defaults` (`NETMAP_BASELINE_MIN_LEARNING_HOURS=48` → 48); `save_wins_over_env_and_reset_restores` ; `validate_rejects_out_of_range` (min_learning_hours 23 → `Err` containing "Durée minimale d'apprentissage"; spike_factor 1.4; scan_min_ports 4; retention 6); `partial_patch_keeps_other_values`; `unknown_key_is_rejected` (`{"foo":1}` → error "Paramètre inconnu : foo"); `schema_applies_twice` (open store twice, no error).
- [ ] **Step 2:** Run `cargo test -p netmap-server --test baseline_settings` → fails (module missing).
- [ ] **Step 3:** Implement types, schema (idempotent `CREATE … IF NOT EXISTS`), settings functions. Values stored as JSON text per key.
- [ ] **Step 4:** Tests pass; `cargo test -p netmap-types` passes; clippy `-D warnings`.
- [ ] **Step 5:** Commit `feat(netmap): baseline settings, schema and wire types`.

### Task 2: Pure detection rules

**Files:** Create `src/baseline/rules.rs`; Test: unit tests in the same file (`#[cfg(test)]`).

**Interfaces — Consumes:** `FlowEv` (eve.rs), `Networks::is_internal`, `rollup::kept_src_port` (make it `pub(crate)` if not). **Produces:**
- `struct Observation { host: u128, kind: ObsKind, key: String, peer: u128 }`, `enum ObsKind { Host, Service, DstPort, Protocol, InternetOut, InternetIn }`.
- `fn is_successful(f: &FlowEv) -> bool` (Global Constraints rule).
- `fn port_key(proto: &str, port: u16) -> Option<String>` → `"tcp/445"`; `None` for 49152–65535 unless named.
- `fn observe_flow(f: &FlowEv, nets: &Networks) -> (Vec<Observation>, Option<ScanAttempt>)` — for each internal, non-link-local endpoint: `Host`; client side: `DstPort` (any flow), `InternetOut` if peer is Internet; server side (only if successful): `Service`, `InternetIn` if client is Internet; `Protocol` (app_proto, or L4 when not TCP/UDP) only if successful. `ScanAttempt { host: client, peer, key }` when the flow is unsuccessful and the client is internal.
- `fn is_internet(ip: u128, nets: &Networks) -> bool`.
- `fn spike(value: u64, history: &[u64], neighbours: &[u64], factor: f64, floor: u64) -> Option<(u64,u64) /* expected lo..hi */>` — `None` if `history.len() < 3`.
- `fn silence(flows: u64, history_flows: &[u64], min_flows: u64) -> bool` — needs ≥ 3 values, all ≥ min.
- `fn learning_done(learned_hours: u32, min: u32) -> bool`; `fn host_learning_done(first_seen: DateTime<Utc>, now: DateTime<Utc>, min_hours: u32) -> bool`.
- `struct ScanWindow` with `fn push(&mut self, at: DateTime<Utc>, peer: u128, key: &str) -> usize /* distinct pairs in last 5 min */`.

- [ ] **Step 1: Failing tests:** `syn_without_reply_is_not_successful`; `udp_with_reply_is_successful`; `dynamic_port_not_a_key` (`port_key("tcp", 50000) == None`, `port_key("tcp", 8443) == Some("tcp/8443")`); `server_side_needs_success` (unsuccessful flow to H:445 → no `Service`, one `ScanAttempt`); `internet_in_and_out` (H→8.8.8.8 = `InternetOut` for H; 1.2.3.4→H:443 successful = `InternetIn` + `Service`); `link_local_ignored` (`fe80::1` produces nothing); `replay_not_handled_here` (doc: caller filters dataset); `spike_rules` (history [10,12,11], value 40, factor 3, floor 0 → `Some`; value 30 → `None`; history len 2 → `None`; below floor → `None`); `silence_rules` ([25,30,22] & 0 → true; [25,10,30] → false with min 20; len 2 → false); `scan_window_counts_distinct_pairs_in_5_min` (24 pairs → 24; a pair older than 5 min dropped).
- [ ] **Step 2:** Run → fail. **Step 3:** Implement. **Step 4:** Pass + clippy. **Step 5:** Commit `feat(netmap): baseline detection rules`.

### Task 3: Novelty at ingest (state, alerts upsert, collector)

**Files:** Create `src/baseline/state.rs`; Modify `src/baseline/store.rs`, `src/store/mod.rs` (`Batch.baseline: BaselineDelta`, applied in `write_batch` before the checkpoint), `src/collector.rs` (call in `tick` for each parsed `Event::Flow` of dataset `live`), `src/server.rs` (build `Baseline` at start, share `Arc`); Test: `tests/baseline_novelty.rs`.

**Interfaces — Produces:**
- `struct BaselineState` (owned by the collector; `Arc<RwLock<BaselineSettings>>` shared with API): `fn load(conn: &Connection, settings: Arc<RwLock<BaselineSettings>>) -> Result<BaselineState>`; `fn observe(&mut self, f: &FlowEv, now: DateTime<Utc>, out: &mut BaselineDelta)`; `fn on_committed(&mut self, delta: &BaselineDelta)` (move pending keys into the committed set; on commit failure the pending keys are discarded and recomputed on retry).
- `struct BaselineDelta { seen: Vec<SeenRow>, alerts: Vec<AlertUpsert>, learned_hours: Vec<DateTime<Utc>> }`; `AlertUpsert { host, kind: AlertKind, key, at, evidence: serde_json::Value }`.
- `baseline::store::apply_delta(tx: &Transaction, d: &BaselineDelta) -> Result<()>` — inserts seen rows (`ON CONFLICT DO UPDATE last_seen`), learned hours into `baseline_meta`, and alerts: update the open row for (host, kind, key) (`count += 1`, `last_ts`, evidence = [first, latest]) or insert a new one with `status = 'nouvelle'`.
- Evidence JSON for a novelty: `{"ts","src_ip","src_port","dst_ip","dst_port","proto","app_proto","bytes_toserver","bytes_toclient","community_id","peer_names":[…]}` (names from `host_names` if cached in memory; empty list otherwise).

Rules wired here: live only; event age < 24 h else learn only; global and per-host learning; per-kind enable switches; `new_host` for IPv6 only if `new_host_ipv6`; `port_scan` alert when `ScanWindow` reaches `scan_min_ports` (evidence `{"ports":n,"targets":m,"sample":[{"ip","key"}…10]}`); backfill plan → learn only.

- [ ] **Step 1: Failing tests** (synthetic `FlowEv`s through `Store::write_batch` + `BaselineState`): `no_alert_during_learning`; `after_learning_new_service_alerts_once_with_evidence`; `repeat_increments_count_not_new_alert`; `repeat_after_traitee_opens_new_alert`; `accepted_key_never_alerts`; `replay_dataset_ignored` (`dataset = "x.pcap"` → no seen rows, no alert); `old_event_learns_only` (ts now−25 h); `new_host_then_host_learning_suppresses_its_other_kinds`; `scan_25_ports_one_alert_on_scanner_none_on_targets`; `disabled_kind_no_alert`; `ipv6_new_host_off_by_default`; `commit_failure_then_retry_single_alert` (Review Focus 1: make the first `write_batch` fail via a test hook, retry → one alert, `count = 1`); `future_event_learns_only` (Review Focus 2, ts now+2 h).
- [ ] **Step 2:** Run → fail. **Step 3:** Implement. **Step 4:** Pass; existing collector/store tests still pass.
- [ ] **Step 5: Ingest gate:** run the backfill bench used in LOADTEST.md (`cargo test --release -p netmap-server --test loadtest_profile -- --ignored backfill`) before and after; record both in the task report; must be within 5 %.
- [ ] **Step 6:** Commit `feat(netmap): baseline novelty detection at ingest`.

### Task 4: Hourly volume, outage skip, retention and forget

**Files:** Create `src/baseline/volume.rs`; Modify `src/server.rs` (`maintenance_loop` calls `evaluate_ready_hours` after archiving; `run_retention` deletes alerts older than `alert_retention_days`, forgets hosts unseen `baseline_forget_days` from `baseline_seen` and `baseline_volume`); Test: `tests/baseline_volume.rs`.

**Interfaces — Produces:** `fn evaluate_ready_hours(conn: &mut Connection, settings: &BaselineSettings, caught_up_through: DateTime<Utc>, now: DateTime<Utc>) -> Result<usize /* hours evaluated */>` — for each hour H not in `baseline_hours_done` with `H + 1h + grace ≤ caught_up_through` and `H + 1h ≤ now`: read `host_1h` and served-port rows of `conv_1h` for `live`; if total live flows of H = 0 → mark done, skip; else for each (host) and (host, served port) with profile: spike/silence per `rules`, alerts upserted (evidence `{"hour","observed_bytes","observed_flows","expected":"2–4 Mo","top_peers":[3]}`, `expected` column = human text), then push values into the 14-value history; respect learning and the 24 h rule. `caught_up_through` = newest live timestamp the collector committed while caught up (from `Health`).

- [ ] **Step 1: Failing tests:** `spike_after_three_days_of_history`; `night_spike_detected_while_daytime_peak_is_not`; `silence_of_regular_host`; `port_silence_needs_host_active`; `outage_hour_skipped_no_silence`; `hour_evaluated_once_across_restart` (call twice → second returns 0); `hour_not_evaluated_before_collector_caught_up`; `future_hour_not_evaluated` (Review Focus 2); `retention_deletes_old_alerts_and_forgets_hosts`; `accepting_volume_alert_adds_value_to_history`.
- [ ] **Step 2–4:** fail → implement → pass. **Step 5:** Commit `feat(netmap): hourly volume spikes and silences`.

### Task 5: Seeding from history

**Files:** Create `src/baseline/seed.rs`; Modify `src/server.rs` (spawn once at start when `baseline_meta.seed_state` ≠ `done`, `spawn_blocking`, `nice`-like low priority via short batches); Test: `tests/baseline_seed.rs`.

**Interfaces — Produces:** `fn seed_step(store: &Mutex<Store>, settings: &BaselineSettings, now: DateTime<Utc>) -> Result<SeedProgress>`; `enum SeedProgress { Working { done_days: u32, total_days: u32 }, Done }`. Reads `hosts`, `conv_1h`/`conv_1m` (live) day by day through `Store::scan_sql`; raw flows (successful filter) where retained, rollups otherwise count as successful; builds `baseline_seen` (origin `learned`), volume profiles (last 14 per hour), learned hours count. Holds the store lock per day only. Never raises alerts. Progress in `baseline_meta` so a restart resumes. Exposed to the UI through `LearningStatus` (Task 6).

- [ ] **Step 1: Failing tests:** `seed_from_four_days_finishes_learning` (alerts start right after: a new port flow afterwards alerts); `seed_from_one_day_continues_learning` (learned 24 h of 72); `seed_never_alerts`; `seed_resumes_after_interrupt` (stop after 2 days, restart → same final state as uninterrupted); `seed_ignores_replays`.
- [ ] **Step 2–4:** fail → implement → pass. **Step 5:** Commit `feat(netmap): seed the baseline from stored history`.

### Task 6: API — alerts, triage, settings, learning status

**Files:** Create `src/api/alerts.rs`; Modify `src/api/mod.rs` (routes), `src/api/handlers.rs` (settings), `src/api/extract.rs` (JSON body extractor requiring `application/json`, else 415 "Le corps doit être du JSON"), `netmap-types` (`Alert`, `AlertPage { items: Vec<Alert>, next_cursor: Option<String> }`, `AlertsSummary { by_status: BTreeMap<AlertStatus,u64>, by_kind: BTreeMap<AlertKind,u64>, learning: LearningStatus }`, `LearningStatus { learned_hours: u32, min_hours: u32, seeding: Option<(u32,u32)>, hosts: u64, keys: u64 }`); Test: `tests/api.rs` (new section).

**Routes (contract):**
- `GET /alerts?status=&kind=&host=&from=&to=&cursor=&limit=` → `AlertPage`, newest `last_ts` first, keyset on `(last_ts, id)`, limit default 100 max 500; invalid filter → 400 French.
- `GET /alerts/summary` → `AlertsSummary` (counts from indexed columns only, no evidence read).
- `GET /alerts/{id}` → `Alert` (404 "Alerte introuvable").
- `PATCH /alerts/{id}` `{"status":"vue"|"traitee"}` → 200 `Alert`; on `acceptee` row → 409 "Alerte déjà acceptée".
- `POST /alerts/{id}/accept` → 200 `Alert` (`acceptee`; novelty key `origin = accepted`; volume: value pushed to history).
- `POST /alerts/bulk` `{"ids":[…≤500],"action":"vue"|"traitee"|"accept"}` → `{"updated":n,"skipped":m}`.
- `GET /settings` → `SettingsView`; `PUT /settings` (partial) → `SettingsView` or 400 French; `DELETE /settings` → `SettingsView` (defaults). A saved change updates the shared `Arc<RwLock<BaselineSettings>>` at once.
- Writes run on the store write connection via `with_store_blocking`, never the reader pool; no CORS headers (unchanged).

- [ ] **Step 1: Failing tests:** one per route for the happy path; `patch_requires_json_content_type` (form body → 415); `bulk_over_500_is_400`; `accept_then_patch_is_409` (Review Focus 5); `fifty_thousand_alerts_page_without_duplicates` (Review Focus 4: insert 50 k rows, read 2 pages of 500 + compare ids; summary under 300 ms on that table); `put_settings_out_of_range_400_french`; `disabling_kind_keeps_open_alerts` (Review Focus 3); `raising_learning_pauses_new_alerts` (Review Focus 3); `unknown_alert_404`.
- [ ] **Step 2–4:** fail → implement → pass. **Step 5:** Commit `feat(netmap): alerts and settings API`.

### Task 7: Web — Alertes page and nav badge

**Files:** Create `netmap-web/src/pages/alertes.rs`, `pages/alertes_vm.rs` (pure view-model, unit-tested natively); Modify `app.rs` (routes `/alertes`, `/alertes/:id`), `shell/topbar.rs` (tab "Alertes" with `Badge` = `by_status.nouvelle`, polled with the health chip's 30 s timer; hidden when 0), `api.rs` (`patch_json`, `post_json`, `put_json`, `delete_json` sharing the session-loss handling), `.github/workflows/netmap.yml` + `LOADTEST.md`/`README.md` (650 000 B gate).

**Interfaces — Consumes:** Task 6 contract. **Produces:** `alertes_vm::{kind_label(AlertKind)->&'static str, status_label, evidence_lines(&Alert)->Vec<(String,String)>, rows(&AlertPage, now)->Vec<Row>}`.

Page (§9): learning banner while `learned_hours < min_hours` ("Apprentissage en cours : 41 h / 72 h — aucune alerte avant la fin") or seeding ("Initialisation de la ligne de base… 12 / 30 jours"); KPI row (Nouvelles, Vues, Traitées 7 j, Acceptées 7 j via `MetricStat`); filters (status, kind, host search, existing range picker); table (Heure locale, Type `Badge`, Hôte link `/netmap/hotes/<ip>`, Clé, Occurrences mono, Statut); checkbox multi-select + bulk buttons "Marquer comme vues", "Marquer comme traitées", "Accepter comme normales" (confirm dialog for accept); side panel on row click / `/alertes/:id` with evidence lines, expected text, buttons "Marquer comme vue", "Marquer comme traitée", "Accepter comme normal"; dataset picker disabled with title "Les alertes portent uniquement sur le trafic direct"; empty state "Aucune alerte sur la période." Kind labels exactly as spec §5 table.

- [ ] **Step 1: Failing tests** (native, `alertes_vm`): `kind_labels_are_french_and_exact` (all 9); `evidence_lines_for_novelty_and_volume`; `rows_sorted_and_local_time`; `badge_hidden_when_zero`.
- [ ] **Step 2–4:** fail → implement → pass; wasm32 clippy clean; bundle < 650 000 B (record size).
- [ ] **Step 5:** Commit `feat(netmap-web): Alertes page and nav badge`.

### Task 8: Web — Paramètres page and host card

**Files:** Create `pages/parametres.rs`, `pages/parametres_vm.rs`; Modify `app.rs` (`/parametres`), `shell/topbar.rs` (gear link "Paramètres" at the right), `pages/host.rs` (card "Alertes de ligne de base" with the host's open alerts via `GET /alerts?host=<ip>&status=nouvelle,vue`, links to `/alertes/<id>`; omit if the bundle would exceed 650 000 B and say so in the report).

Form (§7): fields with French labels ("Durée minimale d'apprentissage (heures)", "Sensibilité des pics (facteur)", "Seuil de volume (octets)", "Seuil de volume (flux)", "Flux minimum pour un silence", "Ports minimum pour un balayage", "Conservation des alertes (jours)", "Oubli d'une machine absente (jours)", one switch per kind, "Nouvelle machine en IPv6"); inline validation mirrors server ranges; "Enregistrer" (PUT only changed keys), "Rétablir les valeurs par défaut" (DELETE, confirm); a dot marks values that differ from defaults; read-only facts block (learning status, hosts and keys in baseline, retention env values from `/health` or a new `GET /settings` field `facts`).

- [ ] **Step 1: Failing tests** (`parametres_vm`): `changed_keys_only_in_patch`; `client_validation_matches_server_ranges` (same table as Task 1 test); `labels_exact`.
- [ ] **Step 2–4:** fail → implement → pass; bundle < 650 000 B.
- [ ] **Step 5:** Commit `feat(netmap-web): Paramètres page and host alerts card`.

### Task 9: evegen behaviour change, smoke, load test, docs

**Files:** Modify `tools/evegen` (flag `--behaviour-change-after <hours>`: after it, emit a new internal host, a new served port, a first outbound Internet access, an inbound Internet connection, a 30-port scan, a night spike ×10 for one host, a silent regular host), `e2e/smoke.spec.ts` (+ `/alertes`, `/alertes/<id>` panel, `/parametres` save + reset; no console/CSP error), `LOADTEST.md` (ingest gate before/after, RSS idle after seeding), `netmap/README.md` (feature, env vars `NETMAP_BASELINE_*`, upgrade seeding), templates fork README only if a new template key is needed (none planned).

- [ ] **Step 1:** evegen test `behaviour_change_profile_emits_expected_events` (counts per kind).
- [ ] **Step 2:** End-to-end check on the host binary. Backfill learns only (§6.2), so: generate 96 h of normal traffic ending 6 h ago and backfill it (learning complete), then append 6 h with `--behaviour-change-after 0` timestamped in the last 6 h while the server tails the file. Assert via the API that each of the 9 kinds has ≥ 1 alert and that there are fewer than 30 alerts in total (anti-goal: no flood).
- [ ] **Step 3:** Ingest gate (Task 3 Step 5 numbers) and Playwright smoke pass.
- [ ] **Step 4:** Commit `test(netmap): baseline end-to-end, smoke and load-test numbers`.
