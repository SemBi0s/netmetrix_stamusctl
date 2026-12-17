//! Hourly volume evaluation (spec §6.3), accepting a volume alert (§6.4) and
//! the baseline retention / forgetting (§6.4, §7). Rollup rows are written
//! straight into `host_1h` / `conv_1h`, as the collector's batches would.

use chrono::{DateTime, Duration, SecondsFormat, Utc};
use duckdb::Connection;
use netmap_server::baseline::store::meta_set;
use netmap_server::baseline::volume::{
    HOUR_GRACE, HourStep, Retries, accept_value, baseline_retention, evaluate_ready_hours,
    evaluate_step,
};
use netmap_server::net::parse_ip;
use netmap_server::store::{Store, StoreConfig};
use netmap_types::BaselineSettings;
use serde_json::Value;
use tempfile::TempDir;

const A: &str = "10.0.0.1";
const B: &str = "10.0.0.2";
const C: &str = "10.0.0.3";
/// Not internal: never gets a profile.
const EXT: &str = "192.0.2.10";
const MB: u64 = 1_000_000;

fn ip(s: &str) -> u128 {
    parse_ip(s).unwrap()
}

fn t(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s).unwrap().into()
}

/// Day `d` (1-based) of the test month at `hour`:00 UTC.
fn at(d: u32, hour: u32) -> DateTime<Utc> {
    t(&format!("2026-11-{d:02}T{hour:02}:00:00Z"))
}

fn rfc(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Micros, true)
}

fn open(dir: &TempDir) -> Store {
    Store::open(&StoreConfig {
        data_dir: dir.path().join("data"),
        memory_limit: "256MB".into(),
        threads: 1,
    })
    .unwrap()
}

fn settings() -> BaselineSettings {
    netmap_server::baseline::settings::builtin()
}

struct Rig {
    dir: TempDir,
    store: Store,
}

/// A seeded store past global learning (72 learned hours ending ten days
/// before day 1), hosts A, B and C known for 30 days, A serving tcp/445.
fn rig() -> Rig {
    rig_with(true, 72)
}

fn rig_with(seeded: bool, learned_hours: i64) -> Rig {
    let dir = TempDir::new().unwrap();
    let store = open(&dir);
    let c = store.reader().unwrap();
    if seeded {
        meta_set(&c, "seed_state", "done").unwrap();
    }
    let first = at(1, 0) - Duration::days(10);
    for h in 0..learned_hours {
        let t = (first + Duration::hours(h)).format("%Y-%m-%dT%H:00:00Z");
        meta_set(&c, &format!("learned_hour:{t}"), "1").unwrap();
    }
    for h in [A, B, C] {
        know(&c, h, "host", "", at(1, 0) - Duration::days(30));
    }
    know(&c, A, "service", "tcp/445", at(1, 0) - Duration::days(30));
    Rig { dir, store }
}

fn know(c: &Connection, host: &str, kind: &str, key: &str, t: DateTime<Utc>) {
    c.execute(
        "INSERT INTO baseline_seen VALUES (?::UHUGEINT, ?, ?, ?::TIMESTAMPTZ, ?::TIMESTAMPTZ, 'learned')",
        duckdb::params![ip(host).to_string(), kind, key, rfc(t), rfc(t)],
    )
    .unwrap();
}

#[derive(Debug, Clone, PartialEq)]
struct Alert {
    id: i64,
    host: u128,
    kind: String,
    key: String,
    status: String,
    count: u64,
    evidence: Vec<Value>,
    expected: Option<String>,
}

impl Rig {
    fn conn(&self) -> Connection {
        self.store.reader().unwrap()
    }

