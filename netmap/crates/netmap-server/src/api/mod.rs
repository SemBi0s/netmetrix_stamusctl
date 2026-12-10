//! HTTP API under `/netmap/api` (spec §5.5) and the web app under `/netmap/`.
//!
//! - Every API answer is JSON (CSV export aside); errors are
//!   `{"error": "<français>"}`: 400 bad parameter, 404 unknown host, dataset
//!   or route, 500 with a generic message (the cause is logged only).
//! - Queries run on the [`ReaderPool`] (cloned connections, blocking pool),
//!   never under the collector's store lock; only `DELETE /datasets/{id}`
//!   takes that lock.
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

pub mod assets;
pub mod csv;
pub mod error;
pub mod extract;
mod handlers;
pub mod pool;

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex, MutexGuard};

use axum::Router;
use axum::extract::Request;
use axum::http::header::{
    CACHE_CONTROL, CONTENT_SECURITY_POLICY, REFERRER_POLICY, X_CONTENT_TYPE_OPTIONS,
    X_FRAME_OPTIONS,
};
use axum::http::{HeaderName, HeaderValue};
use axum::response::Response;
use axum::routing::{delete, get};
use tracing::error;

pub use assets::{AssetSource, Embedded, MemoryAssets};
pub use error::ApiError;
pub use pool::{POOL_SIZE, ReaderPool};

use crate::health::HealthCounters;
use crate::net::Networks;
use crate::store::{Retention, Store};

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
        })
    }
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
        .route("/hosts/{ip}", get(handlers::host_summary))
        .route("/hosts/{ip}/timeline", get(handlers::host_timeline))
        .route("/hosts/{ip}/peers", get(handlers::host_peers))
        .route("/hosts/{ip}/services", get(handlers::host_services))
        .route("/hosts/{ip}/neighbours", get(handlers::host_neighbours))
        .route("/hosts/{ip}/names", get(handlers::host_names))
        .route("/hosts/{ip}/alerts", get(handlers::host_alerts))
        .route("/hosts/{ip}/files", get(handlers::host_files))
        .route("/hosts/{ip}/flows", get(handlers::host_flows))
        .fallback(handlers::api_not_found)
        .method_not_allowed_fallback(handlers::api_method_not_allowed)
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

/// API answers are per-user data behind authentication: never cached.
async fn no_store(mut res: Response) -> Response {
    res.headers_mut()
        .entry(CACHE_CONTROL)
        .or_insert(HeaderValue::from_static("no-store"));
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
