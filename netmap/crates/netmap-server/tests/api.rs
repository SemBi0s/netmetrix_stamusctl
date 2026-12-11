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
    AppState, Limits, MemoryAssets, POOL_SIZE, content_security_policy, lock_store, router,
    router_with_assets, with_store,
};
use netmap_server::config::Config;
use netmap_server::health::HealthCounters;
use netmap_server::net::{Networks, parse_ip};
use netmap_server::query::QueryError;
use netmap_server::server::{healthcheck, retention_due, run_retention};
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
