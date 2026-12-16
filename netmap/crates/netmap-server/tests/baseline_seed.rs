//! Seeding the baseline from the stored live history (spec §6.5, rulings
//! R6, R12, R13, R18, R23). History is written as the collector writes it:
//! raw flows and rollups through `Store::write_batch`.

use std::sync::{Arc, Mutex, RwLock};

use chrono::{DateTime, Duration, DurationRound, SecondsFormat, Utc};
use duckdb::Connection;
use netmap_server::baseline::seed::{SeedProgress, prepare, progress, seed_step};
use netmap_server::baseline::state::{BaselineDelta, BaselineState};
use netmap_server::baseline::store::meta_get;
use netmap_server::baseline::volume::{HOUR_GRACE, evaluate_ready_hours};
use netmap_server::eve::{Event, FlowEv};
use netmap_server::net::{Networks, parse_ip};
use netmap_server::rollup::Aggregator;
use netmap_server::store::{Batch, Checkpoint, Store, StoreConfig};
use netmap_types::BaselineSettings;
use tempfile::TempDir;

const A: &str = "10.0.0.1";
const B: &str = "10.0.0.2";
const C: &str = "10.0.0.3";
const NEWCOMER: &str = "10.0.0.9";
const WEB: &str = "192.0.2.80";

fn ip(s: &str) -> u128 {
    parse_ip(s).unwrap()
}

fn nets() -> Arc<Networks> {
    Arc::new(Networks::parse("10.0.0.0/8", "").unwrap())
}

fn settings() -> BaselineSettings {
    netmap_server::baseline::settings::builtin()
}

fn hour(t: DateTime<Utc>) -> DateTime<Utc> {
    t.duration_trunc(Duration::hours(1)).unwrap()
}

/// Today, 00:00 UTC.
fn today() -> DateTime<Utc> {
    Utc::now().duration_trunc(Duration::days(1)).unwrap()
}

/// A TCP flow ending at `ts`: successful (5/4 packets) or a lone SYN.
fn flow(
    ds: &str,
    src: &str,
    dst: &str,
    port: u16,
    ok: bool,
    ts: DateTime<Utc>,
    bytes: u64,
) -> FlowEv {
    FlowEv {
        dataset: ds.into(),
        ts,
        ts_start: ts - Duration::seconds(2),
        ts_end: ts,
        src_ip: ip(src),
        dst_ip: ip(dst),
        flow_id: None,
        src_port: Some(51000),
        dst_port: Some(port),
        proto: "TCP".into(),
        app_proto: None,
        pkts_ts: if ok { 5 } else { 1 },
        pkts_tc: if ok { 4 } else { 0 },
        bytes_ts: bytes / 2,
        bytes_tc: bytes - bytes / 2,
        state: None,
        reason: None,
        alerted: false,
        community_id: None,
        src_mac: None,
        dst_mac: None,
    }
}

struct Rig {
    dir: TempDir,
    store: Mutex<Store>,
    offset: u64,
}

fn open_at(dir: &TempDir) -> Store {
    Store::open(&StoreConfig {
        data_dir: dir.path().join("data"),
        memory_limit: "256MB".into(),
        threads: 1,
    })
    .unwrap()
}

impl Rig {
    fn new() -> Rig {
        let dir = TempDir::new().unwrap();
        let store = Mutex::new(open_at(&dir));
        Rig {
            dir,
            store,
            offset: 0,
        }
    }

    /// Closes and reopens the store (a restart).
    fn reopen(&mut self) {
        let fresh = Store::open(&StoreConfig {
            data_dir: self.dir.path().join("x-unused"),
            memory_limit: "64MB".into(),
            threads: 1,
        })
        .unwrap();
        drop(std::mem::replace(&mut self.store, Mutex::new(fresh)));
        self.store = Mutex::new(open_at(&self.dir));
    }

    fn conn(&self) -> Connection {
        self.store.lock().unwrap().reader().unwrap()
    }

    /// One collector batch: raw rows and rollups, no baseline delta.
    fn write(&mut self, flows: Vec<FlowEv>) {
        let mut agg = Aggregator::new(nets());
        let events: Vec<Event> = flows.into_iter().map(Event::Flow).collect();
        for e in &events {
            agg.add(e);
        }
        self.offset += 1;
        let b = Batch {
            events,
            rollups: agg.drain(),
            checkpoint: Checkpoint {
                path: "eve.json".into(),
                inode: 1,
                offset: self.offset,
            },
            baseline: BaselineDelta::default(),
        };
        self.store.lock().unwrap().write_batch(&b).unwrap();
    }

