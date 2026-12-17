# Netmap cold storage Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Pack live archive days older than `NETMAP_COLD_AFTER_DAYS` (7) into zstd-19 cold files, unpack them only when an API query needs them, and never unpack for the alert checks.

**Architecture:** A new `store/cold.rs` owns the cold/thaw file format and a process-wide thaw cache (pins, single-flight unpack, 1 h sweep). `Store::pack_next` turns the warm parts of one (table, live, day) into one cold file per maintenance step. `scan_sql` gains a mode: API queries resolve only pinned cold files and otherwise fail with a typed `ColdMissing` error that the reader pool turns into unpack + retry; the baseline uses the warm-only mode, which ignores cold rows.

**Tech Stack:** Rust (netmap workspace), DuckDB (bundled, parquet), `zstd` 0.13 crate (already a dependency), axum, Leptos (netmap-web).

**Spec:** `docs/superpowers/specs/2026-12-16-netmap-cold-storage-design.md`

## Global Constraints

- All work in `netmap/` on branch `feat/netmap-cold-storage`. Never touch the running ClearNDR stack, `~/config`, or Docker.
- Builds: `nice -n 19`, `cargo … -j 2`, `CARGO_TARGET_DIR=/home/stamus-community/nmxstamusctl/netmetrix_stamusctl-netmap/netmap/target`. Run `free -g` first and stop if less than 3 GB is available. Never run two cargo builds at once.
- Commits: `git -c user.name=SemBi0s -c user.email=alexandre.daumard@gmail.com commit`, message ends with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`. Never commit `data/oui.csv`, never add `.superpowers/`. No push.
- Only the `live` dataset is packed. Only tables of kind Raw and Hour (`flows dns tls http files alerts conv_1h host_1h`); never `conv_1m`, `host_1m`.
- Cold file: `data_dir/cold/<table>/dataset=<dir>/day=YYYY-MM-DD/cold-<unix_ms>.parquet.zst`: the day's warm parts merged as one Parquet with `COMPRESSION uncompressed`, same columns as the warm parts (IPs still `_hi`/`_lo`), wrapped in zstd level 19.
- Unpacked copy: `data_dir/thaw/<table>/dataset=<dir>/day=YYYY-MM-DD/cold-<unix_ms>.parquet` (the cold path with `cold/` → `thaw/` and `.zst` removed). Kept 1 hour after its last unpin; never deleted while pinned; `thaw/` emptied at startup.
- `NETMAP_COLD_AFTER_DAYS`: default 7; `0` disables packing; 1..=6 refused at startup with an error naming the variable.
- A day is packed when `day < today_utc - cold_after_days` and baseline `seed_state` = `done`.
- Verification before switching: count and `bit_xor(hash(row))` of the warm parts equal those of the decompressed cold file.
- The alert code (`baseline/*`) never calls the thaw cache and never sees cold rows.
- UI text (French): `Décompression des jours archivés…`.
- Existing tests must keep passing; `cargo clippy --all-targets -- -D warnings` and `cargo fmt --check` clean.

## Review Focus

1. A day packed while a query runs (or between retry rounds) — the query must return the same rows, never a missing-file I/O error. Test in Task 3.
2. Late live events for a day already packed (new warm part next to a cold file) — both are read, no double counting, and the next step packs the warm part as a second cold file. Test in Task 2.
3. Crash between writing the cold file and the commit — at reopen the day is fully warm, the orphan cold file is gone. Test in Task 2.
4. Retention removing a cold day whose unpacked copy is pinned — the running query finishes; the copy goes away once unpinned. Test in Task 1 (cache) and Task 2 (store).
5. Hourly volume check after > 7 days of downtime — cold hours are marked done without unpacking and without alerts. Test in Task 3.

---

### Task 1: `store/cold.rs` — file format and thaw cache

**Files:**
- Create: `netmap/crates/netmap-server/src/store/cold.rs`
- Modify: `netmap/crates/netmap-server/src/store/mod.rs` (`mod cold; pub use cold::{…}`)
- Test: unit tests in `cold.rs` (`#[cfg(test)] mod tests`, `tempfile`)

**Interfaces:**
- Produces:
  - `pub const COLD_LEVEL: i32 = 19;` `pub const THAW_KEEP: std::time::Duration = Duration::from_secs(3600);`
  - `pub fn thaw_rel(cold_rel: &str) -> Result<String>` — `cold/…/x.parquet.zst` → `thaw/…/x.parquet`; error if not under `cold/` or not ending `.parquet.zst`.
  - `pub fn compress_file(src: &Path, dst: &Path) -> Result<()>` — zstd level `COLD_LEVEL`, streaming, fsyncs `dst`.
  - `pub fn decompress_file(src: &Path, dst: &Path) -> Result<()>` — streaming, writes `dst` (caller picks a `.tmp` and renames).
  - `pub struct ThawCache` with `pub fn for_dir(data_dir: &Path) -> Arc<ThawCache>` (process-wide registry keyed by canonical data_dir, so the store and the reader pool share one cache).
  - `pub fn pin(self: &Arc<Self>, cold_rels: &[String]) -> Result<ThawGuard>` — for each file: if not unpacked, unpack (one unpack at a time across the cache, via a `Mutex<()>`) to `<thaw>.tmp` then rename; increments its pin count. On error removes the `.tmp`, releases pins taken so far, returns an error naming the file.
  - `pub fn is_pinned(&self, cold_rel: &str) -> bool`
  - `pub fn sweep(&self, now: Instant)` — deletes unpacked copies with 0 pins whose last unpin is older than `THAW_KEEP`, and prunes empty dirs.
  - `pub fn forget(&self, cold_rel: &str)` — the cold file is going away: delete its copy now if unpinned, else when its last pin drops.
  - `pub fn clear_all(&self) -> Result<()>` — removes `data_dir/thaw` (startup).
  - `pub struct ThawGuard` — `Drop` unpins (records `Instant::now()` as last use).

- [ ] **Step 1: Write failing unit tests**
  - `thaw_rel_maps_cold_to_thaw`: `thaw_rel("cold/flows/dataset=live/day=2026-12-01/cold-5.parquet.zst")` == `"thaw/flows/dataset=live/day=2026-12-01/cold-5.parquet"`; `thaw_rel("flows/x.parquet")` is Err.
  - `compress_roundtrip`: 1 MiB of repetitive bytes → `compress_file` → `decompress_file` gives identical bytes and the compressed file is smaller.
  - `pin_unpacks_once_and_reuses`: two `pin` calls on the same file; second does not rewrite (mtime unchanged); `is_pinned` true while either guard lives, false after both drop.
  - `sweep_keeps_pinned_and_recent`: with a pinned copy and an unpinned copy last used `THAW_KEEP + 1s` ago (inject `now`), `sweep(now)` deletes only the unpinned one.
  - `forget_waits_for_last_pin`: `forget` on a pinned file keeps it; dropping the guard deletes it.
  - `pin_error_cleans_tmp`: pin of a missing cold file → Err mentioning the file, no `.tmp` left, nothing pinned.
  - `concurrent_pins_unpack_once`: 4 threads pin the same file; it is decompressed exactly once (count via a test counter or mtime) and all see the full file.
- [ ] **Step 2: Run** `cargo test -p netmap-server --lib store::cold -j 2` — FAIL (module missing).
- [ ] **Step 3: Implement** `cold.rs` with the interfaces above (`std::sync::Mutex<HashMap<String, Entry{pins, last_used, doomed}>>`; registry `OnceLock<Mutex<HashMap<PathBuf, Weak<ThawCache>>>>`).
- [ ] **Step 4: Run** the same tests — PASS; clippy clean.
- [ ] **Step 5: Commit** `feat(netmap): cold file format and thaw cache`.

### Task 2: Packing in the store (schema, `pack_next`, startup, retention, views)

**Files:**
- Modify: `netmap/crates/netmap-server/src/store/schema.sql` (append `ALTER TABLE archive_parts ADD COLUMN IF NOT EXISTS cold BOOLEAN DEFAULT false;`)
- Modify: `netmap/crates/netmap-server/src/store/archive.rs`
- Test: create `netmap/crates/netmap-server/tests/cold.rs` (reuse `tests/common` and the helpers style of `tests/archive.rs`)

**Interfaces:**
- Consumes: Task 1 (`compress_file`, `decompress_file`, `thaw_rel`, `ThawCache::for_dir`, `forget`, `clear_all`, `COLD_LEVEL`).
- Produces:
  - `impl Store { pub fn pack_next(&mut self, now: DateTime<Utc>, cold_after_days: u32) -> Result<bool> }` — packs at most one (table, `live`, day) and returns `true`, or `false` when nothing is eligible (0 days → always `false`; seed not done → `false`). Flushes deferred unlinks first. Failures go to `failed_parts` with `PART_RETRY` like `next_part` (logged, returns `true` only if it did work).
  - `pub fn is_cold_day(conn: &Connection, table: &str, dataset: &str, day: NaiveDate) -> Result<bool>` (re-exported from `store`) — true if any `archive_parts` row for it is cold.
  - Packing steps for (t, day): list warm `file`s (`cold = false`) → `COPY (SELECT * FROM read_parquet([...], hive_partitioning=false) ORDER BY <t.order>) TO '<cold>.parquet.tmp' (FORMAT parquet, COMPRESSION uncompressed)` → `compress_file` to `<cold>.parquet.zst.tmp` → decompress to a verify `.tmp` and compare `SELECT count(*), bit_xor(hash(p)) FROM read_parquet(...) p` on both → rename to `.parquet.zst`, fsync dir → one transaction: delete the warm rows from `archive_parts`, insert `(t, 'live', day, cold_rel, rows, now, cold=true)`, `refresh_view`, commit → warm files to `pending_unlink`; all `.tmp` removed on every path. Mismatch → error, nothing switched.
  - `refresh_view` and every `archive_parts` read in `archive.rs` that feeds a view only list `cold = false` rows.
  - `startup`: also walks `cold/<table>`: removes `*.tmp` and unlisted `cold-*.parquet.zst`; calls `ThawCache::for_dir(data_dir).clear_all()`. The existing "listed but missing on disk → forget" rule covers cold rows.
  - `apply_retention` / `unlist_dataset`: cold rows are unlisted like parts; for each cold file also call `ThawCache::forget(rel)`.

- [ ] **Step 1: Write failing tests in `tests/cold.rs`** (live flows/dns/conv_1h/host_1h rows on days `today-9` and `today-8` and `today-3`, archived with `roll_over`, seed marked done via `baseline_meta` `seed_state = done`):
  - `packs_days_older_than_the_boundary_only`: loop `pack_next(now, 7)` until false; `today-9` and `today-8` rows are cold for flows, dns, conv_1h, host_1h; `today-3` stays warm; `conv_1m`/`host_1m` never cold; warm part files of packed days removed after the next maintenance call; cold files exist under the spec path.
  - `cold_files_round_trip_identically`: before packing, collect `SELECT * … ORDER BY all` through `scan_sql` for the range; after packing + pinning (Task 1 `pin`) the same query (Task 3 mode not yet available: read the unpacked file with `read_parquet` and rebuild IPs through the existing view logic, or compare `count(*)` and `bit_xor(hash(...))` of the raw columns) gives the same result.
  - `nothing_packed_while_seeding`: `seed_state` absent → `pack_next` returns false, nothing cold.
  - `zero_disables_packing`: `pack_next(now, 0)` false.
  - `late_rows_become_a_second_cold_file`: pack `today-9`, add live flow rows for `today-9`, `roll_over`, `pack_next` → two cold rows for flows `today-9`, rows total = before + late.
  - `crash_before_commit_leaves_day_warm`: use `fail_next_commit`-style hook (add `#[doc(hidden)] pub fn fail_next_pack(&mut self)` that fails after the rename, before commit) → `pack_next` errs; reopen the store → day still warm with all rows, no `cold-*.zst` file on disk.
  - `retention_removes_cold_files`: pack, then `apply_retention` with `raw_days` making `today-9` expire → no cold row for raw tables, cold files unlinked after the next maintenance call, `conv_1h` cold row kept (365 d).
  - `views_ignore_cold_rows`: `v_flows` still opens without error after packing (count = warm + hot rows only).
- [ ] **Step 2: Run** `cargo test -p netmap-server --test cold -j 2` — FAIL.
- [ ] **Step 3: Implement** the schema line, `pack_next`, `is_cold_day`, the test hook, the startup/retention/view changes.
- [ ] **Step 4: Run** `--test cold` and `--test archive` — PASS. Print (eprintln in the round-trip test) the warm-bytes vs cold-bytes ratio for the packed day; note it in the report.
- [ ] **Step 5: Commit** `feat(netmap): pack archive days older than the cold boundary`.

### Task 3: Reading cold days (scan_sql modes, pool retry, baseline warm-only)

**Files:**
- Modify: `netmap/crates/netmap-server/src/store/archive.rs` (`scan_sql`), `store/mod.rs` (exports, `Store::scan_sql`)
- Modify: `netmap/crates/netmap-server/src/api/pool.rs` (retry loop in `run_blocking`; `f` becomes `Fn`)
- Modify: callers needing `Fn` closures in `api/*.rs` (clone captured values as needed)
- Modify: `netmap/crates/netmap-server/src/baseline/seed.rs` (day listing excludes `cold`; `scan_sql_warm`), `baseline/volume.rs` (`scan_sql_warm`; cold hour → done + `info!` "hour data is in cold storage; not evaluated")
- Test: `tests/cold.rs` (more tests), `tests/api.rs` if an API-level helper exists there

**Interfaces:**
- Consumes: Task 1 `ThawCache`, `thaw_rel`; Task 2 `pack_next`, `is_cold_day`.
- Produces:
  - `pub fn scan_sql(conn, data_dir, table, dataset, from, to) -> Result<(String, Vec<Value>)>` — unchanged signature; cold rows resolved to `thaw_rel` when `ThawCache::for_dir(data_dir).is_pinned(rel)`; any unpinned cold row → `Err(anyhow::Error::new(ColdMissing { files }))` listing every unpinned cold file of that call.
  - `pub fn scan_sql_warm(conn, data_dir, table, dataset, from, to) -> Result<(String, Vec<Value>)>` — same, cold rows ignored. Used by `baseline/*` only.
  - `#[derive(Debug, thiserror::Error)] #[error("cold archive files must be unpacked first")] pub struct ColdMissing { pub files: Vec<String> }` (in `store`).
  - `ReaderPool::run_blocking`: loop up to 10 rounds: run `f`; if `Err(QueryError::Internal(e))` and `e.downcast_ref::<ColdMissing>()` → `pin` those files (adding to the guards held for this call), check `cancel`, run again; guards dropped when `run_blocking` returns. An unpack error becomes `QueryError::Internal` with context naming the day.

- [ ] **Step 1: Write failing tests** in `tests/cold.rs`:
  - `queries_over_cold_days_match_warm_results`: build data, compute `graph`, `host_summary`, `host_flows`, `ports` results through `ReaderPool::run` for a range covering `today-9..today`; pack; same calls return equal results (serialize to JSON and compare).
  - `query_inside_the_boundary_unpacks_nothing`: after packing, a `today-2..today` query leaves `data_dir/thaw` empty.
  - `day_packed_between_rounds_is_still_read`: run a query whose closure packs the next eligible day (via a shared `Arc<Mutex<Store>>`) on its first round only; the result equals the warm result and no I/O error occurs.
  - `baseline_never_unpacks`: pack, then run the seed day listing and `volume::evaluate_ready_hours` over a window containing cold hours; `data_dir/thaw` stays absent/empty, cold hours are marked done, no alert rows for them.
  - `unpack_failure_is_a_clear_error`: delete a cold file behind the store's back; the API query errors with a message naming the day; no `.tmp` left.
- [ ] **Step 2: Run** `cargo test -p netmap-server --test cold -j 2` — the new tests FAIL.
- [ ] **Step 3: Implement** the `scan_sql` modes, `ColdMissing`, the pool loop, the baseline switches and the cold-hour log.
- [ ] **Step 4: Run** the whole crate: `cargo test -p netmap-server -j 2` — PASS; clippy `-D warnings` clean.
- [ ] **Step 5: Commit** `feat(netmap): unpack cold days on demand for API queries`.

### Task 4: Configuration, maintenance loop, health

**Files:**
- Modify: `netmap/crates/netmap-server/src/config.rs` (`cold_after_days: u32` from `NETMAP_COLD_AFTER_DAYS`)
- Modify: `netmap/crates/netmap-server/src/server.rs` (maintenance loop: after the `archive_next` loop, loop `pack_next(Utc::now(), cfg.cold_after_days)` one step per lock the same way; then `ThawCache::for_dir(data_dir).sweep(Instant::now())`)
- Modify: `netmap/crates/netmap-server/src/health.rs` (`cold_bytes` = total size of `*.zst` under `data_dir/cold`; `cold_after_days`; `parquet_bytes` must skip `data_dir/thaw` so temporary copies are not counted)
- Modify: `netmap/crates/netmap-types/src/…` `Health` (`#[serde(default)] pub cold_bytes: u64`, `#[serde(default)] pub cold_after_days: u32`)
- Modify: the env/config documentation where `NETMAP_RETENTION_RAW_DAYS` is documented (grep for it in `netmap/` and the templates of this repo, e.g. `README`/compose env docs); add the new variable next to it.
- Test: `config.rs` unit tests, `tests/api.rs` health test

**Interfaces:**
- Consumes: Task 2 `pack_next`, Task 1 `ThawCache::sweep`.
- Produces: `Config.cold_after_days: u32`; `Health.cold_bytes`, `Health.cold_after_days` (used by Task 5).

- [ ] **Step 1: Write failing tests**: `cold_after_days_defaults_to_7`, `cold_after_days_zero_disables`, `cold_after_days_below_7_is_refused` (error message contains `NETMAP_COLD_AFTER_DAYS`); health JSON contains `cold_bytes` and `cold_after_days: 7`; `parquet_bytes_ignores_thaw` (a file under `thaw/` is not counted); a maintenance-loop test (pattern of the existing retention schedule tests in `tests/api.rs`) showing old days become cold after one tick.
- [ ] **Step 2: Run** — FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `cargo test -p netmap-server -p netmap-types -j 2` — PASS.
- [ ] **Step 5: Commit** `feat(netmap): NETMAP_COLD_AFTER_DAYS setting, packing in maintenance, cold size in health`.

### Task 5: UI message while archived days unpack

**Files:**
- Modify: `netmap/crates/netmap-web/src/shell/mod.rs` (`AppCtx` gains `cold_after_days: RwSignal<Option<u32>>`)
- Modify: `netmap/crates/netmap-web/src/shell/health.rs` (set it from each health poll; `0` → `None`)
- Modify: `netmap/crates/netmap-web/src/shell/common.rs` (`LoadingBar` shows `Décompression des jours archivés…` under the bar when `use_context::<AppCtx>()` exists, `cold_after_days` is `Some(d)`, and the current view's range start is earlier than `now - d days`)
- Test: unit test of the pure decision function

**Interfaces:**
- Consumes: Task 4 `Health.cold_after_days`.
- Produces: `pub fn reaches_cold(range_start: DateTime<Utc>, now: DateTime<Utc>, cold_after_days: Option<u32>) -> bool` in `shell/common.rs`.

- [ ] **Step 1: Write failing tests**: `reaches_cold(now - 8d, now, Some(7))` true; `(now - 6d, now, Some(7))` false; `(now - 30d, now, None)` false.
- [ ] **Step 2: Run** `cargo test -p netmap-web -j 2` — FAIL.
- [ ] **Step 3: Implement** (find how pages compute the range start from `ViewState`; reuse it).
- [ ] **Step 4: Run** tests PASS; `cargo build -p netmap-web --target wasm32-unknown-unknown -j 2` (or the repo's documented web build) succeeds.
- [ ] **Step 5: Commit** `feat(netmap-web): say when archived days are being unpacked`.