    /// `flows` flows of `bytes` bytes in total from `src` to `dst:port`
    /// (TCP) in hour `h`: one `conv_1h` row and the two `host_1h` rows.
    fn traffic(&self, h: DateTime<Utc>, src: &str, dst: &str, port: u16, flows: u64, bytes: u64) {
        let c = self.conn();
        let day = h.date_naive().to_string();
        c.execute(
            "INSERT INTO conv_1h VALUES ('live', ?::TIMESTAMPTZ, ?::DATE, ?::UHUGEINT, ?::UHUGEINT,
               'TCP', NULL, ?, NULL, ?, 0, ?, ?)",
            duckdb::params![
                rfc(h),
                day,
                ip(src).to_string(),
                ip(dst).to_string(),
                port,
                bytes,
                flows * 4,
                flows
            ],
        )
        .unwrap();
        c.execute(
            "INSERT INTO host_1h VALUES ('live', ?::TIMESTAMPTZ, ?::DATE, ?::UHUGEINT, ?, 0, ?, 0)",
            duckdb::params![rfc(h), day, ip(src).to_string(), bytes, flows],
        )
        .unwrap();
        c.execute(
            "INSERT INTO host_1h VALUES ('live', ?::TIMESTAMPTZ, ?::DATE, ?::UHUGEINT, 0, ?, 0, ?)",
            duckdb::params![rfc(h), day, ip(dst).to_string(), bytes, flows],
        )
        .unwrap();
    }

    /// `host_1m` rows of `host` for minutes `0..n` of hour `h` (the minute
    /// coverage the outage gate reads; without any row the hour counts as
    /// covered).
    fn minutes(&self, h: DateTime<Utc>, host: &str, n: i64) {
        let c = self.conn();
        let day = h.date_naive().to_string();
        for m in 0..n {
            c.execute(
                "INSERT INTO host_1m VALUES ('live', ?::TIMESTAMPTZ, ?::DATE, ?::UHUGEINT, 100, 100, 1, 1)",
                duckdb::params![rfc(h + Duration::minutes(m)), day, ip(host).to_string()],
            )
            .unwrap();
        }
    }

    /// Evaluates everything ready, the collector caught up to `through`.
    fn eval(&self, s: &BaselineSettings, through: DateTime<Utc>, now: DateTime<Utc>) -> usize {
        evaluate_ready_hours(&mut self.conn(), s, through, now).unwrap()
    }

    /// Caught up and wall clock both well past `h`'s hour.
    fn eval_after(&self, h: DateTime<Utc>) -> usize {
        let t = h + Duration::minutes(90);
        self.eval(&settings(), t, t)
    }

    fn alerts(&self) -> Vec<Alert> {
        let c = self.conn();
        let mut st = c
            .prepare(
                "SELECT id, host, kind, key, status, count, evidence, expected
                 FROM baseline_alerts ORDER BY id",
            )
            .unwrap();
        st.query_map([], |r| {
            let ev: String = r.get(6)?;
            Ok(Alert {
                id: r.get(0)?,
                host: r.get(1)?,
                kind: r.get(2)?,
                key: r.get(3)?,
                status: r.get(4)?,
                count: r.get(5)?,
                evidence: serde_json::from_str::<Vec<Value>>(&ev)
                    .unwrap_or_else(|e| panic!("evidence {ev:?}: {e}")),
                expected: r.get(7)?,
            })
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
    }

    /// `(bytes, flows)` history of (host, key) at hour of day `hour`.
    fn profile(&self, host: &str, key: &str, hour: u8) -> Option<(Vec<u64>, Vec<u64>)> {
        let c = self.conn();
        let r = c.query_row(
            "SELECT bytes::VARCHAR, flows::VARCHAR FROM baseline_volume WHERE host = ?::UHUGEINT AND key = ? AND hour = ?",
            duckdb::params![ip(host).to_string(), key, hour],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        );
        let parse = |s: String| -> Vec<u64> {
            s.trim_matches(|c| c == '[' || c == ']')
                .split(',')
                .map(str::trim)
                .filter(|x| !x.is_empty())
                .map(|x| x.parse().unwrap())
                .collect()
        };
        match r {
            Ok((b, f)) => Some((parse(b), parse(f))),
            Err(duckdb::Error::QueryReturnedNoRows) => None,
            Err(e) => panic!("{e}"),
        }
    }

    fn sql(&self, q: &str) -> i64 {
        self.conn().query_row(q, [], |r| r.get(0)).unwrap()
    }
}

/// Days 1–3 at `hour`: A serves 445 to an external client.
fn regular(r: &Rig, hour: u32, flows: u64, bytes: u64) {
    for d in 1..=3 {
        r.traffic(at(d, hour), EXT, A, 445, flows, bytes);
    }
}

#[test]
fn spike_after_three_days_of_history() {
    let r = rig();
    regular(&r, 14, 100, 10 * MB);
    r.traffic(at(4, 14), EXT, A, 445, 2000, 200 * MB);
    assert_eq!(r.eval_after(at(4, 14)), 4);

    let alerts = r.alerts();
    let mut keys: Vec<(&str, &str)> = alerts
        .iter()
        .map(|a| (a.kind.as_str(), a.key.as_str()))
        .collect();
    keys.sort();
    assert_eq!(keys, [("volume_spike", ""), ("volume_spike", "tcp/445")]);
    for a in &alerts {
        assert_eq!(a.host, ip(A));
        assert_eq!(a.status, "nouvelle");
        assert_eq!(a.count, 1);
        assert_eq!(a.evidence.len(), 1);
        let ev = &a.evidence[0];
        assert_eq!(ev["hour"], "2026-11-04T14:00:00Z");
        assert_eq!(ev["observed_bytes"], 200 * MB);
        assert_eq!(ev["observed_flows"], 2000);
        assert!(ev["expected"].as_str().unwrap().contains("Mo"), "{ev}");
        let peers = ev["top_peers"].as_array().unwrap();
        assert_eq!(peers, &[Value::from(EXT)]);
        // The range only: the web localises the hour from the evidence.
        let expected = a.expected.as_deref().unwrap();
        assert_eq!(expected, ev["expected"].as_str().unwrap());
        assert!(
            !expected.contains("UTC") && !expected.contains(" h "),
            "{expected}"
        );
    }
    // Days 1–3 (no history yet, and older than 24 h) never alerted.
    assert_eq!(alerts.len(), 2);
    // B never talked: no profile.
    assert!(r.profile(B, "", 14).is_none());
    // EXT is not internal: no profile at all.
    assert!(r.profile(EXT, "", 14).is_none());
}

#[test]
fn night_spike_detected_while_daytime_peak_is_not() {
    let r = rig();
    for d in 1..=3 {
        r.traffic(at(d, 3), A, EXT, 443, 10, MB);
        r.traffic(at(d, 14), A, EXT, 443, 1000, 100 * MB);
    }
    // The daytime peak is 1.5× the usual daytime; the night is 60× its own.
    r.traffic(at(4, 3), A, EXT, 443, 600, 60 * MB);
    r.traffic(at(4, 14), A, EXT, 443, 1500, 150 * MB);
    r.eval_after(at(4, 14));

    let alerts = r.alerts();
    assert_eq!(alerts.len(), 1, "{alerts:?}");
    assert_eq!(alerts[0].kind, "volume_spike");
    assert_eq!(alerts[0].key, "");
    assert_eq!(alerts[0].evidence[0]["hour"], "2026-11-04T03:00:00Z");
}

#[test]
fn silence_of_regular_host() {
    let r = rig();
    regular(&r, 10, 50, MB);
    // Day 4: the network is active (C talks), A is silent.
    r.traffic(at(4, 10), C, EXT, 443, 30, MB);
    r.eval_after(at(4, 10));

    let alerts = r.alerts();
    assert_eq!(alerts.len(), 1, "{alerts:?}");
    let a = &alerts[0];
    assert_eq!(
        (a.host, a.kind.as_str(), a.key.as_str()),
        (ip(A), "volume_silence", "")
    );
    assert_eq!(a.evidence[0]["observed_flows"], 0);
    assert!(a.evidence[0]["top_peers"].as_array().unwrap().is_empty());
    assert!(a.expected.as_deref().unwrap().contains("flux"));
}

#[test]
fn port_silence_needs_host_active() {
    let r = rig();
    regular(&r, 10, 50, MB);
    // Day 4: A is active (outbound), but nobody uses its 445.
    r.traffic(at(4, 10), A, EXT, 443, 60, MB);
    r.eval_after(at(4, 10));

    let alerts = r.alerts();
    assert_eq!(alerts.len(), 1, "{alerts:?}");
    let a = &alerts[0];
    assert_eq!(
        (a.host, a.kind.as_str(), a.key.as_str()),
        (ip(A), "volume_silence", "tcp/445")
    );

    // When the host itself is silent, only the host-level silence fires.
    let r = rig();
    regular(&r, 10, 50, MB);
    r.traffic(at(4, 10), C, EXT, 443, 30, MB);
    r.eval_after(at(4, 10));
    let keys: Vec<String> = r
        .alerts()
        .into_iter()
        .filter(|a| a.host == ip(A))
        .map(|a| a.key)
        .collect();
    assert_eq!(keys, [""]);
}

#[test]
fn outage_hour_skipped_no_silence() {
    let r = rig();
    regular(&r, 10, 50, MB);
    // Day 4 10:00: no live flow at all (sensor down); 11:00 is back.
    r.traffic(at(4, 11), C, EXT, 443, 30, MB);
    r.eval_after(at(4, 11));

    assert!(r.alerts().is_empty(), "{:?}", r.alerts());
    // The outage hour is done and did not enter the profile.
    assert_eq!(r.profile(A, "", 10).unwrap().1, [50, 50, 50]);
    assert_eq!(
        r.sql("SELECT count(*) FROM baseline_hours_done WHERE hour = '2026-11-04T10:00:00Z'::TIMESTAMPTZ"),
        1
    );
}

#[test]
fn hour_evaluated_once_across_restart() {
    let r = rig();
    regular(&r, 10, 50, MB);
    let n = r.eval_after(at(3, 10));
    assert_eq!(n, 3);
    let Rig { dir, store } = r;
    drop(store);
    // Restart: a new store on the same files.
    let r = Rig {
        store: open(&dir),
        dir,
    };
    assert_eq!(r.eval_after(at(3, 10)), 0);
    assert_eq!(r.profile(A, "", 10).unwrap().1, [50, 50, 50]);
}

#[test]
fn hour_not_evaluated_before_collector_caught_up() {
    let r = rig();
    r.traffic(at(4, 10), A, EXT, 443, 30, MB);
    let s = settings();
    let now = at(4, 12);
    // Caught up only to the end of the hour, inside the rollup grace.
    let through = at(4, 11) + HOUR_GRACE - Duration::seconds(1);
    assert_eq!(r.eval(&s, through, now), 0);
    assert!(r.profile(A, "", 10).is_none());
    assert_eq!(r.eval(&s, at(4, 11) + HOUR_GRACE, now), 1);
    assert_eq!(r.profile(A, "", 10).unwrap().1, [30]);
}

#[test]
fn future_hour_not_evaluated() {
    // Review Focus 2: a sensor clock ahead of ours moves `caught_up_through`
    // past an hour that has not ended on the wall clock yet.
    let r = rig();
    r.traffic(at(4, 10), A, EXT, 443, 30, MB);
    let s = settings();
    assert_eq!(r.eval(&s, at(4, 13), at(4, 10) + Duration::minutes(50)), 0);
    assert!(r.profile(A, "", 10).is_none());
    assert_eq!(r.eval(&s, at(4, 13), at(4, 11)), 1);
}

#[test]
fn hour_older_than_24h_learns_only() {
    let r = rig();
    regular(&r, 14, 100, 10 * MB);
    r.traffic(at(4, 14), EXT, A, 445, 2000, 200 * MB);
    // Evaluable only two days later (collector was down).
    let later = at(6, 15);
    r.eval(&settings(), later, later);
    assert!(r.alerts().is_empty());
    // Learned: the outlier enters the profile.
    assert_eq!(r.profile(A, "", 14).unwrap().1, [100, 100, 100, 2000]);
}

#[test]
fn no_volume_alert_during_learning_or_before_seeding() {
    for (seeded, learned) in [(true, 40), (false, 72)] {
        let r = rig_with(seeded, learned);
        regular(&r, 14, 100, 10 * MB);
        r.traffic(at(4, 14), EXT, A, 445, 2000, 200 * MB);
        r.eval_after(at(4, 14));
        assert!(r.alerts().is_empty(), "seeded {seeded}, learned {learned}");
        assert_eq!(r.profile(A, "", 14).unwrap().1.len(), 4);
    }
}

#[test]
fn host_in_its_own_learning_window_does_not_alert() {
    let r = rig();
    // D appears on day 2 (after global learning): learning until day 5.
    const D: &str = "10.0.0.4";
    know(&r.conn(), D, "host", "", at(2, 0));
    regular(&r, 14, 100, 10 * MB);
    for d in 1..=3 {
        r.traffic(at(d, 14), D, EXT, 443, 100, 10 * MB);
    }
    r.traffic(at(4, 14), EXT, A, 445, 2000, 200 * MB);
    r.traffic(at(4, 14), D, EXT, 443, 2000, 200 * MB);
    r.eval_after(at(4, 14));
    let hosts: Vec<u128> = r.alerts().into_iter().map(|a| a.host).collect();
    assert!(hosts.contains(&ip(A)));
    assert!(!hosts.contains(&ip(D)), "D is still learning");
}

#[test]
fn disabled_kind_no_alert() {
    let r = rig();
    regular(&r, 14, 100, 10 * MB);
    r.traffic(at(4, 14), EXT, A, 445, 2000, 200 * MB);
    let mut s = settings();
    s.enabled
        .insert(netmap_types::AlertKind::VolumeSpike, false);
    let t = at(4, 15) + Duration::minutes(30);
    r.eval(&s, t, t);
    assert!(r.alerts().is_empty());
}

#[test]
fn repeat_spike_updates_the_open_alert() {
    let r = rig();
    regular(&r, 14, 100, 10 * MB);
    r.traffic(at(4, 14), EXT, A, 445, 2000, 200 * MB);
    r.traffic(at(5, 14), EXT, A, 445, 3000, 300 * MB);
    r.eval_after(at(4, 14));
    r.eval_after(at(5, 14));
    let host: Vec<Alert> = r
        .alerts()
        .into_iter()
        .filter(|a| a.key.is_empty())
        .collect();
    assert_eq!(host.len(), 1, "{host:?}");
    assert_eq!(host[0].count, 2);
    assert_eq!(host[0].evidence.len(), 2);
    assert_eq!(host[0].evidence[1]["observed_bytes"], 300 * MB);

    // After `traitee`, a new spike opens a new alert (recurring kind, R14).
    r.conn()
        .execute_batch("UPDATE baseline_alerts SET status = 'traitee'")
        .unwrap();
    r.traffic(at(6, 14), EXT, A, 445, 3000, 300 * MB);
    r.eval_after(at(6, 14));
    let open = r.sql("SELECT count(*) FROM baseline_alerts WHERE status = 'nouvelle' AND key = ''");
    assert_eq!(open, 1);
}

#[test]
fn archived_hours_are_read_from_parquet() {
    let mut r = rig();
    regular(&r, 10, 50, MB);
    // Days 1–3 leave the hot tables.
    r.store.roll_over(at(4, 12)).unwrap();
    assert_eq!(r.sql("SELECT count(*) FROM host_1h"), 0);
    r.eval_after(at(3, 10));
    assert_eq!(r.profile(A, "", 10).unwrap().1, [50, 50, 50]);
    assert_eq!(r.profile(A, "tcp/445", 10).unwrap().0, [MB, MB, MB]);
}

#[test]
fn accepting_volume_alert_adds_value_to_history() {
    let r = rig();
    regular(&r, 14, 100, 10 * MB);
    r.traffic(at(4, 14), EXT, A, 445, 2000, 200 * MB);
    r.eval_after(at(4, 14));
    // The outlier that alerted stays out of the history…
    assert_eq!(r.profile(A, "", 14).unwrap().1, [100, 100, 100]);
    let id = r
        .alerts()
        .into_iter()
        .find(|a| a.key.is_empty())
        .unwrap()
        .id;

    // …until it is accepted as normal.
    let mut c = r.conn();
    let tx = c.transaction().unwrap();
    accept_value(&tx, id).unwrap();
    tx.commit().unwrap();
    let (bytes, flows) = r.profile(A, "", 14).unwrap();
    assert_eq!(flows, [100, 100, 100, 2000]);
    assert_eq!(bytes, [10 * MB, 10 * MB, 10 * MB, 200 * MB]);
    // A spike of the same size the next day no longer alerts… (3 × 200 MB
    // is the new reference) — a value below that is normal.
    r.traffic(at(5, 14), EXT, A, 445, 2000, 200 * MB);
    r.conn()
        .execute_batch("UPDATE baseline_alerts SET status = 'acceptee'")
        .unwrap();
    r.eval_after(at(5, 14));
    let open = r.sql("SELECT count(*) FROM baseline_alerts WHERE status = 'nouvelle' AND key = ''");
    assert_eq!(open, 0);

    // Not a volume alert, or already accepted: nothing changes.
    let c = r.conn();
    c.execute_batch(
        "INSERT INTO baseline_alerts VALUES (999, 1, 'new_service', 'tcp/22', 'nouvelle',
           now(), now(), 1, '[{}]', NULL, now())",
    )
    .unwrap();
    let mut c = r.conn();
    let tx = c.transaction().unwrap();
    accept_value(&tx, 999).unwrap();
    accept_value(&tx, id).unwrap();
    tx.commit().unwrap();
    assert_eq!(r.profile(A, "", 14).unwrap().1.len(), 5);
}

