//! netmap must work air-gapped: DuckDB must never download or install an
//! extension (ICU, Parquet, ...). Own test binary because it changes `HOME`.

use std::path::Path;

use netmap_server::store::{Batch, Checkpoint, RollupDelta, Store, StoreConfig};
use tempfile::TempDir;

fn files_under(dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                out.extend(files_under(&p));
            } else {
                out.push(p.display().to_string());
            }
        }
    }
    out
}

#[test]
fn no_extension_is_fetched_or_installed() {
    let home = TempDir::new().unwrap();
    // SAFETY: this test binary has a single test; no other thread reads env.
    unsafe {
        std::env::set_var("HOME", home.path());
        for v in ["XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME"] {
            std::env::set_var(v, home.path().join(v));
        }
    }
    let data = TempDir::new().unwrap();
    let mut s = Store::open(&StoreConfig {
        data_dir: data.path().to_path_buf(),
        memory_limit: "256MB".into(),
        threads: 1,
    })
    .unwrap();
    s.write_batch(&Batch {
        events: vec![],
        rollups: RollupDelta::default(),
        baseline: Default::default(),
        checkpoint: Checkpoint {
            path: "/eve.json".into(),
            inode: 1,
            offset: 10,
        },
    })
    .unwrap();

    let c = s.reader().unwrap();
    // Autoload and autoinstall are both off: a missing extension fails loudly
    // instead of being fetched.
    for setting in ["autoload_known_extensions", "autoinstall_known_extensions"] {
        let on: bool = c
            .query_row(&format!("SELECT current_setting('{setting}')"), [], |r| {
                r.get(0)
            })
            .unwrap();
        assert!(!on, "{setting} must be false");
    }
    // Parquet and time zones (ICU) work from the statically linked build.
    let pq = data.path().join("t.parquet");
    c.execute_batch(&format!(
        "COPY (SELECT 1 AS x) TO '{}' (FORMAT parquet)",
        pq.display()
    ))
    .unwrap();
    let x: i32 = c
        .query_row(
            &format!("SELECT x FROM read_parquet('{}')", pq.display()),
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(x, 1);
    let tz: String = c
        .query_row("SELECT current_setting('TimeZone')", [], |r| r.get(0))
        .unwrap();
    assert_eq!(tz, "UTC");
    let local: String = c
        .query_row(
            "SELECT strftime(TIMESTAMPTZ '2026-12-08 10:00:00+00' AT TIME ZONE 'Europe/Paris', '%H')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(local, "11");

    let installed = files_under(&home.path().join(".duckdb"));
    assert!(installed.is_empty(), "extensions installed: {installed:?}");
    assert!(
        files_under(home.path()).is_empty(),
        "unexpected files under HOME: {:?}",
        files_under(home.path())
    );
}
