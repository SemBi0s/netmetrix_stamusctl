//! Typed extractors whose rejections are the API's French 400 JSON (never
//! axum's plain-text bodies), and the shared query parameters.

use axum::extract::{FromRequestParts, Path, Query};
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
