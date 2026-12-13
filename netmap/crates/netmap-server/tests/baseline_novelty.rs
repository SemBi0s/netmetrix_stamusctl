//! Novelty detection at ingest (spec §6.1, §6.2, §6.4): synthetic flows
//! through `BaselineState` and `Store::write_batch`, and one run of the real
//! collector across a failed commit.

use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration as StdDuration;

use chrono::{DateTime, Duration, SecondsFormat, Utc};
use netmap_server::baseline::state::{BaselineDelta, BaselineState};
use netmap_server::baseline::store::meta_set;
use netmap_server::collector::{CollectorConfig, StartAt, run_collector};
use netmap_server::eve::FlowEv;
use netmap_server::health::HealthCounters;
use netmap_server::net::{Networks, parse_ip};
use netmap_server::store::{Batch, Checkpoint, Store, StoreConfig};
use netmap_types::{AlertKind, BaselineSettings};
use serde_json::Value;
use tempfile::TempDir;
use tokio::sync::watch;

fn ip(s: &str) -> u128 {
    parse_ip(s).unwrap()
}

fn nets() -> Arc<Networks> {
    Arc::new(Networks::parse("10.0.0.0/8,fd00::/8", "").unwrap())
}

fn open(dir: &TempDir) -> Store {
    Store::open(&StoreConfig {
        data_dir: dir.path().join("data"),
        memory_limit: "256MB".into(),
        threads: 1,
    })
    .unwrap()
}

/// A TCP flow, successful (`ok`: 5/4 packets) or a lone SYN (1/0).
fn flow(src: &str, dst: &str, port: u16, ok: bool, ts: DateTime<Utc>) -> FlowEv {
    FlowEv {
        dataset: "live".into(),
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
        bytes_ts: 1200,
        bytes_tc: 3400,
        state: None,
        reason: None,
        alerted: false,
        community_id: Some("1:abc=".into()),
        src_mac: None,
        dst_mac: None,
    }
}

#[derive(Debug, Clone, PartialEq)]
struct Alert {
    host: u128,
    kind: String,
    key: String,
    status: String,
    count: u64,
    evidence: Vec<Value>,
}

struct Rig {
    _dir: TempDir,
    store: Store,
    state: BaselineState,
    settings: Arc<RwLock<BaselineSettings>>,
    offset: u64,
    now: DateTime<Utc>,
}

struct Setup {
    seeded: bool,
    learned_hours: i64,
    /// Hosts already in the baseline (first seen 10 days ago).
    hosts: &'static [&'static str],
}

const PAST_LEARNING: Setup = Setup {
    seeded: true,
    learned_hours: 72,
    hosts: &["10.0.0.1", "10.0.0.2"],
};

fn rig(s: Setup) -> Rig {
    let dir = TempDir::new().unwrap();
    let store = open(&dir);
    let now = Utc::now();
    {
        let c = store.reader().unwrap();
        if s.seeded {
            meta_set(&c, "seed_state", "done").unwrap();
        }
        // Learned hours from 9 days ago: global learning ended ~6 days ago.
        let first = now - Duration::days(9);
        for h in 0..s.learned_hours {
            let t = first + Duration::hours(h);
            let t = t.format("%Y-%m-%dT%H:00:00Z").to_string();
            meta_set(&c, &format!("learned_hour:{t}"), "1").unwrap();
        }
        for h in s.hosts {
            know(&c, h, "host", "", "learned", now - Duration::days(10));
        }
    }
    let settings = Arc::new(RwLock::new(netmap_server::baseline::settings::builtin()));
    let state = load_state(&store, &settings);
    Rig {
        _dir: dir,
        store,
        state,
        settings,
        offset: 0,
        now,
    }
}

/// Loads the state as the collector does, alerts folded at every batch.
fn load_state(store: &Store, settings: &Arc<RwLock<BaselineSettings>>) -> BaselineState {
    let mut st = BaselineState::load(&store.reader().unwrap(), settings.clone(), nets()).unwrap();
    st.set_alert_fold_every(Duration::zero());
    st
}

fn know(c: &duckdb::Connection, host: &str, kind: &str, key: &str, origin: &str, t: DateTime<Utc>) {
    let t = t.to_rfc3339_opts(SecondsFormat::Micros, true);
    c.execute(
        "INSERT INTO baseline_seen VALUES (?::UHUGEINT, ?, ?, ?::TIMESTAMPTZ, ?::TIMESTAMPTZ, ?)",
        duckdb::params![ip(host).to_string(), kind, key, t, t, origin],
    )
    .unwrap();
}

impl Rig {
    fn batch(&mut self, flows: &[FlowEv]) -> Batch {
        let mut delta = BaselineDelta::default();
        for f in flows {
            self.state.observe(f, self.now, false, &mut delta);
        }
        self.state.finish_batch(self.now, &mut delta);
        self.offset += 1;
        Batch {
            events: Vec::new(),
            rollups: Default::default(),
            checkpoint: Checkpoint {
                path: "eve.json".into(),
                inode: 1,
                offset: self.offset,
            },
            baseline: delta,
        }
    }

    /// One batch, committed (as the collector does).
    fn feed(&mut self, flows: &[FlowEv]) {
        let b = self.batch(flows);
        self.store.write_batch(&b).unwrap();
        self.state.on_committed(&b.baseline);
    }

    fn sql(&self, q: &str) -> i64 {
        self.store
            .reader()
            .unwrap()
            .query_row(q, [], |r| r.get(0))
            .unwrap()
    }

