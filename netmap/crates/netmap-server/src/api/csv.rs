//! Streaming CSV export of a host's flows (`/hosts/{ip}/flows?format=csv`).
//!
//! - **Bounds** ([`Limits`](super::Limits)): an export first takes one of
//!   the export slots (2), *then* a pooled connection, so exports can never
//!   hold the whole reader pool; with no free slot the answer is an
//!   immediate 503. The producer gives up when the client takes no chunk for
//!   `export_chunk_timeout` (30 s) or after `export_deadline` (10 min) in
//!   all, which frees its slot and connection.
//! - **Streaming:** a blocking producer runs [`host_flows_csv`] on its
//!   pooled reader connection (no store lock) and writes through a
//!   `BufWriter` into a bounded channel; the body streams the channel.
//! - **Answer:** decided by the producer's first message. CSV bytes start a
//!   `text/csv` download; a raw-retention notice (`{"retained_days": n}`,
//!   200), an unknown host (404) or an error (400 / 500) are answered as
//!   JSON, since nothing has been written yet. An export cut short later
//!   (stalled client, deadline, error) aborts the body, so the client never
//!   mistakes it for a complete file.
//! - **Disconnect:** dropping the body (or the handler, before the first
//!   chunk) closes the channel and interrupts the query; the producer stops.
//! - **Deadline:** a timer interrupts the query at `export_deadline` even
//!   when it has not written anything yet.

use std::cell::RefCell;
use std::io::{self, BufWriter, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant};

use axum::Json;
use axum::body::{Body, Bytes};
use axum::http::StatusCode;
use axum::http::header::{CONTENT_DISPOSITION, CONTENT_TYPE};
use axum::response::{IntoResponse, Response};
use netmap_types::RawNotice;
use tokio::runtime::Handle;
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::SendTimeoutError;
use tracing::{debug, error, warn};

use super::AppState;
use super::error::{ApiError, EXPORTS_BUSY_MESSAGE};
use super::handlers::{host_known, unknown_host};
use super::pool::{Cancel, Panicked};
use crate::net::ip_text;
use crate::query::Params;
use crate::query::host::{FlowFilter, host_flows_csv};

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

const OPEN: u8 = 0;
const CLIENT_GONE: u8 = 1;
const STALLED: u8 = 2;
const DEADLINE: u8 = 3;

/// Sends each write as one chunk, waiting at most the chunk timeout (and
/// never past the deadline) for room in the channel.
struct ChanWriter {
    tx: mpsc::Sender<Msg>,
    rt: Handle,
    chunk_timeout: Duration,
    deadline: Instant,
    state: Arc<AtomicU8>,
}

impl ChanWriter {
    fn fail(&self, why: u8) -> io::Error {
        self.state.store(why, Ordering::Relaxed);
        io::Error::new(io::ErrorKind::BrokenPipe, "CSV export stopped")
    }
}