#[test]
fn retention_deletes_old_alerts_and_forgets_hosts() {
    let r = rig();
    let now = at(20, 0);
    let c = r.conn();
    let old = rfc(now - Duration::days(91));
    let recent = rfc(now - Duration::days(10));
    for (id, ts) in [(1, &old), (2, &recent)] {
        c.execute(
            "INSERT INTO baseline_alerts VALUES (?, 1, 'volume_spike', '', 'traitee',
               ?::TIMESTAMPTZ, ?::TIMESTAMPTZ, 1, '[{}]', NULL, ?::TIMESTAMPTZ)",
            duckdb::params![id, ts, ts, ts],
        )
        .unwrap();
    }
    // A last seen 91 days ago (all its keys and profiles go); B recently.
    c.execute_batch(&format!(
        "UPDATE baseline_seen SET last_seen = '{old}' WHERE host = {a};
         UPDATE baseline_seen SET last_seen = '{recent}' WHERE host <> {a};",
        a = ip(A)
    ))
    .unwrap();
    regular(&r, 10, 50, MB);
    r.traffic(at(3, 10), B, EXT, 443, 5, MB);
    r.eval_after(at(3, 10));
    assert!(r.profile(A, "tcp/445", 10).is_some());

    baseline_retention(&mut r.conn(), &settings(), now).unwrap();

    let ids: Vec<i64> = r.alerts().into_iter().map(|a| a.id).collect();
    assert_eq!(ids, [2]);
    let a = ip(A);
    assert_eq!(
        r.sql(&format!(
            "SELECT count(*) FROM baseline_seen WHERE host = {a}"
        )),
        0
    );
    assert_eq!(
        r.sql(&format!(
            "SELECT count(*) FROM baseline_volume WHERE host = {a}"
        )),
        0
    );
    assert_eq!(
        r.sql(&format!(
            "SELECT count(*) FROM baseline_seen WHERE host = {}",
            ip(B)
        )),
        1
    );
    assert!(r.profile(B, "", 10).is_some());
}

