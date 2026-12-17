//! Process lifecycle: open the store, run the collector, the maintenance
//! task and the HTTP server; stop cleanly on SIGTERM / SIGINT. Also the
//! `--healthcheck` client used by the image's `HEALTHCHECK`.

use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::{DateTime, NaiveDate, Timelike, Utc};
use tokio::sync::watch;
use tracing::{debug, error, info, warn};

use crate::api::graph_cache::GraphCache;
use crate::api::{AppState, Limits, router, with_store_blocking};
use crate::baseline::seed::{self, SeedProgress};
use crate::baseline::volume::{self, HourStep};
use crate::collector::{CollectorConfig, run_collector};
use crate::config::{Config, DEFAULT_LISTEN};
use crate::health::HealthCounters;
use crate::net::Networks;
use crate::store::{Retention, Store, StoreConfig, prepare_pack};
use netmap_types::BaselineSettings;

/// Maintenance period.
pub const MAINTENANCE_EVERY: Duration = Duration::from_secs(60);
/// Hour (UTC) after which the daily retention runs.
pub const RETENTION_HOUR: u32 = 3;
/// Longest graceful shutdown, `CHECKPOINT` included. With `main`'s 1 s
/// runtime shutdown timeout this stays under Docker's 10 s stop grace.
pub const SHUTDOWN_DEADLINE: Duration = Duration::from_secs(8);
/// Longest wait for open HTTP requests once the server stops accepting.
pub const SERVER_DRAIN: Duration = Duration::from_secs(5);
/// Time kept for the final `CHECKPOINT` within [`SHUTDOWN_DEADLINE`].
pub const CHECKPOINT_BUDGET: Duration = Duration::from_secs(2);
/// Pause between two seeding steps (one day each): ingestion gets the
/// store lock in between.
pub const SEED_PAUSE: Duration = Duration::from_millis(250);
/// Wait before retrying a failed seeding step.
pub const SEED_RETRY: Duration = Duration::from_secs(60);
/// Longest time one maintenance tick spends packing old days.
pub const PACK_TICK_BUDGET: Duration = Duration::from_secs(30);

