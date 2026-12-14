//! Route handlers. Each parses its parameters (French 400 on a bad one),
//! then runs its query on the reader pool.

use std::time::Instant;

use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::http::header;
use axum::response::{IntoResponse, Response};
use duckdb::{Connection, OptionalExt};
use netmap_types::Dir;
use serde::Serialize;

use super::error::ApiError;
use super::extract::{ApiQuery, JsonBody, JsonContentType, P, Q, host_ip};
use super::graph_cache::{GraphKey, round_window};
use super::{AppState, with_store};
use crate::baseline::settings::{self, SettingsError};
use crate::net::ip_text;
use crate::query::host::{self, FLOW_PAGE, FlowFilter, timeline_step};
use crate::query::ports::{self, PortSide};
use crate::query::{Params, QResult, check_params, dashboards, datasets, ip_val};

type ApiResult = Result<Response, ApiError>;

fn json<T: Serialize>(v: T) -> ApiResult {
    Ok(Json(v).into_response())
}

fn params(st: &AppState, q: &ApiQuery) -> Result<Params, ApiError> {
    q.params((st.clock)(), &st.retention)
}

pub async fn api_not_found() -> ApiError {
    ApiError::not_found("ressource d'API inconnue")
}

pub async fn api_method_not_allowed() -> ApiError {
    ApiError::MethodNotAllowed
}

// ------------------------------------------------------------- datasets

pub async fn datasets(State(st): State<AppState>) -> ApiResult {
    json(st.reader_pool.run(|c, _| datasets::datasets(c)).await?)
}

