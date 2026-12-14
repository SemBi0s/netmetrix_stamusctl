# Netmap — baseline and anomaly alerts, Alertes and Paramètres pages

Status: design, 2026-12-10. Extends `2026-12-08-network-map-viewer-design.md` (the "main spec"); everything there still applies unless this document says otherwise.

## 1. Intent

Netmap shows who talks to whom. The user wants it to also **learn what is normal on the network over time and raise an alert, carrying the triggering event, when traffic leaves that normal**. Alerts are reviewed in a new Netmap page; the learning period and detection settings are changed in a new Settings page. The analyst's loop is: see an alert → look at the event and the host → mark it seen/handled, or accept it as normal so it never fires again.

## 2. Decisions taken with the user (binding)

1. Baseline **per host (all its traffic)** and **per port on a host**.
2. Always out of baseline, each one an alert: **never-seen port**, **never-seen IP**, **never-seen protocol**, **first Internet access**.
3. Volume anomalies alert on **both spikes and silence** (an active host or port going quiet).
4. Alerts appear in a **new Netmap page, "Alertes"**, which shows **only baseline alerts** (Suricata alerts stay on the host page and graph rings, as today).
5. Each alert has a **status** (nouvelle → vue → traitée) and can be **accepted as normal**, which adds it to the baseline.
6. **Replayed PCAP datasets never feed the baseline** and never produce baseline alerts: only the `live` dataset counts.
7. **No alert before the baseline has learned at least 72 h of traffic**; that minimum is **configurable in a new "Paramètres" page**.
8. Detection cadence (approach A, chosen by the user): novelties are detected **at ingest** (seconds); volume spikes and silences are checked **at the end of each hour** against that hour-of-day's profile.
9. **Upgrade of an install with history**: the baseline is **seeded from the stored live history** at first start (§6.5).
10. **Scans**: a port counts as a novelty only when the connection **succeeded** (the server sent data back); a scan shows up as **one "Balayage de ports" alert on the scanning host** (§6.2).
11. **Internet**: two kinds, **outbound first access** and **inbound first connection from the Internet**; unsuccessful inbound attempts do not count.

## 3. Approaches considered (cadence)

| | Novelties | Volume | Trade-off |
|---|---|---|---|
| **A (chosen)** | at ingest | each hour close, hour-of-day profile | new things are seen at once; stable volume checks; a spike is reported up to 1 h late |
| B | every 5 min | every 5 min vs. pro-rated hourly profile | faster spikes, clearly noisier (silence especially), more CPU |
| C | each hour | each hour | simplest; a first Internet access can wait 1 h |

Rejected outright: a separate container (goes against "one light container"); computing anomalies at page load (cannot keep statuses or acceptances).

## 4. Goals, non-goals, anti-goals

Goals: useful alerts on a small/medium network with few false positives after learning; each alert self-explanatory (what, which host, the event that triggered it, what was normal); one-click triage.

Non-goals (this version): notifications outside Netmap (mail, syslog, webhook); feeding alerts into Scirius/OpenSearch; per-user status; baseline for external hosts; weekday/weekend profiles (§6.3 leaves room for it); machine-learning models.

Anti-goals — the feature is a failure if:
- ingest slows down or lags (main spec target: lag < 5 s) because of detection;
- a fresh install floods the page (hundreds of alerts per day after learning on a normal network);
- a replay produces or changes anything in the baseline or alerts;
- an alert cannot be understood without opening another tool.

## 5. Definitions (my calls unless marked as the user's)