/// Runs the server until SIGTERM / SIGINT.
pub async fn run(cfg: Config) -> Result<()> {
    let store = Store::open(&StoreConfig {
        data_dir: cfg.data_dir.clone(),
        memory_limit: cfg.memory_limit.clone(),
        threads: cfg.threads,
    })
    .context("opening the store")?;
    // Baseline settings: env defaults, a value saved from the UI wins.
    let baseline_settings = crate::baseline::settings::load(&store.reader()?, &cfg.baseline)
        .context("loading the baseline settings")?
        .values;
    let baseline_settings = Arc::new(RwLock::new(baseline_settings));
    let store = Arc::new(Mutex::new(store));
    let health =
        Arc::new(HealthCounters::new(&cfg.data_dir).with_cold_after_days(cfg.cold_after_days));
    let state = AppState::new(
        store.clone(),
        cfg.networks.clone(),
        health.clone(),
        cfg.retention,
    )?
    .with_limits(Limits {
        graph_max_edges: cfg.graph_max_edges,
        ..Limits::default()
    })
    .with_baseline_settings(baseline_settings.clone(), cfg.baseline.clone());

    let (stop_tx, stop_rx) = watch::channel(false);
    // Seeding from the stored live history (§6.5): planned before the
    // collector loads the baseline, so a fresh install is marked done
    // before its first batch (R12); then one day per step in the background.
    let s = store.clone();
    let planned = tokio::task::spawn_blocking(move || seed::prepare(&s, Utc::now())).await;
    let seeder = match planned {
        Ok(Ok(SeedProgress::Done)) => None,
        other => {
            if let Ok(Err(e)) | Err(e) = other.map_err(anyhow::Error::from) {
                warn!("planning the baseline seeding failed: {e:#}; retried in the background");
            }
            Some(tokio::spawn(seed_loop(
                store.clone(),
                baseline_settings.clone(),
                cfg.networks.clone(),
                stop_rx.clone(),
            )))
        }
    };
    let mut ccfg = CollectorConfig::new(
        cfg.eve_path.clone(),
        cfg.live_sensor.clone(),
        cfg.networks.clone(),
    );
    ccfg.backfill = cfg.backfill;
    ccfg.batch_max_bytes = cfg.batch_max_bytes;
    ccfg.stop = Some(stop_rx.clone());
    ccfg.baseline_settings = baseline_settings.clone();
    let collector = tokio::spawn(run_collector(ccfg, store.clone(), health.clone()));
    let maintenance = tokio::spawn(maintenance_loop(
        store.clone(),
        cfg.retention,
        cfg.cold_after_days,
        state.graph_cache.clone(),
        Baseline {
            settings: baseline_settings,
            health,
        },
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
    let deadline = tokio::time::Instant::now() + SHUTDOWN_DEADLINE;
    // In parallel: the server stops accepting and drains its requests
    // (capped at SERVER_DRAIN, then dropped), while the collector commits
    // its batch in progress and the maintenance task finishes its step.
    let server_drain = async {
        if !server.is_finished()
            && tokio::time::timeout(SERVER_DRAIN, &mut server)
                .await
                .is_err()
        {
            warn!("open HTTP requests cut off after the drain limit");
            server.abort();
        }
    };
    let workers = tokio::time::timeout_at(deadline - CHECKPOINT_BUDGET, async {
        let collector = collector.await;
        if let Err(e) = maintenance.await {
            warn!("the maintenance task ended abnormally: {e}");
        }
        if let Some(seeder) = seeder
            && let Err(e) = seeder.await
        {
            warn!("the seeding task ended abnormally: {e}");
        }
        collector
    });
    let ((), workers) = tokio::join!(server_drain, workers);
    match workers {
        Err(_) => {
            warn!(
                "the collector did not stop in time; its last batch is lost, the checkpoint keeps it re-readable"
            );
            return Ok(());
        }
        Ok(Err(e)) => {
            // Panicked or cancelled: no claim about its last batch, and no
            // CHECKPOINT on a store it may have left mid-write (the WAL is
            // replayed at the next start).
            error!("the collector task failed: {e}; skipping the final checkpoint");
            return Ok(());
        }
        Ok(Ok(())) => info!("collector stopped after committing its batch"),
    }
    // Flush: checkpoint the WAL into the database file.
    let flush = tokio::task::spawn_blocking(move || {
        with_store_blocking(&store, |s| {
            s.reader()?.execute_batch("CHECKPOINT")?;
            Ok(())
        })
    });
    match tokio::time::timeout_at(deadline, flush).await {
        Ok(Ok(Ok(()))) => {}
        _ => warn!("final checkpoint failed or timed out; the WAL is replayed at the next start"),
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

/// glibc's mmap threshold for one allocation, fixed (Task 19b). By default
/// it grows up to 32 MiB as large blocks are freed, so DuckDB's large
/// query buffers end up in the heap arenas, which keep them after the
/// query: idle RSS stayed near 400 MiB after use whatever `memory_limit`.
/// Fixed at 1 MiB they are mapped and unmapped per query: idle RSS 60 s
/// after the load-test run 271 MiB instead of 389 (host), 223 MiB in the
/// container, no latency change (LOADTEST.md, Task 19b);
/// `MALLOC_ARENA_MAX=2` saved as much but slowed `/networks` by ~150 ms.
pub const MMAP_THRESHOLD: usize = 1 << 20;

/// Called first thing in `main`: see [`MMAP_THRESHOLD`]. A no-op off glibc.
pub fn tune_allocator() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: mallopt only changes allocator parameters; it has no
    // preconditions and is called before any other thread exists.
    unsafe {
        libc::mallopt(libc::M_MMAP_THRESHOLD, MMAP_THRESHOLD as libc::c_int);
    }
}

/// Hands free heap pages back to the OS (the arenas keep what is below
/// [`MMAP_THRESHOLD`]); after every maintenance tick, so an idle server
/// shrinks within a minute.
pub fn release_free_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: malloc_trim only releases free pages; it is thread-safe and
    // has no preconditions.
    unsafe {
        libc::malloc_trim(0);
    }
}

/// What the maintenance loop needs for the baseline.
pub struct Baseline {
    /// Effective settings, shared with the API and the collector.
    pub settings: Arc<RwLock<BaselineSettings>>,
    /// The collector's counters: [`HealthCounters::caught_up_through`]
    /// drives the hourly volume evaluation.
    pub health: Arc<HealthCounters>,
}

impl Baseline {
    fn settings(&self) -> BaselineSettings {
        self.settings
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

/// Every [`MAINTENANCE_EVERY`] (and once at start): archive finished days
/// and idle replays one part per store lock ([`Store::archive_next`], which
/// does what `roll_over` and `seal_idle_replays` do, but releases the lock
/// between parts so ingestion never waits for more than one COPY); pack old
/// live days into cold files for at most [`PACK_TICK_BUDGET`]
/// ([`pack_old_days`], when `cold_after_days` is not 0; a backlog is spread
/// over the next ticks); sweep the unpacked copies unused for an hour
/// ([`sweep_thaw`]); evaluate the ready volume hours one hour per store lock
/// ([`evaluate_volume_hours`]); then run the daily retention when
/// [`RetentionSchedule::due`] ([`run_retention`]).
pub async fn maintenance_loop(
    store: Arc<Mutex<Store>>,
    retention: Retention,
    cold_after_days: u32,
    graph_cache: Arc<GraphCache>,
    baseline: Baseline,
    mut stop: watch::Receiver<bool>,
) {
    let mut schedule = RetentionSchedule::default();
    let mut retries = volume::Retries::default();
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
        if !pack_old_days(&store, cold_after_days, &stop, PACK_TICK_BUDGET).await {
            return;
        }
        sweep_thaw(&store, std::time::Instant::now()).await;
        if let Some(through) = baseline.health.caught_up_through() {
            let settings = baseline.settings();
            if !evaluate_volume_hours(&store, &settings, through, &mut retries, &stop).await {
                return;
            }
        }
        // Off the runtime threads: trimming walks every arena (a few ms).
        let _ = tokio::task::spawn_blocking(release_free_memory).await;
        let now = Utc::now();
        if schedule.due(now) {
            let settings = baseline.settings();
            let ok = run_retention(&store, retention, &settings, now, &graph_cache).await;
            schedule.record(now, ok);
        }
    }
}

/// Deletes the unpacked copies of cold files unused for
/// [`THAW_KEEP`](crate::store::THAW_KEEP) at `now`, in the store's thaw
/// cache (the one the reader pool pins through). The store lock is only
/// taken to reach the cache; the sweep (a few file removals) runs without it.
pub async fn sweep_thaw(store: &Arc<Mutex<Store>>, now: std::time::Instant) {
    let cache = store.lock().unwrap_or_else(|e| e.into_inner()).thaw_cache();
    let _ = tokio::task::spawn_blocking(move || cache.sweep(now)).await;
}

/// Packs the live days older than `cold_after_days` into cold files, one
/// (table, day) at a time: the plan and the commit take the store lock for
/// a moment each, the slow merge/compression between them runs without it
/// on a reader connection ([`prepare_pack`]). A day that fails is logged
/// and skipped until its retry time ([`Store::finish_pack`]); the next one
/// is tried. No new step starts once `budget` has passed (at least one
/// runs): the rest of the backlog waits for the next tick, so the other
/// maintenance work is never held up for long. A stop request interrupts
/// the step in progress ([`prepare_pack`]'s `stop`). Returns `false` when a
/// stop was requested.
pub async fn pack_old_days(
    store: &Arc<Mutex<Store>>,
    cold_after_days: u32,
    stop: &watch::Receiver<bool>,
    budget: Duration,
) -> bool {
    let started = std::time::Instant::now();
    loop {
        if *stop.borrow() {
            return false;
        }
        let s = store.clone();
        let rx = stop.clone();
        let step = tokio::task::spawn_blocking(move || -> Result<bool, ()> {
            let planned = with_store_blocking(&s, |st| {
                let plan = st.pack_plan(Utc::now(), cold_after_days)?;
                let reader = if plan.is_some() {
                    Some(st.reader()?)
                } else {
                    None
                };
                Ok(plan.zip(reader))
            })
            .map_err(|_| ())?;
            let Some((plan, reader)) = planned else {
                return Ok(false);
            };
            let packed = prepare_pack(&reader, &plan, &|| *rx.borrow());
            drop(reader);
            with_store_blocking(&s, |st| st.finish_pack(plan, packed, Utc::now())).map_err(|_| ())
        })
        .await;
        match step {
            Ok(Ok(true)) if started.elapsed() < budget => continue,
            // Out of time (the next tick goes on), nothing (more) to pack,
            // stopped, or an error logged by `with_store_blocking`.
            _ => return !*stop.borrow(),
        }
    }
}

/// Evaluates the ready volume hours, oldest first, taking the store lock
/// for one hour at a time (ruling R17: ingestion waits for at most one
/// hour's transaction). Stops at the first error (logged; retried at the
/// next tick, an hour failing [`volume::MAX_HOUR_FAILURES`] times in a row
/// is given up: `retries` is kept across ticks). Returns `false` when a
/// stop was requested.
pub async fn evaluate_volume_hours(
    store: &Arc<Mutex<Store>>,
    settings: &BaselineSettings,
    caught_up_through: DateTime<Utc>,
    retries: &mut volume::Retries,
    stop: &watch::Receiver<bool>,
) -> bool {
    loop {
        if *stop.borrow() {
            return false;
        }
        let s = store.clone();
        let set = settings.clone();
        let mut r = std::mem::take(retries);
        let step = tokio::task::spawn_blocking(move || {
            let out = with_store_blocking(&s, |st| {
                let t0 = std::time::Instant::now();
                let step = volume::evaluate_step(
                    st.writer_mut(),
                    &set,
                    caught_up_through,
                    Utc::now(),
                    &mut r,
                )?;
                Ok((step, t0.elapsed()))
            });
            (out, r)
        })
        .await;
        let step = match step {
            Ok((out, r)) => {
                *retries = r;
                Ok(out)
            }
            Err(e) => Err(e),
        };
        match step {
            // Logged (`warn!`, with the error) by `evaluate_step`.
            Ok(Ok((Some(HourStep::GaveUp(_)), _))) => {}
            Ok(Ok((Some(HourStep::Evaluated(h)), held))) => {
                info!(hour = %h, lock_ms = held.as_millis() as u64, "volume hour evaluated");
            }
            Ok(Ok((Some(HourStep::Skipped { last, hours }), held))) => {
                debug!(last = %last, hours, lock_ms = held.as_millis() as u64,
                       "volume hours skipped: no live flow");
            }
            // Nothing ready; or an error, logged by `with_store_blocking`.
            _ => return true,
        }
    }
}

/// Seeds the baseline from the stored live history, one day per store lock
/// ([`seed::seed_step`]), pausing [`SEED_PAUSE`] between days; a failed
/// step is retried after [`SEED_RETRY`]. Ends when seeding is done or a
/// stop is requested.
pub async fn seed_loop(
    store: Arc<Mutex<Store>>,
    settings: Arc<RwLock<BaselineSettings>>,
    nets: Arc<Networks>,
    mut stop: watch::Receiver<bool>,
) {
    loop {
        if *stop.borrow() {
            return;
        }
        let (s, n) = (store.clone(), nets.clone());
        let set = settings.read().unwrap_or_else(|e| e.into_inner()).clone();
        let step =
            tokio::task::spawn_blocking(move || seed::seed_step(&s, &set, &n, Utc::now())).await;
        let pause = match step {
            Ok(Ok(SeedProgress::Done)) => return,
            Ok(Ok(SeedProgress::Working { .. })) => SEED_PAUSE,
            Ok(Err(e)) => {
                warn!(
                    "seeding the baseline failed: {e:#}; retried in {} s",
                    SEED_RETRY.as_secs()
                );
                SEED_RETRY
            }
            Err(e) => {
                error!(
                    "a seeding step panicked: {e}; retried in {} s",
                    SEED_RETRY.as_secs()
                );
                SEED_RETRY
            }
        };
        tokio::select! {
            _ = tokio::time::sleep(pause) => {}
            _ = stop.wait_for(|s| *s) => return,
        }
    }
}

/// Applies the retention on the blocking pool; once it succeeded, clears
/// the `/graph` cache, so an expired replay is not served from it for up to
/// its TTL. Then the baseline's own (alerts older than
/// `alert_retention_days`, hosts unseen for `baseline_forget_days`, see
/// [`volume::baseline_retention`]), in its own lock. Returns whether both
/// succeeded (failures are logged).
pub async fn run_retention(
    store: &Arc<Mutex<Store>>,
    retention: Retention,
    baseline: &BaselineSettings,
    now: DateTime<Utc>,
    graph_cache: &GraphCache,
) -> bool {
    let s = store.clone();
    let r = tokio::task::spawn_blocking(move || {
        with_store_blocking(&s, |st| st.apply_retention(now, &retention))
    })
    .await;
    let ok = matches!(r, Ok(Ok(())));
    if ok {
        graph_cache.clear();
        info!("retention applied");
    }
    let s = store.clone();
    let b = baseline.clone();
    let r = tokio::task::spawn_blocking(move || {
        with_store_blocking(&s, |st| {
            volume::baseline_retention(st.writer_mut(), &b, now)
        })
    })
    .await;
    let baseline_ok = match r {
        Ok(Ok((alerts, hosts))) => {
            info!(alerts, hosts, "baseline retention applied");
            true
        }
        _ => false,
    };
    ok && baseline_ok
}

/// Whether the daily retention should run now: once per UTC day, from
/// 03:00 UTC on. A server started later in the day runs it at its first
/// maintenance tick (a container restarted daily would otherwise never
/// apply it).
pub fn retention_due(now: DateTime<Utc>, last: Option<NaiveDate>) -> bool {
    now.hour() >= RETENTION_HOUR && last != Some(now.date_naive())
}

/// Delay before a failed retention is tried again.
const RETENTION_RETRY: chrono::TimeDelta = chrono::TimeDelta::hours(1);

/// When the retention runs: daily ([`retention_due`]), and again
/// `RETENTION_RETRY` after a failure rather than the next day.
#[derive(Debug, Default)]
pub struct RetentionSchedule {
    /// Day of the last success.
    done: Option<NaiveDate>,
    /// After a failure: not before this.
    retry_at: Option<DateTime<Utc>>,
}

impl RetentionSchedule {
    pub fn due(&self, now: DateTime<Utc>) -> bool {
        retention_due(now, self.done) && self.retry_at.is_none_or(|t| now >= t)
    }

    /// The outcome of the run started at `now`.
    pub fn record(&mut self, now: DateTime<Utc>, ok: bool) {
        if ok {
            self.done = Some(now.date_naive());
            self.retry_at = None;
        } else {
            self.retry_at = Some(now + RETENTION_RETRY);
        }
    }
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

/// One HTTP/1.0 GET of `/netmap/api/health` on the loopback, at the port of
/// `listen`: `127.0.0.1` for an IPv4 listen address; for an IPv6 one,
/// `127.0.0.1` first (a dual-stack `[::]`) then `::1` (IPv6-only). `Ok` on
/// status 200.
pub fn healthcheck(listen: SocketAddr, timeout: Duration) -> Result<()> {
    let v4 = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), listen.port());
    let v6 = SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), listen.port());
    let targets: &[SocketAddr] = if listen.is_ipv4() { &[v4] } else { &[v4, v6] };
    let mut last = None;
    for addr in targets {
        match TcpStream::connect_timeout(addr, timeout) {
            Ok(s) => return probe(s, timeout),
            Err(e) => last = Some(anyhow::Error::from(e).context(format!("connecting to {addr}"))),
        }
    }
    Err(last.unwrap_or_else(|| anyhow::anyhow!("no address to probe")))
}

fn probe(mut s: TcpStream, timeout: Duration) -> Result<()> {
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
