//! Typed extractors whose rejections are the API's French 400 JSON (never
//! axum's plain-text bodies), and the shared query parameters.

use axum::body::Bytes;
use axum::extract::{FromRequest, FromRequestParts, Path, Query, Request};
use axum::http::header::CONTENT_TYPE;
use axum::http::request::Parts;
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde::de::DeserializeOwned;

use super::error::ApiError;
use crate::net::parse_ip;
use crate::query::datasets::MAX_DATASET_ID;
use crate::query::{Params, parse_range};
use crate::store::Retention;

/// [`Query`] with a French rejection naming the bad parameter.
pub struct Q<T>(pub T);

impl<T: DeserializeOwned + Send, S: Send + Sync> FromRequestParts<S> for Q<T> {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, ApiError> {
        match Query::<T>::from_request_parts(parts, state).await {
            Ok(Query(v)) => Ok(Q(v)),
            Err(r) => Err(ApiError::bad(query_message(&r.body_text()))),
        }
    }
}

/// [`Path`] with a French rejection.
pub struct P<T>(pub T);

impl<T: DeserializeOwned + Send, S: Send + Sync> FromRequestParts<S> for P<T> {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, ApiError> {
        match Path::<T>::from_request_parts(parts, state).await {
            Ok(Path(v)) => Ok(P(v)),
            Err(_) => Err(ApiError::bad("chemin de la requête invalide")),
        }
    }
}

/// A JSON request body. The request must declare `Content-Type:
/// application/json` (parameters such as `charset` allowed), else 415
/// "Le corps doit être du JSON": a cross-site page cannot send that type
/// without a CORS preflight, which fails as no CORS header is ever sent
/// (the CSRF defence behind nginx, spec §8). A body that is not JSON is a
/// French 400. Typed checks are the handler's (French messages per field).
pub struct JsonBody(pub serde_json::Value);

/// Whether the request declares a JSON body.
pub fn is_json(parts: &Parts) -> bool {
    parts
        .headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|m| m.trim().eq_ignore_ascii_case("application/json"))
}

impl<S: Send + Sync> FromRequest<S> for JsonBody {
    type Rejection = ApiError;

    async fn from_request(req: Request, state: &S) -> Result<Self, ApiError> {
        let (parts, body) = req.into_parts();
        if !is_json(&parts) {
            return Err(ApiError::UnsupportedMediaType);
        }
        let req = Request::from_parts(parts, body);
        let bytes = Bytes::from_request(req, state)
            .await
            .map_err(|_| ApiError::bad("corps de la requête illisible ou trop grand"))?;
        serde_json::from_slice(&bytes)
            .map(JsonBody)
            .map_err(|_| ApiError::bad("corps de la requête invalide : JSON attendu"))
    }
}

/// Requires `Content-Type: application/json` on a write without a body to
/// read (`POST /alerts/{id}/accept`, `DELETE /settings`, ruling R27): a
/// plain cross-site form `POST` is refused (415).
pub struct JsonContentType;

impl<S: Send + Sync> FromRequestParts<S> for JsonContentType {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, ApiError> {
        if is_json(parts) {
            Ok(JsonContentType)
        } else {
            Err(ApiError::UnsupportedMediaType)
        }
    }
}

/// `Failed to deserialize query string: port: invalid digit…` → `paramètre
/// « port » invalide` (axum's text is English; only the field name is kept).
fn query_message(body: &str) -> String {
    if let Some(field) = body
        .split_once("duplicate field `")
        .and_then(|(_, r)| r.split_once('`'))
        .map(|(f, _)| f)
        .filter(|f| f.len() <= 16 && f.chars().all(|c| c.is_ascii_lowercase() || c == '_'))
    {
        return format!("paramètre « {field} » répété : il est invalide");
    }
    let rest = body.split_once(": ").map_or("", |(_, r)| r);
    match rest.split_once(": ") {
        Some((field, _))
            if !field.is_empty()
                && field.len() <= 16
                && field.chars().all(|c| c.is_ascii_lowercase() || c == '_') =>
        {
            format!("paramètre « {field} » invalide")
        }
        _ => "paramètres de la requête invalides".to_owned(),
    }
}

/// Every query parameter of the API (unknown keys are ignored). `port` and
/// `limit` are typed: a non-number is rejected by [`Q`].
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct ApiQuery {
    pub dataset: Option<String>,
    pub from: Option<String>,
    pub to: Option<String>,
    pub proto: Option<String>,
    pub port: Option<u16>,
    pub limit: Option<usize>,
    pub group: Option<String>,
    pub q: Option<String>,
    pub step: Option<String>,
    pub cursor: Option<String>,
    pub dir: Option<String>,
    pub peer: Option<String>,
    pub format: Option<String>,
    /// `/ports` side: `dst` (default) or `src`.
    pub by: Option<String>,
}

impl ApiQuery {
    /// The query [`Params`]: `dataset` (default `live`), `from` (default
    /// `-1h`), `to` (default now), the global `proto`/`port` filters; `now`
    /// is the request time and the retention windows come from the config.
    pub fn params(&self, now: DateTime<Utc>, retention: &Retention) -> Result<Params, ApiError> {
        let dataset = self.dataset.as_deref().unwrap_or("live");
        if dataset.is_empty()
            || dataset.len() > MAX_DATASET_ID
            || dataset.chars().any(char::is_control)
        {
            return Err(ApiError::bad("paramètre « dataset » invalide"));
        }
        let (from, to) = parse_range(
            self.from.as_deref().unwrap_or("-1h"),
            self.to.as_deref(),
            now,
        )?;
        Ok(Params {
            dataset: dataset.to_owned(),
            from,
            to,
            proto: self.proto.clone(),
            port: self.port,
            now,
            minute_days: retention.minute_days,
            raw_days: retention.raw_days,
        })
    }
}

/// A host IP from the path, in any written form (`fe80::1`, expanded,
/// `::ffff:10.0.0.1`).
pub fn host_ip(s: &str) -> Result<u128, ApiError> {
    parse_ip(s).ok_or_else(|| {
        ApiError::bad(format!(
            "adresse IP invalide : « {} »",
            s.chars().take(64).collect::<String>()
        ))
    })
}
