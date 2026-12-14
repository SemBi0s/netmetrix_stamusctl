//! Static web app under `/netmap/`, embedded from `netmap-web/dist`
//! (`build.rs` writes a placeholder `index.html` when the web is not built).
//!
//! - Precompressed `.br` / `.gz` siblings (made by the Docker build) are sent
//!   when `Accept-Encoding` allows, with `Content-Encoding`; every asset
//!   answer carries `Vary: Accept-Encoding`.
//! - `Cache-Control`: Trunk's content-hashed files (`name-<16 hex>[_bg].ext`)
//!   are `public, max-age=31536000, immutable`; everything else (index.html,
//!   the layout worker JS/wasm and its boot script, copied images) is
//!   `no-cache`, revalidated through a strong `ETag`.
//! - SPA fallback: a path without a static-file extension gets `index.html`
//!   (host pages hold IPv4 dots); a missing `.js`/`.wasm`/`.css`/… is a 404.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::Request;
use axum::http::header::{
    ACCEPT_ENCODING, CACHE_CONTROL, CONTENT_ENCODING, CONTENT_TYPE, ETAG, IF_NONE_MATCH, LOCATION,
    VARY,
};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use sha2::{Digest, Sha256};

pub const BASE: &str = "/netmap/";
pub const IMMUTABLE: &str = "public, max-age=31536000, immutable";
pub const NO_CACHE: &str = "no-cache";

/// One file: its bytes and their SHA-256.
#[derive(Clone)]
pub struct Asset {
    pub data: Cow<'static, [u8]>,
    pub sha256: [u8; 32],
}

/// Where the web assets come from (embedded in the binary; a map in tests).
pub trait AssetSource: Send + Sync + 'static {
    /// `path` is relative to the dist root, e.g. `index.html`.
    fn get(&self, path: &str) -> Option<Asset>;
}

#[derive(rust_embed::Embed)]
#[folder = "../netmap-web/dist"]
struct Dist;

/// The assets embedded at build time.
pub struct Embedded;

impl AssetSource for Embedded {
    fn get(&self, path: &str) -> Option<Asset> {
        let f = Dist::get(path)?;
        Some(Asset {
            sha256: f.metadata.sha256_hash(),
            data: f.data,
        })
    }
}

/// In-memory assets (tests).
#[derive(Default)]
pub struct MemoryAssets(HashMap<String, Asset>);

impl MemoryAssets {
    pub fn with(mut self, path: &str, data: impl Into<Vec<u8>>) -> MemoryAssets {
        let data: Vec<u8> = data.into();
        let sha256 = Sha256::digest(&data).into();
        self.0.insert(
            path.to_owned(),
            Asset {
                data: Cow::Owned(data),
                sha256,
            },
        );
        self
    }
}

impl AssetSource for MemoryAssets {
    fn get(&self, path: &str) -> Option<Asset> {
        self.0.get(path).cloned()
    }
}

/// Fallback handler of the whole router: `/` and `/netmap` redirect to
/// `/netmap/`, `/netmap/...` serves the app, anything else is a 404.
pub async fn serve(assets: Arc<dyn AssetSource>, req: Request) -> Response {
    let path = req.uri().path();
    if path == "/" || path == "/netmap" {
        return (StatusCode::FOUND, [(LOCATION, BASE)]).into_response();
    }
    let Some(rel) = path.strip_prefix(BASE) else {
        return not_found();
    };
    // Whatever the nested API router did not match (`/netmap/api/`,
    // `/netmap/api//x`, …) is an API 404, never the SPA.
    if rel == "api" || rel.starts_with("api/") {
        let mut res = super::ApiError::not_found("ressource d'API inconnue").into_response();
        res.headers_mut()
            .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
        return res;
    }
    if req.method() != Method::GET && req.method() != Method::HEAD {
        return (
            StatusCode::METHOD_NOT_ALLOWED,
            [(axum::http::header::ALLOW, "GET, HEAD")],
        )
            .into_response();
    }
    // Asset names are plain: no traversal, no backslash, no empty segment
    // (the embedded lookup cannot leave dist anyway).
    if rel
        .split('/')
        .any(|s| s == ".." || s == "." || s.contains('\\'))
        || rel.contains("//")
    {
        return not_found();
    }
    let rel = if rel.is_empty() { "index.html" } else { rel };
    let name = if assets.get(rel).is_some() {
        rel
    } else if !is_asset_path(rel) {
        "index.html"
    } else {
        return not_found();
    };
    file_response(&*assets, name, req.headers())
}

/// Extensions of files the web build can emit: a missing one is a 404.
/// Any other path is an app route, even with dots in it (an IPv4 host page
/// `/netmap/hosts/10.0.1.10`, a name).
const ASSET_EXTENSIONS: &[&str] = &[
    "html",
    "js",
    "mjs",
    "wasm",
    "css",
    "map",
    "json",
    "png",
    "svg",
    "ico",
    "jpg",
    "jpeg",
    "webp",
    "gif",
    "woff",
    "woff2",
    "ttf",
    "txt",
    "br",
    "gz",
    "webmanifest",
    "xml",
];

/// Whether `rel` names a static file (its extension is a known asset one).
pub fn is_asset_path(rel: &str) -> bool {
    let last = rel.rsplit('/').next().unwrap_or(rel);
    last.rsplit_once('.')
        .is_some_and(|(_, ext)| ASSET_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()))
}

