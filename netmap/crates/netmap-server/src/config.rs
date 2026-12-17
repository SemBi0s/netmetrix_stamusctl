//! Server configuration from the environment (Global Constraints, spec §5.7).
//!
//! | Variable | Default |
//! |---|---|
//! | `NETMAP_EVE_PATH` | `/var/log/suricata/eve.json` |
//! | `NETMAP_DATA_DIR` | `/data` |
//! | `NETMAP_HOMENET` | `192.168.0.0/16,10.0.0.0/8,172.16.0.0/12` (Suricata's) |
//! | `NETMAP_NETWORKS` | empty (`"CIDR=Nom,…"`) |
//! | `NETMAP_LIVE_SENSOR` | `suricata` |
//! | `NETMAP_RETENTION_RAW_DAYS` | 30 |
//! | `NETMAP_RETENTION_MINUTE_DAYS` | 7 |
//! | `NETMAP_RETENTION_HOUR_DAYS` | 365 |
//! | `NETMAP_RETENTION_REPLAY_DAYS` | 30 |
//! | `NETMAP_COLD_AFTER_DAYS` | 7 (`0` disables packing; 1 to 6 refused) |
//! | `NETMAP_DUCKDB_MEMORY_LIMIT` (or the template's `NETMAP_MEMORY_LIMIT`) | `512MB` |
//! | `NETMAP_GRAPH_MAX_EDGES` | 2500 |
//! | `NETMAP_BACKFILL` | `false` |
//! | `NETMAP_LISTEN` | `0.0.0.0:8080` |
//! | `NETMAP_BATCH_MAX_BYTES` | 32 MiB |
//! | `NETMAP_LOG_FORMAT` | `text` (`json` for JSON lines) |
//! | `NETMAP_BASELINE_*` | baseline alert defaults, see `baseline::settings::env_defaults` and the README |
//!
//! Logging verbosity follows `RUST_LOG` (default `info`). An empty variable
//! counts as unset.
//!
//! `NETMAP_DUCKDB_MEMORY_LIMIT` is DuckDB's `memory_limit` (when both names
//! are set, the DuckDB-specific one wins). The idle RSS after use was not
//! its buffer cache but freed memory kept by glibc (see
//! `server::MMAP_THRESHOLD`): with that fixed, idle RSS after the load test
//! is ~220–270 MiB at 512MB (LOADTEST.md), while 256MB or 384MB made the
//! 7-day `/networks` spill and double to ~1.9 s (Task 19b), so 512MB stays.
//!
//! Deployed through the nmxstamusctl template, set `netmap.memoryLimit`: it
//! sets `NETMAP_MEMORY_LIMIT` and sizes the container's memory cap
//! (`memoryLimit` + 256m). `NETMAP_DUCKDB_MEMORY_LIMIT` is for running the
//! binary or image outside the template: added to a templated container it
//! would win over `memoryLimit` without resizing the cap, and a value above
//! it gets the container OOM-killed under load.
//!
//! `NETMAP_GRAPH_MAX_EDGES` caps the edges of `/graph` (top by bytes; fold
//! edges and each node's heaviest are kept); its answers are cached for
//! 30 s, or 5 min beyond 2 days (`api::graph_cache`).

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result, bail};

use crate::baseline::settings::env_defaults;
use crate::collector::{BATCH_MAX_BYTES_ENV, parse_batch_max_bytes};
use crate::net::Networks;
use crate::query::dashboards::GRAPH_MAX_EDGES;
use crate::store::Retention;
use netmap_types::BaselineSettings;

