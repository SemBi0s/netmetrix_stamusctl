-- netmap DuckDB schema (spec §5.2, §5.3). Applied at every start: idempotent.
-- IPs are UHUGEINT (IPv4 mapped into ::ffff:0:0/96). `day` is the UTC date of
-- `ts_end` for flows and of `ts` otherwise; rollups use the bucket's day.
-- Every event-derived table has `dataset` first; `datasets` is keyed by id and
-- `ingest_state` by file path (one file may hold several datasets).
-- Column order matters: the store appends rows positionally.

CREATE TABLE IF NOT EXISTS flows (
    dataset      VARCHAR NOT NULL,
    day          DATE NOT NULL,
    ts_start     TIMESTAMPTZ NOT NULL,
    ts_end       TIMESTAMPTZ NOT NULL,
    src_ip       UHUGEINT NOT NULL,
    src_port     USMALLINT,
    dst_ip       UHUGEINT NOT NULL,
    dst_port     USMALLINT,
    proto        VARCHAR NOT NULL,
    app_proto    VARCHAR,
    pkts_ts      UBIGINT NOT NULL,
    pkts_tc      UBIGINT NOT NULL,
    bytes_ts     UBIGINT NOT NULL,
    bytes_tc     UBIGINT NOT NULL,
    state        VARCHAR,
    reason       VARCHAR,
    alerted      BOOLEAN NOT NULL,
    flow_id      UBIGINT,
    community_id VARCHAR
);

CREATE TABLE IF NOT EXISTS dns (
    dataset VARCHAR NOT NULL,
    day     DATE NOT NULL,
    ts      TIMESTAMPTZ NOT NULL,
    src_ip  UHUGEINT NOT NULL,
    dst_ip  UHUGEINT NOT NULL,
    flow_id UBIGINT,
    type    VARCHAR,
    rrname  VARCHAR NOT NULL,
    rrtype  VARCHAR,
    rcode   VARCHAR,
    answers VARCHAR[] NOT NULL
);

CREATE TABLE IF NOT EXISTS tls (
    dataset  VARCHAR NOT NULL,
    day      DATE NOT NULL,
    ts       TIMESTAMPTZ NOT NULL,
    src_ip   UHUGEINT NOT NULL,
    dst_ip   UHUGEINT NOT NULL,
    dst_port USMALLINT,
    flow_id  UBIGINT,
    sni      VARCHAR,
    version  VARCHAR,
    ja3      VARCHAR,
    ja3s     VARCHAR,
    ja4      VARCHAR,
    subject  VARCHAR,
    issuer   VARCHAR
);

CREATE TABLE IF NOT EXISTS http (
    dataset    VARCHAR NOT NULL,
    day        DATE NOT NULL,
    ts         TIMESTAMPTZ NOT NULL,
    src_ip     UHUGEINT NOT NULL,
    dst_ip     UHUGEINT NOT NULL,
    dst_port   USMALLINT,
    flow_id    UBIGINT,
    hostname   VARCHAR,
    method     VARCHAR,
    url        VARCHAR,
    status     USMALLINT,
    length     UBIGINT,
    user_agent VARCHAR
);

-- No `direction` column: Suricata's fileinfo has none; it is derived at query time.
CREATE TABLE IF NOT EXISTS files (
    dataset   VARCHAR NOT NULL,
    day       DATE NOT NULL,
    ts        TIMESTAMPTZ NOT NULL,
    src_ip    UHUGEINT NOT NULL,
    dst_ip    UHUGEINT NOT NULL,
    flow_id   UBIGINT,
    app_proto VARCHAR,
    filename  VARCHAR,
    size      UBIGINT,
    magic     VARCHAR,
    sha256    VARCHAR
);

CREATE TABLE IF NOT EXISTS alerts (
    dataset      VARCHAR NOT NULL,
    day          DATE NOT NULL,
    ts           TIMESTAMPTZ NOT NULL,
    src_ip       UHUGEINT NOT NULL,
    dst_ip       UHUGEINT NOT NULL,
    src_port     USMALLINT,
    dst_port     USMALLINT,
    proto        VARCHAR,
    flow_id      UBIGINT,
    signature_id UBIGINT NOT NULL,
    signature    VARCHAR NOT NULL,
    category     VARCHAR,
    severity     UTINYINT NOT NULL,
    action       VARCHAR
);

