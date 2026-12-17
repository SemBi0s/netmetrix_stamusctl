//! HTTP API under `/netmap/api` (spec §5.5) and the web app under `/netmap/`.
//!
//! - Every API answer is JSON (CSV export aside); errors are
//!   `{"error": "<français>"}`: 400 bad parameter, 404 unknown host, dataset
//!   or route, 500 with a generic message (the cause is logged only).
//! - Queries run on the [`ReaderPool`] (cloned connections, blocking pool),
//!   never under the collector's store lock; only the writes take that
//!   lock (`DELETE /datasets/{id}`, alert triage, settings), on the store's
//!   write connection.
//! - Every write (`PATCH`, `PUT`, `POST`, `DELETE /settings`) requires
//!   `Content-Type: application/json`, else 415 ([`extract::JsonBody`],
//!   [`extract::JsonContentType`]; ruling R27).
//! - Every response carries the security headers of [`security_headers`]. No
//!   CORS header is ever sent: the app is same-origin only, so a cross-site
//!   `DELETE` fails its CORS preflight (our CSRF defence behind nginx
//!   `auth_request`, which authenticates every request by cookie).
//!
//! **Store lock and panics.** The store stays behind the collector's
//! `std::sync::Mutex`. Every API / maintenance use goes through
//! [`with_store`]: the closure runs under `catch_unwind`, and a poisoned
//! lock is explicitly recovered ([`lock_store`]: `into_inner` +
//! `clear_poison`). This is sound because every store write is one DuckDB
//! transaction, rolled back when a panic drops it; the only other state,
//! the deferred-unlink list, at worst forgets files that the next open
//! removes.

pub mod alerts;
pub mod assets;
pub mod csv;
pub mod error;
pub mod extract;
pub mod graph_cache;
mod handlers;
pub mod pool;

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use axum::Router;
use axum::extract::{Request, State};
use axum::http::header::{
    CACHE_CONTROL, CONTENT_SECURITY_POLICY, REFERRER_POLICY, X_CONTENT_TYPE_OPTIONS,
    X_FRAME_OPTIONS,
};
use axum::http::{HeaderName, HeaderValue};
use axum::middleware::Next;
use axum::response::IntoResponse;
use axum::response::Response;
use axum::routing::{delete, get, post};
use tokio::sync::Semaphore;
use tracing::error;

pub use assets::{AssetSource, Embedded, MemoryAssets};
pub use error::ApiError;
pub use pool::{MAX_WAITING, POOL_SIZE, ReaderPool};

use crate::health::HealthCounters;
use crate::net::Networks;
use crate::store::{Retention, Store};
use graph_cache::{GRAPH_CACHE_ENTRIES, GraphCache};

#[derive(Clone)]
pub struct AppState {
    /// The collector's store; the API only locks it to delete a dataset.
    pub store: Arc<Mutex<Store>>,
    pub reader_pool: Arc<ReaderPool>,
    pub nets: Arc<Networks>,
    pub health: Arc<HealthCounters>,
    /// `minute_days` / `raw_days` feed every request's `Params`.
    pub retention: Retention,
    /// The request time (`Params::now`, relative ranges); `Utc::now`
    /// except in tests.
    pub clock: Clock,
    /// Timeouts and CSV export bounds.
    pub limits: Limits,
    /// CSV export slots (`limits.export_slots`), taken before a pooled
    /// connection: exports can never hold the whole reader pool.
    pub exports: Arc<Semaphore>,
    /// Recent `/graph` answers (`limits.graph_cache_ttl*`).
    pub graph_cache: Arc<GraphCache>,
    /// Effective baseline settings, shared with the collector.
    ///
    /// **Lock order.** The collector's observer thread takes this lock for
    /// reading while the collector holds the store lock (the novelty check
    /// overlaps the batch write). A writer must therefore never hold the
    /// write side while it acquires the store lock: settings writes save
    /// to the DB in a store transaction, release the store lock, and only
    /// then take this lock for writing ([`AppState::settings_write`]
    /// serialises those two steps between writers).
    pub baseline_settings: Arc<std::sync::RwLock<netmap_types::BaselineSettings>>,
    /// The settings' defaults (environment, else built-in).
    pub baseline_defaults: Arc<netmap_types::BaselineSettings>,
    /// Held by a settings write (on a blocking thread, taken before the
    /// store lock) across its DB save and its update of
    /// [`baseline_settings`](Self::baseline_settings), so two writes publish
    /// in the order they saved. Never taken by the collector.
    pub settings_write: Arc<Mutex<()>>,
}

