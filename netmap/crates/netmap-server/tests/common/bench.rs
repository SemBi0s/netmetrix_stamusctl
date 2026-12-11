//! Synthetic 1 M-flow stores and timing helpers for the ignored p95 benches
//! (query_dashboards, query_host).

use std::time::Instant;

use chrono::Duration;

use super::{fixture_networks, now};

/// Synthetic traffic for the benches.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Profile {
    /// Every flow a random (client, server, service): almost no two flows
    /// share a rollup row (≈ 1 M `conv_1m` rows for 1 M flows).
    WorstCase,
    /// Heavily recurring pairs: 20 % of 2 000 clients make 80 % of the
    /// flows, each to its resolver, 3 favourite SaaS endpoints and one
    /// internal server, plus a 10 % long tail to 20 000 externals.
    Realistic,
}

/// (src, dst, proto, dst_port, app) of flow number `r` (a random u64).
pub fn bench_flow(
    profile: Profile,
    r: u64,
) -> (u128, u128, &'static str, u16, Option<&'static str>) {
    const SERVICES: [(&str, u16, Option<&str>); 8] = [
        ("TCP", 443, Some("tls")),
        ("TCP", 445, Some("smb")),
        ("UDP", 53, Some("dns")),
        ("TCP", 80, Some("http")),
        ("TCP", 22, Some("ssh")),
        ("UDP", 123, Some("ntp")),
        ("TCP", 3389, Some("rdp")),
        ("TCP", 8443, None),
    ];
    let ext = |x: u64| {
        parse(&format!(
            "45.{}.{}.{}",
            10 + x / 65_536,
            (x / 256) % 256,
            x % 256
        ))
    };
    match profile {
        Profile::WorstCase => {
            let src = parse(&format!("10.0.{}.{}", 2 + (r % 8), (r >> 8) % 250 + 1));
            let dst = if (r >> 16).is_multiple_of(3) {
                parse(&format!("10.0.1.{}", (r >> 20) % 200 + 1))
            } else {
                ext((r >> 20) % 20_000)
            };
            let (proto, port, app) = SERVICES[((r >> 40) % 8) as usize];
            (src, dst, proto, port, app)
        }
        Profile::Realistic => {
            let client = if !r.is_multiple_of(5) {
                (r >> 3) % 400
            } else {
                (r >> 3) % 2_000
            };
            let src = parse(&format!("10.0.{}.{}", 2 + client / 250, client % 250 + 1));
            match (r >> 24) % 20 {
                // 40 %: DNS to the client's resolver.
                0..=7 => (
                    src,
                    parse(&format!("10.0.1.{}", 53 + client % 2)),
                    "UDP",
                    53,
                    Some("dns"),
                ),
                // 30 %: HTTPS to one of 3 favourite SaaS endpoints (of 50).
                8..=13 => (
                    src,
                    ext((client * 7 + (r >> 32) % 3) % 50),
                    "TCP",
                    443,
                    Some("tls"),
                ),
                // 15 %: the client's internal server (of 20).
                14..=16 => {
                    let (proto, port, app) = [
                        ("TCP", 445, Some("smb")),
                        ("TCP", 389, Some("ldap")),
                        ("TCP", 88, Some("krb5")),
                    ][((r >> 40) % 3) as usize];
                    (
                        src,
                        parse(&format!("10.0.1.{}", 100 + client % 20)),
                        proto,
                        port,
                        app,
                    )
                }
                // 5 %: NTP to 2 public servers.
                17 => (src, ext(60 + client % 2), "UDP", 123, Some("ntp")),
                // 10 %: long tail.
                _ => (src, ext(100 + (r >> 32) % 20_000), "TCP", 443, Some("tls")),
            }
        }
    }
}

/// A store with 1 M flows (rollups, hosts and names; with `raw`, the raw
/// `flows` rows too) over the last 24 h before [`now`], the previous day
/// archived to Parquet.
pub fn bench_store(
    profile: Profile,
    raw: bool,
) -> (tempfile::TempDir, netmap_server::store::Store) {
    use std::sync::Arc;

    use netmap_server::eve::{Event, FlowEv};
    use netmap_server::rollup::Aggregator;
    use netmap_server::store::{Batch, Checkpoint, Store, StoreConfig};

    let dir = tempfile::TempDir::new().unwrap();
    let mut store = Store::open(&StoreConfig {
        data_dir: dir.path().to_path_buf(),
        memory_limit: "512MB".into(),
        threads: 2,
    })
    .unwrap();
    let nets = fixture_networks();
    let n_flows: u64 = 1_000_000;
    let start = now() - Duration::hours(24);
    let gen_t = Instant::now();
    let mut rng: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut next = || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
    };
    let chunk = 100_000u64;
    for (batch_no, c0) in (0..n_flows).step_by(chunk as usize).enumerate() {
        let mut a = Aggregator::new(Arc::new(nets.clone()));
        let mut events = Vec::new();
        for i in c0..c0 + chunk {
            let r = next();
            let (src, dst, proto, port, app) = bench_flow(profile, r);
            let end = start + Duration::milliseconds((i * 86_400_000 / n_flows) as i64);
            let ev = Event::Flow(FlowEv {
                dataset: "live".into(),
                ts: end,
                ts_start: end,
                ts_end: end,
                src_ip: src,
                dst_ip: dst,
                flow_id: None,
                src_port: Some(30_000 + (r >> 48) as u16 % 30_000),
                dst_port: Some(port),
                proto: proto.into(),
                app_proto: app.map(str::to_owned),
                pkts_ts: 4,
                pkts_tc: 4,
                bytes_ts: 100 + (r >> 33) % 100_000,
                bytes_tc: 100 + (r >> 13) % 500_000,
                state: None,
                reason: None,
                alerted: false,
                community_id: None,
                src_mac: None,
                dst_mac: None,
            });
            a.add(&ev);
            if raw {
                events.push(ev);
            }
        }
        store
            .write_batch(&Batch {
                rollups: a.drain(),
                events,
                baseline: Default::default(),
                checkpoint: Checkpoint {
                    path: "/eve.json".into(),
                    inode: 1,
                    offset: batch_no as u64 + 1,
                },
            })
            .unwrap();
    }
    store.roll_over(now()).unwrap();
    let c = store.reader().unwrap();
    let rows = |t: &str| -> i64 {
        c.query_row(&format!("SELECT count(*) FROM v_{t}"), [], |r| r.get(0))
            .unwrap()
    };
    println!(
        "{profile:?}: {n_flows} flows -> {} raw / {} conv_1m / {} conv_1h / {} host_1m rows in {:?}",
        rows("flows"),
        rows("conv_1m"),
        rows("conv_1h"),
        rows("host_1m"),
        gen_t.elapsed()
    );
    (dir, store)
}

/// p95 of `n` runs of `f` (nearest rank), with min and median.
pub fn p95(
    n: usize,
    mut f: impl FnMut(),
) -> (
    std::time::Duration,
    std::time::Duration,
    std::time::Duration,
) {
    let mut times: Vec<_> = (0..n)
        .map(|_| {
            let t0 = Instant::now();
            f();
            t0.elapsed()
        })
        .collect();
    times.sort();
    let rank = (n * 95).div_ceil(100) - 1;
    (times[0], times[n / 2], times[rank])
}

fn parse(s: &str) -> u128 {
    netmap_server::net::parse_ip(s).unwrap()
}