pub const DEFAULT_EVE_PATH: &str = "/var/log/suricata/eve.json";
pub const DEFAULT_DATA_DIR: &str = "/data";
/// Suricata's default `HOME_NET` (spec §5.2).
pub const DEFAULT_HOMENET: &str = "192.168.0.0/16,10.0.0.0/8,172.16.0.0/12";
pub const DEFAULT_LIVE_SENSOR: &str = "suricata";
pub const DEFAULT_MEMORY_LIMIT: &str = "512MB";
pub const DEFAULT_LISTEN: &str = "0.0.0.0:8080";
/// Days a live archive day stays warm before it is packed.
pub const DEFAULT_COLD_AFTER_DAYS: u32 = 7;
/// Smallest `NETMAP_COLD_AFTER_DAYS` other than 0.
pub const MIN_COLD_AFTER_DAYS: u32 = 7;
/// DuckDB worker threads (spec §5.2; not configurable).
pub const DUCKDB_THREADS: u32 = 2;

#[derive(Debug, Clone)]
pub struct Config {
    pub eve_path: PathBuf,
    pub data_dir: PathBuf,
    pub homenet: String,
    /// Raw `NETMAP_NETWORKS` text.
    pub networks_text: String,
    /// `homenet` and `networks_text`, parsed (startup fails on an error).
    pub networks: Arc<Networks>,
    pub live_sensor: String,
    pub retention: Retention,
    /// Live archive days older than this many days are packed into cold
    /// zstd files; `0` disables packing (`NETMAP_COLD_AFTER_DAYS`).
    pub cold_after_days: u32,
    pub memory_limit: String,
    pub threads: u32,
    pub graph_max_edges: usize,
    pub backfill: bool,
    pub listen: SocketAddr,
    pub batch_max_bytes: usize,
    pub log_json: bool,
    /// Baseline alert defaults (a value saved from the UI wins).
    pub baseline: BaselineSettings,
}

impl Config {
    /// Reads the process environment.
    pub fn from_env() -> Result<Config> {
        Config::from_lookup(|k| std::env::var(k).ok())
    }

    /// Reads the variables through `get` (tests pass a map instead of
    /// mutating the process environment).
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Result<Config> {
        let var = |k: &str| {
            get(k)
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
        };
        let text = |k: &str, d: &str| var(k).unwrap_or_else(|| d.to_owned());
        let days = |k: &str, d: u32| -> Result<u32> {
            match var(k) {
                None => Ok(d),
                Some(v) => match v.parse::<u32>() {
                    Ok(n) if n > 0 => Ok(n),
                    _ => bail!("{k}={v:?}: expected a whole number of days greater than 0"),
                },
            }
        };

        let homenet = text("NETMAP_HOMENET", DEFAULT_HOMENET);
        let networks_text = var("NETMAP_NETWORKS").unwrap_or_default();
        let networks = Networks::parse(&homenet, &networks_text)
            .context("invalid NETMAP_HOMENET or NETMAP_NETWORKS")?;
        let retention = Retention {
            raw_days: days("NETMAP_RETENTION_RAW_DAYS", 30)?,
            minute_days: days("NETMAP_RETENTION_MINUTE_DAYS", 7)?,
            hour_days: days("NETMAP_RETENTION_HOUR_DAYS", 365)?,
            replay_days: days("NETMAP_RETENTION_REPLAY_DAYS", 30)?,
        };
        let cold_after_days = match var("NETMAP_COLD_AFTER_DAYS") {
            None => DEFAULT_COLD_AFTER_DAYS,
            Some(v) => match v.parse::<u32>() {
                Ok(n) if n == 0 || n >= MIN_COLD_AFTER_DAYS => n,
                _ => bail!(
                    "NETMAP_COLD_AFTER_DAYS={v:?}: expected 0 (no packing) or a whole number \
                     of days of at least {MIN_COLD_AFTER_DAYS}"
                ),
            },
        };
        let (memory_var, memory_limit) = ["NETMAP_DUCKDB_MEMORY_LIMIT", "NETMAP_MEMORY_LIMIT"]
            .into_iter()
            .find_map(|k| var(k).map(|v| (k, v)))
            .unwrap_or((
                "NETMAP_DUCKDB_MEMORY_LIMIT",
                DEFAULT_MEMORY_LIMIT.to_owned(),
            ));
        check_memory_limit(memory_var, &memory_limit)?;
        let graph_max_edges = match var("NETMAP_GRAPH_MAX_EDGES") {
            None => GRAPH_MAX_EDGES,
            Some(v) => match v.parse::<usize>() {
                Ok(n) if n > 0 => n,
                _ => bail!("NETMAP_GRAPH_MAX_EDGES={v:?}: expected a whole number greater than 0"),
            },
        };
        let backfill = match var("NETMAP_BACKFILL") {
            None => false,
            Some(v) => parse_bool(&v)
                .with_context(|| format!("NETMAP_BACKFILL={v:?}: expected true or false"))?,
        };
        let listen_text = text("NETMAP_LISTEN", DEFAULT_LISTEN);
        let listen: SocketAddr = listen_text
            .parse()
            .with_context(|| format!("NETMAP_LISTEN={listen_text:?}: expected ADDRESS:PORT"))?;
        let batch_max_bytes = parse_batch_max_bytes(var(BATCH_MAX_BYTES_ENV).as_deref())?;
        let log_json = match var("NETMAP_LOG_FORMAT").as_deref() {
            None | Some("text") => false,
            Some("json") => true,
            Some(v) => bail!("NETMAP_LOG_FORMAT={v:?}: expected text or json"),
        };
        let baseline = env_defaults(&get)?;
        Ok(Config {
            eve_path: text("NETMAP_EVE_PATH", DEFAULT_EVE_PATH).into(),
            data_dir: text("NETMAP_DATA_DIR", DEFAULT_DATA_DIR).into(),
            homenet,
            networks_text,
            networks: Arc::new(networks),
            live_sensor: text("NETMAP_LIVE_SENSOR", DEFAULT_LIVE_SENSOR),
            retention,
            cold_after_days,
            memory_limit,
            threads: DUCKDB_THREADS,
            graph_max_edges,
            backfill,
            listen,
            batch_max_bytes,
            log_json,
            baseline,
        })
    }
}