/// Accepts every open alert as normal, as Task 6's route does (R19).
fn accept_all(r: &Rig) {
    let mut c = r.conn();
    let tx = c.transaction().unwrap();
    for a in r.alerts() {
        accept_value(&tx, a.id).unwrap();
    }
    tx.execute_batch("UPDATE baseline_alerts SET status = 'acceptee'")
        .unwrap();
    tx.commit().unwrap();
}

/// Days 1–3, every hour: A serves 445 to EXT (100 flows, 10 MB).
fn regular_all_day(r: &Rig) {
    for d in 1..=3 {
        for h in 0..24 {
            r.traffic(at(d, h), EXT, A, 445, 100, 10 * MB);
        }
    }
}

fn nouvelles(r: &Rig) -> i64 {
    r.sql("SELECT count(*) FROM baseline_alerts WHERE status = 'nouvelle'")
}

#[test]
fn accepting_a_spike_rebaselines_for_24h() {
    let r = rig();
    regular_all_day(&r);
    // From day 4 00:00 the level is 20× higher, and stays so; at 12:00 a
    // further 100× burst, which would alert outside the window (R21's cost:
    // it is learned silently).
    for h in 0..24 {
        let k = if h == 12 { 100 } else { 1 };
        r.traffic(at(4, h), EXT, A, 445, 2000 * k, 200 * MB * k);
    }
    r.traffic(at(5, 0), EXT, A, 445, 2000, 200 * MB);
    r.eval_after(at(4, 0));
    assert_eq!(nouvelles(&r), 2, "host and port spike");
    accept_all(&r);

    r.eval_after(at(5, 0));
    assert_eq!(nouvelles(&r), 0, "{:?}", r.alerts());
    for hod in 0..24u8 {
        for key in ["", "tcp/445"] {
            let (_, flows) = r.profile(A, key, hod).unwrap();
            let level = if hod == 12 { 200_000 } else { 2000 };
            assert_eq!(
                flows.last(),
                Some(&level),
                "hour {hod} key {key:?}: {flows:?}"
            );
        }
    }
    // After the window, the new level is normal; a real spike still alerts.
    r.traffic(at(5, 1), EXT, A, 445, 20_000, 2_000 * MB);
    r.eval_after(at(5, 1));
    assert_eq!(nouvelles(&r), 2);
}

