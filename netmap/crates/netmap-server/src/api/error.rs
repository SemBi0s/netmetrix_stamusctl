//! API errors: always `{"error": "<message en français>"}`.

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::json;
use tracing::error;

use crate::query::QueryError;

/// Body of every 500: internal details (SQL, paths, causes) are logged,
/// never sent.
pub const INTERNAL_MESSAGE: &str = "Erreur interne du serveur";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiError {
    /// 400 with a French message.
    BadRequest(String),
    /// 404 with a French message (unknown host, dataset, alert or route).
    NotFound(String),
    /// 405 (wrong method on an API route).
    MethodNotAllowed,
    /// 409 with a French message (a change the resource's state forbids).
    Conflict(String),
    /// 415: a write whose body is not declared `application/json`.
    UnsupportedMediaType,
    /// 503 with a French message (too many CSV exports or requests at once).
    Unavailable(String),
    /// 504: the request took longer than the API timeout.
    Timeout,
    /// 500: the settings were saved and apply, but reading the answer failed
    /// (the cause was logged where it happened).
    SavedUnread,
    /// 500; the cause was logged where it happened.
    Internal,
    /// 500 with a French message naming the archived day that could not be
    /// unpacked (the whole cause was logged).
    Unpack(String),
}

/// Body of a 415.
pub const NOT_JSON_MESSAGE: &str = "Le corps doit être du JSON";
/// Body of a 504.
pub const TIMEOUT_MESSAGE: &str =
    "Délai de réponse dépassé : réduisez la période ou réessayez dans un instant";
/// Body of the 500 when saved settings could not be read back.
pub const SAVED_UNREAD_MESSAGE: &str =
    "Paramètres enregistrés, mais leur relecture a échoué : rechargez la page";
/// Body of the 503 when every export slot is taken.
pub const EXPORTS_BUSY_MESSAGE: &str = "Trop d'exports en cours, réessayez dans un instant";

/// Body of the 503 when too many requests already wait for a connection, or
/// for a graph another request is computing.
pub const BUSY_MESSAGE: &str = "Trop de requêtes en cours, réessayez dans un instant";

impl ApiError {
    pub fn bad(msg: impl Into<String>) -> ApiError {
        ApiError::BadRequest(capitalise(msg.into()))
    }

    pub fn not_found(msg: impl Into<String>) -> ApiError {
        ApiError::NotFound(capitalise(msg.into()))
    }

    /// Logs `cause` with its whole chain and returns [`ApiError::Internal`].
    pub fn internal(cause: &anyhow::Error) -> ApiError {
        error!(error = %format!("{cause:#}"), "API request failed");
        ApiError::Internal
    }

    pub fn status(&self) -> StatusCode {
        match self {
            ApiError::BadRequest(_) => StatusCode::BAD_REQUEST,
            ApiError::NotFound(_) => StatusCode::NOT_FOUND,
            ApiError::MethodNotAllowed => StatusCode::METHOD_NOT_ALLOWED,
            ApiError::Conflict(_) => StatusCode::CONFLICT,
            ApiError::UnsupportedMediaType => StatusCode::UNSUPPORTED_MEDIA_TYPE,
            ApiError::Unavailable(_) => StatusCode::SERVICE_UNAVAILABLE,
            ApiError::Timeout => StatusCode::GATEWAY_TIMEOUT,
            ApiError::SavedUnread | ApiError::Internal | ApiError::Unpack(_) => {
                StatusCode::INTERNAL_SERVER_ERROR
            }
        }
    }

    pub fn message(&self) -> &str {
        match self {
            ApiError::BadRequest(m)
            | ApiError::NotFound(m)
            | ApiError::Conflict(m)
            | ApiError::Unavailable(m)
            | ApiError::Unpack(m) => m,
            ApiError::UnsupportedMediaType => NOT_JSON_MESSAGE,
            ApiError::Timeout => TIMEOUT_MESSAGE,
            ApiError::MethodNotAllowed => "Méthode non autorisée pour cette ressource",
            ApiError::SavedUnread => SAVED_UNREAD_MESSAGE,
            ApiError::Internal => INTERNAL_MESSAGE,
        }
    }
}

impl From<QueryError> for ApiError {
    fn from(e: QueryError) -> ApiError {
        match e {
            QueryError::Invalid(m) => ApiError::bad(m),
            e @ QueryError::UnknownDataset(_) => ApiError::not_found(e.to_string()),
            QueryError::Internal(cause) => ApiError::internal(&cause),
            e @ QueryError::Unpack { .. } => {
                if let QueryError::Unpack { cause, .. } = &e {
                    error!(error = %format!("{e}: {cause:#}"), "API request failed");
                }
                ApiError::Unpack(capitalise(e.to_string()))
            }
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status(), Json(json!({ "error": self.message() }))).into_response()
    }
}

fn capitalise(s: String) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) if f.is_lowercase() => f.to_uppercase().chain(c).collect(),
        _ => s,
    }
}
