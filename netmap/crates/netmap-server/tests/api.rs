//! HTTP API, static files and configuration (Task 9).

mod common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::http::{HeaderMap, Method, Request, StatusCode};
use chrono::Duration;
use common::*;
use netmap_server::api::{
    AppState, Limits, MAX_WAITING, MemoryAssets, POOL_SIZE, content_security_policy, lock_store,
    router, router_with_assets, with_store,
};
use netmap_server::config::Config;
use netmap_server::health::HealthCounters;
use netmap_server::net::{Networks, parse_ip};
use netmap_server::query::QueryError;
use netmap_server::server::{RetentionSchedule, healthcheck, retention_due, run_retention};
use netmap_server::store::{Retention, Store, StoreConfig};
use serde_json::Value;
use tempfile::TempDir;
use tower::ServiceExt;

/// The fixture's live window: today 00:00 to the fixture's now.
const WIN: &str = "from=2026-12-09T00:00:00Z&to=2026-12-09T12:00:00Z";

struct App {
    _dir: Option<TempDir>,
    state: AppState,
}

impl App {
    fn router(&self) -> Router {
        router(self.state.clone())
    }

    async fn get(&self, uri: &str) -> (StatusCode, HeaderMap, Bytes) {
        send(self.router(), Method::GET, uri, &[]).await
    }

    async fn json(&self, uri: &str) -> (StatusCode, Value) {
        let (s, h, b) = self.get(uri).await;
        assert!(
            h["content-type"]
                .to_str()
                .unwrap()
                .starts_with("application/json"),
            "{uri}: {:?}",
            h["content-type"]
        );
        (s, serde_json::from_slice(&b).unwrap())
    }
}

async fn send(
    app: Router,
    method: Method,
    uri: &str,
    headers: &[(&str, &str)],
) -> (StatusCode, HeaderMap, Bytes) {
    let mut req = Request::builder().method(method).uri(uri);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let res = app.oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
    let status = res.status();
    let headers = res.headers().clone();
    let body = to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (status, headers, body)
}

fn state_for(store: Store, nets: Networks, dir: &std::path::Path) -> AppState {
    let mut st = AppState::new(
        Arc::new(Mutex::new(store)),
        Arc::new(nets),
        Arc::new(HealthCounters::new(dir)),
        Retention::default(),
    )
    .unwrap();
    st.clock = now;
    st
}

fn fixture_app() -> App {
    let f = fixture_store();
    let state = state_for(f.store, f.nets, f.dir.path());
    App {
        _dir: Some(f.dir),
        state,
    }
}

fn empty_app() -> App {
    let dir = TempDir::new().unwrap();
    let store = Store::open(&StoreConfig {
        data_dir: dir.path().to_path_buf(),
        memory_limit: "256MB".into(),
        threads: 2,
    })
    .unwrap();
    let state = state_for(store, fixture_networks(), dir.path());
    App {
        _dir: Some(dir),
        state,
    }
}

fn error_text(v: &Value) -> &str {
    v["error"].as_str().expect("an error message")
}

// ------------------------------------------------------------------ API

#[tokio::test]
async fn empty_store_endpoints_return_empty() {
    let app = empty_app();
    for path in ["/datasets", "/top-talkers", "/search?q=10.0"] {
        let (s, v) = app.json(&format!("/netmap/api{path}")).await;
        assert_eq!(s, StatusCode::OK, "{path}: {v}");
        assert_eq!(v, serde_json::json!([]), "{path}");
    }
    let (s, v) = app.json("/netmap/api/graph").await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["nodes"], serde_json::json!([]));
    assert_eq!(v["edges"], serde_json::json!([]));
    let (s, v) = app.json("/netmap/api/paths").await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["paths"], serde_json::json!([]));
    let (s, v) = app.json("/netmap/api/networks").await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(v["groups"].as_array().unwrap().is_empty(), "{v}");

    let (s, v) = app.json("/netmap/api/hosts/10.0.0.1").await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert!(!error_text(&v).is_empty());
    for sub in [
        "timeline",
        "peers",
        "services",
        "neighbours",
        "names",
        "alerts",
        "files",
        "flows",
    ] {
        let (s, v) = app.json(&format!("/netmap/api/hosts/10.0.0.1/{sub}")).await;
        assert_eq!(s, StatusCode::NOT_FOUND, "{sub}: {v}");
    }

    let (s, v) = app.json("/netmap/api/health").await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["eve_present"], Value::Bool(false));
    assert_eq!(v["cold_bytes"], 0);
    assert_eq!(v["cold_after_days"], 7);
}

#[tokio::test]
async fn dashboard_and_host_routes_answer_the_web_contract() {
    let app = fixture_app();
    let q = format!("dataset=live&{WIN}");
    let (s, v) = app
        .json(&format!("/netmap/api/top-talkers?limit=10&{q}"))
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let arr = v.as_array().expect("a bare array");
    assert_eq!(arr[0]["ip"], "10.0.1.10");
    let (s, v) = app.json(&format!("/netmap/api/graph?limit=300&{q}")).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(!v["nodes"].as_array().unwrap().is_empty());
    let all = v["edges"].as_array().unwrap().len();
    assert_eq!(v["edges_total"], all as u64, "{v}");
    assert_eq!(v["edges_truncated"], false);
    let (s, v) = app
        .json(&format!("/netmap/api/paths?limit=20&{q}&proto=TCP"))
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(!v["paths"].as_array().unwrap().is_empty());
    let (s, v) = app
        .json(&format!("/netmap/api/networks?group=Serveurs&{q}"))
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (s, v) = app
        .json(&format!("/netmap/api/search?q=fileserver&{q}"))
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v[0]["ip"], "10.0.1.10", "{v}");
    let (s, v) = app.json("/netmap/api/datasets").await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v[0]["id"], "live");
    assert_eq!(v[0]["name"], "Direct");
    assert!(
        v.as_array()
            .unwrap()
            .iter()
            .any(|d| d["id"] == REPLAY && d["kind"] == "replay")
    );

    let host = "/netmap/api/hosts/10.0.1.10";
    let (s, v) = app.json(&format!("{host}?{q}")).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    for sub in [
        "timeline?step=auto",
        "peers?limit=50",
        "services",
        "neighbours?limit=30",
        "names",
        "alerts",
        "files",
        "flows",
    ] {
        let sep = if sub.contains('?') { '&' } else { '?' };
        let (s, v) = app.json(&format!("{host}/{sub}{sep}{q}")).await;
        assert_eq!(s, StatusCode::OK, "{sub}: {v}");
    }
    // The web percent-encodes the IP segment.
    let (s, _) = app
        .json(&format!("/netmap/api/hosts/fe80%3A%3A1?{q}"))
        .await;
    assert_eq!(s, StatusCode::OK);
    // Flow filters as the web sends them.
    let (s, v) = app
        .json(&format!(
            "{host}/flows?{q}&dir=in&peer=10.0.1.42&port=445&proto=TCP"
        ))
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(v["total"].as_u64().unwrap() > 0, "{v}");
    // Beyond raw retention: exactly the notice, 200.
    let (s, v) = app
        .json(&format!(
            "{host}/names?from=2026-10-01T00:00:00Z&to=2026-10-02T00:00:00Z"
        ))
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v, serde_json::json!({"retained_days": 30}));
    // Replay dataset, unknown dataset.
    let (s, _) = app
        .json("/netmap/api/hosts/10.66.66.66?dataset=capture.pcap&from=2025-06-01T00:00:00Z&to=2025-06-02T00:00:00Z")
        .await;
    assert_eq!(s, StatusCode::OK);
    let (s, v) = app.json("/netmap/api/graph?dataset=nope").await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert!(error_text(&v).contains("nope"));
}

#[tokio::test]
async fn host_route_accepts_compressed_ipv6() {
    let mut f = fixture_store();
    // Stored from Suricata's expanded spelling.
    let expanded = "fe80:0000:0000:0000:0200:00ff:fe00:0100";
    let ev = flow(
        "live",
        t("2026-12-09T10:30:00Z"),
        expanded,
        Some(5353),
        "fe80::1",
        Some(5353),
        "UDP",
        None,
        100,
        0,
    );
    write(&mut f.store, &f.nets, vec![ev], 900_000_000);
    let app = App {
        state: state_for(f.store, f.nets, f.dir.path()),
        _dir: Some(f.dir),
    };
    for spelled in [
        "fe80::200:ff:fe00:100",
        expanded,
        "fe80%3A%3A200%3Aff%3Afe00%3A100",
        "FE80::200:FF:FE00:100",
    ] {
        let (s, v) = app
            .json(&format!("/netmap/api/hosts/{spelled}?{WIN}"))
            .await;
        assert_eq!(s, StatusCode::OK, "{spelled}: {v}");
        assert_eq!(v["ip"], "fe80::200:ff:fe00:100", "{v}");
    }
    // A mapped IPv4 finds the IPv4 host.
    let (s, v) = app
        .json(&format!("/netmap/api/hosts/::ffff:10.0.1.10?{WIN}"))
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (s, v) = app.json("/netmap/api/hosts/pas-une-ip").await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(error_text(&v).contains("IP"), "{v}");
}

#[tokio::test]
async fn bad_range_is_400_in_french() {
    let app = fixture_app();
    for q in [
        "from=-400d",
        "from=hier",
        "from=2026-12-09T12:00:00Z&to=2026-12-09T00:00:00Z",
        "proto=TC%20P",
        "dataset=",
    ] {
        let (s, v) = app.json(&format!("/netmap/api/graph?{q}")).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{q}: {v}");
        let e = error_text(&v);
        assert!(!e.is_empty());
        assert!(e.chars().next().unwrap().is_uppercase(), "{e}");
    }
    let (_, v) = app.json("/netmap/api/graph?from=-400d").await;
    assert!(error_text(&v).contains("ériode trop longue"), "{v}");
    // Timeline steps: auto, or the range's own; anything else refused.
    let h = "/netmap/api/hosts/10.0.1.10/timeline";
    let (s, _) = app.json(&format!("{h}?{WIN}&step=5m")).await;
    assert_eq!(s, StatusCode::OK);
    for step in ["1m", "10m", "beaucoup"] {
        let (s, v) = app.json(&format!("{h}?{WIN}&step={step}")).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{step}: {v}");
    }
    for bad in ["dir=up", "peer=x", "format=xml"] {
        let (s, v) = app
            .json(&format!("/netmap/api/hosts/10.0.1.10/flows?{WIN}&{bad}"))
            .await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{bad}: {v}");
    }
}

#[tokio::test]
async fn rejected_params_are_french_json_not_axum_text() {
    let app = fixture_app();
    for (q, field) in [
        ("port=abc", "port"),
        ("port=70000", "port"),
        ("limit=-1", "limit"),
        ("limit=1&limit=2", "limit"),
    ] {
        let (s, v) = app.json(&format!("/netmap/api/top-talkers?{q}")).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{q}: {v}");
        let e = error_text(&v);
        assert!(e.contains(field) && e.contains("invalide"), "{q}: {e}");
        assert!(!e.contains("Failed"), "{e}");
    }
}

#[tokio::test]
async fn unknown_api_route_is_json_404() {
    let app = fixture_app();
    for path in [
        "/netmap/api/",
        "/netmap/api//graph",
        "/netmap/api/hosts/",
        "/netmap/api/nope",
        "/netmap/api/ports/tcp/445",
        "/netmap/api/ports/tcp/445/nope",
        "/netmap/api",
        "/netmap/api/hosts/10.0.1.10/nope",
    ] {
        let (s, v) = app.json(path).await;
        assert_eq!(s, StatusCode::NOT_FOUND, "{path}");
        assert!(!error_text(&v).is_empty());
    }
    let (s, h, b) = send(app.router(), Method::POST, "/netmap/api/graph", &[]).await;
    assert_eq!(s, StatusCode::METHOD_NOT_ALLOWED);
    assert!(h["content-type"].to_str().unwrap().contains("json"));
    assert!(serde_json::from_slice::<Value>(&b).unwrap()["error"].is_string());
}

#[tokio::test]
async fn internal_errors_are_masked() {
    let app = fixture_app();
    // A listed Parquet part vanishes under the server: the query fails.
    fn rm_parquet(d: &std::path::Path) {
        for e in std::fs::read_dir(d).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                rm_parquet(&p);
            } else if p.extension().is_some_and(|x| x == "parquet") {
                std::fs::remove_file(p).unwrap();
            }
        }
    }
    rm_parquet(app._dir.as_ref().unwrap().path());
    let (s, v) = app
        .json("/netmap/api/top-talkers?from=2026-12-08T00:00:00Z&to=2026-12-09T12:00:00Z&proto=TCP")
        .await;
    assert_eq!(s, StatusCode::INTERNAL_SERVER_ERROR, "{v}");
    assert_eq!(v, serde_json::json!({"error": "Erreur interne du serveur"}));
    // A QueryError::Internal maps to the same body.
    let r = app
        .state
        .reader_pool
        .run(|_, _| -> Result<(), QueryError> {
            Err(QueryError::Internal(anyhow::anyhow!(
                "SELECT secret FROM /data/x"
            )))
        })
        .await;
    assert_eq!(r.unwrap_err().message(), "Erreur interne du serveur");
}

