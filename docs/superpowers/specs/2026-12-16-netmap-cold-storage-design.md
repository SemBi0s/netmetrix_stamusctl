# Netmap cold storage for metadata older than 7 days — design

Date: 2026-12-16. Branch: `feat/netmap-cold-storage`. Builds on
`2026-12-08-network-map-viewer-design.md` (§5.2 hot/cold archive) and
`2026-12-10-netmap-baseline-alerts-design.md`.

## Intent

Keep Netmap's disk use small as traffic grows, so months of history fit.
The last 7 days stay ready to query as today. Older days are packed into a
tighter, not directly readable "cold" form and are unpacked only when someone
asks for a view that reaches back more than 7 days.

The alert checks must keep the benefit of everything learned before (known
hosts, ports, peers, hourly volume profiles) but must never unpack cold
metadata.

## How it works today (for the builder)

- Today's rows live in `netmap.duckdb` (hot tables). About 10 min after the
  end of each UTC day, `Store::archive_next` / `roll_over`
  (`store/archive.rs`) exports each (table, dataset, day) to
  `data_dir/<table>/dataset=<dir>/day=YYYY-MM-DD/part-<ms>.parquet`
  (`COMPRESSION zstd`, default level), records it in `archive_parts`, and
  deletes the hot rows, in one transaction. Several parts per day can exist.
- Every reader goes through `scan_sql(conn, data_dir, table, dataset, from,
  to)`, which lists the parts of that day range from `archive_parts` and
  `UNION ALL BY NAME`s them with the hot table. Callers: `query/mod.rs`,
  `query/host.rs`, `baseline/seed.rs`, `baseline/volume.rs`.
- Retention (`config.rs`): raw tables 30 d, `*_1m` 7 d, `*_1h` 365 d,
  replays 30 d. Unlinks are deferred (`pending_unlink`), orphans cleaned at
  open (`archive::startup`).
- The baseline keeps its learned state in its own tables (`baseline_seen`,
  hourly profiles with the last `HISTORY` = 14 values per hour of day). It
  reads metadata only for (a) the first learning pass over past days
  (`seed.rs`) and (b) the hour being evaluated / catch-up after downtime
  (`volume.rs`, window `WINDOW_HOURS` = 168).

## Goals

1. A live day whose UTC date is older than `NETMAP_COLD_AFTER_DAYS` (default
   7) days is packed: per (table, dataset=live, day), all its parts are merged
   into one uncompressed Parquet and that file is compressed with zstd level
   19 to `data_dir/cold/<table>/dataset=<dir>/day=YYYY-MM-DD/cold-<unix_ms>.parquet.zst`.
   The warm parts are removed only after the cold file is written, fsynced,
   verified (decompressed and its row count checked against the warm parts),
   and the switch is committed.
2. A query whose day range touches cold days unpacks those (table, day) files
   into `data_dir/thaw/...parquet` before reading them, then reads them like
   warm parts. Results are identical to what the warm parts gave.
3. An unpacked copy is reused while present and deleted one hour after its last
   use. A copy is never deleted while a query that listed it runs. `thaw/` is
   emptied at startup.
4. Alert checks never unpack:
   - Packing waits until the first learning pass (seed) is `done`, so learning
     still covers every day.
   - The hourly volume check, when it would need an hour whose data is cold
     (long downtime), marks that hour done without evaluating it and logs it.
   - Learned state is untouched by packing.
5. The UI: when the selected period starts before the cold boundary, the
   loading indicator shows "Décompression des jours archivés…" (the UI is in
   French). Nothing else changes for ranges inside the last 7 days.
6. Health exposes the cold size (`cold_bytes`) next to `parquet_bytes`, and
   the cold boundary setting, so the UI can apply goal 5.

## Non-goals

- Replay datasets: not packed (they are short-lived, 30 d retention, and their
  data days can be years old). Only `live`.
- Minute tables (`conv_1m`, `host_1m`): their 7-day retention removes them
  before they would be packed; they are never packed.
- No change to retention periods or to what is collected.
- No new UI page or button; no manual "pack now" / "unpack" command.
- OpenSearch is never involved (standing rule).

## Anti-goals (failure even if it "works")

- Any data loss or double counting during or after packing (crash at any
  point must leave each day either fully warm or fully cold).
- The alert pipeline triggering an unpack, or alerting differently on
  in-window data than before.
- Queries over the last 7 days becoming slower.
- Holding the store lock for long: packing does at most one (table, day) per
  maintenance step, like `archive_next`.