fn not_found() -> Response {
    (
        StatusCode::NOT_FOUND,
        [(CONTENT_TYPE, "text/plain; charset=utf-8")],
        "Introuvable",
    )
        .into_response()
}

fn file_response(assets: &dyn AssetSource, name: &str, req: &HeaderMap) -> Response {
    let Some(plain) = assets.get(name) else {
        return not_found();
    };
    let accept = req
        .get(ACCEPT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let mut chosen = None;
    for (enc, ext) in [("br", "br"), ("gzip", "gz")] {
        if accepts(accept, enc)
            && let Some(a) = assets.get(&format!("{name}.{ext}"))
        {
            chosen = Some((enc, ext, a));
            break;
        }
    }
    let etag_base = hex(&plain.sha256[..16]);
    let (body, etag, encoding) = match chosen {
        Some((enc, ext, a)) => (a.data, format!("\"{etag_base}-{ext}\""), Some(enc)),
        None => (plain.data, format!("\"{etag_base}\""), None),
    };
    let cache = if is_hashed(name) { IMMUTABLE } else { NO_CACHE };
    let mut headers = HeaderMap::new();
    headers.insert(CACHE_CONTROL, HeaderValue::from_static(cache));
    headers.insert(VARY, HeaderValue::from_static("Accept-Encoding"));
    if let Ok(v) = HeaderValue::from_str(&etag) {
        headers.insert(ETAG, v);
    }
    let matches = req
        .get(IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.split(',').any(|t| t.trim() == etag || t.trim() == "*"));
    if matches {
        return (StatusCode::NOT_MODIFIED, headers).into_response();
    }
    headers.insert(CONTENT_TYPE, HeaderValue::from_static(content_type(name)));
    if let Some(enc) = encoding {
        headers.insert(CONTENT_ENCODING, HeaderValue::from_static(enc));
    }
    let body = match body {
        Cow::Borrowed(b) => Body::from(b),
        Cow::Owned(v) => Body::from(v),
    };
    (StatusCode::OK, headers, body).into_response()
}

/// Whether `Accept-Encoding` lists `enc` (or `*`) with a non-zero quality.
pub fn accepts(header: &str, enc: &str) -> bool {
    header.split(',').any(|item| {
        let mut parts = item.split(';');
        let name = parts.next().unwrap_or("").trim();
        if !(name.eq_ignore_ascii_case(enc) || name == "*") {
            return false;
        }
        parts.all(|p| {
            let p = p.trim();
            match p.strip_prefix("q=").or_else(|| p.strip_prefix("Q=")) {
                Some(q) => q.trim().parse::<f32>().is_ok_and(|q| q > 0.0),
                None => true,
            }
        })
    })
}

/// Trunk's content-hashed names: the stem ends with `-<hex>`, optionally
/// followed by `_bg` (the wasm next to its JS). trunk 0.22.2 writes the
/// wasm/JS hash as `{hash:x}` (1 to 16 hex digits, not zero-padded) and
/// copied/CSS assets as `{hash:0>16x}`.
pub fn is_hashed(name: &str) -> bool {
    let file = name.rsplit('/').next().unwrap_or(name);
    let stem = file.split('.').next().unwrap_or(file);
    let stem = stem.strip_suffix("_bg").unwrap_or(stem);
    let Some((_, hash)) = stem.rsplit_once('-') else {
        return false;
    };
    (1..=16).contains(&hash.len())
        && hash
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

pub fn content_type(name: &str) -> &'static str {
    let ext = name.rsplit_once('.').map_or("", |(_, e)| e);
    match ext.to_ascii_lowercase().as_str() {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "wasm" => "application/wasm",
        "css" => "text/css; charset=utf-8",
        "json" => "application/json",
        "png" => "image/png",
        "svg" => "image/svg+xml",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        "txt" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// `'sha256-<base64>'` of every inline `<script>` (no `src`) of `html`, for
/// the CSP: Trunk's module loader and the theme script of `index.html` run
/// without `'unsafe-inline'`. Recomputed from the embedded page at startup,
/// so a rebuilt web app never needs a server change.
pub fn inline_script_hashes(html: &str) -> Vec<String> {
    use base64::Engine;
    let lower = html.to_ascii_lowercase();
    let mut out = Vec::new();
    let mut pos = 0;
    while let Some(start) = lower[pos..].find("<script").map(|i| pos + i) {
        let Some(open_end) = lower[start..].find('>').map(|i| start + i) else {
            break;
        };
        let tag = &lower[start..open_end];
        let Some(close) = lower[open_end..].find("</script").map(|i| open_end + i) else {
            break;
        };
        if !has_src(tag) {
            // The HTML parser normalises CRLF (and lone CR) to LF before
            // the browser hashes the script text.
            let body = html[open_end + 1..close]
                .replace("\r\n", "\n")
                .replace('\r', "\n");
            let digest = Sha256::digest(body.as_bytes());
            out.push(format!(
                "'sha256-{}'",
                base64::engine::general_purpose::STANDARD.encode(digest)
            ));
        }
        pos = close + "</script".len();
    }
    out
}

fn has_src(tag: &str) -> bool {
    tag.split(|c: char| c.is_ascii_whitespace())
        .any(|a| a == "src" || a.starts_with("src="))
}