#[tokio::test]
async fn panics_never_break_later_requests() {
    let app = fixture_app();
    // More panics than pooled connections.
    for _ in 0..6 {
        let r = app
            .state
            .reader_pool
            .run(|c, _| -> Result<(), QueryError> {
                let _tx = c.unchecked_transaction().unwrap();
                panic!("forced panic in a query closure")
            })
            .await;
        assert_eq!(r.unwrap_err().status(), StatusCode::INTERNAL_SERVER_ERROR);
    }
    let (s, v) = app.json(&format!("/netmap/api/top-talkers?{WIN}")).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v[0]["ip"], "10.0.1.10");

    // A panic while holding the store lock poisons it; it is recovered.
    let r = with_store(app.state.store.clone(), |_| -> anyhow::Result<()> {
        panic!("forced panic under the store lock")
    })
    .await;
    assert!(r.is_err());
    assert!(app.state.store.is_poisoned(), "the panic poisoned the lock");
    drop(lock_store(&app.state.store));
    assert!(!app.state.store.is_poisoned());
    let (s, _, _) = send(
        app.router(),
        Method::DELETE,
        &format!("/netmap/api/datasets/{REPLAY}"),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let (s, _) = app.json(&format!("/netmap/api/top-talkers?{WIN}")).await;
    assert_eq!(s, StatusCode::OK);
}

#[tokio::test]
async fn graph_answers_are_cached_and_cleared_by_a_delete() {
    let app = fixture_app();
    let uri =
        "/netmap/api/graph?dataset=capture.pcap&from=2025-06-01T00:00:00Z&to=2025-06-02T00:00:00Z";
    let (s, first) = app.json(uri).await;
    assert_eq!(s, StatusCode::OK, "{first}");
    assert!(!first["nodes"].as_array().unwrap().is_empty(), "{first}");
    assert_eq!(app.state.graph_cache.len(), 1);
    // Same window to the minute: same key, same answer.
    let (_, again) = app
        .json("/netmap/api/graph?dataset=capture.pcap&from=2025-06-01T00:00:20Z&to=2025-06-01T23:59:40Z")
        .await;
    assert_eq!(again, first);
    assert_eq!(app.state.graph_cache.len(), 1);
    let (s, _, _) = send(
        app.router(),
        Method::DELETE,
        &format!("/netmap/api/datasets/{REPLAY}"),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    assert_eq!(app.state.graph_cache.len(), 0);
    // Not served from the cache: the dataset is gone.
    let (s, v) = app.json(uri).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{v}");
}

#[tokio::test]
async fn retention_clears_the_graph_cache() {
    // An expired replay must answer 404 at once, not its cached graph
    // (review M4).
    let app = fixture_app();
    let uri =
        "/netmap/api/graph?dataset=capture.pcap&from=2025-06-01T00:00:00Z&to=2025-06-02T00:00:00Z";
    let (s, v) = app.json(uri).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(app.state.graph_cache.len(), 1);
    let expire_replays = Retention {
        replay_days: 0,
        ..Retention::default()
    };
    let now = chrono::Utc::now() + Duration::days(1);
    assert!(
        run_retention(
            &app.state.store,
            expire_replays,
            &netmap_server::baseline::settings::builtin(),
            now,
            &app.state.graph_cache
        )
        .await
    );
    assert_eq!(app.state.graph_cache.len(), 0);
    let (s, v) = app.json(uri).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{v}");
}

#[tokio::test]
async fn graph_accepts_a_window_of_exactly_the_longest_span() {
    // Rounding the cache window must not push 365 days past the limit
    // (review M2): every endpoint accepts it, so /graph must too.
    let app = fixture_app();
    let q = "dataset=live&from=2025-12-09T10:30:15.500Z&to=2026-12-09T10:30:15.500Z";
    for path in ["/graph", "/top-talkers"] {
        let (s, v) = app.json(&format!("/netmap/api{path}?{q}")).await;
        assert_eq!(s, StatusCode::OK, "{path}: {v}");
    }
}

#[tokio::test]
async fn delete_live_dataset_is_400() {
    let app = fixture_app();
    let del = |id: &str| {
        let uri = format!("/netmap/api/datasets/{id}");
        let r = app.router();
        async move { send(r, Method::DELETE, &uri, &[]).await }
    };
    let (s, _, b) = del("live").await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(serde_json::from_slice::<Value>(&b).unwrap()["error"].is_string());
    let (s, _, _) = del("inconnu.pcap").await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, _, _) = del("a%00b").await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, _, _) = del("..%2F..%2Fetc").await;
    assert_eq!(s, StatusCode::NOT_FOUND);

    let files = |d: &std::path::Path| {
        walk(d)
            .into_iter()
            .filter(|p| p.contains("capture.pcap"))
            .count()
    };
    let dir = app._dir.as_ref().unwrap().path().to_path_buf();
    assert!(files(&dir) > 0, "the replay is archived");
    let (s, _, b) = del(REPLAY).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    assert!(b.is_empty());
    let (_, v) = app.json("/netmap/api/datasets").await;
    assert!(
        !v.as_array().unwrap().iter().any(|d| d["id"] == REPLAY),
        "{v}"
    );
    let (s, _) = app
        .json("/netmap/api/hosts/10.66.66.66?dataset=capture.pcap&from=2025-06-01T00:00:00Z&to=2025-06-02T00:00:00Z")
        .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    // Its parts are unlinked by the next maintenance call.
    lock_store(&app.state.store).archive_next(now()).unwrap();
    assert_eq!(files(&dir), 0);
    let (s, _, _) = del(REPLAY).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

fn walk(d: &std::path::Path) -> Vec<String> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(d).unwrap().flatten() {
        let p = e.path();
        if p.is_dir() {
            out.extend(walk(&p));
        } else {
            out.push(p.to_string_lossy().into_owned());
        }
    }
    out
}

#[tokio::test]
async fn csv_content_type_and_disposition() {
    let app = fixture_app();
    let (s, h, b) = app
        .get(&format!("/netmap/api/hosts/{PAGER}/flows?from=2026-12-07T00:00:00Z&to=2026-12-08T00:00:00Z&format=csv"))
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(h["content-type"], "text/csv; charset=utf-8");
    assert_eq!(
        h["content-disposition"],
        "attachment; filename=\"netmap-172.16.5.5-flux.csv\""
    );
    let text = String::from_utf8(b.to_vec()).unwrap();
    assert!(text.starts_with("Début;Fin;Source"));
    assert_eq!(text.lines().count(), 1 + PAGER_FLOWS);
    // Filters apply; IPv6 file names use `-`.
    let (_, _, b) = app
        .get(&format!("/netmap/api/hosts/{PAGER}/flows?from=2026-12-07T00:00:00Z&to=2026-12-08T00:00:00Z&dir=in&format=csv"))
        .await;
    assert_eq!(String::from_utf8_lossy(&b).lines().count(), 1 + 150);
    let (s, h, _) = app
        .get(&format!(
            "/netmap/api/hosts/fe80%3A%3A1/flows?{WIN}&format=csv"
        ))
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        h["content-disposition"],
        "attachment; filename=\"netmap-fe80--1-flux.csv\""
    );
    // Unknown host, bad param: JSON errors.
    let (s, v) = app
        .json(&format!(
            "/netmap/api/hosts/10.9.9.9/flows?{WIN}&format=csv"
        ))
        .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{v}");
    let (s, _) = app
        .json("/netmap/api/hosts/10.0.1.10/flows?from=-400d&format=csv")
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn csv_beyond_raw_retention_is_json_notice() {
    let app = fixture_app();
    let (s, v) = app
        .json("/netmap/api/hosts/10.0.1.10/flows?from=2026-10-01T00:00:00Z&to=2026-10-02T00:00:00Z&format=csv")
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v, serde_json::json!({"retained_days": 30}));
}

/// Fixture app with tiny export buffers (1 KiB chunks, 2 in flight), so the
/// scanner's 5 000-flow export (~500 KB) far exceeds what the channel holds.
fn small_export_app(f: impl FnOnce(&mut Limits)) -> App {
    let mut app = fixture_app();
    let mut l = Limits {
        export_chunk: 1024,
        export_depth: 2,
        ..Limits::default()
    };
    f(&mut l);
    app.state = app.state.clone().with_limits(l);
    app
}

fn scanner_csv() -> String {
    format!("/netmap/api/hosts/{SCANNER}/flows?{WIN}&format=csv")
}