/// Request bounds. Defaults: JSON routes 30 s; at most 2 CSV exports at
/// once, each aborted when the client does not take a chunk for 30 s or
/// after 10 min in all; 64 KiB chunks, 8 in flight; `/graph` keeps at most
/// 2 500 edges (`NETMAP_GRAPH_MAX_EDGES`, see `dashboards::cap_edges`)
/// and its answers are cached 30 s, or 5 min beyond 2 days ([`graph_cache`]).
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub request_timeout: Duration,
    pub export_slots: usize,
    pub export_chunk_timeout: Duration,
    pub export_deadline: Duration,
    pub export_chunk: usize,
    pub export_depth: usize,
    pub graph_max_edges: usize,
    /// Lifetime of a cached `/graph` answer (zero: no cache).
    pub graph_cache_ttl: Duration,
    /// The same for windows over 2 days (hour grain).
    pub graph_cache_ttl_hours: Duration,
    /// Tests only: run on the export's connection before its query, to
    /// make an export that writes nothing for a long time.
    #[doc(hidden)]
    pub export_before_query: Option<fn(&duckdb::Connection) -> crate::query::QResult<()>>,
}

impl Default for Limits {
    fn default() -> Limits {
        Limits {
            request_timeout: Duration::from_secs(30),
            export_slots: 2,
            export_chunk_timeout: Duration::from_secs(30),
            export_deadline: Duration::from_secs(600),
            export_chunk: 64 * 1024,
            export_depth: 8,
            graph_max_edges: crate::query::dashboards::GRAPH_MAX_EDGES,
            graph_cache_ttl: graph_cache::GRAPH_CACHE_TTL,
            graph_cache_ttl_hours: graph_cache::GRAPH_CACHE_TTL_HOURS,
            export_before_query: None,
        }
    }
}

/// Source of the request time.
pub type Clock = fn() -> chrono::DateTime<chrono::Utc>;

impl AppState {
    /// Builds the state and its reader pool of [`POOL_SIZE`] connections.
    pub fn new(
        store: Arc<Mutex<Store>>,
        nets: Arc<Networks>,
        health: Arc<HealthCounters>,
        retention: Retention,
    ) -> anyhow::Result<AppState> {
        let reader_pool = Arc::new(ReaderPool::new(&lock_store(&store), POOL_SIZE)?);
        Ok(AppState {
            store,
            reader_pool,
            nets,
            health,
            retention,
            clock: chrono::Utc::now,
            limits: Limits::default(),
            exports: Arc::new(Semaphore::new(Limits::default().export_slots)),
            graph_cache: Arc::new(cache_for(&Limits::default())),
            baseline_settings: Arc::new(std::sync::RwLock::new(
                crate::baseline::settings::builtin(),
            )),
            baseline_defaults: Arc::new(crate::baseline::settings::builtin()),
            settings_write: Arc::new(Mutex::new(())),
        })
    }

    /// The same state sharing `settings` with the collector; `defaults`
    /// are what `DELETE /settings` goes back to.
    pub fn with_baseline_settings(
        mut self,
        settings: Arc<std::sync::RwLock<netmap_types::BaselineSettings>>,
        defaults: netmap_types::BaselineSettings,
    ) -> AppState {
        self.baseline_settings = settings;
        self.baseline_defaults = Arc::new(defaults);
        self
    }