#[test]
fn accepting_a_silence_rebaselines_for_24h() {
    let r = rig();
    regular_all_day(&r);
    // A is decommissioned on day 4; C keeps the network alive.
    for d in 4..=5 {
        for h in 0..24 {
            r.traffic(at(d, h), C, EXT, 443, 30, MB);
        }
    }
    r.eval_after(at(4, 0));
    let kinds: Vec<(String, String)> = r.alerts().into_iter().map(|a| (a.kind, a.key)).collect();
    assert_eq!(kinds, [("volume_silence".to_owned(), String::new())]);
    accept_all(&r);

    r.eval_after(at(5, 0));
    assert_eq!(nouvelles(&r), 0, "{:?}", r.alerts());
    for hod in 0..24u8 {
        let (_, flows) = r.profile(A, "", hod).unwrap();
        assert_eq!(flows.last(), Some(&0), "hour {hod}: {flows:?}");
    }
    // After the window: no silence any more (a 0 in the history).
    r.eval_after(at(5, 12));
    assert_eq!(nouvelles(&r), 0);
}

#[test]
fn eve_missing_part_of_an_hour_is_an_outage() {
    let r = rig();
    regular(&r, 10, 50, MB);
    // Day 4: eve.json missing 10:00–10:40; C's flows after it.
    r.conn()
        .execute(
            "INSERT INTO baseline_eve_missing VALUES (?::TIMESTAMPTZ, ?::TIMESTAMPTZ)",
            duckdb::params![rfc(at(4, 10)), rfc(at(4, 10) + Duration::minutes(40))],
        )
        .unwrap();
    r.traffic(at(4, 10), C, EXT, 443, 30, MB);
    r.traffic(at(4, 11), C, EXT, 443, 30, MB);
    r.eval_after(at(4, 11));
    assert!(r.alerts().is_empty(), "{:?}", r.alerts());
    assert_eq!(r.profile(A, "", 10).unwrap().1, [50, 50, 50]);
    assert!(r.profile(C, "", 10).is_none());
    // The hour is done; 11:00 was evaluated normally.
    assert_eq!(
        r.sql("SELECT count(*) FROM baseline_hours_done WHERE hour = '2026-11-04T10:00:00Z'::TIMESTAMPTZ"),
        1
    );
    assert_eq!(r.profile(C, "", 11).unwrap().1, [30]);

    // An interval still open (eve.json missing now) covers every later hour.
    let r = rig();
    r.conn()
        .execute(
            "INSERT INTO baseline_eve_missing VALUES (?::TIMESTAMPTZ, NULL)",
            [rfc(at(4, 9) + Duration::minutes(50))],
        )
        .unwrap();
    r.traffic(at(4, 8), C, EXT, 443, 30, MB);
    r.traffic(at(4, 9), C, EXT, 443, 30, MB);
    r.traffic(at(4, 10), C, EXT, 443, 30, MB);
    assert_eq!(r.eval_after(at(4, 10)), 1);
    assert_eq!(r.profile(C, "", 8).unwrap().1, [30]);
    assert!(r.profile(C, "", 9).is_none());
    assert!(r.profile(C, "", 10).is_none());
}