/// Waits until every export slot and pooled connection is free again.
async fn permits_return(app: &App) {
    for _ in 0..300 {
        if app.state.exports.available_permits() == app.state.limits.export_slots
            && app.state.reader_pool.available() == POOL_SIZE
        {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!(
        "permits not returned: exports {} / pool {}",
        app.state.exports.available_permits(),
        app.state.reader_pool.available()
    );
}

#[tokio::test]
async fn csv_export_stops_on_client_disconnect() {
    let app = small_export_app(|_| {});
    let res = app
        .router()
        .oneshot(Request::get(scanner_csv()).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    // The producer is now blocked on the full channel; the client leaves.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert_eq!(app.state.exports.available_permits(), 1, "export in flight");
    drop(res);
    permits_return(&app).await;
    let (s, _) = app.json(&format!("/netmap/api/top-talkers?{WIN}")).await;
    assert_eq!(s, StatusCode::OK);
    // A complete export still works afterwards.
    let (s, _, b) = app.get(&scanner_csv()).await;
    assert_eq!(s, StatusCode::OK);
    assert!(String::from_utf8_lossy(&b).lines().count() > SCANNED);
}

#[tokio::test]
async fn csv_export_aborts_a_stalled_reader() {
    for (chunk, deadline) in [(200, 60_000), (30_000, 2_500)] {
        let app = small_export_app(|l| {
            l.export_chunk_timeout = std::time::Duration::from_millis(chunk);
            l.export_deadline = std::time::Duration::from_millis(deadline);
        });
        let res = app
            .router()
            .oneshot(Request::get(scanner_csv()).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        // The client never reads: the producer gives up on its own.
        permits_return(&app).await;
        // What the client gets is an aborted body, not a clean short file.
        assert!(
            to_bytes(res.into_body(), usize::MAX).await.is_err(),
            "chunk {chunk} ms, deadline {deadline} ms"
        );
    }
}

#[tokio::test]
async fn csv_deadline_applies_before_the_first_write() {
    // A query that never produces a row must not hold its export slot past
    // the deadline (review M7): the timer interrupts it.
    fn never_ends(c: &duckdb::Connection) -> netmap_server::query::QResult<()> {
        c.query_row("SELECT sum(range) FROM range(100000000000)", [], |r| {
            r.get::<_, i128>(0)
        })?;
        Ok(())
    }
    let app = small_export_app(|l| {
        l.export_deadline = std::time::Duration::from_millis(300);
        l.export_before_query = Some(never_ends);
    });
    let t0 = std::time::Instant::now();
    let (s, v) = app.json(&scanner_csv()).await;
    assert_eq!(s, StatusCode::GATEWAY_TIMEOUT, "{v}");
    permits_return(&app).await;
    assert!(
        t0.elapsed() < std::time::Duration::from_secs(2),
        "slot back after {:?}",
        t0.elapsed()
    );
}

#[tokio::test]
async fn csv_exports_are_limited_to_two_at_once() {
    let app = fixture_app();
    let _a = app.state.exports.clone().try_acquire_owned().unwrap();
    let _b = app.state.exports.clone().try_acquire_owned().unwrap();
    let t0 = std::time::Instant::now();
    let (s, v) = app.json(&scanner_csv()).await;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "{v}");
    assert_eq!(
        error_text(&v),
        "Trop d'exports en cours, réessayez dans un instant"
    );
    assert!(
        t0.elapsed() < std::time::Duration::from_secs(2),
        "fast refusal"
    );
    // JSON routes are not affected.
    let (s, _) = app.json(&format!("/netmap/api/top-talkers?{WIN}")).await;
    assert_eq!(s, StatusCode::OK);
}

#[tokio::test]
async fn json_routes_time_out_in_french() {
    let mut app = fixture_app();
    app.state = app.state.clone().with_limits(Limits {
        request_timeout: std::time::Duration::from_millis(200),
        ..Limits::default()
    });
    // Every pooled connection busy: the request can only wait.
    let mut held = Vec::new();
    for _ in 0..POOL_SIZE {
        held.push(app.state.reader_pool.permit().await);
    }
    let (s, v) = app.json(&format!("/netmap/api/top-talkers?{WIN}")).await;
    assert_eq!(s, StatusCode::GATEWAY_TIMEOUT, "{v}");
    assert!(error_text(&v).contains("Délai"), "{v}");
    drop(held);
    // Recovery: every connection is free again, and the same pool answers
    // under the normal timeout (a real query never runs under 200 ms here).
    permits_return(&app).await;
    let normal = App {
        _dir: None,
        state: app.state.clone().with_limits(Limits::default()),
    };
    let (s, _) = normal.json(&format!("/netmap/api/top-talkers?{WIN}")).await;
    assert_eq!(s, StatusCode::OK);
}

/// Yields until `count()` is `want`: what the spawned requests need to reach
/// their queue, whatever the scheduler does.
async fn reaches(what: &str, want: usize, count: impl Fn() -> usize) {
    let t0 = std::time::Instant::now();
    while count() != want {
        assert!(
            t0.elapsed() < std::time::Duration::from_secs(10),
            "{what}: {} instead of {want}",
            count()
        );
        tokio::task::yield_now().await;
    }
}

/// Every pooled connection, taken until the guards are dropped.
async fn hold_pool(app: &App) -> Vec<tokio::sync::OwnedSemaphorePermit> {
    let mut held = Vec::new();
    for _ in 0..POOL_SIZE {
        held.push(app.state.reader_pool.permit().await);
    }
    held
}

/// `n` more requests waiting for a connection (the pool must be held); each
/// task tells whether its request was served.
async fn wait_in_pool(app: &App, n: usize) -> Vec<tokio::task::JoinHandle<bool>> {
    let pool = &app.state.reader_pool;
    let want = pool.waiting() + n;
    let tasks = (0..n)
        .map(|_| {
            let pool = pool.clone();
            tokio::spawn(async move { pool.run(|_, _| Ok(())).await.is_ok() })
        })
        .collect();
    reaches("waiting for a connection", want, || pool.waiting()).await;
    tasks
}

/// Only so many requests wait for a connection; the next ones get a 503.
#[tokio::test]
async fn waiting_requests_are_bounded() {
    let app = fixture_app();
    let held = hold_pool(&app).await;
    let waiting = wait_in_pool(&app, MAX_WAITING).await;
    let (s, v) = app.json(&format!("/netmap/api/top-talkers?{WIN}")).await;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "{v}");
    assert!(error_text(&v).contains("Trop de requêtes"), "{v}");
    // Those already waiting are served, and the queue frees up.
    drop(held);
    for w in waiting {
        assert!(w.await.unwrap());
    }
    let (s, _) = app.json(&format!("/netmap/api/top-talkers?{WIN}")).await;
    assert_eq!(s, StatusCode::OK);
}

/// A caller that goes away gives its place in the queue to the next one.
#[tokio::test]
async fn an_abandoned_wait_frees_its_place() {
    let app = fixture_app();
    let held = hold_pool(&app).await;
    let mut waiting = wait_in_pool(&app, MAX_WAITING).await;
    let gone = waiting.swap_remove(MAX_WAITING / 2);
    gone.abort();
    assert!(gone.await.unwrap_err().is_cancelled());
    assert_eq!(app.state.reader_pool.waiting(), MAX_WAITING - 1);
    waiting.extend(wait_in_pool(&app, 1).await);
    drop(held);
    for w in waiting {
        assert!(w.await.unwrap());
    }
    assert_eq!(app.state.reader_pool.waiting(), 0);
}

/// Requests for a graph being computed wait for it, but only so many, all
/// graphs together; the next ones get a 503, unless the cache answers them.
#[tokio::test]
async fn graph_waiters_are_bounded() {
    let app = fixture_app();
    let day =
        |d: u32| format!("/netmap/api/graph?from=2026-12-0{d}T00:00:00Z&to=2026-12-0{d}T12:00:00Z");
    let (cached, a, b) = (day(7), day(8), day(9));
    let (s, v) = app.json(&cached).await;
    assert_eq!(s, StatusCode::OK, "{v}");

    let ask = |uri: &str| {
        let (app, uri) = (app.router(), uri.to_owned());
        tokio::spawn(async move { send(app, Method::GET, &uri, &[]).await.0 })
    };
    let pool = &app.state.reader_pool;
    let cache = &app.state.graph_cache;
    let held = hold_pool(&app).await;
    // The first request of each graph runs its query (it waits for a
    // connection, not for a flight); the others wait for that one.
    let mut served = vec![ask(&a), ask(&b)];
    reaches("running their query", 2, || pool.waiting()).await;
    let mut waiters: Vec<_> = (0..MAX_WAITING)
        .map(|i| ask(if i % 2 == 0 { &a } else { &b }))
        .collect();
    reaches("waiting for a flight", MAX_WAITING, || cache.waiting()).await;
    assert_eq!(pool.waiting(), 2);

    for uri in [&a, &b] {
        let (s, v) = app.json(uri).await;
        assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "{v}");
        assert!(error_text(&v).contains("Trop de requêtes"), "{v}");
    }
    let (s, v) = app.json(&cached).await;
    assert_eq!(s, StatusCode::OK, "{v}");

    // A caller that goes away frees its place for another one.
    let gone = waiters.pop().unwrap();
    gone.abort();
    assert!(gone.await.unwrap_err().is_cancelled());
    assert_eq!(cache.waiting(), MAX_WAITING - 1);
    waiters.push(ask(&b));
    reaches("waiting for a flight", MAX_WAITING, || cache.waiting()).await;

    // Once the flights end, everybody waiting is served.
    drop(held);
    served.append(&mut waiters);
    for r in served {
        assert_eq!(r.await.unwrap(), StatusCode::OK);
    }
    assert_eq!((cache.waiting(), cache.flights()), (0, 0));
}

#[tokio::test]
async fn abandoned_queries_are_interrupted() {
    let app = fixture_app();
    // Far too heavy to finish on its own within the test.
    let heavy = app.state.reader_pool.run(|c, _| {
        Ok(
            c.query_row("SELECT sum(range) FROM range(100000000000)", [], |r| {
                r.get::<_, i128>(0)
            })?,
        )
    });
    let t0 = std::time::Instant::now();
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(500), heavy)
            .await
            .is_err(),
        "the query is abandoned"
    );
    // Dropping the caller interrupts the query: its connection is free
    // again within seconds, not after the full scan.
    while app.state.reader_pool.available() < POOL_SIZE {
        assert!(
            t0.elapsed() < std::time::Duration::from_secs(5),
            "the abandoned query still holds its connection"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    // A late interrupt never hits the next query on that connection.
    for _ in 0..(2 * POOL_SIZE) {
        let (s, _) = app.json(&format!("/netmap/api/top-talkers?{WIN}")).await;
        assert_eq!(s, StatusCode::OK);
    }
}

#[tokio::test]
async fn a_cancel_before_the_statement_starts_is_not_lost() {
    // The cancel lands after the interrupt handle is published but before
    // DuckDB starts the statement (review M6): it must still stop it.
    let app = fixture_app();
    let heavy = app.state.reader_pool.run(|c, _| {
        std::thread::sleep(std::time::Duration::from_millis(300));
        Ok(
            c.query_row("SELECT sum(range) FROM range(100000000000)", [], |r| {
                r.get::<_, i128>(0)
            })?,
        )
    });
    let t0 = std::time::Instant::now();
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(100), heavy)
            .await
            .is_err()
    );
    while app.state.reader_pool.available() < POOL_SIZE {
        assert!(
            t0.elapsed() < std::time::Duration::from_secs(5),
            "the cancelled query still holds its connection"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let (s, _) = app.json(&format!("/netmap/api/top-talkers?{WIN}")).await;
    assert_eq!(s, StatusCode::OK);
}

#[tokio::test]
async fn unknown_protocols_are_an_empty_answer() {
    // Suricata emits other transports (SCTP, GRE, …): a well-formed but
    // unseen protocol filters everything out instead of being refused.
    let app = fixture_app();
    let (s, v) = app
        .json(&format!("/netmap/api/top-talkers?{WIN}&proto=SCTP"))
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v, serde_json::json!([]));
    let (s, _) = app
        .json(&format!("/netmap/api/top-talkers?{WIN}&proto=tc%2Fp"))
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
}

// ---------------------------------------------------------------- ports

/// The `/ports` page's calls (netmap-web `pages/ports.rs` and `ports_vm.rs`),
/// with the query the web appends (`api_query`).
const PORT_ROUTES: [&str; 6] = [
    "/ports/kpis",
    "/protocols",
    "/ports?by=dst&limit=50",
    "/ports?by=src&limit=50",
    "/ports/heatmap?limit=12",
    "/ports/tcp/445/talkers?limit=20",
];

fn with_query(path: &str, q: &str) -> String {
    let sep = if path.contains('?') { '&' } else { '?' };
    format!("/netmap/api{path}{sep}{q}")
}

#[tokio::test]
async fn ports_routes_respond() {
    let app = fixture_app();
    let q = format!("dataset=live&{WIN}");
    for path in PORT_ROUTES {
        let (s, v) = app.json(&with_query(path, &q)).await;
        assert_eq!(s, StatusCode::OK, "{path}: {v}");
    }
    let (_, v) = app.json(&with_query("/ports?by=dst&limit=50", &q)).await;
    let ports: Vec<netmap_types::PortStat> = serde_json::from_value(v).unwrap();
    assert_eq!(
        (ports[0].port, ports[0].service.as_str()),
        (Some(445), "SMB")
    );
    let (_, v) = app.json(&with_query("/ports?by=src&limit=50", &q)).await;
    let src: Vec<netmap_types::PortStat> = serde_json::from_value(v).unwrap();
    assert_eq!(src.iter().filter(|p| p.port.is_none()).count(), 1);
    let (_, v) = app.json(&with_query("/protocols", &q)).await;
    serde_json::from_value::<Vec<netmap_types::ProtoStat>>(v).unwrap();
    let (_, v) = app.json(&with_query("/ports/kpis", &q)).await;
    let k: netmap_types::PortsKpis = serde_json::from_value(v).unwrap();
    assert!(k.tls_share_pct > 0.0);
    let (_, v) = app.json(&with_query("/ports/heatmap?limit=12", &q)).await;
    let h: netmap_types::PortHeatmap = serde_json::from_value(v).unwrap();
    assert_eq!(h.flows.len(), h.ports.len());
    let (_, v) = app
        .json(&with_query("/ports/tcp/445/talkers?limit=20", &q))
        .await;
    let t: Vec<netmap_types::PortTalker> = serde_json::from_value(v).unwrap();
    assert_eq!(
        (t[0].client.as_str(), t[0].server.as_str()),
        ("10.0.1.42", "10.0.1.10")
    );
    // Upper-case proto in the path, shared filters, the web's ipv6-icmp/0.
    let (s, v) = app.json(&with_query("/ports/TCP/445/talkers", &q)).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v.as_array().unwrap().len(), 20);
    for path in [
        "/ports/ipv6-icmp/0/talkers?limit=20",
        "/ports?by=dst&proto=UDP&port=53",
        "/protocols?proto=ICMP",
        "/ports/heatmap?port=4444",
        "/ports/kpis?proto=tcp",
    ] {
        let (s, v) = app.json(&with_query(path, &q)).await;
        assert_eq!(s, StatusCode::OK, "{path}: {v}");
    }
}

#[tokio::test]
async fn ports_routes_empty_on_fresh_store() {
    let app = empty_app();
    for path in PORT_ROUTES {
        let (s, v) = app.json(&with_query(path, "from=-1h")).await;
        assert_eq!(s, StatusCode::OK, "{path}: {v}");
        if path == "/ports/kpis" {
            assert_eq!(v["dst_ports"], 0);
            assert_eq!(v["tls_share_pct"], 0.0);
        } else if path.starts_with("/ports/heatmap") {
            assert_eq!(v["ports"], serde_json::json!([]));
            assert_eq!(v["flows"], serde_json::json!([]));
        } else {
            assert_eq!(v, serde_json::json!([]), "{path}");
        }
    }
}

