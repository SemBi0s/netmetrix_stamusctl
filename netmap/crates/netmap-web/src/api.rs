//! Typed client for `/netmap/api`.

use crate::state::ViewState;
use gloo_net::http::{Method, Request, RequestBuilder, Response};
use serde::de::DeserializeOwned;

pub const BASE: &str = "/netmap/api";

/// Shown when the server cannot be reached or its body cannot be decoded.
const UNREADABLE: &str = "Le serveur est injoignable ou sa réponse est illisible.";

#[derive(Clone, Debug, PartialEq)]
pub enum ApiError {
    /// Session lost (401/403, login redirect, HTML instead of JSON); the browser is being sent to the login page.
    Unauthenticated,
    /// French message, from the server's `{"error": "..."}` body when present.
    Message(String),
    /// 404 with the server's `{"error": "..."}` body (e.g. unknown host); a 404
    /// from a proxy (no JSON `error`) stays a [`ApiError::Message`].
    NotFound(String),
}

impl ApiError {
    pub fn message(&self) -> String {
        match self {
            ApiError::Unauthenticated => {
                "Votre session a expiré. Redirection vers la connexion…".into()
            }
            ApiError::Message(m) | ApiError::NotFound(m) => m.clone(),
        }
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    Ok,
    Unauthenticated,
    Failed,
}

/// The content type [`classify`] checks: always for JSON requests; for the
/// others (DELETE, answered 204 without a body) only when the answer has
/// one, so a login page served in place of the 204 is caught.
pub fn checked_type(want_json: bool, ct: &str) -> Option<&str> {
    (want_json || !ct.is_empty()).then_some(ct)
}

/// Pure response classification. `content_type` is `None` when the body type is irrelevant.
pub fn classify(
    status: u16,
    redirected: bool,
    final_url: &str,
    content_type: Option<&str>,
) -> Class {
    if status == 401 || status == 403 || (redirected && final_url.contains("/accounts/login")) {
        return Class::Unauthenticated;
    }
    if (200..300).contains(&status) {
        if let Some(ct) = content_type
            && !ct.to_ascii_lowercase().contains("json")
        {
            return Class::Unauthenticated;
        }
        return Class::Ok;
    }
    Class::Failed
}

/// Sends the browser to the login page, coming back to the current view afterwards.
fn go_login() {
    let Some(w) = web_sys::window() else { return };
    let loc = w.location();
    let here = format!(
        "{}{}",
        loc.pathname().unwrap_or_default(),
        loc.search().unwrap_or_default()
    );
    let next: String = js_sys::encode_uri_component(&here).into();
    let _ = loc.set_href(&format!("/accounts/login/?next={next}"));
}

pub fn now() -> chrono::DateTime<chrono::Utc> {
    chrono::Utc::now()
}

fn net_err(_: gloo_net::Error) -> ApiError {
    ApiError::Message(UNREADABLE.into())
}

/// Extracts the `error` text of a failed response.
pub fn error_message(status: u16, body: &str) -> String {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v.get("error").and_then(|e| e.as_str().map(str::to_owned)))
        .unwrap_or_else(|| format!("Erreur du serveur (code {status})."))
}

/// Pure classification of a failed (non-2xx, non-auth) response.
pub fn failure(status: u16, body: &str) -> ApiError {
    let json_error = serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v.get("error").and_then(|e| e.as_str().map(str::to_owned)));
    match (status, json_error) {
        (404, Some(m)) => ApiError::NotFound(m),
        _ => ApiError::Message(error_message(status, body)),
    }
}

async fn check(resp: &Response, want_json: bool) -> Result<(), ApiError> {
    let ct = resp.headers().get("content-type").unwrap_or_default();
    match classify(
        resp.status(),
        resp.redirected(),
        &resp.url(),
        checked_type(want_json, &ct),
    ) {
        Class::Ok => Ok(()),
        Class::Unauthenticated => {
            go_login();
            Err(ApiError::Unauthenticated)
        }
        Class::Failed => {
            let body = resp.text().await.unwrap_or_default();
            Err(failure(resp.status(), &body))
        }
    }
}

async fn fetch_text(url: &str) -> Result<String, ApiError> {
    let resp = Request::get(url).send().await.map_err(net_err)?;
    check(&resp, true).await?;
    resp.text().await.map_err(net_err)
}

/// Decoding is the only generic part, so each endpoint type adds little code.
pub fn parse<T: DeserializeOwned>(text: &str) -> Result<T, ApiError> {
    serde_json::from_str(text).map_err(|_| ApiError::Message(UNREADABLE.into()))
}

async fn fetch<T: DeserializeOwned>(url: &str) -> Result<T, ApiError> {
    parse(&fetch_text(url).await?)
}

/// Like [`get`], but returns the body for [`parse`].
pub async fn get_text(path: &str, st: &ViewState) -> Result<String, ApiError> {
    let sep = if path.contains('?') { '&' } else { '?' };
    fetch_text(&format!("{BASE}{path}{sep}{}", st.api_query(now()))).await
}

/// GET `path` (e.g. `/graph`) with the view's dataset, window and filters appended.
pub async fn get<T: DeserializeOwned>(path: &str, st: &ViewState) -> Result<T, ApiError> {
    let sep = if path.contains('?') { '&' } else { '?' };
    fetch(&format!("{BASE}{path}{sep}{}", st.api_query(now()))).await
}