#[test]
fn hour_failing_three_times_is_given_up() {
    let r = rig();
    // The baseline starts on day 2 at 23:00; that day's archived part is
    // listed but its file is gone: every read of day 2 fails.
    let c = r.conn();
    c.execute_batch(
        "DELETE FROM baseline_meta WHERE starts_with(key, 'learned_hour:');
         INSERT INTO baseline_meta VALUES ('learned_hour:2026-11-02T23:00:00Z', '1');
         INSERT INTO archive_parts (table_name, dataset, day, file, rows, created_at) VALUES
           ('host_1h', 'live', '2026-11-02', 'host_1h/gone.parquet', 1, now()),
           ('conv_1h', 'live', '2026-11-02', 'conv_1h/gone.parquet', 1, now());",
    )
    .unwrap();
    r.traffic(at(3, 10), A, EXT, 443, 30, MB);
    let t = at(3, 11) + Duration::minutes(30);
    let mut retries = Retries::default();
    let mut c = r.conn();
    let s = settings();
    assert!(evaluate_step(&mut c, &s, t, t, &mut retries).is_err());
    assert!(evaluate_step(&mut c, &s, t, t, &mut retries).is_err());
    assert_eq!(
        evaluate_step(&mut c, &s, t, t, &mut retries).unwrap(),
        Some(HourStep::GaveUp(at(2, 23)))
    );
    // Later hours are no longer blocked.
    let mut steps = Vec::new();
    while let Some(st) = evaluate_step(&mut c, &s, t, t, &mut retries).unwrap() {
        steps.push(st);
    }
    assert!(steps.contains(&HourStep::Evaluated(at(3, 10))), "{steps:?}");
    assert_eq!(r.profile(A, "", 10).unwrap().1, [30]);
}