#[tokio::test]
async fn ports_routes_reject_bad_input_in_french() {
    let app = fixture_app();
    for path in [
        "/ports?by=both",
        "/ports?by=DST%27--",
        "/ports?limit=abc",
        "/ports/tc'p/445/talkers",
        "/ports/tcp%3B%20DROP%20TABLE%20flows/445/talkers",
        "/ports/tcp/70000/talkers",
        "/ports/tcp/abc/talkers",
        "/protocols?proto=x%27%20OR%201%3D1",
        "/ports/heatmap?from=hier",
        "/ports/kpis?proto=t%2Fcp",
    ] {
        let (s, v) = app.json(&with_query(path, WIN)).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{path}: {v}");
        let e = error_text(&v);
        assert!(!e.is_empty() && !e.contains("Failed"), "{path}: {e}");
    }
    let (_, v) = app.json(&with_query("/ports?by=both", WIN)).await;
    assert!(error_text(&v).contains("« by »"), "{v}");
    let (s, _) = app.json("/netmap/api/ports?dataset=nope&by=dst").await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

// --------------------------------------------------------------- static

fn assets() -> MemoryAssets {
    MemoryAssets::default()
        .with(
            "index.html",
            "<!DOCTYPE html><html><head><script>theme()</script>\
             <script type=\"module\">import init from '/netmap/netmap-web-0123456789abcdef.js';</script>\
             <script src=\"/netmap/x.js\"></script></head><body></body></html>",
        )
        .with("index.html.gz", "GZ-INDEX")
        .with("netmap-web-0123456789abcdef.js", "JS")
        .with("netmap-web-0123456789abcdef.js.br", "BR-JS")
        .with("netmap-web-0123456789abcdef.js.gz", "GZ-JS")
        .with("netmap-web-0123456789abcdef_bg.wasm", "WASM")
        .with("tokens-fedcba9876543210.css", "CSS")
        .with("layout_worker.js", "WJS")
        .with("layout_worker_bg.wasm", "WWASM")
        .with("layout_worker_boot.js", "BOOT")
        .with("assets/netmetrix-mark.png", "PNG")
}

fn static_app() -> (App, Router) {
    let app = empty_app();
    let r = router_with_assets(app.state.clone(), Arc::new(assets()));
    (app, r)
}

#[tokio::test]
async fn spa_fallback_serves_index() {
    // The embedded assets (placeholder or real build).
    let app = empty_app();
    for path in [
        "/netmap/",
        "/netmap/hosts/10.0.1.10",
        "/netmap/hosts/fe80::1",
        "/netmap/graphe",
        "/netmap/reseaux",
    ] {
        let (s, h, b) = app.get(path).await;
        assert_eq!(s, StatusCode::OK, "{path}");
        assert!(
            h["content-type"].to_str().unwrap().starts_with("text/html"),
            "{path}"
        );
        assert!(String::from_utf8_lossy(&b).contains("<html"), "{path}");
        assert_eq!(h["cache-control"], "no-cache");
    }
    for path in ["/", "/netmap"] {
        let (s, h, _) = app.get(path).await;
        assert_eq!(s, StatusCode::FOUND, "{path}");
        assert_eq!(h["location"], "/netmap/");
    }
    let (_, r) = static_app();
    let (s, _, b) = send(r.clone(), Method::GET, "/netmap/hosts/fe80::1", &[]).await;
    assert_eq!(s, StatusCode::OK);
    assert!(String::from_utf8_lossy(&b).contains("theme()"));
    for path in [
        "/netmap/missing.js",
        "/netmap/assets/nope.png",
        "/ailleurs",
        "/netmap/../etc/passwd",
    ] {
        let (s, _, _) = send(r.clone(), Method::GET, path, &[]).await;
        assert_eq!(s, StatusCode::NOT_FOUND, "{path}");
    }
}

#[tokio::test]
async fn precompressed_assets_are_served_with_vary() {
    let (_, r) = static_app();
    let js = "/netmap/netmap-web-0123456789abcdef.js";
    let cases: [(&str, &str, Option<&str>); 5] = [
        ("gzip, deflate, br", "BR-JS", Some("br")),
        ("gzip", "GZ-JS", Some("gzip")),
        ("br;q=0, gzip", "GZ-JS", Some("gzip")),
        ("", "JS", None),
        ("identity", "JS", None),
    ];
    for (accept, body, enc) in cases {
        let (s, h, b) = send(r.clone(), Method::GET, js, &[("accept-encoding", accept)]).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(&b[..], body.as_bytes(), "{accept}");
        assert_eq!(
            h.get("content-encoding").map(|v| v.to_str().unwrap()),
            enc,
            "{accept}"
        );
        assert_eq!(h["vary"], "Accept-Encoding");
        assert_eq!(h["content-type"], "text/javascript; charset=utf-8");
    }
    // index.html has only a .gz sibling; the SPA fallback negotiates too.
    let (_, h, b) = send(
        r.clone(),
        Method::GET,
        "/netmap/graphe",
        &[("accept-encoding", "br, gzip")],
    )
    .await;
    assert_eq!(&b[..], b"GZ-INDEX");
    assert_eq!(h["content-encoding"], "gzip");
    assert_eq!(h["content-type"], "text/html; charset=utf-8");
    // ETag revalidation.
    let (_, h, _) = send(r.clone(), Method::GET, js, &[]).await;
    let etag = h["etag"].to_str().unwrap().to_owned();
    let (s, _, b) = send(r.clone(), Method::GET, js, &[("if-none-match", &etag)]).await;
    assert_eq!(s, StatusCode::NOT_MODIFIED);
    assert!(b.is_empty());
}

#[tokio::test]
async fn cache_control_per_file_type() {
    let (_, r) = static_app();
    for (path, cache, ctype) in [
        (
            "/netmap/netmap-web-0123456789abcdef.js",
            "public, max-age=31536000, immutable",
            "text/javascript; charset=utf-8",
        ),
        (
            "/netmap/netmap-web-0123456789abcdef_bg.wasm",
            "public, max-age=31536000, immutable",
            "application/wasm",
        ),
        (
            "/netmap/tokens-fedcba9876543210.css",
            "public, max-age=31536000, immutable",
            "text/css; charset=utf-8",
        ),
        ("/netmap/index.html", "no-cache", "text/html; charset=utf-8"),
        ("/netmap/", "no-cache", "text/html; charset=utf-8"),
        (
            "/netmap/layout_worker.js",
            "no-cache",
            "text/javascript; charset=utf-8",
        ),
        (
            "/netmap/layout_worker_bg.wasm",
            "no-cache",
            "application/wasm",
        ),
        (
            "/netmap/layout_worker_boot.js",
            "no-cache",
            "text/javascript; charset=utf-8",
        ),
        ("/netmap/assets/netmetrix-mark.png", "no-cache", "image/png"),
    ] {
        let (s, h, _) = send(r.clone(), Method::GET, path, &[]).await;
        assert_eq!(s, StatusCode::OK, "{path}");
        assert_eq!(h["cache-control"], cache, "{path}");
        assert_eq!(h["content-type"], ctype, "{path}");
    }
    // API answers are never cached.
    let (_, h, _) = send(r.clone(), Method::GET, "/netmap/api/health", &[]).await;
    assert_eq!(h["cache-control"], "no-store");
}

#[tokio::test]
async fn security_headers_on_every_response() {
    let (_, r) = static_app();
    let index = netmap_server::api::AssetSource::get(&assets(), "index.html").unwrap();
    let csp = content_security_policy(std::str::from_utf8(&index.data).unwrap());
    // Two inline scripts hashed, the external one not; no relaxations
    // beyond wasm and style attributes.
    assert_eq!(csp.matches("'sha256-").count(), 2, "{csp}");
    assert!(
        csp.contains("script-src 'self' 'wasm-unsafe-eval' 'sha256-"),
        "{csp}"
    );
    assert!(!csp.contains("unsafe-eval'") || csp.contains("'wasm-unsafe-eval'"));
    assert!(!csp.contains("'unsafe-eval'") && !csp.contains("blob:") && !csp.contains("data:"));
    assert!(csp.contains("style-src 'self';") && csp.contains("style-src-attr 'unsafe-inline'"));
    assert!(
        csp.contains("frame-ancestors 'none'")
            && csp.contains("base-uri 'none'")
            && csp.contains("form-action 'none'")
    );
    for (m, path) in [
        (Method::GET, "/netmap/"),
        (Method::GET, "/netmap/netmap-web-0123456789abcdef.js"),
        (Method::GET, "/netmap/missing.js"),
        (Method::GET, "/"),
        (Method::GET, "/netmap/api/health"),
        (Method::GET, "/netmap/api/nope"),
        (Method::GET, "/netmap/api/graph?from=-400d"),
        (Method::DELETE, "/netmap/api/datasets/live"),
        (Method::OPTIONS, "/netmap/api/datasets/x"),
    ] {
        let (_, h, _) = send(
            r.clone(),
            m.clone(),
            path,
            &[
                ("origin", "https://evil.example"),
                ("access-control-request-method", "DELETE"),
            ],
        )
        .await;
        assert_eq!(h["x-content-type-options"], "nosniff", "{path}");
        assert_eq!(h["referrer-policy"], "same-origin", "{path}");
        assert_eq!(h["x-frame-options"], "DENY", "{path}");
        assert_eq!(h["content-security-policy"], csp.as_str(), "{path}");
        assert!(
            !h.keys().any(|k| k.as_str().starts_with("access-control-")),
            "{m} {path}: CORS header sent"
        );
    }
}

// ------------------------------------------------------------ lifecycle

#[tokio::test]
async fn healthcheck_exit_codes() {
    let app = empty_app();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(axum::serve(listener, app.router()).into_future());
    let ok =
        tokio::task::spawn_blocking(move || healthcheck(addr, std::time::Duration::from_secs(3)))
            .await
            .unwrap();
    assert!(ok.is_ok(), "{ok:?}");
    // The binary, as the image's HEALTHCHECK runs it.
    let bin = env!("CARGO_BIN_EXE_netmap");
    let code = tokio::process::Command::new(bin)
        .arg("--healthcheck")
        .env("NETMAP_LISTEN", format!("0.0.0.0:{}", addr.port()))
        .status()
        .await
        .unwrap();
    assert_eq!(code.code(), Some(0));
    // Whatever the listen address, the probe goes to the loopback.
    for listen in [
        format!("192.0.2.10:{}", addr.port()),
        format!("[::]:{}", addr.port()),
    ] {
        let code = tokio::process::Command::new(bin)
            .arg("--healthcheck")
            .env("NETMAP_LISTEN", &listen)
            .status()
            .await
            .unwrap();
        assert_eq!(code.code(), Some(0), "{listen}");
    }
    server.abort();
    let _ = server.await;
    // Nothing listens any more.
    let code = tokio::process::Command::new(bin)
        .arg("--healthcheck")
        .env("NETMAP_LISTEN", format!("127.0.0.1:{}", addr.port()))
        .status()
        .await
        .unwrap();
    assert_eq!(code.code(), Some(1));
    // A non-200 answer is unhealthy too.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let broken = Router::new().fallback(|| async { StatusCode::SERVICE_UNAVAILABLE });
    let server = tokio::spawn(axum::serve(listener, broken).into_future());
    let code = tokio::process::Command::new(bin)
        .arg("--healthcheck")
        .env("NETMAP_LISTEN", addr.to_string())
        .status()
        .await
        .unwrap();
    assert_eq!(code.code(), Some(1));
    server.abort();
}

#[test]
fn trunk_hash_names_and_crlf_scripts() {
    use netmap_server::api::assets::{inline_script_hashes, is_hashed};
    // trunk 0.22.2: `{stem}-{hash:x}` for the wasm/JS (1..=16 hex, not
    // padded), `{stem}-{hash:0>16x}` for copied/CSS assets.
    for n in [
        "netmap-web-0123456789abcdef.js",
        "netmap-web-1a2b3c_bg.wasm",
        "netmap-web-f.js",
        "tokens-fedcba9876543210.css",
    ] {
        assert!(is_hashed(n), "{n}");
    }
    for n in [
        "index.html",
        "layout_worker.js",
        "layout_worker_bg.wasm",
        "layout_worker_boot.js",
        "assets/netmetrix-mark.png",
        "netmap-web-0123456789abcdef0.js",
        "x-.js",
    ] {
        assert!(!is_hashed(n), "{n}");
    }
    // The HTML parser turns CRLF into LF before the browser hashes.
    assert_eq!(
        inline_script_hashes("<script>a();\r\nb();</script>"),
        inline_script_hashes("<script>a();\nb();</script>")
    );
}

#[test]
fn retention_runs_daily_from_three_utc() {
    let day = t("2026-12-09T00:00:00Z").date_naive();
    assert!(!retention_due(t("2026-12-09T02:59:59Z"), None));
    assert!(retention_due(t("2026-12-09T03:00:00Z"), None));
    assert!(retention_due(
        t("2026-12-09T15:00:00Z"),
        Some(day - Duration::days(1))
    ));
    assert!(!retention_due(t("2026-12-09T23:00:00Z"), Some(day)));
    assert!(retention_due(t("2026-12-10T03:01:00Z"), Some(day)));
}

#[test]
fn failed_retention_is_retried_the_same_day() {
    let mut s = RetentionSchedule::default();
    assert!(s.due(t("2026-12-09T03:00:00Z")));
    s.record(t("2026-12-09T03:00:00Z"), false);
    // Not at every maintenance tick, but an hour later.
    assert!(!s.due(t("2026-12-09T03:00:30Z")));
    assert!(!s.due(t("2026-12-09T03:59:59Z")));
    assert!(s.due(t("2026-12-09T04:00:00Z")));
    s.record(t("2026-12-09T04:00:00Z"), true);
    assert!(!s.due(t("2026-12-09T23:00:00Z")));
    assert!(s.due(t("2026-12-10T03:00:00Z")));
}

fn cfg(vars: &[(&str, &str)]) -> anyhow::Result<Config> {
    let m: HashMap<String, String> = vars
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    Config::from_lookup(|k| m.get(k).cloned())
}

#[tokio::test]
async fn graph_edge_cap_comes_from_the_limits() {
    let mut app = fixture_app();
    let q = format!("dataset=live&{WIN}");
    let (_, full) = app.json(&format!("/netmap/api/graph?limit=300&{q}")).await;
    let total = full["edges"].as_array().unwrap().len();
    assert!(total > 10, "{total}");
    app.state = app.state.clone().with_limits(Limits {
        graph_max_edges: 2,
        ..Limits::default()
    });
    let (s, v) = app.json(&format!("/netmap/api/graph?limit=300&{q}")).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let kept = v["edges"].as_array().unwrap().len();
    assert!(kept < total, "{kept} of {total}");
    assert_eq!(v["edges_total"], total as u64);
    assert_eq!(v["edges_truncated"], true);
    assert_eq!(v["nodes"], full["nodes"]);
}

#[test]
fn config_defaults_and_overrides() {
    let c = cfg(&[]).unwrap();
    assert_eq!(c.eve_path.to_str(), Some("/var/log/suricata/eve.json"));
    assert_eq!(c.data_dir.to_str(), Some("/data"));
    assert_eq!(c.homenet, "192.168.0.0/16,10.0.0.0/8,172.16.0.0/12");
    assert!(c.networks.named().is_empty());
    assert_eq!(c.live_sensor, "suricata");
    assert_eq!(
        (
            c.retention.raw_days,
            c.retention.minute_days,
            c.retention.hour_days,
            c.retention.replay_days
        ),
        (30, 7, 365, 30)
    );
    assert_eq!(c.memory_limit, "512MB");
    assert_eq!(c.graph_max_edges, 2500);
    assert_eq!(c.threads, 2);
    assert!(!c.backfill);
    assert_eq!(c.listen.to_string(), "0.0.0.0:8080");
    assert_eq!(c.batch_max_bytes, 32 * 1024 * 1024);
    assert!(!c.log_json);
    assert!(c.networks.is_internal(parse_ip("10.1.2.3").unwrap()));

    let c = cfg(&[
        ("NETMAP_EVE_PATH", "/tmp/eve.json"),
        ("NETMAP_DATA_DIR", "/tmp/nm"),
        ("NETMAP_HOMENET", "10.0.0.0/8"),
        ("NETMAP_NETWORKS", "10.0.1.0/24=Serveurs"),
        ("NETMAP_LIVE_SENSOR", "sonde-1"),
        ("NETMAP_RETENTION_RAW_DAYS", "10"),
        ("NETMAP_RETENTION_MINUTE_DAYS", "3"),
        ("NETMAP_RETENTION_HOUR_DAYS", "90"),
        ("NETMAP_RETENTION_REPLAY_DAYS", "5"),
        ("NETMAP_DUCKDB_MEMORY_LIMIT", "1GB"),
        ("NETMAP_GRAPH_MAX_EDGES", "100"),
        ("NETMAP_BACKFILL", "true"),
        ("NETMAP_LISTEN", "127.0.0.1:18080"),
        ("NETMAP_BATCH_MAX_BYTES", "1048576"),
        ("NETMAP_LOG_FORMAT", "json"),
    ])
    .unwrap();
    assert_eq!(c.eve_path.to_str(), Some("/tmp/eve.json"));
    assert_eq!(c.data_dir.to_str(), Some("/tmp/nm"));
    assert_eq!(c.networks.named().len(), 1);
    assert_eq!(c.networks.named()[0].1, "Serveurs");
    assert_eq!(c.networks.named()[0].0.text(), "10.0.1.0/24");
    assert!(!c.networks.is_internal(parse_ip("192.168.1.1").unwrap()));
    assert_eq!(c.live_sensor, "sonde-1");
    assert_eq!(
        (
            c.retention.raw_days,
            c.retention.minute_days,
            c.retention.hour_days,
            c.retention.replay_days
        ),
        (10, 3, 90, 5)
    );
    assert_eq!(c.memory_limit, "1GB");
    assert_eq!(c.graph_max_edges, 100);
    assert!(c.backfill);
    // The template's older name still works; the DuckDB-specific one wins.
    let m = |v: &[(&str, &str)]| cfg(v).unwrap().memory_limit;
    assert_eq!(m(&[("NETMAP_MEMORY_LIMIT", "384MB")]), "384MB");
    assert_eq!(
        m(&[
            ("NETMAP_MEMORY_LIMIT", "384MB"),
            ("NETMAP_DUCKDB_MEMORY_LIMIT", "192MB")
        ]),
        "192MB"
    );
    assert_eq!(c.listen.to_string(), "127.0.0.1:18080");
    assert_eq!(c.batch_max_bytes, 1_048_576);
    assert!(c.log_json);

    // Empty means unset.
    assert_eq!(cfg(&[("NETMAP_LISTEN", "")]).unwrap().listen.port(), 8080);
    // Startup errors name the variable.
    for (k, v) in [
        ("NETMAP_NETWORKS", "10.0.1.0/24"),
        ("NETMAP_NETWORKS", "10.0.1.0/24=internet"),
        ("NETMAP_HOMENET", "10.0.0.0"),
        ("NETMAP_RETENTION_RAW_DAYS", "0"),
        ("NETMAP_RETENTION_HOUR_DAYS", "-1"),
        ("NETMAP_MEMORY_LIMIT", "lots"),
        ("NETMAP_DUCKDB_MEMORY_LIMIT", "beaucoup"),
        ("NETMAP_GRAPH_MAX_EDGES", "0"),
        ("NETMAP_GRAPH_MAX_EDGES", "many"),
        ("NETMAP_BACKFILL", "peut-être"),
        ("NETMAP_LISTEN", "8080"),
        ("NETMAP_BATCH_MAX_BYTES", "0"),
        ("NETMAP_LOG_FORMAT", "xml"),
    ] {
        let e = format!("{:#}", cfg(&[(k, v)]).unwrap_err());
        let var = if k == "NETMAP_HOMENET" {
            "NETMAP_HOMENET"
        } else {
            k
        };
        assert!(e.contains(var), "{k}={v}: {e}");
    }
}

// ------------------------------------------- baseline alerts and settings

mod baseline_api {
    use std::sync::Arc;
    use std::time::{Duration as StdDuration, Instant};

    use axum::body::Body;
    use axum::http::{Method, Request, StatusCode};
    use chrono::{DateTime, Duration, SecondsFormat, Utc};
    use netmap_server::api::lock_store;
    use netmap_server::baseline::state::{BaselineDelta, BaselineState};
    use netmap_server::baseline::store::meta_set;
    use netmap_server::collector::{CollectorConfig, StartAt, run_collector};
    use netmap_server::eve::FlowEv;
    use netmap_server::health::HealthCounters;
    use netmap_server::net::{Networks, parse_ip};
    use netmap_server::store::{Batch, Checkpoint, Store};
    use netmap_types::{AlertPage, AlertStatus, AlertsSummary, BaselineSettings, SettingsView};
    use serde_json::{Value, json};
    use tower::ServiceExt;

    use super::{App, MAX_WAITING, empty_app, error_text, hold_pool, wait_in_pool};

    const HOST: &str = "10.0.0.2";

    fn ip(s: &str) -> u128 {
        parse_ip(s).unwrap()
    }

    fn nets() -> Arc<Networks> {
        Arc::new(Networks::parse("10.0.0.0/8,fd00::/8", "").unwrap())
    }

    fn rfc(t: DateTime<Utc>) -> String {
        t.to_rfc3339_opts(SecondsFormat::Micros, true)
    }

    /// 2026-12-09T10:00:00Z + `min` minutes.
    fn t(min: i64) -> DateTime<Utc> {
        "2026-12-09T10:00:00Z".parse::<DateTime<Utc>>().unwrap() + Duration::minutes(min)
    }

    async fn call(
        app: &App,
        method: Method,
        uri: &str,
        body: Option<(&str, &str)>,
    ) -> (StatusCode, Value) {
        let mut req = Request::builder().method(method).uri(uri);
        let body = match body {
            Some((ct, b)) => {
                req = req.header("content-type", ct);
                Body::from(b.to_owned())
            }
            None => Body::empty(),
        };
        let res = app.router().oneshot(req.body(body).unwrap()).await.unwrap();
        let s = res.status();
        let b = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let v = if b.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&b).unwrap_or_else(|_| panic!("{uri}: not JSON: {b:?}"))
        };
        (s, v)
    }

    async fn get(app: &App, uri: &str) -> (StatusCode, Value) {
        call(app, Method::GET, &format!("/netmap/api{uri}"), None).await
    }

    async fn send_json(app: &App, method: Method, uri: &str, body: Value) -> (StatusCode, Value) {
        call(
            app,
            method,
            &format!("/netmap/api{uri}"),
            Some(("application/json", &body.to_string())),
        )
        .await
    }

    fn exec(app: &App, sql: &str) {
        lock_store(&app.state.store)
            .reader()
            .unwrap()
            .execute_batch(sql)
            .unwrap();
    }

    fn count(app: &App, sql: &str) -> i64 {
        lock_store(&app.state.store)
            .reader()
            .unwrap()
            .query_row(sql, [], |r| r.get(0))
            .unwrap()
    }

    /// One `baseline_alerts` row.
    #[allow(clippy::too_many_arguments)]
    fn alert(
        app: &App,
        id: i64,
        host: &str,
        kind: &str,
        key: &str,
        status: &str,
        last: DateTime<Utc>,
        evidence: &str,
    ) {
        let c = lock_store(&app.state.store).reader().unwrap();
        c.execute(
            "INSERT INTO baseline_alerts VALUES (?, ?::UHUGEINT, ?, ?, ?, ?::TIMESTAMPTZ,
               ?::TIMESTAMPTZ, 1, ?, NULL, ?::TIMESTAMPTZ)",
            duckdb::params![
                id,
                ip(host).to_string(),
                kind,
                key,
                status,
                rfc(last - Duration::minutes(5)),
                rfc(last),
                evidence,
                rfc(last)
            ],
        )
        .unwrap();
    }

    fn seen(app: &App, host: &str, kind: &str, key: &str, origin: &str) {
        let c = lock_store(&app.state.store).reader().unwrap();
        c.execute(
            "INSERT INTO baseline_seen VALUES (?::UHUGEINT, ?, ?, now(), now(), ?)",
            duckdb::params![ip(host).to_string(), kind, key, origin],
        )
        .unwrap();
    }

    fn origin(app: &App, host: &str, kind: &str, key: &str) -> String {
        lock_store(&app.state.store)
            .reader()
            .unwrap()
            .query_row(
                "SELECT origin FROM baseline_seen WHERE host = ?::UHUGEINT AND kind = ? AND key = ?",
                duckdb::params![ip(host).to_string(), kind, key],
                |r| r.get(0),
            )
            .unwrap()
    }

    const FLOW_EV: &str = r#"[{"ts":"2026-12-09T10:00:00Z","src_ip":"10.0.0.1","dst_ip":"10.0.0.2"},
{"ts":"2026-12-09T10:05:00Z","src_ip":"10.0.0.1","dst_ip":"10.0.0.2"}]"#;

    /// Five alerts: 1 new_service (nouvelle), 2 new_dst_port (vue),
    /// 3 port_scan (traitee), 4 volume_spike (acceptee, another host),
    /// 5 new_service (nouvelle, same last_ts as 1).
    fn five(app: &App) {
        alert(
            app,
            1,
            HOST,
            "new_service",
            "tcp/445",
            "nouvelle",
            t(10),
            FLOW_EV,
        );
        alert(
            app,
            2,
            HOST,
            "new_dst_port",
            "udp/123",
            "vue",
            t(20),
            "[{}]",
        );
        alert(app, 3, HOST, "port_scan", "", "traitee", t(30), "[{}]");
        alert(
            app,
            4,
            "10.0.0.3",
            "volume_spike",
            "",
            "acceptee",
            t(40),
            "[{}]",
        );
        alert(
            app,
            5,
            HOST,
            "new_service",
            "tcp/22",
            "nouvelle",
            t(10),
            "[{}]",
        );
    }

    fn ids(v: &Value) -> Vec<i64> {
        v["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["id"].as_i64().unwrap())
            .collect()
    }

    #[tokio::test]
    async fn alerts_list_newest_first_with_filters_and_cursor() {
        let app = empty_app();
        five(&app);
        let (s, v) = get(&app, "/alerts").await;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert_eq!(ids(&v), [4, 3, 2, 5, 1]);
        assert_eq!(v["next_cursor"], Value::Null);
        let page: AlertPage = serde_json::from_value(v.clone()).unwrap();
        let a1 = page.items.iter().find(|a| a.id == 1).unwrap();
        assert_eq!(a1.host, HOST);
        assert_eq!(a1.key, "tcp/445");
        // Evidence comes back parsed: first and latest.
        assert_eq!(a1.evidence.len(), 2);
        assert_eq!(a1.evidence[1]["ts"], "2026-12-09T10:05:00Z");

        // Comma-separated status and kind lists (R3), host, range.
        let (_, v) = get(&app, "/alerts?status=nouvelle,vue").await;
        assert_eq!(ids(&v), [2, 5, 1]);
        let (_, v) = get(&app, "/alerts?kind=port_scan,volume_spike").await;
        assert_eq!(ids(&v), [4, 3]);
        let (_, v) = get(&app, "/alerts?host=10.0.0.3").await;
        assert_eq!(ids(&v), [4]);
        let (_, v) = get(
            &app,
            "/alerts?from=2026-12-09T10:15:00Z&to=2026-12-09T10:35:00Z",
        )
        .await;
        assert_eq!(ids(&v), [3, 2]);

        // Keyset pages of 2: ties on last_ts are ordered by id.
        let (_, p1) = get(&app, "/alerts?limit=2").await;
        assert_eq!(ids(&p1), [4, 3]);
        let c = p1["next_cursor"].as_str().unwrap().to_owned();
        let (_, p2) = get(&app, &format!("/alerts?limit=2&cursor={c}")).await;
        assert_eq!(ids(&p2), [2, 5]);
        let c = p2["next_cursor"].as_str().unwrap().to_owned();
        let (_, p3) = get(&app, &format!("/alerts?limit=2&cursor={c}")).await;
        assert_eq!(ids(&p3), [1]);
        assert_eq!(p3["next_cursor"], Value::Null);
    }

    #[tokio::test]
    async fn alerts_bad_filters_are_400_french() {
        let app = empty_app();
        for q in [
            "status=ouverte",
            "status=nouvelle,",
            "kind=new_thing",
            "host=pas-une-ip",
            "limit=0",
            "limit=501",
            "cursor=nimporte",
            "from=hier",
            "from=2026-12-09T11:00:00Z&to=2026-12-09T10:00:00Z",
        ] {
            let (s, v) = get(&app, &format!("/alerts?{q}")).await;
            assert_eq!(s, StatusCode::BAD_REQUEST, "{q}: {v}");
            let e = error_text(&v);
            // French, never serde's or axum's English.
            assert!(
                e.contains("invalide") || e.contains("période") || e.contains("date"),
                "{q}: {e}"
            );
            assert!(!e.contains("expected") && !e.contains("Failed"), "{q}: {e}");
        }
    }

    #[tokio::test]
    async fn alerts_summary_counts_and_learning() {
        let app = empty_app();
        five(&app);
        seen(&app, HOST, "host", "", "learned");
        seen(&app, HOST, "service", "tcp/445", "alerted");
        {
            let c = lock_store(&app.state.store).reader().unwrap();
            for h in 0..5 {
                meta_set(&c, &format!("learned_hour:2026-12-0{}T0{h}:00:00Z", 8), "1").unwrap();
            }
            meta_set(&c, "seed_until", "2026-12-09T00:00:00Z").unwrap();
            meta_set(&c, "seed_days", "2026-12-07,2026-12-08").unwrap();
            meta_set(&c, "seed_done_days", "1").unwrap();
        }
        let (s, v) = get(&app, "/alerts/summary").await;
        assert_eq!(s, StatusCode::OK, "{v}");
        let sum: AlertsSummary = serde_json::from_value(v.clone()).unwrap();
        assert_eq!(
            v["by_status"],
            json!({"nouvelle": 2, "vue": 1, "traitee": 1, "acceptee": 1})
        );
        assert_eq!(v["by_kind"]["new_service"], 2);
        assert_eq!(v["by_kind"]["volume_spike"], 1);
        assert_eq!(sum.learning.learned_hours, 5);
        assert_eq!(sum.learning.min_hours, 72);
        assert_eq!(sum.learning.seeding, Some((1, 2)));
        assert_eq!((sum.learning.hosts, sum.learning.keys), (1, 2));
        // Seeding done: no progress any more.
        exec(
            &app,
            "INSERT INTO baseline_meta VALUES ('seed_state', 'done')",
        );
        let (_, v) = get(&app, "/alerts/summary").await;
        assert_eq!(v["learning"]["seeding"], Value::Null);
    }

    #[tokio::test]
    async fn summary_changed_7d_counts_recent_status_changes() {
        let app = empty_app();
        let day = Duration::days(1);
        // updated_at = last_ts in the helper; `now` is 2026-12-09T12:00Z.
        alert(&app, 1, HOST, "port_scan", "", "traitee", t(0), "[{}]");
        alert(
            &app,
            2,
            HOST,
            "port_scan",
            "",
            "traitee",
            t(0) - day * 8,
            "[{}]",
        );
        alert(
            &app,
            3,
            HOST,
            "volume_spike",
            "",
            "acceptee",
            t(0) - day * 6,
            "[{}]",
        );
        alert(
            &app,
            4,
            HOST,
            "volume_spike",
            "",
            "acceptee",
            t(0) - day * 9,
            "[{}]",
        );
        alert(&app, 5, HOST, "new_host", "", "nouvelle", t(0), "[{}]");
        let (s, v) = get(&app, "/alerts/summary").await;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert_eq!(
            v["changed_7d"],
            json!({"nouvelle": 1, "vue": 0, "traitee": 1, "acceptee": 1})
        );
        // The all-time counts are unchanged.
        assert_eq!(v["by_status"]["traitee"], 2);
        let sum: AlertsSummary = serde_json::from_value(v).unwrap();
        assert_eq!(sum.changed_7d.get(&AlertStatus::Acceptee), Some(&1));
    }

    #[tokio::test]
    async fn alert_by_id_and_unknown_alert_404() {
        let app = empty_app();
        five(&app);
        let (s, v) = get(&app, "/alerts/1").await;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert_eq!(v["kind"], "new_service");
        assert_eq!(v["status"], "nouvelle");
        assert_eq!(v["evidence"].as_array().unwrap().len(), 2);
        for m in [Method::GET, Method::PATCH] {
            let body = (m == Method::PATCH).then_some(("application/json", r#"{"status":"vue"}"#));
            let (s, v) = call(&app, m, "/netmap/api/alerts/999", body).await;
            assert_eq!(s, StatusCode::NOT_FOUND, "{v}");
            assert_eq!(error_text(&v), "Alerte introuvable");
        }
        let (s, v) = send_json(&app, Method::POST, "/alerts/999/accept", json!({})).await;
        assert_eq!(s, StatusCode::NOT_FOUND, "{v}");
        let (s, _) = get(&app, "/alerts/abc").await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn patch_vue_then_traitee_moves_novelty_key_to_learned() {
        let app = empty_app();
        five(&app);
        seen(&app, HOST, "service", "tcp/445", "alerted");
        let (s, v) = send_json(&app, Method::PATCH, "/alerts/1", json!({"status": "vue"})).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert_eq!(v["status"], "vue");
        assert_eq!(origin(&app, HOST, "service", "tcp/445"), "alerted");
        let (s, v) = send_json(
            &app,
            Method::PATCH,
            "/alerts/1",
            json!({"status": "traitee"}),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert_eq!(v["status"], "traitee");
        // R14: a handled novelty is learned (never reopens).
        assert_eq!(origin(&app, HOST, "service", "tcp/445"), "learned");
        // A recurring kind changes its status only.
        let (s, v) = send_json(
            &app,
            Method::PATCH,
            "/alerts/2",
            json!({"status": "traitee"}),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{v}");
        // Bad bodies.
        for b in [
            json!({"status": "acceptee"}),
            json!({"status": 3}),
            json!({}),
        ] {
            let (s, v) = send_json(&app, Method::PATCH, "/alerts/5", b.clone()).await;
            assert_eq!(s, StatusCode::BAD_REQUEST, "{b}: {v}");
            assert!(!error_text(&v).contains("expected"), "{v}");
        }
        let (s, v) = call(
            &app,
            Method::PATCH,
            "/netmap/api/alerts/5",
            Some(("application/json", "{pas du json")),
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    }

    #[tokio::test]
    async fn patch_requires_json_content_type() {
        let app = empty_app();
        five(&app);
        for ct in [
            Some("application/x-www-form-urlencoded"),
            Some("text/plain"),
            None,
        ] {
            let body = ct.map(|c| (c, "status=vue"));
            let (s, v) = call(&app, Method::PATCH, "/netmap/api/alerts/1", body).await;
            assert_eq!(s, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{ct:?}: {v}");
            assert_eq!(error_text(&v), "Le corps doit être du JSON");
        }
        for (m, uri) in [
            (Method::POST, "/netmap/api/alerts/bulk"),
            (Method::PUT, "/netmap/api/settings"),
        ] {
            let (s, _) = call(&app, m, uri, Some(("text/plain", "{}"))).await;
            assert_eq!(s, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{uri}");
        }
        // With a charset it is JSON.
        let (s, v) = call(
            &app,
            Method::PATCH,
            "/netmap/api/alerts/1",
            Some(("application/json; charset=utf-8", r#"{"status":"vue"}"#)),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert_eq!(
            count(
                &app,
                "SELECT count(*) FROM baseline_alerts WHERE id = 1 AND status = 'vue'"
            ),
            1
        );
    }

    #[tokio::test]
    async fn accept_novelty_marks_key_accepted() {
        let app = empty_app();
        five(&app);
        seen(&app, HOST, "service", "tcp/445", "alerted");
        seen(&app, HOST, "host", "", "learned");
        let (s, v) = send_json(&app, Method::POST, "/alerts/1/accept", json!({})).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert_eq!(v["status"], "acceptee");
        assert_eq!(origin(&app, HOST, "service", "tcp/445"), "accepted");
        assert_eq!(origin(&app, HOST, "host", ""), "learned");
        // Accept is a write: a body-less form POST is refused (CSRF).
        let (s, v) = call(&app, Method::POST, "/netmap/api/alerts/5/accept", None).await;
        assert_eq!(s, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{v}");
        let (s, v) = call(
            &app,
            Method::POST,
            "/netmap/api/alerts/5/accept",
            Some(("application/x-www-form-urlencoded", "")),
        )
        .await;
        assert_eq!(s, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{v}");
        let (s, v) = send_json(&app, Method::POST, "/alerts/5/accept", json!({})).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        // The key had no row (forgotten): the API never inserts one (the
        // collector appends keys it believes absent).
        assert_eq!(
            count(
                &app,
                "SELECT count(*) FROM baseline_seen WHERE key = 'tcp/22'"
            ),
            0
        );
        // Accepting again changes nothing.
        let (s, v) = send_json(&app, Method::POST, "/alerts/1/accept", json!({})).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert_eq!(v["status"], "acceptee");
    }

    #[tokio::test]
    async fn triage_of_a_dst_port_alert_covers_all_its_ports() {
        // new_dst_port: one open alert per host, its key lists the ports.
        let app = empty_app();
        alert(
            &app,
            10,
            HOST,
            "new_dst_port",
            "tcp/1001,tcp/1002",
            "nouvelle",
            t(10),
            FLOW_EV,
        );
        alert(
            &app,
            11,
            "10.0.0.3",
            "new_dst_port",
            "tcp/2001,udp/2002",
            "vue",
            t(10),
            FLOW_EV,
        );
        for (h, k) in [
            (HOST, "tcp/1001"),
            (HOST, "tcp/1002"),
            (HOST, "tcp/1003"),
            ("10.0.0.3", "tcp/2001"),
            ("10.0.0.3", "udp/2002"),
        ] {
            seen(&app, h, "dst_port", k, "alerted");
        }
        let (s, v) = send_json(&app, Method::POST, "/alerts/10/accept", json!({})).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert_eq!(origin(&app, HOST, "dst_port", "tcp/1001"), "accepted");
        assert_eq!(origin(&app, HOST, "dst_port", "tcp/1002"), "accepted");
        // Not listed in the alert: unchanged.
        assert_eq!(origin(&app, HOST, "dst_port", "tcp/1003"), "alerted");
        let (s, v) = send_json(
            &app,
            Method::PATCH,
            "/alerts/11",
            json!({"status": "traitee"}),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert_eq!(origin(&app, "10.0.0.3", "dst_port", "tcp/2001"), "learned");
        assert_eq!(origin(&app, "10.0.0.3", "dst_port", "udp/2002"), "learned");
    }

    #[tokio::test]
    async fn accept_volume_alert_pushes_value_and_rebaselines() {
        let app = empty_app();
        let ev = r#"[{"hour":"2026-12-09T10:00:00Z","observed_bytes":2000,"observed_flows":20,"expected":"0–1 Ko","top_peers":[]}]"#;
        alert(&app, 7, HOST, "volume_spike", "", "vue", t(60), ev);
        alert(&app, 8, HOST, "port_scan", "", "nouvelle", t(60), "[{}]");
        let (s, v) = send_json(&app, Method::POST, "/alerts/7/accept", json!({})).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert_eq!(v["status"], "acceptee");
        let h = ip(HOST);
        assert_eq!(
            count(
                &app,
                &format!(
                    "SELECT count(*) FROM baseline_volume WHERE host = {h} AND key = '' \
                     AND hour = 10 AND flows = [20]::UBIGINT[] AND bytes = [2000]::UBIGINT[]"
                )
            ),
            1
        );
        assert_eq!(
            count(
                &app,
                &format!("SELECT count(*) FROM baseline_rebaseline WHERE host = {h}")
            ),
            1
        );
        // A scan: status only.
        let (s, v) = send_json(&app, Method::POST, "/alerts/8/accept", json!({})).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert_eq!(count(&app, "SELECT count(*) FROM baseline_seen"), 0);
    }

    #[tokio::test]
    async fn accept_then_patch_is_409() {
        let app = empty_app();
        five(&app);
        let (s, _) = send_json(&app, Method::POST, "/alerts/1/accept", json!({})).await;
        assert_eq!(s, StatusCode::OK);
        for st in ["vue", "traitee"] {
            let (s, v) = send_json(&app, Method::PATCH, "/alerts/1", json!({"status": st})).await;
            assert_eq!(s, StatusCode::CONFLICT, "{v}");
            assert_eq!(error_text(&v), "Alerte déjà acceptée");
        }
        assert_eq!(
            count(
                &app,
                "SELECT count(*) FROM baseline_alerts WHERE id = 1 AND status = 'acceptee'"
            ),
            1
        );
    }

    #[tokio::test]
    async fn bulk_actions_update_and_skip() {
        let app = empty_app();
        five(&app);
        seen(&app, HOST, "service", "tcp/445", "alerted");
        seen(&app, HOST, "dst_port", "udp/123", "alerted");
        let (s, v) = send_json(
            &app,
            Method::POST,
            "/alerts/bulk",
            json!({"ids": [1, 2, 4, 999], "action": "vue"}),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{v}");
        // 1 moves; 2 already vue, 4 accepted, 999 unknown.
        assert_eq!(v, json!({"updated": 1, "skipped": 3}));
        let (_, v) = send_json(
            &app,
            Method::POST,
            "/alerts/bulk",
            json!({"ids": [1, 5], "action": "traitee"}),
        )
        .await;
        assert_eq!(v, json!({"updated": 2, "skipped": 0}));
        assert_eq!(origin(&app, HOST, "service", "tcp/445"), "learned");
        let (_, v) = send_json(
            &app,
            Method::POST,
            "/alerts/bulk",
            json!({"ids": [1, 2, 3, 4], "action": "accept"}),
        )
        .await;
        assert_eq!(v, json!({"updated": 3, "skipped": 1}));
        assert_eq!(origin(&app, HOST, "service", "tcp/445"), "accepted");
        assert_eq!(origin(&app, HOST, "dst_port", "udp/123"), "accepted");
        assert_eq!(
            count(
                &app,
                "SELECT count(*) FROM baseline_alerts WHERE status = 'acceptee'"
            ),
            4
        );
        let (s, v) = send_json(
            &app,
            Method::POST,
            "/alerts/bulk",
            json!({"ids": [1], "action": "supprimer"}),
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    }

    #[tokio::test]
    async fn bulk_over_500_is_400() {
        let app = empty_app();
        five(&app);
        let ids: Vec<i64> = (1..=501).collect();
        let (s, v) = send_json(
            &app,
            Method::POST,
            "/alerts/bulk",
            json!({"ids": ids, "action": "vue"}),
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
        assert!(error_text(&v).contains("500"), "{v}");
        assert_eq!(
            count(
                &app,
                "SELECT count(*) FROM baseline_alerts WHERE status = 'vue'"
            ),
            1
        );
        let ids: Vec<i64> = (1..=500).collect();
        let (s, v) = send_json(
            &app,
            Method::POST,
            "/alerts/bulk",
            json!({"ids": ids, "action": "vue"}),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert_eq!(v, json!({"updated": 2, "skipped": 498}));
    }

    #[tokio::test]
    async fn fifty_thousand_alerts_page_without_duplicates() {
        let app = empty_app();
        // 50 000 alerts, 1 000 distinct last_ts (50 per instant: ties).
        exec(
            &app,
            "INSERT INTO baseline_alerts
             SELECT i, 167772160 + (i % 300), 'new_service', 'tcp/' || (i % 1000),
                    CASE i % 4 WHEN 0 THEN 'nouvelle' WHEN 1 THEN 'vue'
                               WHEN 2 THEN 'traitee' ELSE 'acceptee' END,
                    TIMESTAMPTZ '2026-12-01 00:00:00+00' + to_seconds(i % 1000),
                    TIMESTAMPTZ '2026-12-01 00:00:00+00' + to_seconds(i % 1000),
                    1, '[{\"ts\":\"x\"}]', NULL, TIMESTAMPTZ '2026-12-01 00:00:00+00'
             FROM range(1, 50001) t(i)",
        );
        let expected: Vec<i64> = {
            let c = lock_store(&app.state.store).reader().unwrap();
            let mut st = c
                .prepare("SELECT id FROM baseline_alerts ORDER BY last_ts DESC, id DESC LIMIT 1000")
                .unwrap();
            st.query_map([], |r| r.get(0))
                .unwrap()
                .map(Result::unwrap)
                .collect()
        };
        let (s, p1) = get(&app, "/alerts?limit=500").await;
        assert_eq!(s, StatusCode::OK);
        let c = p1["next_cursor"].as_str().unwrap().to_owned();
        let (_, p2) = get(&app, &format!("/alerts?limit=500&cursor={c}")).await;
        let mut got = ids(&p1);
        got.extend(ids(&p2));
        assert_eq!(got.len(), 1000);
        assert_eq!(got, expected);
        let mut uniq = got.clone();
        uniq.sort_unstable();
        uniq.dedup();
        assert_eq!(uniq.len(), 1000);
        // Filtered pages too (status list + cursor).
        let (_, f1) = get(&app, "/alerts?limit=500&status=nouvelle,vue").await;
        let c = f1["next_cursor"].as_str().unwrap().to_owned();
        let (_, f2) = get(
            &app,
            &format!("/alerts?limit=500&status=nouvelle,vue&cursor={c}"),
        )
        .await;
        let a = ids(&f1);
        let b = ids(&f2);
        assert!(a.iter().all(|i| i % 4 <= 1) && b.iter().all(|i| i % 4 <= 1));
        assert!(a.iter().all(|i| !b.contains(i)));

        // Warm once, then time the summary.
        let _ = get(&app, "/alerts/summary").await;
        let started = Instant::now();
        let (s, v) = get(&app, "/alerts/summary").await;
        let took = started.elapsed();
        assert_eq!(s, StatusCode::OK);
        assert_eq!(v["by_kind"]["new_service"], 50_000);
        assert_eq!(v["by_status"]["nouvelle"], 12_500);
        assert!(
            took < StdDuration::from_millis(300),
            "summary took {took:?}"
        );
        eprintln!("summary on 50 000 alerts: {took:?}");
        let started = Instant::now();
        let _ = get(&app, &format!("/alerts?limit=500&cursor={c}")).await;
        eprintln!("page of 500 after a cursor: {:?}", started.elapsed());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn alerts_are_read_without_the_store_lock() {
        let app = empty_app();
        five(&app);
        // Another thread holds the store lock for the whole test.
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let store = app.state.store.clone();
        let holder = std::thread::spawn(move || {
            let _guard = lock_store(&store);
            locked_tx.send(()).unwrap();
            let _ = release_rx.recv();
        });
        locked_rx.recv().unwrap();
        let r = tokio::time::timeout(StdDuration::from_secs(5), async {
            let (s, _) = get(&app, "/alerts").await;
            let (s2, _) = get(&app, "/alerts/summary").await;
            let (s3, _) = get(&app, "/alerts/1").await;
            let (s4, _) = get(&app, "/settings").await;
            (s, s2, s3, s4)
        })
        .await
        .expect("reads waited for the store lock");
        release_tx.send(()).unwrap();
        holder.join().unwrap();
        assert_eq!(
            r,
            (
                StatusCode::OK,
                StatusCode::OK,
                StatusCode::OK,
                StatusCode::OK
            )
        );
    }

    // ------------------------------------------------------- settings

    fn shared(app: &App) -> BaselineSettings {
        app.state.baseline_settings.read().unwrap().clone()
    }

    #[tokio::test]
    async fn settings_get_put_delete() {
        let app = empty_app();
        let (s, v) = get(&app, "/settings").await;
        assert_eq!(s, StatusCode::OK, "{v}");
        let view: SettingsView = serde_json::from_value(v.clone()).unwrap();
        assert_eq!(view.values.min_learning_hours, 72);
        assert!(view.saved.is_empty());
        assert_eq!(view.facts.retention_raw_days, 30);
        assert_eq!(view.facts.retention_minute_days, 7);
        assert_eq!(view.facts.retention_hour_days, 365);
        assert_eq!(view.facts.retention_replay_days, 30);
        assert_eq!(view.facts.learning.min_hours, 72);

        let (s, v) = send_json(
            &app,
            Method::PUT,
            "/settings",
            json!({"min_learning_hours": 96, "enabled": {"port_scan": false}}),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{v}");
        let view: SettingsView = serde_json::from_value(v).unwrap();
        assert_eq!(view.values.min_learning_hours, 96);
        assert_eq!(view.facts.learning.min_hours, 96);
        assert_eq!(view.saved, ["enabled", "min_learning_hours"]);
        // The shared settings changed at once.
        let sh = shared(&app);
        assert_eq!(sh.min_learning_hours, 96);
        assert!(!sh.enabled[&netmap_types::AlertKind::PortScan]);
        assert_eq!(
            get(&app, "/settings").await.1["values"]["min_learning_hours"],
            96
        );

        let (s, v) = call(
            &app,
            Method::DELETE,
            "/netmap/api/settings",
            Some(("application/json", "")),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{v}");
        let view: SettingsView = serde_json::from_value(v).unwrap();
        assert_eq!(view.values, view.defaults);
        assert!(view.saved.is_empty());
        assert_eq!(shared(&app).min_learning_hours, 72);
    }

    /// The change is saved: a full reader pool must not turn its answer
    /// into an error.
    #[tokio::test]
    async fn settings_writes_answer_while_the_pool_is_full() {
        let app = empty_app();
        for (method, body, expect) in [
            (Method::PUT, json!({"scan_min_ports": 77}).to_string(), 77),
            (Method::DELETE, String::new(), 25),
        ] {
            let held = hold_pool(&app).await;
            let waiting = wait_in_pool(&app, MAX_WAITING).await;
            let (s, answer) = call(
                &app,
                method.clone(),
                "/netmap/api/settings",
                Some(("application/json", &body)),
            )
            .await;
            assert_eq!(s, StatusCode::OK, "{method}: {answer}");
            assert_eq!(answer["values"]["scan_min_ports"], expect, "{method}");
            assert_eq!(shared(&app).scan_min_ports, expect, "{method}");
            // Reading the settings still goes through the pool.
            let (s, v) = get(&app, "/settings").await;
            assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "{method}: {v}");
            drop(held);
            for w in waiting {
                assert!(w.await.unwrap());
            }
            let (s, v) = get(&app, "/settings").await;
            assert_eq!(s, StatusCode::OK, "{method}: {v}");
            assert_eq!(answer, v, "{method}: the same answer as a GET");
        }
    }

    #[tokio::test]
    async fn a_saved_change_that_cannot_be_read_back_says_so() {
        let app = empty_app();
        // Saving works, reading the learning facts does not.
        exec(&app, "DROP TABLE baseline_seen");
        for (method, body, expect) in [
            (Method::PUT, json!({"scan_min_ports": 77}).to_string(), 77),
            (Method::DELETE, String::new(), 25),
        ] {
            let (s, v) = call(
                &app,
                method.clone(),
                "/netmap/api/settings",
                Some(("application/json", &body)),
            )
            .await;
            assert_eq!(s, StatusCode::INTERNAL_SERVER_ERROR, "{method}: {v}");
            assert!(
                error_text(&v).contains("Paramètres enregistrés"),
                "{method}: {v}"
            );
            assert_eq!(shared(&app).scan_min_ports, expect, "{method}: applied");
            let saved = count(&app, "SELECT count(*) FROM settings");
            assert_eq!(saved, i64::from(method == Method::PUT), "{method}");
        }
    }

    #[tokio::test]
    async fn put_settings_out_of_range_400_french() {
        let app = empty_app();
        for (body, needle) in [
            (
                json!({"min_learning_hours": 10}),
                "Durée minimale d'apprentissage",
            ),
            (
                json!({"spike_factor": 50}),
                "Sensibilité des pics (facteur) : valeur attendue entre 1,5 et 20.",
            ),
            (
                json!({"scan_min_ports": 4}),
                "Ports minimum pour un balayage : valeur attendue entre 5 et 10000.",
            ),
            (json!({"scan_min_ports": "beaucoup"}), "scan_min_ports"),
            (json!({"couleur": "bleu"}), "Paramètre inconnu"),
            (
                json!({"enabled": {"new_thing": true}}),
                "Type d'alerte inconnu",
            ),
            (json!([1, 2]), "objet JSON"),
        ] {
            let (s, v) = send_json(&app, Method::PUT, "/settings", body.clone()).await;
            assert_eq!(s, StatusCode::BAD_REQUEST, "{body}: {v}");
            assert!(error_text(&v).contains(needle), "{body}: {v}");
        }
        // Nothing was saved, nothing changed.
        assert_eq!(count(&app, "SELECT count(*) FROM settings"), 0);
        assert_eq!(shared(&app).min_learning_hours, 72);
    }

    #[tokio::test]
    async fn disabling_kind_keeps_open_alerts() {
        let app = empty_app();
        five(&app);
        let (s, v) = send_json(
            &app,
            Method::PUT,
            "/settings",
            json!({"enabled": {"new_service": false, "new_dst_port": false}}),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{v}");
        let (_, v) = get(&app, "/alerts?status=nouvelle,vue").await;
        assert_eq!(ids(&v), [2, 5, 1]);
        let (_, v) = get(&app, "/alerts/summary").await;
        assert_eq!(v["by_kind"]["new_service"], 2);
    }

    // ---------------------------------------- settings vs. detection

    fn flow(src: &str, dst: &str, port: u16, ts: DateTime<Utc>) -> FlowEv {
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
            pkts_ts: 5,
            pkts_tc: 4,
            bytes_ts: 1200,
            bytes_tc: 3400,
            state: None,
            reason: None,
            alerted: false,
            community_id: None,
            src_mac: None,
            dst_mac: None,
        }
    }

    /// Seeded, 72 learned hours from 9 days ago, two known hosts.
    fn past_learning(store: &Store, now: DateTime<Utc>) {
        let c = store.reader().unwrap();
        meta_set(&c, "seed_state", "done").unwrap();
        for h in 0..72 {
            let t = (now - Duration::days(9) + Duration::hours(h))
                .format("%Y-%m-%dT%H:00:00Z")
                .to_string();
            meta_set(&c, &format!("learned_hour:{t}"), "1").unwrap();
        }
        for h in ["10.0.0.1", "10.0.0.2"] {
            c.execute(
                "INSERT INTO baseline_seen VALUES (?::UHUGEINT, 'host', '', ?::TIMESTAMPTZ,
                   ?::TIMESTAMPTZ, 'learned')",
                duckdb::params![
                    ip(h).to_string(),
                    rfc(now - Duration::days(10)),
                    rfc(now - Duration::days(10))
                ],
            )
            .unwrap();
        }
    }

    fn feed(app: &App, st: &mut BaselineState, n: &mut u64, f: FlowEv, now: DateTime<Utc>) {
        let mut delta = BaselineDelta::default();
        st.observe(&f, now, false, &mut delta);
        st.finish_batch(now, &mut delta);
        *n += 1;
        let b = Batch {
            events: Vec::new(),
            rollups: Default::default(),
            checkpoint: Checkpoint {
                path: "eve.json".into(),
                inode: 1,
                offset: *n,
            },
            baseline: delta,
        };
        lock_store(&app.state.store).write_batch(&b).unwrap();
        st.on_committed(&b.baseline);
    }

    #[tokio::test]
    async fn raising_learning_pauses_new_alerts() {
        let app = empty_app();
        let now = Utc::now();
        past_learning(&lock_store(&app.state.store), now);
        let mut st = BaselineState::load(
            &lock_store(&app.state.store).reader().unwrap(),
            app.state.baseline_settings.clone(),
            nets(),
        )
        .unwrap();
        st.set_alert_fold_every(Duration::zero());
        let mut n = 0;
        // 72 h learned: past learning. Raise the minimum to 96 h.
        let (s, v) = send_json(
            &app,
            Method::PUT,
            "/settings",
            json!({"min_learning_hours": 96}),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{v}");
        feed(
            &app,
            &mut st,
            &mut n,
            flow("10.0.0.1", "10.0.0.2", 445, now),
            now,
        );
        assert_eq!(count(&app, "SELECT count(*) FROM baseline_alerts"), 0);
        let (_, v) = get(&app, "/alerts/summary").await;
        assert_eq!(v["learning"]["min_hours"], 96);
        assert_eq!(v["learning"]["learned_hours"], 73);
        // Back to the defaults: the next novelty alerts.
        let (s, _) = call(
            &app,
            Method::DELETE,
            "/netmap/api/settings",
            Some(("application/json", "")),
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        feed(
            &app,
            &mut st,
            &mut n,
            flow("10.0.0.1", "10.0.0.2", 446, now),
            now,
        );
        assert_eq!(
            count(
                &app,
                "SELECT count(*) FROM baseline_alerts WHERE key = 'tcp/446'"
            ),
            2
        );
        assert_eq!(
            count(
                &app,
                "SELECT count(*) FROM baseline_alerts WHERE key = 'tcp/445'"
            ),
            0
        );
    }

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

    /// Lock order (Task 3 forward constraint): the collector's observer
    /// reads the settings while the collector holds the store lock; a PUT
    /// must never hold the settings write lock while it waits for the store.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn put_settings_while_collector_ingests_does_not_deadlock() {
        // A deadlock would keep the runtime (and the whole run) from ever
        // finishing: a watchdog thread ends the process instead.
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let watchdog = {
            let done = done.clone();
            std::thread::spawn(move || {
                let start = Instant::now();
                while !done.load(std::sync::atomic::Ordering::SeqCst) {
                    if start.elapsed() > StdDuration::from_secs(60) {
                        eprintln!("PUT /settings deadlocked against the collector");
                        std::process::exit(101);
                    }
                    std::thread::sleep(StdDuration::from_millis(100));
                }
            })
        };
        let app = Arc::new(empty_app());
        let now = Utc::now();
        past_learning(&lock_store(&app.state.store), now);
        let dir = tempfile::TempDir::new().unwrap();
        let eve = dir.path().join("eve.json");
        let mut lines = String::new();
        // Large batches: the observer thread reads the settings for long
        // stretches while the collector holds the store lock.
        for i in 0..40_000u32 {
            let ts = now - Duration::seconds(i64::from(40_000 - i));
            lines.push_str(&eve_flow("10.0.0.1", "10.0.0.2", 1 + (i % 2000) as u16, ts));
        }
        std::fs::write(&eve, lines).unwrap();
        let (tx, rx) = tokio::sync::watch::channel(false);
        let mut cfg = CollectorConfig::new(eve.clone(), "suricata".into(), nets());
        cfg.start = Some(StartAt::Beginning);
        cfg.batch_lines = 2000;
        cfg.idle_sleep = StdDuration::from_millis(5);
        cfg.missing_retry = StdDuration::from_millis(20);
        cfg.stop = Some(rx);
        cfg.alert_fold_every = Duration::zero();
        cfg.baseline_settings = app.state.baseline_settings.clone();
        let health = Arc::new(HealthCounters::new(dir.path()));
        let h = tokio::spawn(run_collector(cfg, app.state.store.clone(), health));
        let puts = {
            let app = app.clone();
            tokio::spawn(async move {
                for i in 0..60u32 {
                    let f = if i % 2 == 0 { 3.0 } else { 4.0 };
                    let (s, v) =
                        send_json(&app, Method::PUT, "/settings", json!({"spike_factor": f})).await;
                    assert_eq!(s, StatusCode::OK, "{v}");
                    tokio::time::sleep(StdDuration::from_millis(5)).await;
                }
            })
        };
        puts.await.unwrap();
        let ingested = count(&app, "SELECT count(*) FROM flows");
        assert!(ingested > 0, "the collector ingested nothing meanwhile");
        tx.send(true).unwrap();
        tokio::time::timeout(StdDuration::from_secs(30), h)
            .await
            .expect("collector did not stop")
            .unwrap();
        assert_eq!(shared(&app).spike_factor, 4.0);
        done.store(true, std::sync::atomic::Ordering::SeqCst);
        watchdog.join().unwrap();
    }

    // ------------------------------------------------- fix round 1

    #[tokio::test]
    async fn delete_settings_requires_json_content_type() {
        let app = empty_app();
        let (s, _) = send_json(
            &app,
            Method::PUT,
            "/settings",
            json!({"scan_min_ports": 50}),
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        for ct in [
            None,
            Some("text/plain"),
            Some("application/x-www-form-urlencoded"),
        ] {
            let (s, v) = call(
                &app,
                Method::DELETE,
                "/netmap/api/settings",
                ct.map(|c| (c, "")),
            )
            .await;
            assert_eq!(s, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{ct:?}: {v}");
            assert_eq!(error_text(&v), "Le corps doit être du JSON");
        }
        assert_eq!(count(&app, "SELECT count(*) FROM settings"), 1);
        assert_eq!(shared(&app).scan_min_ports, 50);
    }

    /// The saved value (DB) as JSON text.
    fn saved(app: &App, key: &str) -> Option<String> {
        use duckdb::OptionalExt;
        lock_store(&app.state.store)
            .reader()
            .unwrap()
            .query_row("SELECT value FROM settings WHERE key = ?", [key], |r| {
                r.get(0)
            })
            .optional()
            .unwrap()
    }

    /// A PUT whose request is dropped (API timeout, client gone) while it
    /// waits for the store lock still publishes what it saves.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dropped_settings_write_still_publishes() {
        let app = empty_app();
        for (method, body, expect) in [
            (Method::PUT, json!({"scan_min_ports": 77}).to_string(), 77),
            (Method::DELETE, String::new(), 25),
        ] {
            let (locked_tx, locked_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
            let store = app.state.store.clone();
            let holder = std::thread::spawn(move || {
                let _guard = lock_store(&store);
                locked_tx.send(()).unwrap();
                let _ = release_rx.recv();
            });
            locked_rx.recv().unwrap();
            let req = call(
                &app,
                method.clone(),
                "/netmap/api/settings",
                Some(("application/json", &body)),
            );
            // The request future is dropped while the store is locked.
            assert!(
                tokio::time::timeout(StdDuration::from_millis(200), req)
                    .await
                    .is_err()
            );
            release_tx.send(()).unwrap();
            holder.join().unwrap();
            let start = Instant::now();
            while shared(&app).scan_min_ports != expect {
                assert!(
                    start.elapsed() < StdDuration::from_secs(10),
                    "{method}: saved {:?} but never published",
                    saved(&app, "scan_min_ports")
                );
                tokio::time::sleep(StdDuration::from_millis(10)).await;
            }
            let db = saved(&app, "scan_min_ports");
            assert_eq!(db, (expect == 77).then(|| "77".to_owned()), "{method}");
        }
    }

    #[tokio::test]
    async fn traitee_then_vue_is_409() {
        let app = empty_app();
        five(&app);
        // Alert 3 is traitee.
        let (s, v) = send_json(&app, Method::PATCH, "/alerts/3", json!({"status": "vue"})).await;
        assert_eq!(s, StatusCode::CONFLICT, "{v}");
        assert_eq!(
            error_text(&v),
            "Alerte déjà traitée : elle ne peut pas redevenir « vue »"
        );
        assert_eq!(
            count(
                &app,
                "SELECT count(*) FROM baseline_alerts WHERE id = 3 AND status = 'traitee'"
            ),
            1
        );
        // Already traitee: idempotent.
        let (s, v) = send_json(
            &app,
            Method::PATCH,
            "/alerts/3",
            json!({"status": "traitee"}),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{v}");
    }

    #[tokio::test]
    async fn traitee_then_accept_volume_still_pushes_and_rebaselines() {
        let app = empty_app();
        let ev = r#"[{"hour":"2026-12-09T10:00:00Z","observed_bytes":2000,"observed_flows":20,"expected":"0–1 Ko","top_peers":[]}]"#;
        alert(
            &app,
            7,
            HOST,
            "volume_silence",
            "tcp/445",
            "nouvelle",
            t(60),
            ev,
        );
        let (s, v) = send_json(
            &app,
            Method::PATCH,
            "/alerts/7",
            json!({"status": "traitee"}),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{v}");
        let h = ip(HOST);
        // traitee changes the status only.
        assert_eq!(count(&app, "SELECT count(*) FROM baseline_volume"), 0);
        assert_eq!(count(&app, "SELECT count(*) FROM baseline_rebaseline"), 0);
        let (s, v) = send_json(&app, Method::POST, "/alerts/7/accept", json!({})).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert_eq!(v["status"], "acceptee");
        assert_eq!(
            count(
                &app,
                &format!(
                    "SELECT count(*) FROM baseline_volume WHERE host = {h} AND key = 'tcp/445' \
                     AND hour = 10 AND flows = [20]::UBIGINT[]"
                )
            ),
            1
        );
        assert_eq!(
            count(
                &app,
                &format!(
                    "SELECT count(*) FROM baseline_rebaseline WHERE host = {h} AND key = 'tcp/445'"
                )
            ),
            1
        );
    }

    #[tokio::test]
    async fn traitee_never_downgrades_an_accepted_key() {
        let app = empty_app();
        five(&app);
        seen(&app, HOST, "service", "tcp/445", "accepted");
        seen(&app, HOST, "service", "tcp/22", "alerted");
        let (_, v) = send_json(
            &app,
            Method::POST,
            "/alerts/bulk",
            json!({"ids": [1, 5], "action": "traitee"}),
        )
        .await;
        assert_eq!(v, json!({"updated": 2, "skipped": 0}));
        assert_eq!(origin(&app, HOST, "service", "tcp/445"), "accepted");
        assert_eq!(origin(&app, HOST, "service", "tcp/22"), "learned");
    }
}
