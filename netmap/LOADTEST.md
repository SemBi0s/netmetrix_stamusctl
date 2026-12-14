# Netmap load test (Task 19)

Date: 2026-12-10. Branch `feat/netmap`. Machine: WSL2, 16 vCPU, 15 GiB RAM, ext4 disk.
Server: `cargo build --release -p netmap-server` on the host, then the
`netmap:dev` image (distroless) for a confirmation subset. DuckDB defaults:
`memory_limit=512MB`, `threads=2`. Task 19b (graph edge cap, graph cache,
idle RSS) re-ran the 7-day set: see "Task 19b" below.

## Data

`tools/evegen` (release), `--flows-per-day 1000000 --hosts 2000`, homenet `10.0.0.0/8`,
scanner `10.0.19.100`, ending at the time of generation (the `live` dataset).

| Set | Command | Lines | JSON size | Ingest (`NETMAP_BACKFILL=true`) |
|---|---|---|---|---|
| 1 day | `--days 1 --seed 19 --start <now-24h>` | 2 146 640 | 1 269.6 MB | 59 s (36 k lines/s), peak RSS 353 MB |
| 7 days | `--days 7 --seed 7 --start <now-7d>` | 15 040 099 | 8 897.1 MB | 552 s (27 k lines/s), peak RSS **644 MiB** |
| replay | `--days 1 --flows-per-day 20000 --sensor capture-t19` appended | 54 112 | 27.4 MB | read at container start |

The 7-day store ran with `NETMAP_NETWORKS=10.0.0.0/24=Serveurs,10.0.4.0/22=Postes`
so that named groups (one folded beyond 300 hosts) are measured too.

## Method

- `measure.py` (scratchpad, not committed): 50 sequential requests per endpoint
  (CSV: 10), each with `from`/`to` recomputed like the web (`now-24h .. now`,
  millisecond RFC 3339, so mixed hour/minute reads), `dataset=live`. Time = full
  response read. p95 = 48th of 50 sorted values.
- Host pages: `10.0.0.1` (top talker of the 1-day set) and `10.0.19.100` (the scanner).
- Run A: 1-day store, code before the fixes, new connection per request.
- Run C: 7-day store, after the fixes, new connection per request.
- Run D: 7-day store, after the fixes, one keep-alive connection (as a browser).
- Container: `netmap:dev` rebuilt with the fixes, same 7-day data dir, keep-alive.

**Noise.** This WSL2 machine has slow phases. The same old-code bench binary
gave graph p95 199–225 ms in Task 7 and 625 ms today. Run D ran in a slower
phase than run C: `ports/kpis`, for example, went from 86 to 217 ms median.
**Connection-per-request spikes.** Runs A and C show isolated requests at
`+1 000 ms` (ports dst, alerts, neighbours). They came in bursts and never
reproduced in 2 100+ probe requests or with keep-alive (run D: none). A
constant +1.0 s points to a TCP SYN retransmit on loopback rather than the
server. Verdicts use run D, the keep-alive client.

## Results against targets (p95, ms)

24 h dashboards, target ≤ 300 ms:

| Endpoint | A (1 d, before fix) | C (7 d) | D (7 d, keep-alive) | Container | Verdict |
|---|---|---|---|---|---|
| `/graph?limit=300` | 507 | 453 | 554 | 472 | **MISS** |
| `/networks` | 227 | 250 | 366 | – | marginal (C pass, D over) |
| `/networks?group=Serveurs` (/24, named) | – | 217 | 339 | – | marginal |
| `/networks?group=Postes` (/22, folded) | – | 197 | 291 | – | pass |
| `/networks?group=10.0.0.0/24` (largest /24, 1-day set) | 516 | – | – | – | pass after fix (296, run B) |
| `/networks?group=internet` | 455 | 177 | 345 | – | marginal |
| `/paths?limit=20` | 200 | 186 | 305 | – | marginal |
| `/top-talkers?limit=10` | 52 | 60 | 84 | 85 | pass |
| `/search?q=10.0.1` | 24 | 31 | 32 | – | pass |
| `/search?q=mail` | 31 | 29 | 39 | – | pass |
| `/ports?by=dst&limit=50` | 180 | 1204 (spike) | 317 | – | marginal |
| `/ports?by=src&limit=50` | 200 | 154 | 262 | – | pass |
| `/protocols` | 197 | 175 | 254 | – | pass |
| `/ports/kpis` | 120 | 94 | 260 | – | pass |
| `/ports/heatmap?limit=12` | 131 | 103 | 232 | – | pass |
| `/ports/tcp/443/talkers` | 125 | 86 | 181 | – | pass |
| `/ports/tcp/445/talkers` | 101 | 64 | 100 | – | pass |
| `/datasets` | 22 | 17 | 13 | – | pass |