fn parse_bool(v: &str) -> Option<bool> {
    match v.to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Some(true),
        "false" | "0" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// `<digits>[ ]<unit>` (e.g. `512MB`, `1GiB`, `2 GB`): DuckDB parses it, but
/// a typo is reported at startup with the variable's name.
fn check_memory_limit(k: &str, v: &str) -> Result<()> {
    let digits = v.chars().take_while(char::is_ascii_digit).count();
    let unit = v[digits..].trim_start();
    if digits == 0 || unit.is_empty() || !unit.chars().all(|c| c.is_ascii_alphabetic()) {
        bail!("{k}={v:?}: expected a size such as 512MB");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(vars: &[(&str, &str)]) -> Result<Config> {
        let m: std::collections::HashMap<String, String> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        Config::from_lookup(|k| m.get(k).cloned())
    }

    #[test]
    fn cold_after_days_defaults_to_7() {
        assert_eq!(cfg(&[]).unwrap().cold_after_days, 7);
        assert_eq!(
            cfg(&[("NETMAP_COLD_AFTER_DAYS", "")])
                .unwrap()
                .cold_after_days,
            7
        );
        assert_eq!(
            cfg(&[("NETMAP_COLD_AFTER_DAYS", "14")])
                .unwrap()
                .cold_after_days,
            14
        );
    }

    #[test]
    fn cold_after_days_zero_disables() {
        assert_eq!(
            cfg(&[("NETMAP_COLD_AFTER_DAYS", "0")])
                .unwrap()
                .cold_after_days,
            0
        );
    }

    #[test]
    fn cold_after_days_below_7_is_refused() {
        for v in ["1", "6", "-1", "abc", "7.5"] {
            let e = cfg(&[("NETMAP_COLD_AFTER_DAYS", v)]).unwrap_err();
            assert!(e.to_string().contains("NETMAP_COLD_AFTER_DAYS"), "{v}: {e}");
        }
        assert!(cfg(&[("NETMAP_COLD_AFTER_DAYS", "7")]).is_ok());
    }
}