## Constraints

- Rust workspace in `netmap/`; `zstd` 0.13 is already a dependency. No new
  crate is needed (no tar: one file per table-day).
- DuckDB stays offline (no extension installs). Parquet IP encoding
  (`_hi`/`_lo`) is unchanged: cold files are the same Parquet schema, just
  uncompressed inside and zstd-wrapped outside.
- Crash safety follows the existing archive pattern: write `*.tmp`, fsync,
  rename, then one transaction switches `archive_parts`; orphans are removed
  at open.
- Retention deletes cold files the same way it deletes warm parts (deferred
  unlink), including any unpacked copy.
- `NETMAP_COLD_AFTER_DAYS=0` disables packing; otherwise the value must be
  at least 7 (smaller values are refused at startup), so the hourly volume
  check's 168 h window never reaches cold data in normal operation.

## Approaches considered

1. **Recompress warm parts in place at a higher zstd level.** Simplest, no
   unpack step, likely similar savings. Rejected by the user: they want old
   days packed away and unpacked only on request.
2. **One `tar.zst` bundle per (dataset, day) holding every table.** Best
   ratio (cross-table), but tables have different retention (raw 30 d, hour
   365 d), so retention would have to rewrite bundles. Rejected.
3. **One zstd-wrapped uncompressed Parquet per (table, dataset, day).**
   Chosen: retention stays a per-file delete, unpacking one table-day is cheap,
   zstd sees uncompressed data so it compresses better than per-page zstd.

## Decided by the user

- The pack-and-unpack-on-demand design (approach 3 shape), 7 days by default,
  "Unpacking archived days" message, unpacked copies kept 1 hour.
- Alert checks keep using past learning but never unpack metadata.

## Settled after the builder check (Claude's calls, correct if wrong)

1. **Unpacking runs outside the store lock and outside the query's read
   transaction.** `scan_sql` never unpacks. For API queries it resolves a cold
   row to its unpacked copy only if that copy is pinned; otherwise it fails
   with a typed "cold files needed" error listing them. The reader pool
   catches that error, unpacks and pins the listed files (no transaction
   open), and runs the query again; a bounded number of rounds (one per
   archived table at most). Pins are released when the request ends. If a
   day is packed between two rounds, the next round simply lists it.
   Unpacking is single-flight: one unpack at a time, and a file already
   unpacked is reused. Days are unpacked one after another.
2. **"Cold" means the day's `archive_parts` rows are cold**, never a date
   comparison. The volume check and the seeder call a variant that never
   unpacks: cold rows are treated as absent. The volume check marks an hour
   whose `host_1h` day is cold as done, unevaluated, with an info log.
3. **Seed gating:** packing waits while `seed_state` is not `done`. The seed
   plan only lists days that are not cold. A settings reset does not touch
   the seed (it only clears saved settings), so it never needs cold data.
4. **Verification** before the switch: the unpacked-back cold file must match
   the warm parts on `count(*)` and on an order-independent content hash
   (`bit_xor(hash(<whole row>))`), computed by DuckDB on both sides.
5. **Disk full / any unpack error:** the `*.tmp` is removed and the query
   fails with a clear error naming the day; nothing is cached.
6. **UI message** is a client-side check: period start earlier than
   `now - cold_after_days` (from health). It only shows while loading, so a
   fast cached answer simply never shows it. No server signal.
7. **Upgrade:** `archive_parts` gets `ALTER TABLE ... ADD COLUMN IF NOT
   EXISTS cold BOOLEAN DEFAULT false` (the existing additive-migration
   pattern in `schema.sql`); a cold row's `file` is the cold file path. A
   (table, day) can hold several cold files (late events archived after a
   day was packed are packed again as an extra cold file). Existing old days become cold one (table, day) per
   maintenance step, like archiving. `archive::startup` extends its orphan
   rule: unlisted `cold/` files and `*.tmp` are removed, `thaw/` is emptied.
8. **Retention vs. a pinned unpacked copy:** retention unlists the day at
   once (new queries no longer see it); the cold file and the unpacked copy
   are unlinked by the deferred-unlink pass only once no guard pins them.

## Left to the builder (Claude's calls, correct if wrong)

- The exact shape of the thaw manager API and of the cold row in
  `archive_parts` (one row per cold table-day is expected).
- zstd level 19 single-threaded; measure the ratio on a realistic test day and
  report it in the PR.
- Thaw disk space is bounded by the range asked; no separate cap.