Run B (1-day store, after the fixes, new connection per request): graph 415,
networks 291, group 10.0.0.0/24 296, group internet 208, top-talkers 66.

Host page, target ≤ 500 ms (`10.0.0.1` / scanner `10.0.19.100`):

| Endpoint | A | C | D | Container (10.0.0.1) | Verdict |
|---|---|---|---|---|---|
| `/hosts/{ip}` | 190 / 1165 (spike) | 143 / 232 | 214 / 255 | 333 | pass |
| `…/timeline?step=auto` | 64 / 84 | 46 / 68 | 61 / 70 | 88 | pass |
| `…/peers?limit=50` | 149 / 108 | 104 / 166 | 188 / 164 | 210 | pass |
| `…/services` | 1085 (spike) / – | 96 / 191 | 129 / 181 | 208 | pass |
| `…/neighbours?limit=30` | 166 / 1098 (spike) | 338 / 1145 (spike) | 184 / 188 | 257 | pass |
| `…/names` | 152 / 112 | 369 / 130 | 198 / 207 | 250 | pass |
| `…/alerts` | 35 / 28 | 1040 (spike) / 48 | 42 / 64 | 48 | pass |
| `…/files` | 37 / 27 | 29 / 58 | 33 / 62 | 40 | pass |
| `…/flows` (first page) | 134 / 165 | 335 / 303 | 303 / 383 | 272 | pass |
| `…/flows?format=csv` full body (28–29 MB / 1.9 MB) | 1888 / 1207 | 1204 / 558 | 1785 / 477 | 1667 | full download over 500 |
| same, time to first byte (container, 5 runs) | – | – | – | 318–426 / 202–357 | pass |

7 days, target ≤ 1 000 ms (7 generated days, hour grain):

| Endpoint | Host binary | Container | Verdict |
|---|---|---|---|
| `/graph?limit=300` (3.4 MB, from `-7d`) | 1198 (median 1036) | 1766 (median 1508, 20 req.) | **MISS** |
| `/networks` 7 d | 606 | – | pass |
| `/top-talkers` 7 d | 104 | – | pass |

Ingest lag at a 1 000 lines/s burst (`evegen --rate 1000 --out -` appended to the
watched file, `/health` polled every second, first 10 s dropped), target ≤ 5 s p95.
These runs predate the final review's health ruling: they read what is now
`last_event_age_secs` (now − newest event read). Since then `ingest_lag_secs` is 0
while the collector is caught up at the end of the file, and the event age otherwise,
so it can only be lower than the figures below.

| Run | Samples | p50 | p95 | max |
|---|---|---|---|---|
| Host binary, 120 s | 110 | 0.27 s | 0.39 s | 0.56 s |
| Container, 90 s | 80 | 0.19 s | 0.40 s | 0.74 s |

Disk, target ≤ 10 % of the generator JSON (after `archive_next` ran to completion;
only today stays hot). Ratio = (DuckDB file or used blocks + Parquet) / JSON.
The JSON column is the eve file as measured with the store, so for 7 days it
includes the lines appended after the backfill (the 1 000 lines/s lag bursts
and the 27.4 MB replay): 8 976.9 MB, against 8 897.1 MB generated (Data table).

| Store | DuckDB file | DuckDB used blocks | Parquet | JSON | Ratio (file) | Ratio (used) |
|---|---|---|---|---|---|---|
| 1 day | 276.6 MB (1 055 blocks, 656 free) | 104.6 MB | 54.3 MB | 1 269.6 MB | **26.1 %** | 12.5 % |
| 7 days | 631.8 MB (2 410 blocks, 1 943 free) | 122.4 MB | 614.6 MB | 8 976.9 MB | **13.9 %** | 8.2 % |