    /// `days` whole UTC days of live history ending at midnight `end`:
    /// every hour, A → B:445 and A → WEB:443 (successful), B → C:22 with
    /// `1000 × (day index + 1)` bytes, one failed SYN A → C:3389.
    fn history(&mut self, end: DateTime<Utc>, days: i64) {
        let start = end - Duration::days(days);
        for d in 0..days {
            let mut flows = Vec::new();
            for h in 0..24 {
                let t = start + Duration::days(d) + Duration::hours(h) + Duration::minutes(30);
                flows.push(flow("live", A, B, 445, true, t, 10_000));
                flows.push(flow("live", A, WEB, 443, true, t, 20_000));
                flows.push(flow("live", B, C, 22, true, t, 1000 * (d as u64 + 1)));
                flows.push(flow("live", A, C, 3389, false, t, 60));
            }
            self.write(flows);
        }
    }

    fn step(&self, now: DateTime<Utc>) -> SeedProgress {
        seed_step(&self.store, &settings(), &nets(), now).unwrap()
    }

    /// Seeds to the end; returns the number of steps.
    fn seed(&self, now: DateTime<Utc>) -> u32 {
        prepare(&self.store, now).unwrap();
        let mut n = 0;
        loop {
            n += 1;
            assert!(n < 1000, "seeding does not end");
            if self.step(now) == SeedProgress::Done {
                return n;
            }
        }
    }

    fn sql(&self, q: &str) -> i64 {
        self.conn().query_row(q, [], |r| r.get(0)).unwrap()
    }

