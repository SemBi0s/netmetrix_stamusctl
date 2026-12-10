//! Streaming CSV export of a host's flows (`/hosts/{ip}/flows?format=csv`).
//!
//! A blocking producer runs [`host_flows_csv`] on a pooled reader connection
//! (no store lock) and writes through a `BufWriter` into a bounded channel;
//! the response body streams the channel. The answer is decided by the
//! producer's first message: CSV bytes start a `text/csv` download, while a
//! raw-retention notice (`{"retained_days": n}`, 200), an unknown host (404)
//! or an error (400 / 500) are answered as JSON, since nothing has been
//! written yet. A client disconnect closes the channel: the producer's next
//! write fails and the export stops.

use std::io::{self, BufWriter, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::Json;
use axum::body::{Body, Bytes};
use axum::http::StatusCode;
use axum::http::header::{CONTENT_DISPOSITION, CONTENT_TYPE};
use axum::response::{IntoResponse, Response};
use netmap_types::RawNotice;
use tokio::sync::mpsc;
use tracing::{debug, error};

use super::AppState;
use super::error::ApiError;
use super::handlers::{host_known, unknown_host};
use super::pool::Panicked;
use crate::net::ip_text;
use crate::query::Params;
use crate::query::host::{FlowFilter, host_flows_csv};

/// Channel depth, in chunks of up to [`CHUNK`] bytes.
const DEPTH: usize = 8;
/// `BufWriter` capacity: the size of most streamed chunks.
pub const CHUNK: usize = 64 * 1024;

pub const CSV_CONTENT_TYPE: &str = "text/csv; charset=utf-8";

enum Msg {
    Chunk(Bytes),
    /// Last message: the notice, `None` when the CSV was written in full,
    /// or the error.
    Done(Result<Option<RawNotice>, ApiError>),
}

/// `netmap-<ip>-flux.csv`, the IP in canonical text, IPv6 `:` as `-`.
pub fn file_name(ip: u128) -> String {
    format!("netmap-{}-flux.csv", ip_text(ip).replace(':', "-"))
}

struct ChanWriter {
    tx: mpsc::Sender<Msg>,
    closed: Arc<AtomicBool>,
}

impl Write for ChanWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self
            .tx
            .blocking_send(Msg::Chunk(Bytes::copy_from_slice(buf)))
            .is_err()
        {
            self.closed.store(true, Ordering::Relaxed);
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "client disconnected",
            ));
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub async fn export(state: &AppState, p: Params, ip: u128, f: FlowFilter) -> Response {
    let (tx, mut rx) = mpsc::channel::<Msg>(DEPTH);
    let pool = state.reader_pool.clone();
    let permit = pool.permit().await;
    tokio::task::spawn_blocking(move || {
        let closed = Arc::new(AtomicBool::new(false));
        let writer = ChanWriter {
            tx: tx.clone(),
            closed: closed.clone(),
        };
        let r = pool.run_blocking(permit, move |c, d| {
            if !host_known(c, &p, ip)? {
                return Ok(None);
            }
            let mut out = BufWriter::with_capacity(CHUNK, writer);
            let notice = host_flows_csv(c, d, &p, ip, &f, &mut out)?;
            Ok(Some(notice))
        });
        let done = match r {
            Ok(Ok(Some(notice))) => Ok(notice),
            Ok(Ok(None)) => Err(unknown_host(ip)),
            Ok(Err(_)) if closed.load(Ordering::Relaxed) => {
                debug!("CSV export stopped: the client went away");
                return;
            }
            Ok(Err(e)) => Err(ApiError::from(e)),
            Err(Panicked) => Err(ApiError::Internal),
        };
        let _ = tx.blocking_send(Msg::Done(done));
    });

    let first = match rx.recv().await {
        Some(Msg::Chunk(b)) => b,
        Some(Msg::Done(Ok(Some(notice)))) => return Json(notice).into_response(),
        Some(Msg::Done(Ok(None))) => Bytes::new(),
        Some(Msg::Done(Err(e))) => return e.into_response(),
        None => {
            error!("CSV export ended without an answer");
            return ApiError::Internal.into_response();
        }
    };
    let stream = futures_util::stream::unfold((Some(first), rx), |(pending, mut rx)| async move {
        if let Some(b) = pending {
            return Some((Ok::<Bytes, io::Error>(b), (None, rx)));
        }
        match rx.recv().await {
            Some(Msg::Chunk(b)) => Some((Ok(b), (None, rx))),
            Some(Msg::Done(Err(_))) => {
                Some((Err(io::Error::other("export CSV interrompu")), (None, rx)))
            }
            Some(Msg::Done(Ok(_))) | None => None,
        }
    });
    (
        StatusCode::OK,
        [
            (CONTENT_TYPE, CSV_CONTENT_TYPE.to_owned()),
            (
                CONTENT_DISPOSITION,
                format!("attachment; filename=\"{}\"", file_name(ip)),
            ),
        ],
        Body::from_stream(stream),
    )
        .into_response()
}