The free blocks are the backfill high-water mark: every generated day was hot
before the maintenance loop archived it, and DuckDB reuses free blocks but never
shrinks the file. A live sensor keeps at most about one day hot, so its file
should settle near the 1-day high-water mark (~280 MB at 1 M flows/day). That
gives (280 + 615) / 8 977 ≈ 10 % over 7 days, falling as more days are
archived. Parquet alone is 6.9 % of the JSON (zstd).

Resources (`docker stats`, container on the 7-day store):

| State | CPU | Memory | Target |
|---|---|---|---|
| Idle 60 s after start, no query yet | 0.2 % | 147.3 MiB | < 150 MB idle: pass (barely) |
| Idle after the query runs | 0.3 % | 418–484 MiB | < 150 MB idle: **MISS** |
| 1 000 lines/s burst | median 46 %, max 112 % | 427–469 MiB | < 600 MB peak: pass |
| Host binary, 7-day backfill (15 M lines) | ~100 % (1 core) | peak 644 MiB | < 600 MB peak: **MISS** (backfill only) |

Task 19 attributed the idle RSS after queries to DuckDB's buffer cache
(blocks kept up to `memory_limit`). Task 19b found that most of it was glibc
keeping DuckDB's large freed buffers in its arenas: with a fixed 1 MiB mmap
threshold and `malloc_trim`, the same container idles at 223 MiB after use
(see "Task 19b" below).

## Task 19b: graph edge cap, graph cache, idle RSS

Same machine, a fresh 7-day set (same `evegen` command, `--seed 7`, ending at
generation time, same named networks), the `measure.py` keep-alive client of
run D. "Before" is the Task 19 binary (`c65bedc`) on this store in this
session (a slower phase than run D). Changes, in order:

1. `/graph` keeps at most `NETMAP_GRAPH_MAX_EDGES` edges (default 2 500): the
   heaviest by bytes (ties on `src`, `dst`), plus every edge touching a fold
   and the heaviest edge of every node. The answer carries `edges_total` and
   `edges_truncated`; the graph card shows "2 500 liens affichés sur 19 571
   (les plus volumineux)". Done in Rust after aggregation: a phase timing of the
   7-day graph gave SQL ~820 ms, Rust ~160 ms, so moving the cap into SQL
   could not reach 1 s, and the edge-level cap needs the whole aggregate.
2. `/graph` answers are cached in process, keyed by dataset, window rounded
   out to the grain the query reads (the query runs on that window),
   filters, clamped node limit and edge cap: whole minutes and 30 s up to
   2 days, whole hours and 5 min beyond (fix round, review I1; the first
   version used minutes and 30 s for every window). A dataset delete clears
   the cache, and a query started before the delete cannot put its answer
   back; concurrent misses on one key run one query. Chosen over a
   day-grain rollup: simpler, and evegen conversations barely compress from
   minute to hour grain, so a day grain would gain little.
3. Idle RSS: most of it was not DuckDB's buffer cache but glibc keeping the
   large freed query buffers in its arenas. The server now fixes the mmap
   threshold at 1 MiB at startup (`mallopt`) and calls `malloc_trim` after each
   maintenance tick. `memory_limit` stays 512MB: 256MB or 384MB did not lower
   the idle RSS further but made the 7-day `/networks` spill (container: 1.0 s
   to 1.9 s). It is now `NETMAP_DUCKDB_MEMORY_LIMIT` (`NETMAP_MEMORY_LIMIT`
   still works; the new name wins). Deployments through the nmxstamusctl
   template should keep using `netmap.memoryLimit`, which sets
   `NETMAP_MEMORY_LIMIT` and sizes the container cap (`memoryLimit` + 256m);
   the new name is for running the image outside the template, since adding
   it to a templated container would bypass the cap sizing (OOM risk).

Graph p95 / median / max in ms, burst client (50 back-to-back requests, so
nearly all hits; the max is the cache miss). This overstates what a browser
sees: see the paced run below.

| Graph | Before | Cap only (no cache) | Final, host | Final, container |
|---|---|---|---|---|
| 24 h, p95 | 685 | 357 | **24** | **15** |
| 24 h, median | 474 | 294 | 5 | 9 |
| 24 h, miss (max) | 773 | 363 | 229 | 242 |
| 24 h, body | 2 027 845 B | 305 853 B | 305 622 B | 305 435 B |
| 7 d, p95 | 1 407 (20 req.) | 1 117 (20 req.) | **12** | **35** |
| 7 d, median | 1 212 | 1 042 | 5 | 9 |
| 7 d, miss (max) | 1 407 | 1 117 | 873 | 945 |
| 7 d, body | 3 375 899 B | 311 351 B | 311 294 B | 311 294 B |