    /// The same state with other limits (and export slots to match).
    pub fn with_limits(mut self, limits: Limits) -> AppState {
        self.exports = Arc::new(Semaphore::new(limits.export_slots.max(1)));
        self.graph_cache = Arc::new(cache_for(&limits));
        self.limits = limits;
        self
    }
}

fn cache_for(l: &Limits) -> GraphCache {
    GraphCache::new(
        l.graph_cache_ttl,
        l.graph_cache_ttl_hours,
        GRAPH_CACHE_ENTRIES,
    )
}

/// The whole app: API, embedded web assets, security headers.
pub fn router(state: AppState) -> Router {
    router_with_assets(state, Arc::new(Embedded))
}

/// [`router`] with another asset source (tests).
pub fn router_with_assets(state: AppState, assets: Arc<dyn AssetSource>) -> Router {
    let index = assets
        .get("index.html")
        .map(|a| String::from_utf8_lossy(&a.data).into_owned())
        .unwrap_or_default();
    let csp = HeaderValue::from_str(&content_security_policy(&index)).expect("the CSP is ASCII");
    let api = Router::new()
        .route("/datasets", get(handlers::datasets))
        .route("/datasets/{id}", delete(handlers::delete_dataset))
        .route("/graph", get(handlers::graph))
        .route("/networks", get(handlers::networks))
        .route("/paths", get(handlers::paths))
        .route("/top-talkers", get(handlers::top_talkers))
        .route("/search", get(handlers::search))
        .route("/health", get(handlers::health))
        .route("/ports", get(handlers::ports))
        .route("/ports/kpis", get(handlers::ports_kpis))
        .route("/ports/heatmap", get(handlers::port_heatmap))
        .route("/ports/{proto}/{port}/talkers", get(handlers::port_talkers))
        .route("/protocols", get(handlers::protocols))
        .route("/hosts/{ip}", get(handlers::host_summary))
        .route("/hosts/{ip}/timeline", get(handlers::host_timeline))
        .route("/hosts/{ip}/peers", get(handlers::host_peers))
        .route("/hosts/{ip}/services", get(handlers::host_services))
        .route("/hosts/{ip}/neighbours", get(handlers::host_neighbours))
        .route("/hosts/{ip}/names", get(handlers::host_names))
        .route("/hosts/{ip}/alerts", get(handlers::host_alerts))
        .route("/hosts/{ip}/files", get(handlers::host_files))
        .route("/hosts/{ip}/flows", get(handlers::host_flows))
        .route("/alerts", get(alerts::list))
        .route("/alerts/summary", get(alerts::summary_route))
        .route("/alerts/bulk", post(alerts::bulk))
        .route("/alerts/{id}", get(alerts::one).patch(alerts::patch))
        .route("/alerts/{id}/accept", post(alerts::accept))
        .route(
            "/settings",
            get(handlers::get_settings)
                .put(handlers::put_settings)
                .delete(handlers::reset_settings),
        )
        .fallback(handlers::api_not_found)
        .method_not_allowed_fallback(handlers::api_method_not_allowed)
        .layer(axum::middleware::from_fn_with_state(
            state.limits.request_timeout,
            api_timeout,
        ))
        .layer(axum::middleware::map_response(no_store))
        .with_state(state);
    Router::new()
        .nest("/netmap/api", api)
        .fallback(move |req: Request| assets::serve(assets.clone(), req))
        .layer(axum::middleware::map_response(move |res: Response| {
            let csp = csp.clone();
            async move { security_headers(res, csp) }
        }))
}

/// The CSP of the app (see the Task 9 report for each source):
/// `'wasm-unsafe-eval'` to compile the wasm modules, the hashes of the
/// inline scripts of `index.html` (Trunk's loader, the theme script), and
/// inline `style` attributes only (the views set widths and colours through
/// `style=`); no `<style>` element, `eval`, `blob:` or `data:`.
pub fn content_security_policy(index_html: &str) -> String {
    let mut script = String::from("'self' 'wasm-unsafe-eval'");
    for h in assets::inline_script_hashes(index_html) {
        script.push(' ');
        script.push_str(&h);
    }
    format!(
        "default-src 'self'; script-src {script}; worker-src 'self'; style-src 'self'; \
         style-src-attr 'unsafe-inline'; img-src 'self'; font-src 'self'; connect-src 'self'; \
         object-src 'none'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'"
    )
}