**Internal host**: an IP for which the existing `Networks::is_internal` is true (Suricata's home network, `NETMAP_HOMENET`) — the same rule the graph fold uses. Only internal hosts get a baseline and alerts. External IPs are only ever *keys* (peers). **IPv6 link-local addresses are ignored** entirely for the baseline. Host identity is the IP (DHCP churn is an accepted limitation of this version).

**Successful flow**: the handshake completed and the server sent something after it — TCP `pkts_toserver ≥ 3` and `pkts_toclient ≥ 2` (half-open and connect scans show one packet back); any other protocol: at least one packet back. Only successful flows can create port, protocol and inbound-Internet novelties.

**Internet**: any IP that is not internal and not private/loopback/link-local/multicast/broadcast.

Alert kinds (all per internal host H; the user's list, my precise definitions):

| Kind (`kind`) | Fires when | Key |
|---|---|---|
| `new_host` ("Nouvelle machine") — *never-seen IP* | H appears for the first time (off by default for IPv6, whose temporary addresses change daily) | — |
| `new_service` ("Nouveau port en écoute") — *never-seen port*, server side | H answers on (proto, port) for the first time (H is the flow's server/dst) | `tcp/445` |
| `new_dst_port` ("Nouveau port contacté") — *never-seen port*, client side | H opens a flow to a (proto, port) it never used as client | `udp/123`. One open alert per host, listing its new ports (user decision 2026-12-12); a new port makes a `vue` alert `nouvelle` again |
| `new_protocol` ("Nouveau protocole") — *never-seen protocol* | H uses an L7 `app_proto` (or, when none, an L4 protocol other than TCP/UDP, e.g. ICMP, GRE, ESP) it never used | `smb` |
| `first_internet_out` ("Premier accès Internet") | H opens a flow to an Internet peer for the first time | — |
| `first_internet_in` ("Première connexion depuis Internet") | an Internet peer opens a **successful** flow to H for the first time | — |
| `port_scan` ("Balayage de ports") | H attempts unsuccessful flows to ≥ `scan_min_ports` (default 25) distinct (peer, port) pairs within 5 min | — |
| `volume_spike` ("Pic de trafic") | hour bytes or flows of H — or of (H, a port H **serves**) — far above that hour-of-day's normal (§6.3) | `host` or `tcp/445` |
| `volume_silence` ("Silence inhabituel") | H — or (H, service port) — usually active at that hour, now 0 flows (§6.3) | same |

"Never-seen *IP*" means a new internal machine (my call). New external peers of a host are **not** alerted: every visited website would fire. Per-host *learning* still records them (cheap) so a later version can add "new peer" for servers if wanted.

Port keys use the flow's server port (the main spec's "service port": `dst_port`, or the kept low/named `src_port` rule already in the rollups). Ephemeral ports never become keys, and **destination ports in the dynamic range 49152–65535 are not keys** unless they are in the named-service list `kept_src_port` already uses. Per-port **volume** profiles exist only for ports a host **serves** (server side); client-side ports only get novelty (`new_dst_port`).

## 6. Engine

### 6.1 Learning periods (user: min 72 h, configurable; my call: global *and* per host)

- **Global learning**: from the first `live` event ever ingested until `min_learning_hours` (default 72) of live traffic have been seen. Counted as hours that contain ≥ 1 live flow, so a stopped sensor does not count. No alert of any kind before it ends. The page shows the progress ("Apprentissage : 41 h / 72 h").
- **Per-host learning**: a host first seen after global learning raises one `new_host` alert, then has its own learning window of the same length, during which its other novelties and volume checks are recorded but not alerted. Without this, a new laptop would raise a dozen alerts in its first minute.
- Changing `min_learning_hours` applies at once (both kinds of learning are recomputed from stored first-seen times). Lowering it never back-fills alerts for the past.

### 6.2 Novelty (at ingest)

- State: one table `baseline_seen(host, kind, key, first_seen, last_seen, origin)` where `origin` ∈ `learned | accepted`. Loaded into an in-memory hash set at start; kept in step by the collector's batch transaction (insert new keys in the same transaction as the batch, so a crash cannot lose or duplicate a novelty).
- The check runs on `live` flow events in the collector path, after parsing, before the batch commit: O(1) lookups per flow (host × kind × key). It must not measurably change ingest throughput (gate: backfill throughput and live lag within 5 % of today's numbers in LOADTEST.md).
- On a miss: record the key; if H and the network are past learning → raise or update an alert (§6.4) with the flow as evidence.
- Unsuccessful flows never create keys; they feed the scan detector instead: a small per-host sliding window (5 min) of distinct (peer, port) pairs attempted without success; crossing `scan_min_ports` raises/updates one `port_scan` alert for the scanning host, with evidence = counts of ports and targets and a sample of 10 (peer, port). The scanned hosts get nothing.
- **Event age rule**: novelties alert only for events less than **24 h old** at ingest; older events (backfill of rotated files, long catch-up after a restart) learn without alerting.

### 6.3 Volume (each hour close)

- Profile per (host) and per (host, service port): for each hour of day (0–23, UTC; the web shows local time), keep the last **14** hourly values of bytes and of flow counts, stored in `baseline_volume(host, key, hour, values[])`. 14 values ≈ two weeks of history; with 72 h there are 3, which is enough for a first rule and gets better with time. Room is left for a weekday dimension later.
- Runs from the maintenance loop when an hour closes (after the hour rollup is final, i.e. after the grace window the rollups already use). Reads `host_1h` / `conv_1h` for the `live` dataset only.
- **Spike** (my call, tunable): value > `spike_factor` (default 3) × max(the same-hour history, plus the neighbouring hours ±1 to smooth small histories) **and** value > `spike_floor` (defaults 50 MB and 500 flows; either metric can trigger). Needs ≥ 3 history values for that hour.
- **Silence** (my call, tunable): 0 flows this hour while **every** one of the last ≥ 3 same-hour values had ≥ `silence_min_flows` (default 20). Silence for a (host, port) needs the host itself to be active this hour (otherwise only the host-level silence fires).
- Volume checks also respect per-host learning.
- Driven by **event time**, not wall clock: an hour is evaluated once the collector has ingested past its end plus the rollup grace window; evaluated hours are recorded (`baseline_hours_done`) so a restart neither skips nor repeats one. Hours older than 24 h when they become evaluable are learned without alerting (same rule as §6.2).
- **Sensor outage**: an hour in which the whole `live` dataset has 0 flows (or the collector reported eve.json missing) is skipped — no silence alerts, and it does not enter the profiles. Also skipped (final review): an hour with live flows in fewer than 50 of its minutes while the same hour of the day before had them in at least 50. When more than 10 % of the regular hosts (at least 3) would be silent in the same hour, that hour raises no silence and stays out of the profiles.

### 6.4 Alerts

- Table `baseline_alerts(id, host, kind, key, status, first_ts, last_ts, count, evidence, expected, updated_at)`.
- **Grouping** (my call): at most one *open* alert (status ≠ `traitée`) per (host, kind, key). A repeat updates `last_ts`, `count` and adds to evidence (keep the first and the latest event, max 2). A repeat after `traitée` opens a new alert.
- **Evidence** = the triggering event: for novelties, the flow (timestamp, 5-tuple, proto, app_proto, bytes both ways, community_id, the peer's names if known); for volume, the hour, the observed value, the expected range ("habituellement 2–4 Mo entre 14 h et 15 h") and the top 3 peers of that hour.
- **Accept as normal**: for novelties, the key is marked `origin = accepted` in `baseline_seen` (it already exists from the miss) and the alert closes as `acceptée`; for volume, the hour's value is added to the profile history even though it was an outlier, and an optional one-off "raise the floor for this host/key" is **not** in this version. Statuses: `nouvelle`, `vue`, `traitée`, `acceptée` (terminal).
- Retention: alerts older than `alert_retention_days` (default 90) are deleted by the existing nightly retention; `baseline_seen` and profiles are not subject to flow retention (they are tiny) — a host unseen for `baseline_forget_days` (default 90) is forgotten (so it would be "new" again).
- Replays: the collector only feeds detection for dataset `live`; deleting a replay does not touch baseline tables.

### 6.5 Seeding from history (upgrade)

At first start of a version with this feature (empty baseline tables), a one-off job seeds the baseline from the stored **live** data only:
- `baseline_seen` from `hosts` and the hour/minute conversation rollups (hosts, served ports, contacted ports, app protos, Internet peers in/out). Successful-flow filtering is only possible where raw flows are still retained (30 days by default); older rollup rows count as successful (they are conversations that existed).
- Volume profiles from `host_1h` / `conv_1h` (last 14 values per hour of day).
- Global learning progress counts the live hours already stored; if it is ≥ `min_learning_hours`, alerting starts at once, otherwise learning continues from there.
- The job runs in the background at low priority, holds the writer only in short batches, shows "Initialisation de la ligne de base…" in the UI, and is resumable. No alert is raised for anything seen during seeding.

## 7. Settings (Paramètres)

Stored in a DuckDB table `settings(key, value, updated_at)`. Environment variables give the **defaults**; a value saved in the UI wins. A "Rétablir les valeurs par défaut" button removes the saved values.

| Setting | Default | Range |
|---|---|---|
| `min_learning_hours` — Durée minimale d'apprentissage | 72 | 24–720 |
| `spike_factor` — Sensibilité des pics (facteur) | 3 | 1.5–20 |
| `spike_floor_bytes` / `spike_floor_flows` | 50 MB / 500 | ≥ 0 |
| `silence_min_flows` | 20 | ≥ 1 |
| `scan_min_ports` | 25 | 5–10000 |
| per-kind enable switches (9 kinds) | all on, except `new_host` for IPv6 | — |
| `alert_retention_days` | 90 | 7–3650 |
| `baseline_forget_days` | 90 | 7–3650 |

The page also shows read-only facts: learning progress, number of hosts and keys in the baseline, current retention settings from env (flows, minutes, hours, replays) for reference. Only baseline settings are editable in this version.

## 8. API (under `/netmap/api`, same conventions as the main spec: French `{"error"}`, typed extractors, reader pool)

- `GET /alerts?status=&kind=&host=&from=&to=&cursor=&limit=` — newest first, keyset cursor like host flows.
- `GET /alerts/summary` — counts by status and by kind (for the page header and the nav badge), plus learning progress.
- `GET /alerts/{id}` — one alert with evidence.
- `PATCH /alerts/{id}` body `{"status":"vue"|"traitée"}`; `POST /alerts/{id}/accept`.
- `POST /alerts/bulk` body `{"ids":[…], "action":"vue"|"traitée"|"accept"}` (max 500 ids).
- `GET /settings`, `PUT /settings` (partial object; validated ranges; 400 with French message), `DELETE /settings` (back to defaults).
- Writes require `Content-Type: application/json` (keeps the existing CSRF defence: non-simple request → preflight → refused, as no CORS headers are sent). Writes go through a single writer path (the store's write connection), not the reader pool.
- Security note (accepted for this version, as for dataset delete): any logged-in ClearNDR user can change statuses and settings.

## 9. Web

- New nav entries: **Alertes** (with a badge = number of `nouvelle`) and **Paramètres** (right side of the top bar, gear icon). Routes `/alertes`, `/alertes/:id` (deep link opens the side panel), `/parametres`.
- **Alertes page**: learning banner while learning ("Apprentissage en cours : 41 h / 72 h — aucune alerte avant la fin"); KPI row (nouvelles, vues, traitées 7 j, acceptées 7 j); filters (status, kind, host search, time range from the existing range picker); table (time, kind badge, host with link to its page, key, count, status); multi-select + bulk actions; side panel with the evidence (§6.4), what was normal, and buttons "Marquer comme vue", "Traitée", "Accepter comme normal". Auto-refresh like other pages. The dataset picker does not apply (alerts are live-only): show it disabled with a tooltip.
- **Paramètres page**: the form of §7 with inline validation, Save / Reset, and the read-only facts.
- Host page: a small "Alertes de ligne de base" card listing that host's open alerts (links to the panel). Optional if the bundle budget is tight.
- Design system and wording as in the main spec (French, Aptos, nmx-ds components, light/dark).
- **Bundle budget raised from 600 000 to 650 000 B** gzip (my call; current 592 439 B). Leptos lazy route splitting is experimental, so not used.

## 10. Constraints (unchanged from the main spec unless noted)

One container, no OpenSearch, DuckDB, Rust/Leptos, `nice`/4-job build limits and no concurrent DuckDB builds on this machine, template changes only in the fork, French UI, CSP unchanged (no inline script added). Detection must stay inside the existing memory budget (§ main spec; the in-memory novelty set is expected < 20 MB for 1 000 hosts).

## 11. Testing

Pure functions (spike/silence rules, learning-window logic, grouping) with unit tests; collector integration tests with synthetic EVE (evegen extended with a "new behaviour after day 3" profile: new service, new host, Internet first access, night spike, silence); API tests for every route and validation; Playwright smoke extended to both pages (no console/CSP error); load-test re-run to prove the ingest gate in §6.2.

## 12. Left to the builder

Exact table schemas and indexes; in-memory structure for the novelty set; evidence JSON shape (must carry the fields in §6.4); how bulk actions are batched; table component details and empty states; evegen extension details; order of tasks.