The 24 h answer kept 2 500 of 19 571–20 283 edges, among 302 nodes.

**Browser-paced run** (fix round, host binary, fresh 7-day store): one
`/graph?limit=300` every 30 s for 10 min after a cold first load, window
recomputed from "now" like the web (`paced.py`, scratchpad); a request under
200 ms counts as a hit.

| Window | Cold first load | Refresh hits | p95 of hits | Misses (ms) | p95 of all 21 |
|---|---|---|---|---|---|
| 7 days (hour key, 5 min TTL) | 1 034 | 19 / 20 | 26 | 1 006 (the 5-min expiry) | 1 006 |
| 24 h (minute key, 30 s TTL) | 399 | 11 / 20 | 192 | 272–641 | 530 |

So a 7-day graph left open is computed about once per 5 min, and its other
refreshes take ~10–30 ms; the first load and each refresh after an expiry
still take ~0.9–1.2 s (**known miss** against the 1 s target). The 24 h
graph hits about every other refresh (the minute key changes every second
tick) and its misses take 0.27–0.64 s here. Four identical concurrent cold
7-day requests all answered in ~1.0 s (one query).

No regression elsewhere (final host run, p95 ms): every 24 h dashboard and
port endpoint 4–194 (`/networks` 194, `ports dst` 172, `paths` 155); host
pages ≤ 151 (flows first page 118 / 151); full CSV body 564 (26 MB) / 171. Container: 24 h
dashboards 15–360 in a noisier phase (`ports dst` 360, `networks` 316 and
Serveurs 321, against 252/247/207 on the host minutes before), host pages
≤ 240. 7-day `/networks`: 1 047 on the host, 971 in the container (Task 19:
606, faster phase); 7-day `/top-talkers` 86 / 99.

Resident memory (host `ps` RSS, container `docker stats`):

| State | Before (512MB) | 256MB | 256MB, `MALLOC_ARENA_MAX=2` | Final (512MB, mmap 1 MiB + trim) |
|---|---|---|---|---|
| Host, idle after start | 120 MiB | 120 MiB | 120 MiB | 135 MiB |
| Host, idle 60 s after the full run | **389 MiB** | **399 MiB** | 266 MiB | **271 MiB** |
| Container, idle after start | 147 MiB (Task 19) | – | – | 96 MiB |
| Container, idle 70–130 s after the full run | 418–484 MiB (Task 19) | – | – | **223 MiB** |

`MALLOC_ARENA_MAX=2` saved as much but slowed `/networks` from ~250 to
400–490 ms in A/B runs; the fixed mmap threshold did not (268 ms in A/B).
The < 150 MB idle budget of spec §6 still holds only before the first
queries; after use it is ~220–270 MiB, below the 300 MiB of the Task 19b
ruling.

Backfill of the 7-day set (15.1 M lines, host binary, final code): 466 s,
peak RSS (`VmHWM`) **664 MiB** (Task 19: 644 MiB). Not redesigned (ruling).

Tests and gates (after the review fix round): `query_dashboards` 19, `api` 31,
`query_host` 17, `query_ports` 9, server lib 23, web unit 231; clippy
`-D warnings` native and wasm32 clean; fmt clean; web bundle 595 305 B gzip
(< 600 000). Playwright smoke (image pinned by digest in `e2e/run.sh`) on the
rebuilt `netmap:dev`: 9/9 passed; both fold nodes are labelled in
`graphe-light.png` / `graphe-dark.png`.

## Baseline alerts: ingest gate (Task 9b)

Date: 2026-12-12, same machine (WSL2, 16 vCPU, 15 GiB), ClearNDR stack
running, nothing building during the runs. Gate (alerts spec §6.2): ingest
within 5 % of the code before the feature.

**The generator changed (ruling R28).** Since `e388f88`, `evegen`'s normal
TCP flows carry the handshake (`pkts_toserver += 3`, `pkts_toclient += 2`),
as real Suricata flows do; before, ~86 % of them looked like failed
connections. Volumes, line counts and the RNG stream are unchanged, but
**numbers measured with an older `evegen` are not comparable** with the
ones below. Both sides here use the same new binary (HEAD's
`tools/evegen`, release).