impl Write for ChanWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(self.fail(DEADLINE));
        }
        let (wait, on_timeout) = if left < self.chunk_timeout {
            (left, DEADLINE)
        } else {
            (self.chunk_timeout, STALLED)
        };
        let msg = Msg::Chunk(Bytes::copy_from_slice(buf));
        // A blocking-pool thread may block on the runtime.
        match self.rt.block_on(self.tx.send_timeout(msg, wait)) {
            Ok(()) => Ok(buf.len()),
            Err(SendTimeoutError::Closed(_)) => Err(self.fail(CLIENT_GONE)),
            Err(SendTimeoutError::Timeout(_)) => Err(self.fail(on_timeout)),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub async fn export(state: &AppState, p: Params, ip: u128, f: FlowFilter) -> Response {
    let limits = state.limits;
    let Ok(slot) = state.exports.clone().try_acquire_owned() else {
        return ApiError::Unavailable(EXPORTS_BUSY_MESSAGE.into()).into_response();
    };
    let started = Instant::now();
    let deadline = started + limits.export_deadline;
    let pool = state.reader_pool.clone();
    let Ok(permit) = tokio::time::timeout(limits.request_timeout, pool.permit()).await else {
        return ApiError::Timeout.into_response();
    };
    let (tx, mut rx) = mpsc::channel::<Msg>(limits.export_depth.max(1));
    let rt = Handle::current();
    let cancel = Cancel::new();
    // Interrupts the query when the handler or, later, the body is dropped.
    let guard = cancel.on_drop();
    // Interrupts it at the deadline, written anything yet or not.
    let timer = {
        let cancel = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep_until(deadline.into()).await;
            cancel.cancel();
        })
    };
    let producer_cancel = cancel.clone();
    tokio::task::spawn_blocking(move || {
        let _slot = slot;
        let rt_done = rt.clone();
        let why = Arc::new(AtomicU8::new(OPEN));
        // Borrowed per run: a run that needs cold days unpacked fails
        // before writing anything and runs again (`run_blocking`).
        let writer = RefCell::new(ChanWriter {
            tx: tx.clone(),
            rt,
            chunk_timeout: limits.export_chunk_timeout,
            deadline,
            state: why.clone(),
        });
        let chunk = limits.export_chunk.max(1);
        let before = limits.export_before_query;
        let r = pool.run_blocking(permit, &producer_cancel, move |c, d| {
            if let Some(f) = before {
                f(c)?;
            }
            if !host_known(c, &p, ip)? {
                return Ok(None);
            }
            let mut w = writer.borrow_mut();
            let mut out = BufWriter::with_capacity(chunk, &mut *w);
            let notice = host_flows_csv(c, d, &p, ip, &f, &mut out)?;
            Ok(Some(notice))
        });
        timer.abort();
        if why.load(Ordering::Relaxed) == OPEN && producer_cancel.is_cancelled() {
            // Interrupted from outside: deadline or a dropped receiver.
            let late = Instant::now() >= deadline;
            why.store(if late { DEADLINE } else { CLIENT_GONE }, Ordering::Relaxed);
        }
        match why.load(Ordering::Relaxed) {
            CLIENT_GONE => {
                debug!("CSV export stopped: the client went away");
                return;
            }
            STALLED => {
                warn!("CSV export aborted: the client took no data for the chunk timeout");
                return;
            }
            DEADLINE => {
                warn!(
                    secs = started.elapsed().as_secs(),
                    "CSV export aborted: deadline reached"
                );
                return;
            }
            _ => {}
        }
        let done = match r {
            Ok(Ok(Some(notice))) => Ok(notice),
            Ok(Ok(None)) => Err(unknown_host(ip)),
            Ok(Err(e)) => Err(ApiError::from(e)),
            Err(Panicked) => Err(ApiError::Internal),
        };
        // Same bounded wait as a chunk: a slow reader still gets the final
        // message; one that stopped reading loses it (its body ends in error).
        let wait = limits
            .export_chunk_timeout
            .min(deadline.saturating_duration_since(Instant::now()));
        let _ = rt_done.block_on(tx.send_timeout(Msg::Done(done), wait));
    });

    let first = match tokio::time::timeout_at(deadline.into(), rx.recv()).await {
        Err(_) => return ApiError::Timeout.into_response(),
        Ok(Some(Msg::Chunk(b))) => b,
        Ok(Some(Msg::Done(Ok(Some(notice))))) => return Json(notice).into_response(),
        Ok(Some(Msg::Done(Ok(None)))) => Bytes::new(),
        Ok(Some(Msg::Done(Err(e)))) => return e.into_response(),
        Ok(None) => {
            error!("CSV export ended without an answer");
            return ApiError::Internal.into_response();
        }
    };
    // (pending chunk, receiver, finished, cancel-on-drop guard: the body
    // owns it, so a client disconnect interrupts the query)
    let stream = futures_util::stream::unfold(
        (Some(first), rx, false, guard),
        |(pending, mut rx, finished, guard)| async move {
            if finished {
                return None;
            }
            if let Some(b) = pending {
                return Some((Ok::<Bytes, io::Error>(b), (None, rx, false, guard)));
            }
            let interrupted = || io::Error::other("export CSV interrompu");
            match rx.recv().await {
                Some(Msg::Chunk(b)) => Some((Ok(b), (None, rx, false, guard))),
                Some(Msg::Done(Ok(_))) => {
                    guard.disarm();
                    None
                }
                // An error after the first bytes, or a producer that gave
                // up (stalled, deadline) without a final message.
                Some(Msg::Done(Err(_))) | None => {
                    Some((Err(interrupted()), (None, rx, true, guard)))
                }
            }
        },
    );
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