/// Deletes a replay dataset (rows and archive parts, through the store):
/// 204; `live` or a malformed id 400; an unknown id 404. The check runs
/// under the store lock, in the same critical section as the delete.
pub async fn delete_dataset(State(st): State<AppState>, P(id): P<String>) -> ApiResult {
    let graph_cache = st.graph_cache.clone();
    let checked = with_store(st.store.clone(), move |s| {
        let c = s.reader()?;
        if let Err(e) = datasets::check_deletable(&c, &id) {
            return Ok(Err(e));
        }
        drop(c);
        s.delete_dataset(&id)?;
        graph_cache.clear();
        Ok(Ok(()))
    })
    .await?;
    checked?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

// ------------------------------------------------------------ dashboards

/// Served from [`GraphCache`](super::graph_cache::GraphCache) when the same
/// graph (window rounded to its grain) was computed within its TTL.
/// Concurrent misses on one key run one query; the others wait for it and
/// read the cache, or get a 503 when too many already wait
/// ([`Flight::turn`](super::graph_cache::Flight::turn)).
pub async fn graph(State(st): State<AppState>, Q(q): Q<ApiQuery>) -> ApiResult {
    let mut p = params(&st, &q)?;
    let span = round_window(&mut p);
    let limit = dashboards::graph_limit(q.limit.unwrap_or(300));
    let max_edges = st.limits.graph_max_edges;
    let key = GraphKey::new(&p, limit, max_edges);
    let cache = st.graph_cache.clone();
    if let Some(b) = cache.get(&key, Instant::now()) {
        return Ok(json_bytes(b));
    }
    // Dropped on every path, an aborted request included.
    let flight = cache.flight(&key);
    let res = {
        let turn = flight.turn().await;
        // Looked up before a refusal too: the flight may have just ended.
        match (cache.get(&key, Instant::now()), turn) {
            (Some(b), _) => Ok(b),
            (None, Err(busy)) => Err(busy),
            (None, Ok(_turn)) => {
                let generation = cache.generation();
                let nets = st.nets.clone();
                let run = st
                    .reader_pool
                    .run(move |c, d| dashboards::graph(c, d, &p, &nets, limit, max_edges))
                    .await;
                run.and_then(|g| {
                    let b = Bytes::from(
                        serde_json::to_vec(&g).map_err(|e| ApiError::internal(&e.into()))?,
                    );
                    cache.put(key.clone(), span, b.clone(), Instant::now(), generation);
                    Ok(b)
                })
            }
        }
    };
    drop(flight);
    Ok(json_bytes(res?))
}

fn json_bytes(b: Bytes) -> Response {
    ([(header::CONTENT_TYPE, "application/json")], b).into_response()
}

pub async fn networks(State(st): State<AppState>, Q(q): Q<ApiQuery>) -> ApiResult {
    let p = params(&st, &q)?;
    let nets = st.nets.clone();
    let group = q.group.clone();
    json(
        st.reader_pool
            .run(move |c, d| dashboards::networks(c, d, &p, &nets, group.as_deref()))
            .await?,
    )
}

pub async fn paths(State(st): State<AppState>, Q(q): Q<ApiQuery>) -> ApiResult {
    let p = params(&st, &q)?;
    let limit = q.limit.unwrap_or(20);
    json(
        st.reader_pool
            .run(move |c, d| dashboards::paths(c, d, &p, limit))
            .await?,
    )
}

/// A bare JSON array of [`netmap_types::TopTalker`].
pub async fn top_talkers(State(st): State<AppState>, Q(q): Q<ApiQuery>) -> ApiResult {
    let p = params(&st, &q)?;
    let limit = q.limit.unwrap_or(10);
    json(
        st.reader_pool
            .run(move |c, d| dashboards::top_talkers(c, d, &p, limit))
            .await?,
    )
}

pub async fn search(State(st): State<AppState>, Q(q): Q<ApiQuery>) -> ApiResult {
    let p = params(&st, &q)?;
    let text = q.q.clone().unwrap_or_default();
    json(
        st.reader_pool
            .run(move |c, d| dashboards::search(c, d, &p, &text))
            .await?,
    )
}

/// Collector health; never touches the store or its lock.
pub async fn health(State(st): State<AppState>) -> ApiResult {
    let h = st.health.clone();
    match tokio::task::spawn_blocking(move || h.snapshot()).await {
        Ok(s) => json(s),
        Err(e) => Err(ApiError::internal(&e.into())),
    }
}

// ----------------------------------------------------------------- ports

/// `/ports?by=dst|src&limit=50`: a bare array of [`netmap_types::PortStat`].
pub async fn ports(State(st): State<AppState>, Q(q): Q<ApiQuery>) -> ApiResult {
    let p = params(&st, &q)?;
    let by = PortSide::parse(q.by.as_deref().unwrap_or("dst"))?;
    let limit = q.limit.unwrap_or(50);
    json(
        st.reader_pool
            .run(move |c, d| ports::ports(c, d, &p, by, limit))
            .await?,
    )
}

pub async fn ports_kpis(State(st): State<AppState>, Q(q): Q<ApiQuery>) -> ApiResult {
    let p = params(&st, &q)?;
    json(
        st.reader_pool
            .run(move |c, d| ports::ports_kpis(c, d, &p))
            .await?,
    )
}

pub async fn protocols(State(st): State<AppState>, Q(q): Q<ApiQuery>) -> ApiResult {
    let p = params(&st, &q)?;
    json(
        st.reader_pool
            .run(move |c, d| ports::protocols(c, d, &p))
            .await?,
    )
}

/// `/ports/heatmap?limit=12`.
pub async fn port_heatmap(State(st): State<AppState>, Q(q): Q<ApiQuery>) -> ApiResult {
    let p = params(&st, &q)?;
    let limit = q.limit.unwrap_or(12);
    json(
        st.reader_pool
            .run(move |c, d| ports::port_heatmap(c, d, &p, limit))
            .await?,
    )
}

/// `/ports/{proto}/{port}/talkers?limit=20`: the proto is matched
/// case-insensitively (the web sends it lower-case); the pairs are keyed by
/// the destination port.
pub async fn port_talkers(
    State(st): State<AppState>,
    P((proto, port)): P<(String, String)>,
    Q(q): Q<ApiQuery>,
) -> ApiResult {
    let p = params(&st, &q)?;
    let port: u16 = port.parse().map_err(|_| {
        ApiError::bad(format!(
            "port invalide : « {} »",
            port.chars().take(16).collect::<String>()
        ))
    })?;
    let limit = q.limit.unwrap_or(20);
    json(
        st.reader_pool
            .run(move |c, d| ports::port_talkers(c, d, &p, &proto, port, limit))
            .await?,
    )
}

// ----------------------------------------------------------------- hosts

pub fn unknown_host(ip: u128) -> ApiError {
    ApiError::not_found(format!(
        "hôte inconnu dans ce jeu de données : {}",
        ip_text(ip)
    ))
}

/// Whether `ip` was ever seen in the dataset (a `hosts` row). Checks the
/// params first (unknown dataset → 404, bad range or proto → 400).
pub fn host_known(c: &Connection, p: &Params, ip: u128) -> QResult<bool> {
    check_params(c, p)?;
    Ok(c.query_row(
        "SELECT 1 FROM hosts WHERE dataset = ? AND ip = ?",
        duckdb::params![p.dataset, ip_val(ip)],
        |_| Ok(()),
    )
    .optional()?
    .is_some())
}

/// Runs a host query after checking that the host exists (404 otherwise).
async fn host_query<T, F>(st: &AppState, ip: u128, p: Params, f: F) -> ApiResult
where
    T: Serialize + Send + 'static,
    F: FnOnce(&Connection, &std::path::Path, &Params) -> QResult<T> + Send + 'static,
{
    let r = st
        .reader_pool
        .run(move |c, d| {
            if !host_known(c, &p, ip)? {
                return Ok(None);
            }
            f(c, d, &p).map(Some)
        })
        .await?;
    match r {
        Some(v) => json(v),
        None => Err(unknown_host(ip)),
    }
}

pub async fn host_summary(
    State(st): State<AppState>,
    P(ip): P<String>,
    Q(q): Q<ApiQuery>,
) -> ApiResult {
    let ip = host_ip(&ip)?;
    let p = params(&st, &q)?;
    let nets = st.nets.clone();
    match st
        .reader_pool
        .run(move |c, d| host::host_summary(c, d, &p, &nets, ip))
        .await?
    {
        Some(s) => json(s),
        None => Err(unknown_host(ip)),
    }
}

/// `step=auto` (what the web sends) or the explicit step the range gets
/// anyway (`1m`, `5m`, `1h`, `1d`, see [`timeline_step`]); the server
/// picks the step, so any other value is refused rather than ignored.
fn check_step(step: Option<&str>, p: &Params) -> Result<(), ApiError> {
    let Some(step) = step else { return Ok(()) };
    if step == "auto" {
        return Ok(());
    }
    let s = timeline_step(p.from, p.to);
    let expected = match s.num_minutes() {
        1 => "1m",
        5 => "5m",
        60 => "1h",
        _ => "1d",
    };
    if !["1m", "5m", "1h", "1d"].contains(&step) {
        return Err(ApiError::bad(
            "paramètre « step » invalide : auto, 1m, 5m, 1h ou 1d",
        ));
    }
    if step != expected {
        return Err(ApiError::bad(format!(
            "pas « {step} » non pris en charge pour cette période : utilisez auto ({expected})"
        )));
    }
    Ok(())
}

pub async fn host_timeline(
    State(st): State<AppState>,
    P(ip): P<String>,
    Q(q): Q<ApiQuery>,
) -> ApiResult {
    let ip = host_ip(&ip)?;
    let p = params(&st, &q)?;
    check_step(q.step.as_deref(), &p)?;
    host_query(&st, ip, p, move |c, d, p| host::host_timeline(c, d, p, ip)).await
}

pub async fn host_peers(
    State(st): State<AppState>,
    P(ip): P<String>,
    Q(q): Q<ApiQuery>,
) -> ApiResult {
    let ip = host_ip(&ip)?;
    let p = params(&st, &q)?;
    let limit = q.limit.unwrap_or(50);
    host_query(&st, ip, p, move |c, d, p| {
        host::host_peers(c, d, p, ip, limit)
    })
    .await
}

pub async fn host_services(
    State(st): State<AppState>,
    P(ip): P<String>,
    Q(q): Q<ApiQuery>,
) -> ApiResult {
    let ip = host_ip(&ip)?;
    let p = params(&st, &q)?;
    host_query(&st, ip, p, move |c, d, p| host::host_services(c, d, p, ip)).await
}

pub async fn host_neighbours(
    State(st): State<AppState>,
    P(ip): P<String>,
    Q(q): Q<ApiQuery>,
) -> ApiResult {
    let ip = host_ip(&ip)?;
    let p = params(&st, &q)?;
    let limit = q.limit.unwrap_or(30);
    let nets = st.nets.clone();
    host_query(&st, ip, p, move |c, d, p| {
        host::host_neighbours(c, d, p, &nets, ip, limit)
    })
    .await
}

pub async fn host_names(
    State(st): State<AppState>,
    P(ip): P<String>,
    Q(q): Q<ApiQuery>,
) -> ApiResult {
    let ip = host_ip(&ip)?;
    let p = params(&st, &q)?;
    let limit = q.limit;
    host_query(&st, ip, p, move |c, d, p| {
        host::host_names(c, d, p, ip, limit)
    })
    .await
}

pub async fn host_alerts(
    State(st): State<AppState>,
    P(ip): P<String>,
    Q(q): Q<ApiQuery>,
) -> ApiResult {
    let ip = host_ip(&ip)?;
    let p = params(&st, &q)?;
    let limit = q.limit;
    host_query(&st, ip, p, move |c, d, p| {
        host::host_alerts(c, d, p, ip, limit)
    })
    .await
}

pub async fn host_files(
    State(st): State<AppState>,
    P(ip): P<String>,
    Q(q): Q<ApiQuery>,
) -> ApiResult {
    let ip = host_ip(&ip)?;
    let p = params(&st, &q)?;
    let limit = q.limit;
    host_query(&st, ip, p, move |c, d, p| {
        host::host_files(c, d, p, ip, limit)
    })
    .await
}

/// Flow table page (JSON) or CSV export (`format=csv`). `dir`, `peer`,
/// `port` and `proto` are the table's own filters (the web sends no global
/// filter here), so they are not applied as global filters.
pub async fn host_flows(
    State(st): State<AppState>,
    P(ip): P<String>,
    Q(q): Q<ApiQuery>,
) -> ApiResult {
    let ip = host_ip(&ip)?;
    let mut p = params(&st, &q)?;
    p.proto = None;
    p.port = None;
    let dir = match q.dir.as_deref() {
        None => None,
        Some("out") => Some(Dir::Out),
        Some("in") => Some(Dir::In),
        Some("both") => Some(Dir::Both),
        Some(_) => {
            return Err(ApiError::bad(
                "paramètre « dir » invalide : out, in ou both",
            ));
        }
    };
    let peer = q
        .peer
        .as_deref()
        .map(|s| {
            crate::net::parse_ip(s)
                .ok_or_else(|| ApiError::bad("paramètre « peer » invalide : adresse IP attendue"))
        })
        .transpose()?;
    let filter = FlowFilter {
        dir,
        peer,
        port: q.port,
        proto: q.proto.clone(),
    };
    match q.format.as_deref() {
        None | Some("json") => {
            let cursor = q.cursor.clone();
            host_query(&st, ip, p, move |c, d, p| {
                host::host_flows(c, d, p, ip, &filter, cursor.as_deref(), FLOW_PAGE)
            })
            .await
        }
        Some("csv") => Ok(super::csv::export(&st, p, ip, filter).await),
        Some(_) => Err(ApiError::bad("paramètre « format » invalide : json ou csv")),
    }
}

// -------------------------------------------------------------- settings

/// The settings with their read-only facts (learning, env retention).
fn settings_view(
    c: &Connection,
    defaults: &netmap_types::BaselineSettings,
    retention: &crate::store::Retention,
) -> anyhow::Result<netmap_types::SettingsView> {
    let mut v = settings::load(c, defaults)?;
    v.facts = netmap_types::SettingsFacts {
        learning: super::alerts::learning_status(c, v.values.min_learning_hours)?,
        retention_raw_days: retention.raw_days,
        retention_minute_days: retention.minute_days,
        retention_hour_days: retention.hour_days,
        retention_replay_days: retention.replay_days,
    };
    Ok(v)
}

/// Saves `patch` (or, for `None`, forgets every saved value) and makes the
/// result the effective settings, in **one blocking step that runs to its
/// end** even when the request is dropped (API timeout, client gone): the
/// DB and the shared settings never disagree. The answer is read in that
/// step too, not through the reader pool: once saved, a change is never
/// answered with the pool's 503. Lock order: `settings_write`, then the
/// store lock, released before the settings write lock (see
/// `AppState::baseline_settings`).
async fn write_settings(st: &AppState, patch: Option<serde_json::Value>) -> ApiResult {
    let store = st.store.clone();
    let shared = st.baseline_settings.clone();
    let turn = st.settings_write.clone();
    let defaults = st.baseline_defaults.clone();
    let retention = st.retention;
    let task = tokio::task::spawn_blocking(move || {
        let _turn = turn.lock().unwrap_or_else(|e| e.into_inner());
        let (values, view) = super::with_store_blocking(&store, |s| {
            let values = match &patch {
                Some(p) => match settings::save(s.writer(), p, &defaults) {
                    Ok(v) => v.values,
                    Err(SettingsError::Db(e)) => return Err(e),
                    Err(e) => return Ok(Err(ApiError::bad(e.to_string()))),
                },
                None => {
                    settings::reset(s.writer())?;
                    (*defaults).clone()
                }
            };
            // Saved: a failure to read the answer must not keep the values
            // from being published below.
            let view = settings_view(s.writer(), &defaults, &retention);
            Ok(Ok((values, view)))
        })??;
        // The store lock is released: only now the settings write lock.
        *shared.write().unwrap_or_else(|e| e.into_inner()) = values;
        view.map_err(|e| ApiError::internal(&e))
    });
    match task.await {
        Ok(r) => json(r?),
        Err(e) => Err(ApiError::internal(&e.into())),
    }
}

pub async fn get_settings(State(st): State<AppState>) -> ApiResult {
    let defaults = st.baseline_defaults.clone();
    let retention = st.retention;
    json(
        st.reader_pool
            .run(move |c, _| Ok(settings_view(c, &defaults, &retention)?))
            .await?,
    )
}

/// `PUT /settings`: a partial object; unknown keys, wrong types and out of
/// range values are a French 400 and nothing is saved.
pub async fn put_settings(State(st): State<AppState>, JsonBody(patch): JsonBody) -> ApiResult {
    write_settings(&st, Some(patch)).await
}

/// `DELETE /settings`: forgets every saved value, back to the defaults.
/// Requires the JSON content type like every write (ruling R27).
pub async fn reset_settings(State(st): State<AppState>, _json: JsonContentType) -> ApiResult {
    write_settings(&st, None).await
}