    fn rows(&self, q: &str) -> Vec<String> {
        let c = self.conn();
        let mut st = c.prepare(q).unwrap();
        st.query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    fn seen(&self, host: &str, kind: &str, key: &str) -> Option<String> {
        self.conn()
            .query_row(
                "SELECT origin FROM baseline_seen WHERE host = ?::UHUGEINT AND kind = ? AND key = ?",
                duckdb::params![ip(host).to_string(), kind, key],
                |r| r.get(0),
            )
            .ok()
    }

    fn learned_hours(&self) -> i64 {
        self.sql("SELECT count(*) FROM baseline_meta WHERE key LIKE 'learned_hour:%'")
    }

    fn alerts(&self) -> i64 {
        self.sql("SELECT count(*) FROM baseline_alerts")
            + self.sql("SELECT count(*) FROM baseline_alert_log")
    }

    fn profile_flows(&self, host: &str, key: &str, hod: u8) -> Vec<u64> {
        self.profile(host, key, hod).1
    }

    fn profile(&self, host: &str, key: &str, hod: u8) -> (Vec<u64>, Vec<u64>) {
        self.conn()
            .query_row(
                "SELECT bytes::VARCHAR[], flows::VARCHAR[]
                 FROM baseline_volume WHERE host = ?::UHUGEINT AND key = ? AND hour = ?",
                duckdb::params![ip(host).to_string(), key, hod],
                |r| {
                    let l = |v: duckdb::types::Value| match v {
                        duckdb::types::Value::List(xs) => xs
                            .into_iter()
                            .map(|x| match x {
                                duckdb::types::Value::Text(s) => s.parse().unwrap(),
                                o => panic!("{o:?}"),
                            })
                            .collect(),
                        o => panic!("{o:?}"),
                    };
                    Ok((l(r.get(0)?), l(r.get(1)?)))
                },
            )
            .or_else(|e| match e {
                duckdb::Error::QueryReturnedNoRows => Ok(Default::default()),
                e => Err(e),
            })
            .unwrap()
    }

    /// The collector's novelty state, loaded as the collector does.
    fn state(&self) -> BaselineState {
        let mut st =
            BaselineState::load(&self.conn(), Arc::new(RwLock::new(settings())), nets()).unwrap();
        st.set_alert_fold_every(Duration::zero());
        st
    }

    /// Feeds live flows through the collector's novelty path (one batch).
    fn observe(&mut self, flows: Vec<FlowEv>, now: DateTime<Utc>) {
        let mut st = self.state();
        let mut delta = BaselineDelta::default();
        for f in &flows {
            st.observe(f, now, false, &mut delta);
        }
        st.finish_batch(now, &mut delta);
        let mut agg = Aggregator::new(nets());
        let events: Vec<Event> = flows.into_iter().map(Event::Flow).collect();
        for e in &events {
            agg.add(e);
        }
        self.offset += 1;
        let b = Batch {
            events,
            rollups: agg.drain(),
            checkpoint: Checkpoint {
                path: "eve.json".into(),
                inode: 1,
                offset: self.offset,
            },
            baseline: delta,
        };
        self.store.lock().unwrap().write_batch(&b).unwrap();
    }

    fn alert_kinds(&self) -> Vec<String> {
        self.rows("SELECT kind || ':' || key FROM baseline_alerts ORDER BY kind, key")
    }
}

#[test]
fn seed_from_four_days_finishes_learning() {
    let now = Utc::now();
    let mut r = Rig::new();
    r.history(today(), 4);
    // Older days come from the Parquet archive, as on a real install.
    while r.store.lock().unwrap().archive_next(now).unwrap() {}
    r.seed(now);
    assert_eq!(
        meta_get(&r.conn(), "seed_state").unwrap().as_deref(),
        Some("done")
    );
    assert_eq!(r.learned_hours(), 96);
    assert_eq!(r.seen(A, "dst_port", "tcp/445").as_deref(), Some("learned"));
    assert_eq!(r.seen(B, "service", "tcp/445").as_deref(), Some("learned"));
    assert_eq!(r.seen(A, "internet_out", "").as_deref(), Some("learned"));
    assert_eq!(r.alerts(), 0);
    // Alerting starts right after: a known pair stays quiet, a new port alerts.
    r.observe(
        vec![
            flow("live", A, B, 445, true, now, 1000),
            flow("live", A, B, 8080, true, now, 1000),
        ],
        now,
    );
    assert_eq!(
        r.alert_kinds(),
        ["new_dst_port:tcp/8080", "new_service:tcp/8080"]
    );
}

#[test]
fn seed_from_one_day_continues_learning() {
    let now = Utc::now();
    let mut r = Rig::new();
    r.history(today(), 1);
    r.seed(now);
    assert_eq!(r.learned_hours(), 24);
    let st = r.state();
    assert!(st.seeded());
    assert_eq!(st.learned_hours(), 24);
    // Still learning (24 h of 72): a new port does not alert.
    r.observe(vec![flow("live", A, B, 8080, true, now, 1000)], now);
    assert_eq!(r.alerts(), 0);
    assert_eq!(
        r.seen(A, "dst_port", "tcp/8080").as_deref(),
        Some("learned")
    );
}

#[test]
fn seed_never_alerts() {
    let now = Utc::now();
    let mut r = Rig::new();
    r.history(today() - Duration::days(1), 5);
    // Yesterday: novelties everywhere, a huge spike, a scan.
    let t0 = today() - Duration::days(1);
    let mut flows = Vec::new();
    for h in 0..18 {
        let t = t0 + Duration::hours(h) + Duration::minutes(10);
        flows.push(flow("live", A, B, 445, true, t, 900_000_000));
        flows.push(flow("live", NEWCOMER, WEB, 8443, true, t, 1000));
        for p in 0..40 {
            flows.push(flow("live", C, B, 1000 + p, false, t, 60));
        }
    }
    r.write(flows);
    prepare(&r.store, now).unwrap();
    // Live observation while seeding runs learns but never alerts (R6).
    r.observe(vec![flow("live", A, B, 9999, true, now, 1000)], now);
    r.seed(now);
    assert_eq!(r.alerts(), 0);
    assert_eq!(r.seen(NEWCOMER, "host", "").as_deref(), Some("learned"));
    assert_eq!(
        r.seen(A, "dst_port", "tcp/9999").as_deref(),
        Some("learned")
    );
    // The volume evaluator finds every seeded hour done: whatever it
    // raises is at or after the seed boundary (yesterday 17:00).
    let until = t0 + Duration::hours(17);
    evaluate_ready_hours(&mut r.conn(), &settings(), now + HOUR_GRACE, now).unwrap();
    assert_eq!(
        r.sql(&format!(
            "SELECT count(*) FROM baseline_alerts WHERE first_ts < '{}'",
            until.to_rfc3339()
        )),
        0
    );
}

/// Every baseline table, as sorted text (to compare two stores).
fn dump(r: &Rig) -> Vec<String> {
    let mut out = r.rows(
        "SELECT host::VARCHAR || kind || key || first_seen::VARCHAR || last_seen::VARCHAR || origin
         FROM baseline_seen ORDER BY ALL",
    );
    out.extend(r.rows(
        "SELECT host::VARCHAR || key || hour::VARCHAR || bytes::VARCHAR || flows::VARCHAR
         FROM baseline_volume ORDER BY ALL",
    ));
    out.extend(r.rows("SELECT key || '=' || value FROM baseline_meta ORDER BY ALL"));
    out.extend(r.rows("SELECT hour::VARCHAR FROM baseline_hours_done ORDER BY ALL"));
    out
}

#[test]
fn seed_resumes_after_interrupt() {
    let now = Utc::now();
    let mut whole = Rig::new();
    whole.history(today(), 5);
    whole.seed(now);

    let mut cut = Rig::new();
    cut.history(today(), 5);
    prepare(&cut.store, now).unwrap();
    assert_eq!(
        cut.step(now),
        SeedProgress::Working {
            done_days: 1,
            total_days: 5
        }
    );
    cut.step(now);
    assert_eq!(progress(&cut.conn()).unwrap(), Some((2, 5)));
    // Restart: the plan and the progress are in the store.
    cut.reopen();
    assert_eq!(progress(&cut.conn()).unwrap(), Some((2, 5)));
    let steps = cut.seed(now);
    assert_eq!(steps, 4, "3 days left, then the final step");
    assert_eq!(dump(&cut), dump(&whole));
    assert!(!dump(&whole).is_empty());
}

#[test]
fn seed_ignores_replays() {
    let now = Utc::now();
    let mut r = Rig::new();
    let t = hour(now) - Duration::days(2);
    r.write(vec![
        flow("replay-x", A, B, 4444, true, t, 1000),
        flow("replay-x", C, WEB, 443, true, t, 1000),
    ]);
    // Only a replay: nothing to seed, done at once (R12).
    assert_eq!(prepare(&r.store, now).unwrap(), SeedProgress::Done);
    assert_eq!(
        meta_get(&r.conn(), "seed_state").unwrap().as_deref(),
        Some("done")
    );
    assert_eq!(r.sql("SELECT count(*) FROM baseline_seen"), 0);
    assert_eq!(r.learned_hours(), 0);

    // With live history too, the replay's keys stay out.
    let mut r = Rig::new();
    r.history(today(), 2);
    r.write(vec![flow("replay-x", A, B, 4444, true, t, 1000)]);
    r.seed(now);
    assert!(r.seen(A, "dst_port", "tcp/445").is_some());
    assert!(r.seen(A, "dst_port", "tcp/4444").is_none());
    assert_eq!(r.learned_hours(), 48);
}

#[test]
fn fresh_install_is_seeded_at_once() {
    let r = Rig::new();
    assert_eq!(prepare(&r.store, Utc::now()).unwrap(), SeedProgress::Done);
    assert_eq!(
        meta_get(&r.conn(), "seed_state").unwrap().as_deref(),
        Some("done")
    );
    assert_eq!(r.step(Utc::now()), SeedProgress::Done);
    assert_eq!(progress(&r.conn()).unwrap(), None);
}

#[test]
fn seed_skips_unsuccessful_flows_but_trusts_rollups() {
    let now = Utc::now();
    let mut r = Rig::new();
    r.history(today(), 3);
    // Raw flows of the oldest day are gone (retention): its rollups count
    // as successful, so the failed A → C:3389 is learned from that day only.
    let oldest = (hour(now) - Duration::days(3)).date_naive().to_string();
    r.conn()
        .execute("DELETE FROM flows WHERE day = ?::DATE", [&oldest])
        .unwrap();
    let mut r2 = Rig::new();
    r2.history(today(), 3);
    r.seed(now);
    r2.seed(now);
    assert_eq!(
        r.seen(A, "dst_port", "tcp/3389").as_deref(),
        Some("learned")
    );
    assert_eq!(r.seen(C, "service", "tcp/3389").as_deref(), Some("learned"));
    // All raw: unsuccessful flows create no key at all (R13).
    assert!(r2.seen(A, "dst_port", "tcp/3389").is_none());
    assert!(r2.seen(C, "service", "tcp/3389").is_none());
    assert_eq!(r2.seen(C, "service", "tcp/22").as_deref(), Some("learned"));
}

#[test]
fn seed_never_downgrades_an_origin() {
    let now = Utc::now();
    let mut r = Rig::new();
    r.history(today(), 2);
    let c = r.conn();
    let old = (now - Duration::days(30)).to_rfc3339_opts(SecondsFormat::Micros, true);
    for (host, kind, key, origin) in [
        (A, "dst_port", "tcp/445", "alerted"),
        (B, "service", "tcp/445", "accepted"),
    ] {
        c.execute(
            "INSERT INTO baseline_seen VALUES (?::UHUGEINT, ?, ?, ?::TIMESTAMPTZ, ?::TIMESTAMPTZ, ?)",
            duckdb::params![ip(host).to_string(), kind, key, old, old, origin],
        )
        .unwrap();
    }
    r.seed(now);
    assert_eq!(r.seen(A, "dst_port", "tcp/445").as_deref(), Some("alerted"));
    assert_eq!(r.seen(B, "service", "tcp/445").as_deref(), Some("accepted"));
    // Times still merged: first_seen kept, last_seen moved forward.
    let last: i64 = r.sql(&format!(
        "SELECT epoch(last_seen)::BIGINT FROM baseline_seen WHERE host = {} AND kind = 'dst_port' AND key = 'tcp/445'",
        ip(A)
    ));
    assert!(last > (now - Duration::days(1)).timestamp() - 3600);
}

#[test]
fn seeded_hours_are_done_and_done_hours_skipped() {
    let now = Utc::now();
    let mut r = Rig::new();
    r.history(today(), 3);
    // The evaluator already did one hour (learn-only, R23): not pushed again.
    let first = today() - Duration::days(3);
    let done = first + Duration::days(1) + Duration::hours(5);
    r.conn()
        .execute(
            "INSERT INTO baseline_hours_done VALUES (?::TIMESTAMPTZ)",
            [done.to_rfc3339()],
        )
        .unwrap();
    r.seed(now);
    // Every hour before the seed boundary (yesterday 23:00) is done (R18).
    let until = today() - Duration::hours(1);
    assert_eq!(
        r.sql(&format!(
            "SELECT count(*) FROM baseline_hours_done WHERE hour >= '{}' AND hour < '{}'",
            first.to_rfc3339(),
            until.to_rfc3339()
        )),
        (until - first).num_hours()
    );
    assert_eq!(
        r.sql(&format!(
            "SELECT count(*) FROM baseline_hours_done WHERE hour >= '{}'",
            until.to_rfc3339()
        )),
        0,
        "the boundary hour is the evaluator's"
    );
    // Three days at each hour of day, minus the hour done before, minus
    // the boundary hour (23:00).
    assert_eq!(r.profile_flows(B, "", 5), [2, 2]);
    assert_eq!(r.profile_flows(B, "", 6), [2, 2, 2]);
    assert_eq!(r.profile_flows(B, "", 23), [2, 2]);
    assert_eq!(r.profile(A, "", 6), (vec![30_060; 3], vec![3; 3]));
    // Served-port profiles, keyed as the evaluator keys them.
    assert_eq!(r.profile(C, "tcp/22", 6).0, [1000, 2000, 3000]);
    assert!(r.profile_flows(C, "tcp/3389", 6).is_empty());
    // External peers never get a profile.
    assert!(r.profile_flows(WEB, "", 6).is_empty());
}

#[test]
fn profiles_keep_the_newest_values_by_time() {
    // 20 days of history; then, while seeding runs, the evaluator pushes a
    // newer hour first. The profile must end up as the newest 14 by time.
    let now = Utc::now();
    let mut r = Rig::new();
    let end = today() - Duration::days(1);
    r.history(end, 20);
    assert_eq!(
        prepare(&r.store, now).unwrap(),
        SeedProgress::Working {
            done_days: 0,
            total_days: 20
        }
    );
    // Yesterday 12:00, after the seed boundary (the day before, 23:00):
    // 12 flows B → C:22.
    let fresh = end + Duration::hours(12);
    r.write(
        (0..12)
            .map(|_| flow("live", B, C, 22, true, fresh + Duration::minutes(5), 777))
            .collect(),
    );
    r.step(now);
    r.step(now);
    // The evaluator runs (learn-only) and leaves the seeded range alone.
    let n = evaluate_ready_hours(&mut r.conn(), &settings(), now + HOUR_GRACE, now).unwrap();
    assert_eq!(n, 2, "the boundary hour and the fresh one");
    let third_day = end - Duration::days(18);
    assert_eq!(
        r.sql(&format!(
            "SELECT count(*) FROM baseline_hours_done WHERE hour >= '{}' AND hour < '{}'",
            third_day.to_rfc3339(),
            (end - Duration::hours(1)).to_rfc3339()
        )),
        0
    );
    assert_eq!(r.profile_flows(C, "tcp/22", 12), [12]);
    r.seed(now);
    let (bytes, flows) = r.profile(C, "tcp/22", 12);
    assert_eq!(flows, [1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 12]);
    // The 13 newest seeded days, oldest first, then the evaluator's hour.
    let expect: Vec<u64> = (8..=20).map(|d| d * 1000).chain([12 * 777]).collect();
    assert_eq!(bytes, expect);
}

#[test]
fn seeded_hours_count_for_per_host_learning() {
    let now = Utc::now();
    let mut r = Rig::new();
    r.history(today(), 4);
    // NEWCOMER appears 10 h ago: still in its own learning window.
    let t = hour(now) - Duration::hours(10) + Duration::minutes(15);
    r.write(vec![flow("live", NEWCOMER, B, 445, true, t, 1000)]);
    r.seed(now);
    r.observe(
        vec![
            flow("live", NEWCOMER, B, 8081, true, now, 1000),
            flow("live", A, B, 8082, true, now, 1000),
        ],
        now,
    );
    let kinds = r.alert_kinds();
    assert!(
        kinds.contains(&"new_dst_port:tcp/8082".to_string()),
        "{kinds:?}"
    );
    assert!(
        !kinds.contains(&"new_dst_port:tcp/8081".to_string()),
        "{kinds:?}"
    );
}

#[test]
fn seed_boundary_never_lies_in_the_future() {
    // A sensor clock that was ahead left rollups in hours still to come:
    // the boundary is capped at the current hour, so the evaluator, not
    // the seeder, owns those hours (T5.2).
    let now = Utc::now();
    let mut r = Rig::new();
    r.history(today(), 2);
    r.write(vec![flow(
        "live",
        A,
        B,
        445,
        true,
        hour(now) + Duration::hours(3) + Duration::minutes(5),
        1000,
    )]);
    prepare(&r.store, now).unwrap();
    let until = netmap_server::baseline::seed::boundary(&r.conn())
        .unwrap()
        .unwrap();
    assert!(until <= hour(now), "boundary {until} after {}", hour(now));
    r.seed(now);
    assert_eq!(
        r.sql(&format!(
            "SELECT count(*) FROM baseline_hours_done WHERE hour > '{}'",
            hour(now).to_rfc3339()
        )),
        0
    );
}

/// A successful TCP flow logged server-first (Suricata picked it up
/// midstream): `server:sport -> client:cport`, the client's packets counted
/// as "to client".
fn reply_first(server: &str, sport: u16, client: &str, cport: u16, ts: DateTime<Utc>) -> FlowEv {
    FlowEv {
        src_port: Some(sport),
        pkts_ts: 26,
        pkts_tc: 41,
        ..flow("live", server, client, cport, true, ts, 5000)
    }
}

#[test]
fn seed_turns_replies_logged_first_around() {
    let now = Utc::now();
    let t = today() - Duration::days(1) + Duration::hours(3);
    // Raw flows, then rollups only (raw rows past retention).
    for raw in [true, false] {
        let mut r = Rig::new();
        r.history(today(), 2);
        r.write(vec![reply_first(WEB, 443, A, 37232, t)]);
        if !raw {
            r.conn().execute("DELETE FROM flows", []).unwrap();
        }
        r.seed(now);
        assert!(r.seen(A, "service", "tcp/37232").is_none(), "raw={raw}");
        assert!(r.seen(A, "internet_in", "").is_none(), "raw={raw}");
        assert!(r.seen(WEB, "service", "tcp/443").is_none(), "raw={raw}");
        assert_eq!(
            r.seen(A, "dst_port", "tcp/443").as_deref(),
            Some("learned"),
            "raw={raw}"
        );
    }
}

#[test]
fn live_reply_logged_first_does_not_alert() {
    let now = Utc::now();
    let mut r = Rig::new();
    r.history(today(), 4);
    r.seed(now);
    r.observe(vec![reply_first(WEB, 443, A, 37232, now)], now);
    assert_eq!(r.alert_kinds(), Vec::<String>::new());
}
