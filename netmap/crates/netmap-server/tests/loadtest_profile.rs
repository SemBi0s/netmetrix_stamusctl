//! Task 19 diagnostics on a real data dir (not run by default).
//! `NETMAP_PROFILE_DIR=<copy of a data dir> cargo test --release -p netmap-server
//!  --test loadtest_profile -- --ignored --nocapture` (store sizes, graph and
//! networks timings, DuckDB per-statement profile on stdout).
use std::path::PathBuf;
use std::time::Instant;

use chrono::{Duration, Utc};
use netmap_server::net::Networks;
use netmap_server::query::Params;
use netmap_server::query::dashboards::{GRAPH_MAX_EDGES, graph, networks};
use netmap_server::store::{Store, StoreConfig};

#[test]
#[ignore]
fn profile_real_store() {
    let dir = PathBuf::from(std::env::var("NETMAP_PROFILE_DIR").expect("NETMAP_PROFILE_DIR"));
    let store = Store::open(&StoreConfig {
        data_dir: dir.clone(),
        memory_limit: "512MB".into(),
        threads: 2,
    })
    .unwrap();
    let c = store.reader().unwrap();
    for sql in [
        "SELECT table_name, estimated_size, column_count FROM duckdb_tables() ORDER BY 2 DESC",
        "SELECT database_size, block_size, total_blocks, used_blocks, free_blocks, wal_size FROM pragma_database_size()",
    ] {
        let mut st = c.prepare(sql).unwrap();
        let mut rows = st.query([]).unwrap();
        let n = rows.as_ref().unwrap().column_count();
        while let Some(r) = rows.next().unwrap() {
            let v: Vec<String> = (0..n)
                .map(|i| format!("{:?}", r.get::<_, duckdb::types::Value>(i).unwrap()))
                .collect();
            println!("{}", v.join("\t"));
        }
    }
    let nets = Networks::parse(
        &std::env::var("NETMAP_HOMENET")
            .unwrap_or("192.168.0.0/16,10.0.0.0/8,172.16.0.0/12".into()),
        &std::env::var("NETMAP_NETWORKS").unwrap_or_default(),
    )
    .unwrap();
    let to = std::env::var("NETMAP_PROFILE_TO")
        .ok()
        .map(|s| s.parse().unwrap())
        .unwrap_or_else(Utc::now);
    let p = Params::new("live", to - Duration::hours(24), to);
    let group = std::env::var("NETMAP_PROFILE_GROUP").unwrap_or("10.0.0.0/24".into());
    let time = |name: &str, f: &mut dyn FnMut() -> usize| {
        let mut v = Vec::new();
        let mut n = 0;
        for _ in 0..10 {
            let t = Instant::now();
            n = f();
            v.push(t.elapsed().as_millis());
        }
        v.sort();
        println!("{name}: median {} ms, max {} ms, size {n}", v[5], v[9]);
    };
    time("graph", &mut || {
        let g = graph(&c, &dir, &p, &nets, 300, GRAPH_MAX_EDGES).unwrap();
        println!("  nodes {} edges {}", g.nodes.len(), g.edges.len());
        serde_json::to_vec(&g).unwrap().len()
    });
    time("networks", &mut || {
        serde_json::to_vec(&networks(&c, &dir, &p, &nets, None).unwrap())
            .unwrap()
            .len()
    });
    time(&format!("networks group={group}"), &mut || {
        let r = networks(&c, &dir, &p, &nets, Some(&group)).unwrap();
        serde_json::to_vec(&r).unwrap().len()
    });
    // DuckDB's own per-statement profile, printed to stdout.
    c.execute_batch("PRAGMA enable_profiling='query_tree';")
        .unwrap();
    println!("=== PROFILE graph");
    graph(&c, &dir, &p, &nets, 300, GRAPH_MAX_EDGES).unwrap();
    println!("=== PROFILE group");
    networks(&c, &dir, &p, &nets, Some(&group)).unwrap();
}