**Binaries.** Before = `8b0552e` (the plan commit, the last one without
baseline code), built in a separate worktree and target with the same
`oui.csv`. After = `5670bac` (HEAD). Both `cargo build --release`.

**Method** (the Task 3 method, ruling R5): a template store is copied for
every run; the server starts with `eve.json` absent, then a fresh 1-day set
is hard-linked in place: a new inode, so it is read from the start as live
traffic (not a back-fill: the "after" build alerts). Time from the
collector's "tailing eve.json" log line to `/health` caught up on the new
set; lines/s = 2 146 640 / time. Runs alternate before/after (round 2 in
ABBA order). `NETMAP_HOMENET=10.0.0.0/8`, defaults otherwise.

- Template: `evegen --flows-per-day 1000000 --hosts 2000 --hours 73 --seed 18
  --start <now-97h>` (6 533 276 lines) back-filled by HEAD: 74 learned
  hours, so learning (72 h) is complete, seeding done, 52 620 keys.
- Ingested set: `--days 1 --seed 19 --start <now-24h>`, 2 146 640 lines,
  1 269.6 MB. The after runs raised about 800–1 300 `new_dst_port`, 53–83
  `new_protocol` and 0–1 `port_scan` (the Zipf tail of a set with another
  seed): the alerting path is exercised. The set was generated once, just
  before the runs, which took about 30 min: its first minutes were more
  than 24 h old in the later runs and only learned there.

(i) **Seeded and learned, alerting active**, template days already archived
(maintenance idle apart from archiving the new set's finished day):

| Round | Before (lines/s) | After (lines/s) | Δ means | Pairs |
|---|---|---|---|---|
| 1 (from the link) | 41 226 / 42 516 / 43 666 | 39 041 / 42 283 / 40 905 | −4.1 % | −5.3 / −0.5 / −6.3 % |
| 2 (from tail start) | 44 255 / 43 633 / 44 455 / 44 237 | 42 862 / 43 088 / 42 742 / 43 834 | **−2.3 %** | −3.1 / −1.2 / −3.9 / −0.9 % |

Round 1 timed from the hard link, which adds the collector's 0–2 s retry
wait for the missing file to each run (50 s runs: ±2 % of noise); round 2
times from the collector's own start of reading. **Pass** (within 5 %).
Peak RSS (`VmHWM`) 462–472 MiB before, 477–506 MiB after.

(ii) **Archive running concurrently** (ruling R17): the same template, built
with the archive folders read-only so that its 4 days stayed hot; on each
run the maintenance loop archives them (and the after build also evaluates
their 73 volume hours) while the new set is ingested.

| Round | Before (lines/s) | After (lines/s) | Δ means | Pairs |
|---|---|---|---|---|
| 1 (from the link) | 35 528 / 34 840 / 35 858 | 33 100 / 33 405 / 33 798 | −5.6 % | −6.8 / −4.1 / −5.7 % |
| 2 (from tail start) | 35 196 / 36 687 / 37 894 / 35 079 | 35 765 / 34 998 / 32 450 / 33 826 | **−5.4 %** | +1.6 / −4.6 / −14.4 / −3.6 % |

About −5 % (one outlier pair at −14 %). Task 3 measured about −14 % in
this case, with the old generator (not comparable). Just over the 5 % target; it only
applies while the maintenance loop has days to archive (day roll, or after
a back-fill). Peak RSS 575–601 MiB before, 593–614 MiB after.

**After the final review (2026-12-12).** The collector took the store lock on
every batch even with the baseline loaded and seeded, so it waited for an
archive COPY twice per batch. It no longer does (b71d2a5). Re-measured from
tail start with three binaries in rotated order, the template learned and
seeded, no volume hour evaluated inside the window, new data set (2 146 640
lines). Lines/s:

| Machine speed | Before (8b0552e) | Feature, with the lock (a1c424f) | Lock removed (781575f) |
|---|---|---|---|
| slower | 25 457 / 25 910 / 26 347 / 25 545 | 22 186 / 23 940 / 24 150 / 23 828 / 24 406 (−8.2 %) | 24 743 / 24 145 / 25 473 / 25 736 (**−3.1 %**) |
| faster | 37 150 / 35 764 | 33 452 (−8.2 %) | 36 913 (+1.3 %) |

Within the 5 % target. The machine's speed changed during the series (all
binaries went from about 85 s to 58 s a run), so means are compared only
within one speed; the faster row has too few runs to conclude on its own.
Every valid run is listed. One run of 781575f was void: the VM was suspended
during it. Peak RSS 521–553 MiB before, 532–568 MiB after. The absolute
numbers are not comparable with rounds 1 and 2.