/// GET `path` as is (no view state), e.g. `/datasets`.
pub async fn get_plain<T: DeserializeOwned>(path: &str) -> Result<T, ApiError> {
    fetch(&format!("{BASE}{path}")).await
}

/// DELETE `path`; the response body is ignored.
pub async fn delete(path: &str) -> Result<(), ApiError> {
    let resp = Request::delete(&format!("{BASE}{path}"))
        .send()
        .await
        .map_err(net_err)?;
    check(&resp, false).await
}

/// Content type of every write: the server refuses writes without it (415),
/// which keeps cross-site forms out (CSRF, rulings R27).
pub const JSON_TYPE: &str = "application/json";

/// One write (`PATCH`, `POST`, `PUT`, `DELETE`) with `Content-Type:
/// application/json` always set, even without a body; same session-loss
/// and error handling as the reads. Returns the JSON answer's text.
async fn write(method: Method, path: &str, body: Option<String>) -> Result<String, ApiError> {
    let req = RequestBuilder::new(&format!("{BASE}{path}"))
        .method(method)
        .header("Content-Type", JSON_TYPE);
    let req = match body {
        Some(b) => req.body(b),
        None => req.build(),
    }
    .map_err(net_err)?;
    let resp = req.send().await.map_err(net_err)?;
    check(&resp, true).await?;
    resp.text().await.map_err(net_err)
}

fn json_body<B: serde::Serialize>(body: &B) -> Option<String> {
    serde_json::to_string(body).ok()
}

/// `PATCH path` with a JSON body.
pub async fn patch_json<B: serde::Serialize, T: DeserializeOwned>(
    path: &str,
    body: &B,
) -> Result<T, ApiError> {
    parse(&write(Method::PATCH, path, json_body(body)).await?)
}

/// `POST path`; `None` sends no body (the content type is still set).
pub async fn post_json<B: serde::Serialize, T: DeserializeOwned>(
    path: &str,
    body: Option<&B>,
) -> Result<T, ApiError> {
    parse(&write(Method::POST, path, body.and_then(json_body)).await?)
}

/// `PUT path` with a JSON body.
pub async fn put_json<B: serde::Serialize, T: DeserializeOwned>(
    path: &str,
    body: &B,
) -> Result<T, ApiError> {
    parse(&write(Method::PUT, path, json_body(body)).await?)
}

/// `DELETE path` sending the JSON content type (e.g. `/settings`) and
/// reading the JSON answer.
pub async fn delete_json<T: DeserializeOwned>(path: &str) -> Result<T, ApiError> {
    parse(&write(Method::DELETE, path, None).await?)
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

    #[test]
    fn classify_detects_auth_loss() {
        let json = Some("application/json");
        assert_eq!(classify(200, false, "/netmap/api/graph", json), Class::Ok);
        assert_eq!(
            classify(200, false, "", Some("application/json; charset=utf-8")),
            Class::Ok
        );
        assert_eq!(classify(401, false, "", json), Class::Unauthenticated);
        assert_eq!(classify(403, false, "", None), Class::Unauthenticated);
        assert_eq!(
            classify(200, true, "https://h/accounts/login/?next=/netmap/", json),
            Class::Unauthenticated
        );
        assert_eq!(
            classify(200, false, "", Some("text/html")),
            Class::Unauthenticated
        );
        assert_eq!(classify(204, false, "", None), Class::Ok);
        assert_eq!(classify(404, false, "", json), Class::Failed);
        assert_eq!(classify(500, false, "", Some("text/html")), Class::Failed);
        assert_eq!(
            classify(200, true, "https://h/netmap/api/x", json),
            Class::Ok
        );
    }

    #[test]
    fn a_delete_answered_by_the_login_page_is_auth_loss() {
        // nginx turns a logged-out DELETE into a GET of the login page:
        // 200 text/html, never a success (review M1).
        let html = checked_type(false, "text/html; charset=utf-8");
        assert_eq!(classify(200, false, "", html), Class::Unauthenticated);
        assert_eq!(classify(204, false, "", checked_type(false, "")), Class::Ok);
        assert_eq!(checked_type(true, ""), Some(""));
        assert_eq!(
            classify(200, false, "", checked_type(true, "")),
            Class::Unauthenticated
        );
    }

    #[test]
    fn failure_tells_unknown_host_from_other_errors() {
        assert_eq!(
            failure(404, r#"{"error":"Hôte inconnu"}"#),
            ApiError::NotFound("Hôte inconnu".into())
        );
        // A proxy's HTML 404 or a JSON body without `error` is not "unknown host".
        assert_eq!(
            failure(404, "<html>nginx</html>"),
            ApiError::Message("Erreur du serveur (code 404).".into())
        );
        assert_eq!(
            failure(404, r#"{"detail":"x"}"#),
            ApiError::Message("Erreur du serveur (code 404).".into())
        );
        assert_eq!(
            failure(500, r#"{"error":"Base indisponible"}"#),
            ApiError::Message("Base indisponible".into())
        );
        assert_eq!(
            failure(400, r#"{"error":"Période invalide"}"#),
            ApiError::Message("Période invalide".into())
        );
    }
}