#[test]
fn retention_forgets_nothing_while_seeding_runs() {
    // Seeding goes oldest day first and refreshes `last_seen` late: a host
    // seeded so far looks long unseen until it ends (T5.1).
    let r = rig_with(false, 72);
    let now = at(20, 0);
    let c = r.conn();
    let old = rfc(now - Duration::days(91));
    c.execute(
        "INSERT INTO baseline_alerts VALUES (1, 1, 'volume_spike', '', 'traitee',
           ?::TIMESTAMPTZ, ?::TIMESTAMPTZ, 1, '[{}]', NULL, ?::TIMESTAMPTZ)",
        duckdb::params![&old, &old, &old],
    )
    .unwrap();
    c.execute_batch(&format!(
        "UPDATE baseline_seen SET last_seen = '{old}' WHERE host = {a};",
        a = ip(A)
    ))
    .unwrap();
    let (alerts, hosts) = baseline_retention(&mut r.conn(), &settings(), now).unwrap();
    // Alerts still expire; no host is forgotten.
    assert_eq!((alerts, hosts), (1, 0));
    assert_eq!(
        r.sql(&format!(
            "SELECT count(*) FROM baseline_seen WHERE host = {}",
            ip(A)
        )),
        2
    );
    // Once seeding is done, the same host is forgotten.
    meta_set(&r.conn(), "seed_state", "done").unwrap();
    let (_, hosts) = baseline_retention(&mut r.conn(), &settings(), now).unwrap();
    assert_eq!(hosts, 1);
}

#[test]
fn hour_with_few_live_minutes_is_an_outage() {
    // Suricata stopped at 10:03 with eve.json left in place: the hour holds
    // flows for 4 minutes only, while 10:00 the day before had them in every
    // minute. No silence, nothing enters the profiles.
    let r = rig();
    regular(&r, 10, 50, MB);
    r.minutes(at(3, 10), C, 60);
    r.traffic(at(4, 10), C, EXT, 443, 30, MB);
    r.minutes(at(4, 10), C, 4);
    r.traffic(at(4, 11), C, EXT, 443, 30, MB);
    r.minutes(at(4, 11), C, 60);
    r.eval_after(at(4, 11));
    assert!(r.alerts().is_empty(), "{:?}", r.alerts());
    assert_eq!(r.profile(A, "", 10).unwrap().1, [50, 50, 50]);
    assert!(r.profile(C, "", 10).is_none());
    assert_eq!(
        r.sql("SELECT count(*) FROM baseline_hours_done WHERE hour = '2026-11-04T10:00:00Z'::TIMESTAMPTZ"),
        1
    );
    assert_eq!(r.profile(C, "", 11).unwrap().1, [30]);
}