(iii) **Upgrade seeding of 7 days under live input.** A 7-day store
(`--days 7 --seed 7`, 15 040 099 lines, 1 M flows/day) back-filled by the
**before** binary (no baseline tables), then restarted on a copy of it with
`evegen --rate 1000` appended to `eve.json` from 15 s before the start,
for 180 s; `/health` every second.

| Binary | Seeding | Lag after catch-up (`ingest_lag_secs`) | Event age p50 / p95 / max | Peak RSS |
|---|---|---|---|---|
| Before | – | 0 at all 178 samples | 0.23 / 0.35 / 0.63 s | 302 MiB |
| After (seeds on start) | 8 days in 9.1 s | 0 at all 175 samples (8 during seeding) | 0.22 / 0.37 / 0.80 s (during seeding 0.33 / 0.41 / 0.80) | 316 MiB |

Seed steps (read without the lock / lock held): 510/522, 653/258, 624/225,
625/527, 649/249, 628/259, 623/243 ms, and the **last day** (today, 3 h,
21 650 keys, where every moved `last_seen` is written) 147/104 ms; final
merge 141 ms. So the store lock is held at most 0.53 s per step here; the
"~1–2 s once on the last day" estimated in Task 5 did not show, because
the last planned day is the current, partial one. A last day holding a full
day of traffic (upgrade just before midnight) was not measured. The first
volume hour after seeding took 67 ms of lock. 17 alerts appeared after
seeding (keys of the live generator absent from the history).