fn security_headers(mut res: Response, csp: HeaderValue) -> Response {
    let h = res.headers_mut();
    h.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    h.insert(REFERRER_POLICY, HeaderValue::from_static("same-origin"));
    h.insert(X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    h.insert(CONTENT_SECURITY_POLICY, csp);
    h.insert(
        HeaderName::from_static("cross-origin-opener-policy"),
        HeaderValue::from_static("same-origin"),
    );
    res
}

/// JSON routes answer within `request_timeout` or get a French 504. The CSV
/// export is exempt: it streams for longer, under its own bounds
/// ([`Limits`]). A query cut off here still finishes on the blocking pool
/// before its connection returns to the pool.
async fn api_timeout(State(d): State<Duration>, req: Request, next: Next) -> Response {
    if is_csv_export(&req) {
        return next.run(req).await;
    }
    match tokio::time::timeout(d, next.run(req)).await {
        Ok(r) => r,
        Err(_) => ApiError::Timeout.into_response(),
    }
}

fn is_csv_export(req: &Request) -> bool {
    req.uri().path().ends_with("/flows")
        && req
            .uri()
            .query()
            .is_some_and(|q| q.split('&').any(|kv| kv == "format=csv"))
}

/// API answers are per-user data behind authentication: never cached,
/// whatever a handler set.
async fn no_store(mut res: Response) -> Response {
    res.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

/// Locks the store, recovering a poisoned lock (see the module docs).
pub fn lock_store(m: &Mutex<Store>) -> MutexGuard<'_, Store> {
    m.lock().unwrap_or_else(|e| {
        error!("store lock was poisoned by a panic; recovering it");
        m.clear_poison();
        e.into_inner()
    })
}

/// Runs `f` with the store locked, on the current (blocking) thread, under
/// `catch_unwind`. A panic or an error is logged and becomes
/// [`ApiError::Internal`]; the lock is released (and usable) either way.
pub fn with_store_blocking<T>(
    store: &Mutex<Store>,
    f: impl FnOnce(&mut Store) -> anyhow::Result<T>,
) -> Result<T, ApiError> {
    let out = catch_unwind(AssertUnwindSafe(|| {
        let mut guard = lock_store(store);
        f(&mut guard)
    }));
    match out {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(ApiError::internal(&e)),
        Err(_) => {
            error!("a store operation panicked");
            Err(ApiError::Internal)
        }
    }
}

/// [`with_store_blocking`] on the blocking pool.
pub async fn with_store<T: Send + 'static>(
    store: Arc<Mutex<Store>>,
    f: impl FnOnce(&mut Store) -> anyhow::Result<T> + Send + 'static,
) -> Result<T, ApiError> {
    match tokio::task::spawn_blocking(move || with_store_blocking(&store, f)).await {
        Ok(r) => r,
        Err(e) => Err(ApiError::internal(&anyhow::Error::from(e))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn no_store_replaces_what_a_handler_set() {
        let res = ([(CACHE_CONTROL, "public, max-age=60")], "{}").into_response();
        let res = no_store(res).await;
        let values: Vec<_> = res.headers().get_all(CACHE_CONTROL).iter().collect();
        assert_eq!(values, ["no-store"]);
    }

    /// Warm parts unlisted by a pack must outlive any read that may have
    /// listed them, the longest being a CSV export.
    #[test]
    fn pack_unlink_grace_outlives_an_export() {
        let grace = crate::store::PACK_UNLINK_GRACE
            .to_std()
            .expect("a positive grace");
        assert!(grace > Limits::default().export_deadline);
        assert!(grace > Limits::default().request_timeout);
    }
}
