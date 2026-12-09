//! Typed client for `/netmap/api`.

use crate::state::ViewState;
use gloo_net::http::Request;
use serde::de::DeserializeOwned;

pub const BASE: &str = "/netmap/api";

#[derive(Clone, Debug, PartialEq)]
pub struct ApiError {
    /// French message, from the server's `{"error": "..."}` body when present.
    pub message: String,
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

fn now() -> chrono::DateTime<chrono::Utc> {
    chrono::Utc::now()
}

fn net_err(_: gloo_net::Error) -> ApiError {
    ApiError {
        message: "Le serveur est injoignable ou sa réponse est illisible.".into(),
    }
}

/// Extracts the `error` text of a failed response.
pub fn error_message(status: u16, body: &str) -> String {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v.get("error").and_then(|e| e.as_str().map(str::to_owned)))
        .unwrap_or_else(|| format!("Erreur du serveur (code {status})."))
}

async fn send<T: DeserializeOwned>(
    req: gloo_net::http::RequestBuilder,
    url: &str,
) -> Result<T, ApiError> {
    let _ = url;
    let resp = req.send().await.map_err(net_err)?;
    if !resp.ok() {
        let body = resp.text().await.unwrap_or_default();
        return Err(ApiError {
            message: error_message(resp.status(), &body),
        });
    }
    resp.json::<T>().await.map_err(net_err)
}

/// GET `path` (e.g. `/graph`) with the view's dataset, window and filters appended.
pub async fn get<T: DeserializeOwned>(path: &str, st: &ViewState) -> Result<T, ApiError> {
    let sep = if path.contains('?') { '&' } else { '?' };
    let url = format!("{BASE}{path}{sep}{}", st.api_query(now()));
    send(Request::get(&url), &url).await
}

/// GET `path` as is (no view state), e.g. `/datasets`.
pub async fn get_plain<T: DeserializeOwned>(path: &str) -> Result<T, ApiError> {
    let url = format!("{BASE}{path}");
    send(Request::get(&url), &url).await
}

/// DELETE `path`; the response body is ignored.
pub async fn delete(path: &str) -> Result<(), ApiError> {
    let url = format!("{BASE}{path}");
    let resp = Request::delete(&url).send().await.map_err(net_err)?;
    if resp.ok() {
        Ok(())
    } else {
        let body = resp.text().await.unwrap_or_default();
        Err(ApiError {
            message: error_message(resp.status(), &body),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_message_prefers_server_text() {
        assert_eq!(
            error_message(500, r#"{"error":"Jeu inconnu"}"#),
            "Jeu inconnu"
        );
        assert_eq!(
            error_message(502, "<html>"),
            "Erreur du serveur (code 502)."
        );
    }
}
