# Netmap load test (Task 19)

Date: 2026-12-10. Branch `feat/netmap`. Machine: WSL2, 16 vCPU, 15 GiB RAM, ext4 disk.
Server: `cargo build --release -p netmap-server` on the host, then the
`netmap:dev` image (distroless) for a confirmation subset. DuckDB defaults:
`memory_limit=512MB`, `threads=2`.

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
watched file, `/health` polled every second, first 10 s dropped), target ≤ 5 s p95:

| Run | Samples | p50 | p95 | max |
|---|---|---|---|---|
| Host binary, 120 s | 110 | 0.27 s | 0.39 s | 0.56 s |
| Container, 90 s | 80 | 0.19 s | 0.40 s | 0.74 s |

Disk, target ≤ 10 % of the generator JSON (after `archive_next` ran to completion;
only today stays hot):

| Store | DuckDB file | DuckDB used blocks | Parquet | JSON | Ratio (file) | Ratio (used) |
|---|---|---|---|---|---|---|
| 1 day | 276.6 MB (1 055 blocks, 656 free) | 104.6 MB | 54.3 MB | 1 269.6 MB | **26.5 %** | 12.5 % |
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

After queries, the DuckDB buffer manager keeps cached blocks up to
`memory_limit` (512 MB), so idle RSS stays high until the process restarts.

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

## Remaining misses (not fixed: each needs a design decision)

1. **24 h graph p95 415–554 ms** (median ~300–475 depending on the machine phase).
   On this data the hour rollups barely compress: conv_1h has ~27 k rows/h
   against 36 k in conv_1m, so a 24 h graph reads ~611 k rows. The answer
   holds 20 096 edges among 302 nodes (2 MB of JSON), which also draws as a
   hairball. Options:
   - (a) cap the edges, e.g. the top 2 000–3 000 by bytes plus the fold edges;
   - (b) a day-grain conversation rollup;
   - (c) a short-TTL response cache keyed on minute-truncated bounds.
2. **7-day graph p95 1.2 s (host binary), 1.8 s (container).** Hour grain over
   7 days is ~4.5 M rows; same options (a) and (b).
3. **Idle RSS after use ~420–480 MiB** (DuckDB buffer cache). Options: a lower
   default `memory_limit`, or `PRAGMA` cache trimming when idle.
4. **Peak RSS 644 MiB during a 7-day backfill** (not in live operation: the
   burst peaks at 469 MiB).
5. **Disk 13.9 % right after a 7-day backfill**: the file keeps its high-water
   mark. About 10 % in live operation, by estimate (see above). Option: a
   one-off `COPY FROM DATABASE` compaction after a backfill.
6. CSV export of the top host's full day (28 MB) takes 1.0–1.9 s to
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
