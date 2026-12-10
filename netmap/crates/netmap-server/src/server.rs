//! Process lifecycle: open the store, run the collector, the maintenance
//! task and the HTTP server; stop cleanly on SIGTERM / SIGINT. Also the
//! `--healthcheck` client used by the image's `HEALTHCHECK`.

use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::{DateTime, NaiveDate, Timelike, Utc};
use tokio::sync::watch;
use tracing::{error, info, warn};

use crate::api::{AppState, router, with_store_blocking};
use crate::collector::{CollectorConfig, run_collector};
use crate::config::{Config, DEFAULT_LISTEN};
use crate::health::HealthCounters;
use crate::store::{Retention, Store, StoreConfig};

/// Maintenance period.
pub const MAINTENANCE_EVERY: Duration = Duration::from_secs(60);
/// Hour (UTC) after which the daily retention runs.
pub const RETENTION_HOUR: u32 = 3;
/// Longest graceful shutdown.
pub const SHUTDOWN_DEADLINE: Duration = Duration::from_secs(10);

/// Runs the server until SIGTERM / SIGINT.
pub async fn run(cfg: Config) -> Result<()> {
    let store = Store::open(&StoreConfig {
        data_dir: cfg.data_dir.clone(),
        memory_limit: cfg.memory_limit.clone(),
        threads: cfg.threads,
    })
    .context("opening the store")?;
    let store = Arc::new(Mutex::new(store));
    let health = Arc::new(HealthCounters::new(&cfg.data_dir));
    let state = AppState::new(
        store.clone(),
        cfg.networks.clone(),
        health.clone(),
        cfg.retention,
    )?;

    let (stop_tx, stop_rx) = watch::channel(false);
    let mut ccfg = CollectorConfig::new(
        cfg.eve_path.clone(),
        cfg.live_sensor.clone(),
        cfg.networks.clone(),
    );
    ccfg.backfill = cfg.backfill;
    ccfg.batch_max_bytes = cfg.batch_max_bytes;
    ccfg.stop = Some(stop_rx.clone());
    let collector = tokio::spawn(run_collector(ccfg, store.clone(), health));
    let maintenance = tokio::spawn(maintenance_loop(
        store.clone(),
        cfg.retention,
        stop_rx.clone(),
    ));

    let listener = tokio::net::TcpListener::bind(cfg.listen)
        .await
        .with_context(|| format!("binding {}", cfg.listen))?;
    info!(
        listen = %cfg.listen,
        eve = %cfg.eve_path.display(),
        data = %cfg.data_dir.display(),
        "netmap started"
    );
    let mut srv_stop = stop_rx.clone();
    let mut server = tokio::spawn(
        axum::serve(listener, router(state))
            .with_graceful_shutdown(async move {
                let _ = srv_stop.wait_for(|s| *s).await;
            })
            .into_future(),
    );

    tokio::select! {
        sig = shutdown_signal() => info!(signal = sig, "stopping"),
        r = &mut server => {
            error!("the HTTP server stopped unexpectedly: {r:?}");
        }
    }
    let _ = stop_tx.send(true);
    let drained = tokio::time::timeout(SHUTDOWN_DEADLINE, async {
        // Stop accepting, finish the current requests, then let the
        // collector commit its batch in progress.
        if !server.is_finished() {
            let _ = (&mut server).await;
        }
        let _ = collector.await;
        let _ = maintenance.await;
    })
    .await;
    if drained.is_err() {
        warn!("shutdown took longer than 10 s; exiting anyway");
        return Ok(());
    }
    // Flush: checkpoint the WAL into the database file, then close it.
    let flushed = tokio::task::spawn_blocking(move || {
        with_store_blocking(&store, |s| {
            s.reader()?.execute_batch("CHECKPOINT")?;
            Ok(())
        })
    })
    .await;
    if !matches!(flushed, Ok(Ok(()))) {
        warn!("final checkpoint failed; the WAL is replayed at the next start");
    }
    info!("netmap stopped");
    Ok(())
}