**Idle RSS** (host `VmRSS`, 90 s after the live input stopped, 7-day store):
before 219 MiB; after, once seeded, **272 MiB** (+53 MiB: the collector's
in-memory baseline of 55 635 keys and the seeding's freed buffers). Below
the 300 MiB of the Task 19b ruling.

## Web bundle budget (baseline alerts)

The gzip budget of the `.wasm`, `.js` and `.css` files in
`crates/netmap-web/dist` is raised from 600 000 to 650 000 B (alerts
spec §9), then to **700 000 B** (ruling R30: the Paramètres page and the
host page's alerts card; CI step "Front-end size gate"). Measured with
`trunk build --release`, `gzip -9`, same machine:

| Build | Total gzip |
|---|---|
| Before the Alertes page (a9635df) | 592 362 B |
| With the Alertes page and the nav badge (Task 7, fix round 1) | 647 219 B |
| With the Paramètres page and the host alerts card (Task 8) | 685 819 B |
| Task 8 fix round 1 (u64 settings, shared labels) | 687 747 B |

## Benches (`#[ignore]`, release, `--test-threads=1`, slow machine phase)

| Bench | Result |
|---|---|
| `query_dashboards::graph_24h_realistic_under_300ms` | ok: graph p95 182–256, networks 254, group Postes 313–321 (over, not asserted), paths 238–260 |
| `query_dashboards::graph_24h_1m_flows_under_300ms` (worst case) | **FAILED**: graph p95 446–580. The old code failed too in the same minute: 625. |
| `query_host::host_page_24h_under_500ms` | ok: worst p95 252 (summary, worst case) |
| `query_ports::ports_24h_realistic_under_300ms` | ok: worst p95 165 |
| `query_ports::ports_24h_worst_case_bench` | ok (not asserted): ports dst 438, protocols 415 |

Same-machine A/B (old `dashboards.rs` at 10d2535 vs the fix, consecutive runs):
realistic graph p95 281 → 182, realistic drill-down 491 → 313, worst-case graph
625 → 580, worst-case drill-down 841 → 416.

## Fixes made

`fix(netmap): faster 24 h graph and networks drill-down`. Profiled with
`tests/loadtest_profile.rs` (DuckDB `query_tree` profile of a copy of the store):

1. Graph: conversation ends outside the top N are folded by the internal
   predicate after a `LEFT JOIN` on the top-N table. Before, every one of the
   611 k rollup rows was joined twice against all 25 932 hosts.
2. Graph: the dominant `app_proto` per (edge, proto, port) and the per-edge
   label sums are computed in one sorted pass in Rust. The second SQL
   `GROUP BY … arg_max` cost as much as the first, because almost every
   (edge, proto, port) has a single app.
3. `/networks?group=`: only the group's hosts and host edges are computed;
   `groups` and `edges` are empty. The web takes them from its overview call
   (`pages/networks.rs` uses the drill-down's `hosts`/`host_edges` only).

Graph SQL went from 232 to 118 ms and the /24 drill-down from 338 to 140 ms
(harness medians, 1-day store). The responses are unchanged: 302 nodes and
20 096 edges, byte-identical size.

## Remaining misses

Items 1–3 were the Task 19 misses; Task 19b reduced them (see above).

1. **24 h graph: uncached loads 0.23–0.64 s.** The edge cap took the answer
   from 2 MB to 0.3 MB and the query from ~0.5–0.7 s to ~0.3 s; the 30 s
   cache answers about every other 30 s refresh in ~10 ms. Over the 300 ms
   target on a miss in slow machine phases.
2. **7-day graph: cold load 0.9–1.2 s** (first load, and once per 5-min
   expiry). A browser keeping it open gets ~19 of 20 refreshes from the cache
   in 10–30 ms. Known miss against the 1 s target; the next step would be a
   day-grain conversation rollup (or recomputing the default 7-day graph
   ahead of expiry).
3. ~~Idle RSS after use ~420–480 MiB~~: 223 MiB (container), 271 MiB (host).
4. **Peak RSS 644–664 MiB during a 7-day backfill** (not in live operation:
   the burst peaks at 469 MiB). Reported, not redesigned.
5. **Disk 13.9 % right after a 7-day backfill**: the file keeps its high-water
   mark. About 10 % in live operation, by estimate (see above). Known, not in
   scope: a one-off `COPY FROM DATABASE` compaction after a backfill would fix
   it.
6. CSV export of the top host's full day (28 MB) takes 0.6–1.9 s to
   download. The first byte arrives in under 430 ms.

Endpoints marked marginal are under 300 ms in run C and 305–366 ms in run D,
the slower machine phase.

## Browser smoke tests

`e2e/` (`@playwright/test` 1.65.2, image
`mcr.microsoft.com/playwright:v1.65.2-noble`, digest
`sha256:d25b33f3d4d72b7cdc149823ebe8ced8df5d9cd2ceb543cfc92e1bfac071d2e5`):

```
docker run --rm -d --name netmap-t19 --user 1000:1000 -p 127.0.0.1:18080:8080 \
  -v <data7>:/data -v <eve7>:<eve7>:ro -e NETMAP_EVE_PATH=<eve7>/eve.json \
  -e NETMAP_NETWORKS=10.0.0.0/24=Serveurs,10.0.4.0/22=Postes netmap:dev
BASE_URL=http://127.0.0.1:18080 REPLAY=capture-t19 SHOTS=<ledger>/screenshots e2e/run.sh
```

9 tests passed (44 s): `/graphe`, `/reseaux`, `/chemins`, `/ports` and
`/hotes/<top ip>` each load with zero console errors, zero
`securitypolicyviolation` events and no API 4xx/5xx. On each page the
canvas/SVG has drawn content, the French `<h1>` is present, and
"Thème sombre" sets `data-theme="dark"`. Also checked: the named drill-down
(`g=Postes`), the dataset picker (Direct + `capture-t19`), the URL round-trip
on reload (`a=7d&proto=TCP&n=10`), and the host CSV link (200, `text/csv`).

Task 9b added `/alertes` (list, nav badge, a row opening the panel, Escape
closing it), the `/alertes/<id>` deep link, and `/parametres` (save a
value with `PUT`, then "Rétablir les valeurs par défaut", confirmed, with
`DELETE`), each with no console error, no CSP violation and no API 4xx/5xx.
The CI job seeds the alerts: 96 h of evegen traffic ending 6 h ago are
back-filled (learning completes, nothing alerts), then 6 h made with
`--behaviour-change-after 0` are appended. Run locally on the host binary
(same data and steps, port 18095): 13 tests passed (31 s). Default
screenshots now go to `e2e/screenshots/`: under `test-results/`, which
Playwright empties at start, every screenshot failed with ENOENT unless
`SHOTS` was set.