-- Rollups: delta rows appended each batch; queries SUM them.
-- src_port is NULL unless the flow's source port is well-known (<= 1023) or
-- named in service_label's table (query::kept_src_port): bounded cardinality.
CREATE TABLE IF NOT EXISTS conv_1m (
    dataset   VARCHAR NOT NULL,
    bucket    TIMESTAMPTZ NOT NULL,
    day       DATE NOT NULL,
    src_ip    UHUGEINT NOT NULL,
    dst_ip    UHUGEINT NOT NULL,
    proto     VARCHAR NOT NULL,
    src_port  USMALLINT,
    dst_port  USMALLINT,
    app_proto VARCHAR,
    bytes_ts  UBIGINT NOT NULL,
    bytes_tc  UBIGINT NOT NULL,
    pkts      UBIGINT NOT NULL,
    flows     UBIGINT NOT NULL
);

CREATE TABLE IF NOT EXISTS conv_1h (
    dataset   VARCHAR NOT NULL,
    bucket    TIMESTAMPTZ NOT NULL,
    day       DATE NOT NULL,
    src_ip    UHUGEINT NOT NULL,
    dst_ip    UHUGEINT NOT NULL,
    proto     VARCHAR NOT NULL,
    src_port  USMALLINT,
    dst_port  USMALLINT,
    app_proto VARCHAR,
    bytes_ts  UBIGINT NOT NULL,
    bytes_tc  UBIGINT NOT NULL,
    pkts      UBIGINT NOT NULL,
    flows     UBIGINT NOT NULL
);

CREATE TABLE IF NOT EXISTS host_1m (
    dataset   VARCHAR NOT NULL,
    bucket    TIMESTAMPTZ NOT NULL,
    day       DATE NOT NULL,
    ip        UHUGEINT NOT NULL,
    bytes_out UBIGINT NOT NULL,
    bytes_in  UBIGINT NOT NULL,
    flows_out UBIGINT NOT NULL,
    flows_in  UBIGINT NOT NULL
);

CREATE TABLE IF NOT EXISTS host_1h (
    dataset   VARCHAR NOT NULL,
    bucket    TIMESTAMPTZ NOT NULL,
    day       DATE NOT NULL,
    ip        UHUGEINT NOT NULL,
    bytes_out UBIGINT NOT NULL,
    bytes_in  UBIGINT NOT NULL,
    flows_out UBIGINT NOT NULL,
    flows_in  UBIGINT NOT NULL
);

CREATE TABLE IF NOT EXISTS hosts (
    dataset    VARCHAR NOT NULL,
    ip         UHUGEINT NOT NULL,
    first_seen TIMESTAMPTZ NOT NULL,
    last_seen  TIMESTAMPTZ NOT NULL,
    mac        VARCHAR,
    mac_vendor VARCHAR,
    internal   BOOLEAN NOT NULL,
    PRIMARY KEY (dataset, ip)
);

CREATE TABLE IF NOT EXISTS host_names (
    dataset    VARCHAR NOT NULL,
    ip         UHUGEINT NOT NULL,
    name       VARCHAR NOT NULL,
    source     VARCHAR NOT NULL,
    first_seen TIMESTAMPTZ NOT NULL,
    last_seen  TIMESTAMPTZ NOT NULL,
    count      UBIGINT NOT NULL,
    PRIMARY KEY (dataset, ip, name, source)
);

CREATE TABLE IF NOT EXISTS datasets (
    id          VARCHAR PRIMARY KEY,
    kind        VARCHAR NOT NULL,
    first_event TIMESTAMPTZ NOT NULL,
    last_event  TIMESTAMPTZ NOT NULL,
    imported_at TIMESTAMPTZ NOT NULL,
    flows       UBIGINT NOT NULL,
    events      UBIGINT NOT NULL,
    sealed_at   TIMESTAMPTZ
);

-- Parquet parts that count (spec §5.2): a part on disk but not listed here is
-- an unfinished export (its rows are still hot) and is deleted at open.
-- `file` is relative to the data dir; `dataset` is the original id.
CREATE TABLE IF NOT EXISTS archive_parts (
    table_name VARCHAR NOT NULL,
    dataset    VARCHAR NOT NULL,
    day        DATE NOT NULL,
    file       VARCHAR PRIMARY KEY,
    rows       UBIGINT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL
);
-- `cold`: `file` is a zstd-wrapped day (`cold/…/cold-<ms>.parquet.zst`,
-- see store/cold.rs), not a Parquet part; views and warm reads skip it.
ALTER TABLE archive_parts ADD COLUMN IF NOT EXISTS cold BOOLEAN DEFAULT false;