    fn alerts(&self) -> Vec<Alert> {
        let c = self.store.reader().unwrap();
        let mut st = c
            .prepare(
                "SELECT host, kind, key, status, count, evidence FROM baseline_alerts ORDER BY id",
            )
            .unwrap();
        st.query_map([], |r| {
            let ev: String = r.get(5)?;
            Ok(Alert {
                host: r.get(0)?,
                kind: r.get(1)?,
                key: r.get(2)?,
                status: r.get(3)?,
                count: r.get(4)?,
                evidence: serde_json::from_str::<Vec<Value>>(&ev).unwrap(),
            })
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
    }

    fn alerts_of(&self, host: &str) -> Vec<Alert> {
        let h = ip(host);
        self.alerts().into_iter().filter(|a| a.host == h).collect()
    }

    fn kinds_of(&self, host: &str) -> Vec<String> {
        let mut k: Vec<String> = self.alerts_of(host).into_iter().map(|a| a.kind).collect();
        k.sort();
        k
    }
}

#[test]
fn no_alert_during_learning() {
    let mut r = rig(Setup {
        seeded: true,
        learned_hours: 10,
        hosts: &["10.0.0.1", "10.0.0.2"],
    });
    let now = r.now;
    r.feed(&[flow("10.0.0.1", "10.0.0.2", 445, true, now)]);
    assert!(r.alerts().is_empty());
    // Learned: the keys and the hour.
    assert_eq!(
        r.sql("SELECT count(*) FROM baseline_seen WHERE kind = 'service' AND key = 'tcp/445'"),
        1
    );
    assert_eq!(
        r.sql("SELECT count(*) FROM baseline_meta WHERE key LIKE 'learned_hour:%'"),
        11
    );
}

#[test]
fn no_alert_before_seeding_is_done() {
    let mut r = rig(Setup {
        seeded: false,
        ..PAST_LEARNING
    });
    let now = r.now;
    r.feed(&[flow("10.0.0.1", "10.0.0.2", 445, true, now)]);
    r.feed(&[flow("10.0.0.9", "10.0.0.2", 446, true, now)]);
    assert!(r.alerts().is_empty());
    assert_eq!(
        r.sql("SELECT count(*) FROM baseline_seen WHERE kind = 'service'"),
        2
    );
}

#[test]
fn after_learning_new_service_alerts_once_with_evidence() {
    let mut r = rig(PAST_LEARNING);
    let now = r.now;
    let f = flow("10.0.0.1", "10.0.0.2", 445, true, now);
    r.feed(&[f.clone(), f.clone()]);
    let svc: Vec<Alert> = r
        .alerts_of("10.0.0.2")
        .into_iter()
        .filter(|a| a.kind == "new_service")
        .collect();
    assert_eq!(svc.len(), 1);
    let a = &svc[0];
    assert_eq!((a.key.as_str(), a.status.as_str()), ("tcp/445", "nouvelle"));
    // Both flows of the batch are the same key: one alert, counted twice.
    assert_eq!(a.count, 2);
    let e = &a.evidence[0];
    assert_eq!(e["src_ip"], "10.0.0.1");
    assert_eq!(e["dst_ip"], "10.0.0.2");
    assert_eq!(e["src_port"], 51000);
    assert_eq!(e["dst_port"], 445);
    assert_eq!(e["proto"], "TCP");
    assert_eq!(e["app_proto"], Value::Null);
    assert_eq!(e["bytes_toserver"], 1200);
    assert_eq!(e["bytes_toclient"], 3400);
    assert_eq!(e["community_id"], "1:abc=");
    assert_eq!(e["peer_names"], serde_json::json!([]));
    assert!(
        e["ts"]
            .as_str()
            .unwrap()
            .starts_with(&now.format("%Y-%m-%dT%H").to_string())
    );
    // The client side: a new contacted port.
    assert_eq!(r.kinds_of("10.0.0.1"), ["new_dst_port"]);
    assert_eq!(r.alerts_of("10.0.0.1")[0].key, "tcp/445");
    // Seen row origin.
    assert_eq!(
        r.sql(
            "SELECT count(*) FROM baseline_seen WHERE kind = 'service' AND key = 'tcp/445' \
             AND origin = 'alerted'"
        ),
        1
    );
}

#[test]
fn repeat_increments_count_not_new_alert() {
    let mut r = rig(PAST_LEARNING);
    let now = r.now;
    r.feed(&[flow(
        "10.0.0.1",
        "10.0.0.2",
        445,
        true,
        now - Duration::minutes(10),
    )]);
    r.feed(&[flow("10.0.0.1", "10.0.0.2", 445, true, now)]);
    let svc: Vec<Alert> = r
        .alerts_of("10.0.0.2")
        .into_iter()
        .filter(|a| a.kind == "new_service")
        .collect();
    assert_eq!(svc.len(), 1);
    assert_eq!(svc[0].count, 2);
    // Evidence: the first and the latest flow.
    assert_eq!(svc[0].evidence.len(), 2);
    assert_ne!(svc[0].evidence[0]["ts"], svc[0].evidence[1]["ts"]);
    // A third: still first + latest only.
    r.feed(&[flow(
        "10.0.0.1",
        "10.0.0.2",
        445,
        true,
        now + Duration::minutes(1),
    )]);
    let a = r
        .alerts_of("10.0.0.2")
        .into_iter()
        .find(|a| a.kind == "new_service")
        .unwrap();
    assert_eq!(a.count, 3);
    assert_eq!(a.evidence.len(), 2);
    assert_eq!(a.evidence[0], svc[0].evidence[0]);
}

#[test]
fn novelty_traitee_never_reopens() {
    // Ruling R14: a handled novelty does not come back on later flows (nor
    // after its row is purged by retention).
    let mut r = rig(PAST_LEARNING);
    let now = r.now;
    r.feed(&[flow(
        "10.0.0.1",
        "10.0.0.2",
        445,
        true,
        now - Duration::minutes(10),
    )]);
    r.store
        .reader()
        .unwrap()
        .execute_batch("UPDATE baseline_alerts SET status = 'traitee'")
        .unwrap();
    r.feed(&[flow("10.0.0.1", "10.0.0.2", 445, true, now)]);
    let a = r.alerts();
    assert_eq!(a.len(), 2, "{a:?}"); // new_service + new_dst_port
    assert!(a.iter().all(|a| a.status == "traitee" && a.count == 1));
    // Purged by retention: still no reopening.
    r.store
        .reader()
        .unwrap()
        .execute_batch("DELETE FROM baseline_alerts")
        .unwrap();
    r.feed(&[flow(
        "10.0.0.1",
        "10.0.0.2",
        445,
        true,
        now + Duration::minutes(1),
    )]);
    assert!(r.alerts().is_empty());
}

#[test]
fn port_scan_after_traitee_opens_new_alert() {
    let mut r = rig(PAST_LEARNING);
    let now = r.now;
    let scan = |t0: DateTime<Utc>| -> Vec<FlowEv> {
        (1..=30u16)
            .map(|p| {
                flow(
                    "10.0.0.1",
                    "10.0.0.2",
                    p,
                    false,
                    t0 + Duration::milliseconds(i64::from(p)),
                )
            })
            .collect()
    };
    r.feed(&scan(now - Duration::minutes(20)));
    assert_eq!(r.alerts().len(), 1);
    r.store
        .reader()
        .unwrap()
        .execute_batch("UPDATE baseline_alerts SET status = 'traitee'")
        .unwrap();
    // A later scan, once the window has emptied: a new alert.
    r.feed(&scan(now));
    let a = r.alerts();
    assert_eq!(a.len(), 2, "{a:?}");
    assert_eq!((a[0].status.as_str(), a[0].count), ("traitee", 1));
    assert_eq!(
        (a[1].kind.as_str(), a[1].status.as_str(), a[1].count),
        ("port_scan", "nouvelle", 1)
    );
}

#[test]
fn accepted_key_never_alerts() {
    let mut r = rig(PAST_LEARNING);
    let now = r.now;
    {
        let c = r.store.reader().unwrap();
        know(
            &c,
            "10.0.0.2",
            "service",
            "tcp/445",
            "accepted",
            now - Duration::days(1),
        );
        know(
            &c,
            "10.0.0.1",
            "dst_port",
            "tcp/445",
            "accepted",
            now - Duration::days(1),
        );
    }
    r.state = load_state(&r.store, &r.settings);
    r.feed(&[flow("10.0.0.1", "10.0.0.2", 445, true, now)]);
    assert!(r.alerts().is_empty());

    // Accepted from the UI while the collector runs (its memory still says
    // `alerted`): the next sight does not reopen it.
    r.feed(&[flow("10.0.0.1", "10.0.0.2", 3389, true, now)]);
    assert_eq!(r.alerts_of("10.0.0.2").len(), 1);
    r.store
        .reader()
        .unwrap()
        .execute_batch(
            "UPDATE baseline_seen SET origin = 'accepted' WHERE key = 'tcp/3389';
             UPDATE baseline_alerts SET status = 'acceptee';",
        )
        .unwrap();
    r.feed(&[flow(
        "10.0.0.1",
        "10.0.0.2",
        3389,
        true,
        now + Duration::minutes(1),
    )]);
    let a = r.alerts();
    assert_eq!(a.len(), 2, "{a:?}");
    assert!(a.iter().all(|a| a.status == "acceptee" && a.count == 1));
}

#[test]
fn replay_dataset_ignored() {
    let mut r = rig(PAST_LEARNING);
    let now = r.now;
    let mut f = flow("10.0.0.1", "10.0.0.2", 445, true, now);
    f.dataset = "x.pcap".into();
    let mut g = flow("10.0.0.9", "10.0.0.2", 22, false, now);
    g.dataset = "x.pcap".into();
    r.feed(&[f, g]);
    assert!(r.alerts().is_empty());
    // Only the two hosts of the setup.
    assert_eq!(r.sql("SELECT count(*) FROM baseline_seen"), 2);
    assert_eq!(
        r.sql("SELECT count(*) FROM baseline_meta WHERE key LIKE 'learned_hour:%'"),
        72
    );
}

#[test]
fn old_event_learns_only() {
    let mut r = rig(PAST_LEARNING);
    let now = r.now;
    r.feed(&[flow(
        "10.0.0.1",
        "10.0.0.2",
        445,
        true,
        now - Duration::hours(25),
    )]);
    assert!(r.alerts().is_empty());
    assert_eq!(
        r.sql("SELECT count(*) FROM baseline_seen WHERE key = 'tcp/445'"),
        2
    );
    // Learned: a recent sight of the same key does not alert either.
    r.feed(&[flow("10.0.0.1", "10.0.0.2", 445, true, now)]);
    assert!(r.alerts().is_empty());
}

#[test]
fn future_event_learns_only() {
    let mut r = rig(PAST_LEARNING);
    let now = r.now;
    r.feed(&[flow(
        "10.0.0.1",
        "10.0.0.2",
        445,
        true,
        now + Duration::hours(2),
    )]);
    assert!(r.alerts().is_empty());
    assert_eq!(
        r.sql("SELECT count(*) FROM baseline_seen WHERE key = 'tcp/445'"),
        2
    );
    // Its hour is not counted as learned, its time is clamped to now.
    assert_eq!(
        r.sql("SELECT count(*) FROM baseline_meta WHERE key LIKE 'learned_hour:%'"),
        72
    );
    assert_eq!(
        r.sql(&format!(
            "SELECT count(*) FROM baseline_seen WHERE key = 'tcp/445' \
             AND first_seen <= '{}'::TIMESTAMPTZ",
            (now + Duration::seconds(1)).to_rfc3339()
        )),
        2
    );
}

#[test]
fn new_host_then_host_learning_suppresses_its_other_kinds() {
    let mut r = rig(PAST_LEARNING);
    let t0 = r.now - Duration::hours(80);
    // A host first seen 80 h ago (after global learning), at that time.
    r.now = t0;
    r.feed(&[flow("10.0.0.9", "10.0.0.1", 22, true, t0)]);
    assert_eq!(r.kinds_of("10.0.0.9"), ["new_host"]);
    // The known peer still gets its own novelty.
    assert_eq!(r.kinds_of("10.0.0.1"), ["new_service"]);
    // Within its 72 h: nothing new is alerted for it.
    r.now = t0 + Duration::hours(71);
    r.feed(&[flow("10.0.0.9", "10.0.0.2", 8080, true, r.now)]);
    assert_eq!(r.kinds_of("10.0.0.9"), ["new_host"]);
    // After: its novelties alert.
    r.now = t0 + Duration::hours(73);
    r.feed(&[flow("10.0.0.9", "10.0.0.2", 9090, true, r.now)]);
    assert_eq!(r.kinds_of("10.0.0.9"), ["new_dst_port", "new_host"]);
    assert_eq!(
        r.alerts_of("10.0.0.9")
            .into_iter()
            .find(|a| a.kind == "new_dst_port")
            .unwrap()
            .key,
        "tcp/9090"
    );
}

#[test]
fn host_learning_survives_restart() {
    let mut r = rig(PAST_LEARNING);
    let t0 = r.now - Duration::hours(10);
    r.now = t0;
    r.feed(&[flow("10.0.0.9", "10.0.0.1", 22, true, t0)]);
    r.state = load_state(&r.store, &r.settings);
    assert_eq!(r.state.learned_hours(), 72 + 1);
    r.now = t0 + Duration::hours(1);
    r.feed(&[flow("10.0.0.9", "10.0.0.2", 8080, true, r.now)]);
    assert_eq!(r.kinds_of("10.0.0.9"), ["new_host"]);
}

/// A scan that crossed the threshold while nothing could alert (learning,
/// or the kind switched off) still alerts, once, when alerting starts.
#[test]
fn scan_under_way_when_alerting_starts_alerts_once() {
    let mut r = rig(PAST_LEARNING);
    let now = r.now;
    let set = |r: &Rig, on: bool| {
        r.settings
            .write()
            .unwrap()
            .enabled
            .insert(netmap_types::AlertKind::PortScan, on);
    };
    let syns: Vec<FlowEv> = (1..=60u16)
        .map(|p| {
            let ts = now + Duration::milliseconds(i64::from(p));
            flow("10.0.0.1", "10.0.0.2", p, false, ts)
        })
        .collect();
    set(&r, false);
    r.feed(&syns[..40]);
    assert!(r.alerts().is_empty());
    set(&r, true);
    r.feed(&syns[40..50]);
    let a = r.alerts();
    assert_eq!(a.len(), 1, "{a:?}");
    assert_eq!((a[0].kind.as_str(), a[0].count), ("port_scan", 1));
    // Still the same scan: not counted again.
    r.feed(&syns[50..]);
    let a = r.alerts();
    assert_eq!((a.len(), a[0].count), (1, 1), "{a:?}");
}

#[test]
fn scan_25_ports_one_alert_on_scanner_none_on_targets() {
    let mut r = rig(PAST_LEARNING);
    let now = r.now;
    let syns: Vec<FlowEv> = (1..=40u16)
        .map(|p| {
            flow(
                "10.0.0.1",
                "10.0.0.2",
                p,
                false,
                now + Duration::milliseconds(i64::from(p)),
            )
        })
        .collect();
    r.feed(&syns[..20]);
    assert!(r.alerts().is_empty());
    r.feed(&syns[20..]);
    let a = r.alerts();
    assert_eq!(a.len(), 1, "{a:?}");
    let a = &a[0];
    assert_eq!(
        (a.host, a.kind.as_str(), a.key.as_str()),
        (ip("10.0.0.1"), "port_scan", "")
    );
    assert_eq!(a.count, 1);
    let e = &a.evidence[0];
    assert_eq!(e["ports"], 25);
    assert_eq!(e["targets"], 1);
    let sample = e["sample"].as_array().unwrap();
    assert_eq!(sample.len(), 10);
    assert_eq!(sample[0]["ip"], "10.0.0.2");
    assert!(sample[0]["key"].as_str().unwrap().starts_with("tcp/"));
    // The scan teaches nothing: no key for the scanner or the target.
    assert_eq!(
        r.sql("SELECT count(*) FROM baseline_seen WHERE kind <> 'host'"),
        0
    );
}

#[test]
fn disabled_kind_no_alert() {
    let mut r = rig(PAST_LEARNING);
    r.settings
        .write()
        .unwrap()
        .enabled
        .insert(AlertKind::NewService, false);
    let now = r.now;
    r.feed(&[flow("10.0.0.1", "10.0.0.2", 445, true, now)]);
    assert!(r.kinds_of("10.0.0.2").is_empty());
    assert_eq!(r.kinds_of("10.0.0.1"), ["new_dst_port"]);
    // Learned meanwhile: enabling it later does not alert this key.
    r.settings
        .write()
        .unwrap()
        .enabled
        .insert(AlertKind::NewService, true);
    r.feed(&[flow("10.0.0.1", "10.0.0.2", 445, true, now)]);
    assert!(r.kinds_of("10.0.0.2").is_empty());
}

#[test]
fn ipv6_new_host_off_by_default() {
    let mut r = rig(PAST_LEARNING);
    let now = r.now;
    r.feed(&[flow("fd00::9", "10.0.0.1", 22, true, now)]);
    assert!(r.kinds_of("fd00::9").is_empty());
    assert_eq!(
        r.sql("SELECT count(*) FROM baseline_seen WHERE kind = 'host'"),
        3
    );
    r.settings.write().unwrap().new_host_ipv6 = true;
    r.feed(&[flow("fd00::10", "10.0.0.1", 22, true, now)]);
    assert_eq!(r.kinds_of("fd00::10"), ["new_host"]);
}

#[test]
fn commit_failure_then_retry_single_alert() {
    let mut r = rig(PAST_LEARNING);
    let now = r.now;
    let b = r.batch(&[flow("10.0.0.1", "10.0.0.2", 445, true, now)]);
    r.store.fail_next_commit();
    assert!(r.store.write_batch(&b).is_err());
    r.state.on_failed();
    assert!(r.alerts().is_empty());
    // The collector retries the same batch as is.
    r.store.write_batch(&b).unwrap();
    r.state.on_committed(&b.baseline);
    let a = r.alerts_of("10.0.0.2");
    assert_eq!(a.len(), 1);
    assert_eq!((a[0].kind.as_str(), a[0].count), ("new_service", 1));
    // Later flows of the key are repeats of that one alert.
    r.feed(&[flow(
        "10.0.0.1",
        "10.0.0.2",
        445,
        true,
        now + Duration::seconds(1),
    )]);
    let svc: Vec<Alert> = r
        .alerts_of("10.0.0.2")
        .into_iter()
        .filter(|a| a.kind == "new_service")
        .collect();
    assert_eq!(svc.len(), 1);
    assert_eq!(svc[0].count, 2);
    assert_eq!(
        r.sql("SELECT count(*) FROM baseline_seen WHERE kind = 'service'"),
        1
    );
}

// ------------------------------------------------- the real collector

fn eve_flow(src: &str, dst: &str, port: u16, ts: DateTime<Utc>) -> String {
    let t = ts.format("%Y-%m-%dT%H:%M:%S%.6f+0000");
    format!(
        concat!(
            r#"{{"timestamp":"{t}","flow_id":1,"event_type":"flow","src_ip":"{src}","#,
            r#""src_port":51000,"dest_ip":"{dst}","dest_port":{port},"proto":"TCP","#,
            r#""flow":{{"pkts_toserver":5,"pkts_toclient":4,"bytes_toserver":100,"#,
            r#""bytes_toclient":200,"start":"{t}","end":"{t}","age":0,"state":"closed","#,
            r#""reason":"shutdown","alerted":false}},"host":"suricata"}}"#,
            "\n"
        ),
        t = t,
        src = src,
        dst = dst,
        port = port
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn collector_commit_failure_then_retry_single_alert() {
    let dir = TempDir::new().unwrap();
    let eve = dir.path().join("eve.json");
    let store = open(&dir);
    let now = Utc::now();
    {
        let c = store.reader().unwrap();
        meta_set(&c, "seed_state", "done").unwrap();
        for h in 0..72 {
            let t = (now - Duration::days(9) + Duration::hours(h))
                .format("%Y-%m-%dT%H:00:00Z")
                .to_string();
            meta_set(&c, &format!("learned_hour:{t}"), "1").unwrap();
        }
        for h in ["10.0.0.1", "10.0.0.2"] {
            know(&c, h, "host", "", "learned", now - Duration::days(10));
        }
    }
    std::fs::write(&eve, eve_flow("10.0.0.1", "10.0.0.2", 445, now)).unwrap();
    let mut store = store;
    store.fail_next_commit();
    let store = Arc::new(Mutex::new(store));
    let health = Arc::new(HealthCounters::new(dir.path().join("data")));
    let (tx, rx) = watch::channel(false);
    let mut cfg = CollectorConfig::new(eve.clone(), "suricata".into(), nets());
    cfg.start = Some(StartAt::Beginning);
    cfg.idle_sleep = StdDuration::from_millis(20);
    cfg.missing_retry = StdDuration::from_millis(20);
    cfg.stop = Some(rx);
    cfg.alert_fold_every = Duration::zero();
    let h = tokio::spawn(run_collector(cfg, store.clone(), health.clone()));
    let count = |q: &str| -> i64 {
        store
            .lock()
            .unwrap()
            .reader()
            .unwrap()
            .query_row(q, [], |r| r.get(0))
            .unwrap()
    };
    for _ in 0..500 {
        if count("SELECT count(*) FROM flows") == 1 {
            break;
        }
        tokio::time::sleep(StdDuration::from_millis(20)).await;
    }
    // A second line with the same key: a repeat of the same alert.
    let mut f = std::fs::OpenOptions::new().append(true).open(&eve).unwrap();
    std::io::Write::write_all(
        &mut f,
        eve_flow("10.0.0.1", "10.0.0.2", 445, now + Duration::seconds(1)).as_bytes(),
    )
    .unwrap();
    for _ in 0..500 {
        if count("SELECT count(*) FROM flows") == 2 {
            break;
        }
        tokio::time::sleep(StdDuration::from_millis(20)).await;
    }
    tx.send(true).unwrap();
    tokio::time::timeout(StdDuration::from_secs(10), h)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(count("SELECT count(*) FROM flows"), 2);
    assert_eq!(
        count("SELECT count(*) FROM baseline_alerts WHERE kind = 'new_service'"),
        1
    );
    assert_eq!(
        count("SELECT sum(count)::BIGINT FROM baseline_alerts WHERE kind = 'new_service'"),
        2
    );
    assert_eq!(
        count("SELECT count(*) FROM baseline_seen WHERE kind = 'service'"),
        1
    );
}

#[test]
fn last_seen_refreshes_are_buffered_then_written() {
    let mut r = rig(PAST_LEARNING);
    let now = r.now;
    r.feed(&[flow(
        "10.0.0.1",
        "10.0.0.2",
        445,
        true,
        now - Duration::hours(30),
    )]);
    let fresh = |r: &Rig| {
        r.sql(&format!(
            "SELECT count(*) FROM baseline_seen WHERE key = 'tcp/445' \
             AND last_seen >= '{}'::TIMESTAMPTZ",
            (now - Duration::hours(1)).to_rfc3339()
        ))
    };
    r.feed(&[flow("10.0.0.1", "10.0.0.2", 445, true, now)]);
    // Buffered: not written by this batch.
    assert_eq!(fresh(&r), 0);
    r.now = now + Duration::minutes(6);
    r.feed(&[flow("10.0.0.1", "10.0.0.2", 22, true, r.now)]);
    // Both sides of the key (service and contacted port) moved forward.
    assert_eq!(fresh(&r), 2);
    assert!(r.alerts().iter().all(|a| a.key != "tcp/445"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn backfill_learns_only_then_live_alerts() {
    // A first back-fill of 80 h (learning completes inside it, its last
    // lines are minutes old) raises nothing; the first live line after the
    // catch-up with a new key does.
    let dir = TempDir::new().unwrap();
    let eve = dir.path().join("eve.json");
    let store = open(&dir);
    meta_set(&store.reader().unwrap(), "seed_state", "done").unwrap();
    let now = Utc::now();
    let mut lines = String::new();
    for h in (0..80i64).rev() {
        let t = now - Duration::hours(h) - Duration::minutes(5);
        // Known pair, and each hour a port never seen before.
        lines.push_str(&eve_flow("10.0.0.1", "10.0.0.2", 22, t));
        lines.push_str(&eve_flow("10.0.0.1", "10.0.0.2", 1000 + h as u16, t));
    }
    std::fs::write(&eve, lines).unwrap();
    let store = Arc::new(Mutex::new(store));
    let health = Arc::new(HealthCounters::new(dir.path().join("data")));
    let (tx, rx) = watch::channel(false);
    let mut cfg = CollectorConfig::new(eve.clone(), "suricata".into(), nets());
    cfg.backfill = true;
    cfg.idle_sleep = StdDuration::from_millis(20);
    cfg.missing_retry = StdDuration::from_millis(20);
    cfg.stop = Some(rx);
    cfg.alert_fold_every = Duration::zero();
    let h = tokio::spawn(run_collector(cfg, store.clone(), health.clone()));
    let count = |q: &str| -> i64 {
        store
            .lock()
            .unwrap()
            .reader()
            .unwrap()
            .query_row(q, [], |r| r.get(0))
            .unwrap()
    };
    let wait = |n: i64| {
        let count = &count;
        async move {
            for _ in 0..500 {
                if count("SELECT count(*) FROM flows") == n {
                    return;
                }
                tokio::time::sleep(StdDuration::from_millis(20)).await;
            }
            panic!("flows never reached {n}");
        }
    };
    wait(160).await;
    // Caught up (idle ticks follow the last commit).
    for _ in 0..500 {
        if health.snapshot().caught_up {
            break;
        }
        tokio::time::sleep(StdDuration::from_millis(20)).await;
    }
    assert!(count("SELECT count(*) FROM baseline_meta WHERE key LIKE 'learned_hour:%'") >= 72);
    assert_eq!(count("SELECT count(*) FROM baseline_alerts"), 0);
    let mut f = std::fs::OpenOptions::new().append(true).open(&eve).unwrap();
    std::io::Write::write_all(
        &mut f,
        eve_flow("10.0.0.1", "10.0.0.2", 9999, Utc::now()).as_bytes(),
    )
    .unwrap();
    wait(161).await;
    tx.send(true).unwrap();
    tokio::time::timeout(StdDuration::from_secs(10), h)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        count("SELECT count(*) FROM baseline_alerts WHERE key = 'tcp/9999'"),
        2
    );
    assert_eq!(count("SELECT count(*) FROM baseline_alerts"), 2);
}

#[test]
fn alert_occurrences_fold_at_most_every_30_s() {
    let mut r = rig(PAST_LEARNING);
    r.state
        .set_alert_fold_every(netmap_server::baseline::state::ALERT_FOLD_EVERY);
    let now = r.now;
    let svc = |r: &Rig| {
        r.alerts_of("10.0.0.2")
            .into_iter()
            .find(|a| a.kind == "new_service")
            .map(|a| a.count)
    };
    // First batch after a load: folded at once.
    r.feed(&[flow("10.0.0.1", "10.0.0.2", 445, true, now)]);
    assert_eq!(svc(&r), Some(1));
    // 10 s later: logged, not folded yet.
    r.now = now + Duration::seconds(10);
    r.feed(&[flow("10.0.0.1", "10.0.0.2", 445, true, r.now)]);
    assert_eq!(svc(&r), Some(1));
    assert_eq!(r.sql("SELECT count(*) FROM baseline_alert_log"), 2); // service and contacted port
    // 31 s after the fold: both folded, the log is empty.
    r.now = now + Duration::seconds(31);
    r.feed(&[flow("10.0.0.1", "10.0.0.2", 445, true, r.now)]);
    assert_eq!(svc(&r), Some(3));
    assert_eq!(r.sql("SELECT count(*) FROM baseline_alert_log"), 0);
    let a = r.alerts_of("10.0.0.2");
    assert_eq!(a[0].evidence.len(), 2);
}

// ------------------------------------- back-fill progress across restarts

fn sql(store: &Arc<Mutex<Store>>, q: &str) -> i64 {
    store
        .lock()
        .unwrap()
        .reader()
        .unwrap()
        .query_row(q, [], |r| r.get(0))
        .unwrap()
}

async fn wait_for(store: &Arc<Mutex<Store>>, q: &str, n: i64) {
    for _ in 0..500 {
        if sql(store, q) == n {
            return;
        }
        tokio::time::sleep(StdDuration::from_millis(20)).await;
    }
    panic!("{q} never reached {n}");
}

async fn wait_caught_up(health: &HealthCounters) {
    for _ in 0..500 {
        if health.snapshot().caught_up {
            return;
        }
        tokio::time::sleep(StdDuration::from_millis(20)).await;
    }
    panic!("never caught up");
}

fn collector_cfg(eve: &std::path::Path, rx: watch::Receiver<bool>) -> CollectorConfig {
    let mut cfg = CollectorConfig::new(eve.to_path_buf(), "suricata".into(), nets());
    cfg.idle_sleep = StdDuration::from_millis(20);
    cfg.missing_retry = StdDuration::from_millis(20);
    cfg.stop = Some(rx);
    cfg.alert_fold_every = Duration::zero();
    cfg
}

/// A seeded store and an `eve.json` of 80 h (160 flows): a known pair and,
/// each hour, a port never seen before. Learning completes inside it, so
/// its last ports would alert if the back-fill were not learn-only.
fn backfill_rig() -> (TempDir, std::path::PathBuf, Arc<Mutex<Store>>) {
    let dir = TempDir::new().unwrap();
    let eve = dir.path().join("eve.json");
    let store = open(&dir);
    meta_set(&store.reader().unwrap(), "seed_state", "done").unwrap();
    let now = Utc::now();
    let mut lines = String::new();
    for h in (0..80i64).rev() {
        let t = now - Duration::hours(h) - Duration::minutes(5);
        lines.push_str(&eve_flow("10.0.0.1", "10.0.0.2", 22, t));
        lines.push_str(&eve_flow("10.0.0.1", "10.0.0.2", 1000 + h as u16, t));
    }
    std::fs::write(&eve, lines).unwrap();
    (dir, eve, Arc::new(Mutex::new(store)))
}

const FLOWS: &str = "SELECT count(*) FROM flows";
const PENDING: &str = "SELECT count(*) FROM baseline_meta WHERE key = 'backfill_pending'";

/// After the catch-up: nothing raised, the flag cleared; then a live line
/// with a new port alerts.
async fn assert_learned_then_live(
    store: &Arc<Mutex<Store>>,
    health: &HealthCounters,
    eve: &std::path::Path,
) {
    wait_for(store, FLOWS, 160).await;
    wait_caught_up(health).await;
    wait_for(store, PENDING, 0).await;
    assert!(
        sql(
            store,
            "SELECT count(*) FROM baseline_meta WHERE key LIKE 'learned_hour:%'"
        ) >= 72
    );
    assert_eq!(sql(store, "SELECT count(*) FROM baseline_alerts"), 0);
    let mut f = std::fs::OpenOptions::new().append(true).open(eve).unwrap();
    std::io::Write::write_all(
        &mut f,
        eve_flow("10.0.0.1", "10.0.0.2", 9999, Utc::now()).as_bytes(),
    )
    .unwrap();
    wait_for(store, FLOWS, 161).await;
    wait_for(
        store,
        "SELECT count(*) FROM baseline_alerts WHERE key = 'tcp/9999'",
        2,
    )
    .await;
    assert_eq!(sql(store, "SELECT count(*) FROM baseline_alerts"), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn backfill_restart_midway_stays_learn_only() {
    let (dir, eve, store) = backfill_rig();
    let health = Arc::new(HealthCounters::new(dir.path().join("data")));
    // First run: stop requested up front, so exactly one tick (one batch
    // of 40 lines) commits, then the process "dies".
    let (_tx, rx) = watch::channel(true);
    let mut cfg = collector_cfg(&eve, rx);
    cfg.backfill = true;
    cfg.batch_lines = 40;
    tokio::time::timeout(
        StdDuration::from_secs(10),
        run_collector(cfg, store.clone(), health.clone()),
    )
    .await
    .unwrap();
    assert_eq!(sql(&store, FLOWS), 40);
    assert_eq!(sql(&store, PENDING), 1);
    // Restart on the same store: a checkpoint exists (plan `Start`), the
    // stored flag keeps it learn-only until the end of the file.
    let (tx, rx) = watch::channel(false);
    let mut cfg = collector_cfg(&eve, rx);
    cfg.backfill = true;
    cfg.batch_lines = 40;
    let h = tokio::spawn(run_collector(cfg, store.clone(), health.clone()));
    assert_learned_then_live(&store, &health, &eve).await;
    tx.send(true).unwrap();
    tokio::time::timeout(StdDuration::from_secs(10), h)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn backfill_read_error_stays_learn_only() {
    let (dir, eve, store) = backfill_rig();
    let health = Arc::new(HealthCounters::new(dir.path().join("data")));
    let (tx, rx) = watch::channel(false);
    let mut cfg = collector_cfg(&eve, rx);
    cfg.backfill = true;
    cfg.batch_lines = 40;
    // Reads 1 and 2 commit a batch each; read 3 fails: reopened at the
    // checkpoint (plan `Start`) in the middle of the back-fill.
    cfg.fail_read_at
        .store(3, std::sync::atomic::Ordering::Relaxed);
    let fault = cfg.fail_read_at.clone();
    let h = tokio::spawn(run_collector(cfg, store.clone(), health.clone()));
    assert_learned_then_live(&store, &health, &eve).await;
    assert_eq!(fault.load(std::sync::atomic::Ordering::Relaxed), 0);
    tx.send(true).unwrap();
    tokio::time::timeout(StdDuration::from_secs(10), h)
        .await
        .unwrap()
        .unwrap();
}

fn seeded_store(dir: &TempDir, now: DateTime<Utc>) -> Store {
    let store = open(dir);
    {
        let c = store.reader().unwrap();
        meta_set(&c, "seed_state", "done").unwrap();
        for h in 0..72 {
            let t = (now - Duration::days(9) + Duration::hours(h))
                .format("%Y-%m-%dT%H:00:00Z")
                .to_string();
            meta_set(&c, &format!("learned_hour:{t}"), "1").unwrap();
        }
        for h in ["10.0.0.1", "10.0.0.2"] {
            know(&c, h, "host", "", "learned", now - Duration::days(10));
        }
    }
    store
}

const LOG: &str = "SELECT count(*) FROM baseline_alert_log";
const CP: &str = r#"SELECT "offset"::BIGINT FROM ingest_state"#;
const CP_AT: &str = "SELECT epoch_us(updated_at) FROM ingest_state";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_collector_folds_once_in_an_empty_batch() {
    let dir = TempDir::new().unwrap();
    let eve = dir.path().join("eve.json");
    let now = Utc::now();
    let store = Arc::new(Mutex::new(seeded_store(&dir, now)));
    std::fs::write(&eve, eve_flow("10.0.0.1", "10.0.0.2", 445, now)).unwrap();
    let health = Arc::new(HealthCounters::new(dir.path().join("data")));
    let (tx, rx) = watch::channel(false);
    let mut cfg = collector_cfg(&eve, rx);
    cfg.start = Some(StartAt::Beginning);
    cfg.alert_fold_every = Duration::seconds(2);
    let h = tokio::spawn(run_collector(cfg, store.clone(), health.clone()));
    // The first batch folds at once (no fold yet).
    wait_for(&store, "SELECT count(*) FROM baseline_alerts", 2).await;
    // A repeat inside the interval: logged, not folded.
    let mut f = std::fs::OpenOptions::new().append(true).open(&eve).unwrap();
    std::io::Write::write_all(
        &mut f,
        eve_flow("10.0.0.1", "10.0.0.2", 445, Utc::now()).as_bytes(),
    )
    .unwrap();
    wait_for(&store, FLOWS, 2).await;
    assert_eq!(sql(&store, LOG), 2);
    let offset = sql(&store, CP);
    let line_commit = sql(&store, CP_AT);
    // No more lines: the idle collector folds once the interval passed.
    wait_for(&store, LOG, 0).await;
    assert_eq!(
        sql(&store, "SELECT sum(count)::BIGINT FROM baseline_alerts"),
        4
    );
    assert_eq!(sql(&store, CP), offset, "the fold keeps the checkpoint");
    let fold_commit = sql(&store, CP_AT);
    assert!(fold_commit > line_commit, "the fold is its own commit");
    // Later idle ticks (well past another interval) commit nothing.
    tokio::time::sleep(StdDuration::from_millis(2500)).await;
    assert_eq!(sql(&store, CP_AT), fold_commit);
    tx.send(true).unwrap();
    tokio::time::timeout(StdDuration::from_secs(10), h)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unfolded_log_left_by_a_previous_run_folds_when_idle() {
    let dir = TempDir::new().unwrap();
    let eve = dir.path().join("eve.json");
    let now = Utc::now();
    let store = seeded_store(&dir, now);
    // An occurrence logged by a previous run that stopped before its fold.
    store
        .reader()
        .unwrap()
        .execute(
            "INSERT INTO baseline_alert_log VALUES (?::UHUGEINT, 'new_service', 'tcp/445', 'service', \
             ?::TIMESTAMPTZ, ?::TIMESTAMPTZ, 1, '{}', '{}', true, NULL)",
            duckdb::params![
                ip("10.0.0.2").to_string(),
                now.to_rfc3339(),
                now.to_rfc3339()
            ],
        )
        .unwrap();
    std::fs::write(&eve, "").unwrap();
    let store = Arc::new(Mutex::new(store));
    let health = Arc::new(HealthCounters::new(dir.path().join("data")));
    let (tx, rx) = watch::channel(false);
    let mut cfg = collector_cfg(&eve, rx);
    cfg.start = Some(StartAt::Beginning);
    let h = tokio::spawn(run_collector(cfg, store.clone(), health.clone()));
    // No eve line ever arrives: folded on an idle tick.
    wait_for(&store, LOG, 0).await;
    assert_eq!(
        sql(
            &store,
            "SELECT count(*) FROM baseline_alerts WHERE key = 'tcp/445'"
        ),
        1
    );
    tx.send(true).unwrap();
    tokio::time::timeout(StdDuration::from_secs(10), h)
        .await
        .unwrap()
        .unwrap();
}

const EVE_OPEN: &str = "SELECT count(*) FROM baseline_eve_missing WHERE end_ts IS NULL";
const EVE_ALL: &str = "SELECT count(*) FROM baseline_eve_missing";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn eve_missing_interval_is_persisted_across_a_restart() {
    let dir = TempDir::new().unwrap();
    let eve = dir.path().join("eve.json");
    let store = Arc::new(Mutex::new(seeded_store(&dir, Utc::now())));
    let run = |store: Arc<Mutex<Store>>| {
        let (tx, rx) = watch::channel(false);
        let mut cfg = collector_cfg(&eve, rx);
        cfg.start = Some(StartAt::Beginning);
        let health = Arc::new(HealthCounters::new(dir.path().join("data")));
        (tx, tokio::spawn(run_collector(cfg, store, health)))
    };
    // eve.json missing: one open interval.
    let (tx, h) = run(store.clone());
    wait_for(&store, EVE_OPEN, 1).await;
    tx.send(true).unwrap();
    h.await.unwrap();
    // Restart (store reopened) while still missing: the same interval.
    drop(store);
    let store = Arc::new(Mutex::new(open(&dir)));
    assert_eq!(sql(&store, EVE_OPEN), 1);
    let (tx, h) = run(store.clone());
    tokio::time::sleep(StdDuration::from_millis(300)).await;
    assert_eq!(sql(&store, EVE_ALL), 1);
    assert_eq!(sql(&store, EVE_OPEN), 1);
    // Missing for a while (a rotation blip under 30 s would be forgotten).
    store
        .lock()
        .unwrap()
        .reader()
        .unwrap()
        .execute_batch("UPDATE baseline_eve_missing SET start_ts = start_ts - INTERVAL 10 MINUTE")
        .unwrap();
    // The file appears: the interval is closed.
    std::fs::write(&eve, "").unwrap();
    wait_for(&store, EVE_OPEN, 0).await;
    assert_eq!(sql(&store, EVE_ALL), 1);
    tx.send(true).unwrap();
    h.await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fold_by_another_writer_leaves_no_empty_commit() {
    let dir = TempDir::new().unwrap();
    let eve = dir.path().join("eve.json");
    let now = Utc::now();
    let store = Arc::new(Mutex::new(seeded_store(&dir, now)));
    std::fs::write(&eve, eve_flow("10.0.0.1", "10.0.0.2", 445, now)).unwrap();
    let health = Arc::new(HealthCounters::new(dir.path().join("data")));
    let (tx, rx) = watch::channel(false);
    let mut cfg = collector_cfg(&eve, rx);
    cfg.start = Some(StartAt::Beginning);
    cfg.alert_fold_every = Duration::seconds(2);
    let h = tokio::spawn(run_collector(cfg, store.clone(), health.clone()));
    wait_for(&store, "SELECT count(*) FROM baseline_alerts", 2).await;
    let mut f = std::fs::OpenOptions::new().append(true).open(&eve).unwrap();
    std::io::Write::write_all(
        &mut f,
        eve_flow("10.0.0.1", "10.0.0.2", 445, Utc::now()).as_bytes(),
    )
    .unwrap();
    wait_for(&store, FLOWS, 2).await;
    assert_eq!(sql(&store, LOG), 2);
    let line_commit = sql(&store, CP_AT);
    // The maintenance loop (volume hour) folds the log meanwhile.
    {
        let st = store.lock().unwrap();
        let mut c = st.reader().unwrap();
        let t = c.transaction().unwrap();
        netmap_server::baseline::store::fold_alerts(&t, Utc::now()).unwrap();
        t.commit().unwrap();
    }
    assert_eq!(sql(&store, LOG), 0);
    // The collector's fold comes due: nothing to fold, nothing committed.
    tokio::time::sleep(StdDuration::from_millis(3000)).await;
    assert_eq!(sql(&store, CP_AT), line_commit);
    assert_eq!(
        sql(&store, "SELECT sum(count)::BIGINT FROM baseline_alerts"),
        4
    );
    tx.send(true).unwrap();
    tokio::time::timeout(StdDuration::from_secs(10), h)
        .await
        .unwrap()
        .unwrap();
}

// ------------------------- new_dst_port: one open alert per host (user decision 2026-12-12)

fn dst_port_alerts(r: &Rig, host: &str) -> Vec<Alert> {
    r.alerts_of(host)
        .into_iter()
        .filter(|a| a.kind == "new_dst_port")
        .collect()
}

#[test]
fn new_dst_ports_of_a_host_share_one_open_alert() {
    let mut r = rig(PAST_LEARNING);
    let now = r.now;
    r.feed(&[flow(
        "10.0.0.1",
        "10.0.0.2",
        1001,
        true,
        now - Duration::minutes(10),
    )]);
    // Another new port, later: appended to the open alert.
    r.feed(&[flow(
        "10.0.0.1",
        "10.0.0.2",
        1002,
        true,
        now - Duration::minutes(5),
    )]);
    let a = dst_port_alerts(&r, "10.0.0.1");
    assert_eq!(a.len(), 1, "{a:?}");
    assert_eq!(a[0].key, "tcp/1001,tcp/1002");
    assert_eq!(a[0].count, 2);
    assert_eq!(a[0].evidence.len(), 2);
    assert_eq!(a[0].evidence[0]["dst_port"], 1001);
    assert_eq!(a[0].evidence[1]["dst_port"], 1002);
    // Two more new ports in one batch, and a repeat of a listed one.
    r.feed(&[
        flow(
            "10.0.0.1",
            "10.0.0.2",
            1004,
            true,
            now - Duration::minutes(2),
        ),
        flow(
            "10.0.0.1",
            "10.0.0.2",
            1003,
            true,
            now - Duration::minutes(3),
        ),
        flow("10.0.0.1", "10.0.0.2", 1001, true, now),
    ]);
    let a = dst_port_alerts(&r, "10.0.0.1");
    assert_eq!(a.len(), 1, "{a:?}");
    assert_eq!(a[0].key, "tcp/1001,tcp/1002,tcp/1003,tcp/1004");
    assert_eq!(a[0].count, 5);
    assert_eq!(a[0].evidence[0]["dst_port"], 1001);
    // Latest: the repeat of 1001 at `now`.
    assert_eq!(a[0].evidence[1]["dst_port"], 1001);
    // Other kinds are unchanged: one new_service per served port.
    let svc: Vec<Alert> = r
        .alerts_of("10.0.0.2")
        .into_iter()
        .filter(|a| a.kind == "new_service")
        .collect();
    assert_eq!(svc.len(), 4);
}

#[test]
fn first_new_dst_ports_in_one_batch_open_one_alert() {
    let mut r = rig(PAST_LEARNING);
    let now = r.now;
    r.feed(&[
        flow("10.0.0.1", "10.0.0.2", 2002, true, now),
        flow(
            "10.0.0.1",
            "10.0.0.2",
            2001,
            true,
            now - Duration::seconds(1),
        ),
        flow("10.0.0.2", "10.0.0.1", 2003, true, now),
    ]);
    let a = dst_port_alerts(&r, "10.0.0.1");
    assert_eq!(a.len(), 1, "{a:?}");
    // Ports in order of first sight.
    assert_eq!(a[0].key, "tcp/2001,tcp/2002");
    assert_eq!(a[0].count, 2);
    // Another host has its own alert.
    let b = dst_port_alerts(&r, "10.0.0.2");
    assert_eq!(b.len(), 1, "{b:?}");
    assert_eq!(b[0].key, "tcp/2003");
}

#[test]
fn new_dst_port_after_traitee_opens_a_new_alert() {
    let mut r = rig(PAST_LEARNING);
    let now = r.now;
    r.feed(&[flow(
        "10.0.0.1",
        "10.0.0.2",
        3001,
        true,
        now - Duration::minutes(10),
    )]);
    r.store
        .reader()
        .unwrap()
        .execute_batch("UPDATE baseline_alerts SET status = 'traitee'")
        .unwrap();
    r.feed(&[flow(
        "10.0.0.1",
        "10.0.0.2",
        3002,
        true,
        now - Duration::minutes(5),
    )]);
    // A repeat of the handled port is not counted in the new alert.
    r.feed(&[flow("10.0.0.1", "10.0.0.2", 3001, true, now)]);
    let a = dst_port_alerts(&r, "10.0.0.1");
    assert_eq!(a.len(), 2, "{a:?}");
    assert_eq!(
        (a[0].key.as_str(), a[0].status.as_str(), a[0].count),
        ("tcp/3001", "traitee", 1)
    );
    assert_eq!(
        (a[1].key.as_str(), a[1].status.as_str(), a[1].count),
        ("tcp/3002", "nouvelle", 1)
    );
    // `vue` is still open: a repeat of its port leaves it `vue`…
    r.store
        .reader()
        .unwrap()
        .execute_batch("UPDATE baseline_alerts SET status = 'vue' WHERE status = 'nouvelle'")
        .unwrap();
    r.feed(&[flow("10.0.0.1", "10.0.0.2", 3002, true, now)]);
    let a = dst_port_alerts(&r, "10.0.0.1");
    assert_eq!(
        (a[1].key.as_str(), a[1].status.as_str(), a[1].count),
        ("tcp/3002", "vue", 2)
    );
    // …and a new port is appended to it and makes it `nouvelle` again:
    // nobody has seen that port yet.
    r.feed(&[flow("10.0.0.1", "10.0.0.2", 3003, true, now)]);
    let a = dst_port_alerts(&r, "10.0.0.1");
    assert_eq!(a.len(), 2, "{a:?}");
    assert_eq!(
        (a[1].key.as_str(), a[1].status.as_str(), a[1].count),
        ("tcp/3002,tcp/3003", "nouvelle", 3)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn backfill_first_batch_retried_still_clears_the_flag() {
    // The first back-fill batch (which records BACKFILL_PENDING) fails and
    // is retried: the flag must still be cleared at the end of the file.
    let (dir, eve, store) = backfill_rig();
    store.lock().unwrap().fail_next_commit();
    let health = Arc::new(HealthCounters::new(dir.path().join("data")));
    let (tx, rx) = watch::channel(false);
    let mut cfg = collector_cfg(&eve, rx);
    cfg.backfill = true;
    // Two batches: the failed first one (retried), then the one reaching
    // the end of the file.
    cfg.batch_lines = 120;
    let h = tokio::spawn(run_collector(cfg, store.clone(), health.clone()));
    assert_learned_then_live(&store, &health, &eve).await;
    tx.send(true).unwrap();
    tokio::time::timeout(StdDuration::from_secs(10), h)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(sql(&store, PENDING), 0);
}