/// Resolves on SIGTERM or SIGINT, with the signal's name.
async fn shutdown_signal() -> &'static str {
    use tokio::signal::unix::{SignalKind, signal};
    let mut term = match signal(SignalKind::terminate()) {
        Ok(s) => s,
        Err(e) => {
            error!("cannot listen for SIGTERM: {e}");
            let _ = tokio::signal::ctrl_c().await;
            return "SIGINT";
        }
    };
    tokio::select! {
        _ = term.recv() => "SIGTERM",
        _ = tokio::signal::ctrl_c() => "SIGINT",
    }
}

/// Every [`MAINTENANCE_EVERY`] (and once at start): archive finished days
/// and idle replays one part per store lock ([`Store::archive_next`], which
/// does what `roll_over` and `seal_idle_replays` do, but releases the lock
/// between parts so ingestion never waits for more than one COPY), then the
/// daily retention when [`retention_due`].
pub async fn maintenance_loop(
    store: Arc<Mutex<Store>>,
    retention: Retention,
    mut stop: watch::Receiver<bool>,
) {
    let mut last_retention: Option<NaiveDate> = None;
    let mut tick = tokio::time::interval(MAINTENANCE_EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = tick.tick() => {}
            _ = stop.wait_for(|s| *s) => return,
        }
        loop {
            if *stop.borrow() {
                return;
            }
            let s = store.clone();
            let step = tokio::task::spawn_blocking(move || {
                with_store_blocking(&s, |st| st.archive_next(Utc::now()))
            })
            .await;
            match step {
                Ok(Ok(true)) => continue,
                Ok(Ok(false)) => break,
                // Logged by `with_store_blocking`; retried at the next tick.
                _ => break,
            }
        }
        let now = Utc::now();
        if retention_due(now, last_retention) {
            last_retention = Some(now.date_naive());
            let s = store.clone();
            let r = tokio::task::spawn_blocking(move || {
                with_store_blocking(&s, |st| st.apply_retention(now, &retention))
            })
            .await;
            if matches!(r, Ok(Ok(()))) {
                info!("retention applied");
            }
        }
    }
}

/// Whether the daily retention should run now: once per UTC day, from
/// 03:00 UTC on. A server started later in the day runs it at its first
/// maintenance tick (a container restarted daily would otherwise never
/// apply it).
pub fn retention_due(now: DateTime<Utc>, last: Option<NaiveDate>) -> bool {
    now.hour() >= RETENTION_HOUR && last != Some(now.date_naive())
}

/// `netmap --healthcheck`: GET `/netmap/api/health` on the local listener
/// (`NETMAP_LISTEN`); exit code 0 on HTTP 200, 1 otherwise.
pub fn healthcheck_main() -> i32 {
    let listen = std::env::var("NETMAP_LISTEN")
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| DEFAULT_LISTEN.to_owned());
    let Ok(addr) = listen.parse::<SocketAddr>() else {
        eprintln!("netmap --healthcheck: NETMAP_LISTEN={listen:?} is not ADDRESS:PORT");
        return 1;
    };
    match healthcheck(addr, Duration::from_secs(3)) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("netmap --healthcheck: {e:#}");
            1
        }
    }
}

/// One HTTP/1.0 GET of `/netmap/api/health` on `listen` (an unspecified
/// address means loopback); `Ok` on status 200.
pub fn healthcheck(listen: SocketAddr, timeout: Duration) -> Result<()> {
    let ip = match listen.ip() {
        IpAddr::V4(v) if v.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(v) if v.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
        ip => ip,
    };
    let addr = SocketAddr::new(ip, listen.port());
    let mut s = TcpStream::connect_timeout(&addr, timeout)
        .with_context(|| format!("connecting to {addr}"))?;
    s.set_read_timeout(Some(timeout))?;
    s.set_write_timeout(Some(timeout))?;
    s.write_all(
        b"GET /netmap/api/health HTTP/1.0\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )?;
    let mut head = Vec::new();
    let mut buf = [0u8; 256];
    while !head.contains(&b'\n') && head.len() < 4096 {
        let n = s.read(&mut buf)?;
        if n == 0 {
            break;
        }
        head.extend_from_slice(&buf[..n]);
    }
    let line = String::from_utf8_lossy(&head);
    let line = line.lines().next().unwrap_or("");
    let status = line.split_whitespace().nth(1).unwrap_or("");
    if line.starts_with("HTTP/1.") && status == "200" {
        Ok(())
    } else {
        anyhow::bail!("unhealthy answer: {line:?}")
    }
}