#[test]
fn hour_with_fifty_live_minutes_is_evaluated() {
    let r = rig();
    regular(&r, 10, 50, MB);
    r.minutes(at(3, 10), C, 60);
    r.traffic(at(4, 10), C, EXT, 443, 30, MB);
    r.minutes(at(4, 10), C, 50);
    r.eval_after(at(4, 10));
    let alerts = r.alerts();
    assert_eq!(alerts.len(), 1, "{alerts:?}");
    assert_eq!(
        (alerts[0].host, alerts[0].kind.as_str()),
        (ip(A), "volume_silence")
    );
}

#[test]
fn quiet_network_hour_with_few_minutes_is_evaluated() {
    // 10:00 the day before did not fill 50 minutes: a quiet network, not an
    // outage. The hour is evaluated.
    let r = rig();
    regular(&r, 10, 50, MB);
    r.minutes(at(3, 10), C, 20);
    r.traffic(at(4, 10), C, EXT, 443, 30, MB);
    r.minutes(at(4, 10), C, 4);
    r.eval_after(at(4, 10));
    let alerts = r.alerts();
    assert_eq!(alerts.len(), 1, "{alerts:?}");
    assert_eq!(
        (alerts[0].host, alerts[0].kind.as_str()),
        (ip(A), "volume_silence")
    );
}

/// 20 more known hosts, each talking 50 flows at 10:00 on days 1–3.
fn twenty_regular_hosts(r: &Rig) -> Vec<String> {
    let c = r.conn();
    let hosts: Vec<String> = (1..=20).map(|i| format!("10.0.1.{i}")).collect();
    for h in &hosts {
        know(&c, h, "host", "", at(1, 0) - Duration::days(30));
        for d in 1..=3 {
            r.traffic(at(d, 10), h, EXT, 443, 50, MB);
        }
    }
    hosts
}

#[test]
fn mass_silence_raises_nothing() {
    // 3 of the 20 profiled hosts silent in the same hour (more than 10 %):
    // a partial sensor outage, not 3 hosts going quiet. No silence alert,
    // and the hour stays out of the profiles.
    let r = rig();
    let hosts = twenty_regular_hosts(&r);
    for h in &hosts[3..] {
        r.traffic(at(4, 10), h, EXT, 443, 50, MB);
    }
    r.eval_after(at(4, 10));
    assert!(r.alerts().is_empty(), "{:?}", r.alerts());
    assert_eq!(r.profile(&hosts[0], "", 10).unwrap().1, [50, 50, 50]);
    assert_eq!(r.profile(&hosts[5], "", 10).unwrap().1, [50, 50, 50]);
    assert_eq!(
        r.sql("SELECT count(*) FROM baseline_hours_done WHERE hour = '2026-11-04T10:00:00Z'::TIMESTAMPTZ"),
        1
    );
}

#[test]
fn a_few_silent_hosts_still_alert() {
    // 2 of 20 (10 %, not more): both alert.
    let r = rig();
    let hosts = twenty_regular_hosts(&r);
    for h in &hosts[2..] {
        r.traffic(at(4, 10), h, EXT, 443, 50, MB);
    }
    r.eval_after(at(4, 10));
    let mut silent: Vec<u128> = r
        .alerts()
        .into_iter()
        .filter(|a| a.kind == "volume_silence")
        .map(|a| a.host)
        .collect();
    silent.sort_unstable();
    assert_eq!(silent, [ip(&hosts[0]), ip(&hosts[1])]);
}

#[test]
fn quiet_night_of_a_network_busy_by_day_is_evaluated() {
    // Busy in every minute by day, in a few minutes only at night, as the
    // night before: not an outage, so a night spike still alerts.
    let r = rig();
    regular(&r, 3, 50, MB);
    r.minutes(at(3, 3), C, 10);
    r.minutes(at(3, 14), C, 60);
    r.traffic(at(4, 3), A, EXT, 443, 5_000, 900 * MB);
    r.minutes(at(4, 3), A, 10);
    r.eval_after(at(4, 3));
    let alerts = r.alerts();
    assert!(
        alerts
            .iter()
            .any(|a| a.host == ip(A) && a.kind == "volume_spike"),
        "{alerts:?}"
    );
}