CREATE TABLE IF NOT EXISTS ingest_state (
    path       VARCHAR PRIMARY KEY,
    inode      UBIGINT NOT NULL,
    "offset"   UBIGINT NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL
);

-- Baseline alerts (spec §6-§7).
CREATE TABLE IF NOT EXISTS settings (
    key        TEXT PRIMARY KEY,
    value      TEXT,
    updated_at TIMESTAMPTZ
);

-- Host-level rows use kind 'host' and key ''.
CREATE TABLE IF NOT EXISTS baseline_seen (
    host       UHUGEINT,
    kind       TEXT,
    key        TEXT,
    first_seen TIMESTAMPTZ,
    last_seen  TIMESTAMPTZ,
    origin     TEXT,
    PRIMARY KEY (host, kind, key)
);

CREATE TABLE IF NOT EXISTS baseline_volume (
    host  UHUGEINT,
    key   TEXT,
    hour  UTINYINT,
    bytes UBIGINT[],
    flows UBIGINT[],
    PRIMARY KEY (host, key, hour)
);

CREATE SEQUENCE IF NOT EXISTS baseline_alert_id;

CREATE TABLE IF NOT EXISTS baseline_alerts (
    id         BIGINT PRIMARY KEY,
    host       UHUGEINT,
    kind       TEXT,
    key        TEXT,
    status     TEXT,
    first_ts   TIMESTAMPTZ,
    last_ts    TIMESTAMPTZ,
    count      UBIGINT,
    evidence   TEXT, -- JSON text: the duckdb json extension is not linked
    expected   TEXT,
    updated_at TIMESTAMPTZ
);
CREATE INDEX IF NOT EXISTS baseline_alerts_status_last ON baseline_alerts (status, last_ts);
CREATE INDEX IF NOT EXISTS baseline_alerts_host ON baseline_alerts (host);

CREATE TABLE IF NOT EXISTS baseline_hours_done (
    hour TIMESTAMPTZ PRIMARY KEY
);

-- Alert occurrences written with each batch (one appender, cheap), folded
-- into baseline_alerts in one set-based pass at most every 30 s.
CREATE TABLE IF NOT EXISTS baseline_alert_log (
    host           UHUGEINT,
    kind           TEXT,
    key            TEXT,
    seen_kind      TEXT, -- baseline_seen.kind of a novelty, NULL otherwise
    first_at       TIMESTAMPTZ,
    last_at        TIMESTAMPTZ,
    count          UBIGINT,
    first_evidence TEXT,
    evidence       TEXT,
    may_open       BOOLEAN,
    expected       TEXT  -- volume alerts: what was normal, in words
);
-- Logs created before `expected` existed (development stores).
ALTER TABLE baseline_alert_log ADD COLUMN IF NOT EXISTS expected TEXT;

-- Wall-clock intervals during which eve.json was missing (end NULL: still
-- missing). Volume hours overlapping one are outage hours (ruling R22).
CREATE TABLE IF NOT EXISTS baseline_eve_missing (
    start_ts TIMESTAMPTZ PRIMARY KEY,
    end_ts   TIMESTAMPTZ
);

-- Accepted volume alerts: until `until` (event time, exclusive), every hour
-- of (host, key) enters the history and raises nothing (ruling R21).
CREATE TABLE IF NOT EXISTS baseline_rebaseline (
    host  UHUGEINT,
    key   TEXT,
    until TIMESTAMPTZ,
    PRIMARY KEY (host, key)
);

-- Learning hours, seed progress.
CREATE TABLE IF NOT EXISTS baseline_meta (
    key   TEXT PRIMARY KEY,
    value TEXT
);

-- Profiles built by the history seeder (spec §6.5), same shape as
-- baseline_volume; merged into it (before newer values) when seeding ends.
CREATE TABLE IF NOT EXISTS baseline_seed_volume (
    host  UHUGEINT,
    key   TEXT,
    hour  UTINYINT,
    bytes UBIGINT[],
    flows UBIGINT[]
);
