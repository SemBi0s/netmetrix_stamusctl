//! Reader pool: a few DuckDB connections cloned from the store's
//! (`Connection::try_clone`), handed out behind a semaphore. Queries run on
//! the blocking pool, never under the collector's store lock.
//!
//! **Panics.** A query closure runs inside `catch_unwind`: a panic is logged
//! and answered as a 500. The connection it used is dropped (any open
//! transaction rolls back as the panic unwinds) and replaced by a fresh
//! clone, so the next request never sees a half-used connection. No lock is
//! held while the closure runs, so nothing can be poisoned.
//!
//! **Abandoned queries.** A caller that goes away (API timeout, client
//! disconnect, export deadline) fires its [`Cancel`], which interrupts the
//! DuckDB query through the connection's interrupt handle. The handle is
//! only reachable while the closure runs (the "running" slot is cleared,
//! under its lock, before the connection is given back), so a late cancel
//! can never interrupt the next user's query; and a connection whose run
//! was cancelled is dropped and replaced rather than reused.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use anyhow::Result;
use duckdb::{Connection, InterruptHandle};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tracing::error;

use super::error::{ApiError, BUSY_MESSAGE};
use crate::query::{QResult, QueryError};
use crate::store::{ColdMissing, Store, ThawCache, ThawGuard, with_cold_pins};

/// Connections in the pool (Task 9: 4).
pub const POOL_SIZE: usize = 4;

/// Requests that may wait for a connection at once; the next ones get a 503
/// right away instead of piling up.
pub const MAX_WAITING: usize = 64;

/// Runs of one query closure at most: the first, then one per round of
/// cold files unpacked ([`ReaderPool::run_blocking`]).
pub const MAX_COLD_ROUNDS: usize = 10;

/// Period at which a cancelled run is interrupted again until it ends.
pub const REINTERRUPT_EVERY: std::time::Duration = std::time::Duration::from_millis(50);

pub struct ReaderPool {
    /// Source of replacement connections.
    seed: Mutex<Connection>,
    idle: Mutex<Vec<Connection>>,
    permits: Arc<Semaphore>,
    /// Places in the queue for a permit ([`MAX_WAITING`]).
    queue: Semaphore,
    data_dir: PathBuf,
    /// The store's thaw cache (cold files unpacked for queries).
    thaw: Arc<ThawCache>,
}

/// The query closure panicked (already logged).
#[derive(Debug)]
pub struct Panicked;

/// Cancels one pooled run: interrupts its query if it is running, and
/// keeps it from starting otherwise. Cheap to clone.
#[derive(Clone, Default)]
pub struct Cancel(Arc<CancelInner>);

#[derive(Default)]
struct CancelInner {
    cancelled: AtomicBool,
    /// The running connection's interrupt handle; `None` when not running.
    running: Mutex<Option<Arc<InterruptHandle>>>,
}

impl Cancel {
    pub fn new() -> Cancel {
        Cancel::default()
    }

    /// Interrupts the running query, then again every
    /// [`REINTERRUPT_EVERY`] until the run ends: a cancel that lands
    /// between the publication of the handle and the start of a statement
    /// (DuckDB may clear the flag when a statement starts), or between two
    /// statements of one closure, is not lost.
    pub fn cancel(&self) {
        // Only the first cancel starts the retry loop; later ones (the
        // export's deadline timer, then its body drop) interrupt once.
        let again = self.0.cancelled.swap(true, Ordering::SeqCst);
        if !self.interrupt_running() || again {
            return;
        }
        let me = self.clone();
        let again = async move {
            loop {
                tokio::time::sleep(REINTERRUPT_EVERY).await;
                if !me.interrupt_running() {
                    break;
                }
            }
        };
        match tokio::runtime::Handle::try_current() {
            Ok(rt) => {
                rt.spawn(again);
            }
            // Outside a runtime (not the case in the server): one shot.
            Err(_) => drop(again),
        }
    }

    /// Interrupts the running query, if any; returns whether one runs.
    /// Under the lock: the run cannot clear its slot (and hand the
    /// connection to someone else) in between.
    fn interrupt_running(&self) -> bool {
        match lock(&self.0.running).as_ref() {
            Some(h) => {
                h.interrupt();
                true
            }
            None => false,
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.cancelled.load(Ordering::SeqCst)
    }

    /// A guard that cancels on drop unless [`CancelOnDrop::disarm`]ed.
    pub fn on_drop(&self) -> CancelOnDrop {
        CancelOnDrop(Some(self.clone()))
    }
}

/// Fires its [`Cancel`] when dropped (the caller went away).
pub struct CancelOnDrop(Option<Cancel>);

impl CancelOnDrop {
    pub fn disarm(mut self) {
        self.0 = None;
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if let Some(c) = self.0.take() {
            c.cancel();
        }
    }
}

impl ReaderPool {
    pub fn new(store: &Store, size: usize) -> Result<ReaderPool> {
        let size = size.max(1);
        let seed = store.reader()?;
        let idle = (0..size)
            .map(|_| Ok(seed.try_clone()?))
            .collect::<Result<Vec<_>>>()?;
        Ok(ReaderPool {
            seed: Mutex::new(seed),
            idle: Mutex::new(idle),
            permits: Arc::new(Semaphore::new(size)),
            queue: Semaphore::new(MAX_WAITING),
            data_dir: store.data_dir().to_path_buf(),
            thaw: store.thaw_cache(),
        })
    }

    /// Free connections right now (tests, diagnostics).
    pub fn available(&self) -> usize {
        self.permits.available_permits()
    }

    /// Requests waiting in the bounded queue right now (tests, diagnostics).
    pub fn waiting(&self) -> usize {
        MAX_WAITING - self.queue.available_permits()
    }

    /// A free connection, waiting for one if the queue has room (503 if not).
    async fn queued_permit(&self) -> Result<OwnedSemaphorePermit, ApiError> {
        if let Ok(p) = self.permits.clone().try_acquire_owned() {
            return Ok(p);
        }
        // Given back when served, or when the caller goes away.
        let Ok(_place) = self.queue.try_acquire() else {
            return Err(ApiError::Unavailable(BUSY_MESSAGE.into()));
        };
        Ok(self.permit().await)
    }

    /// Waits for a free connection, outside the bounded queue (the CSV
    /// exports, bounded by their own slots).
    pub async fn permit(&self) -> OwnedSemaphorePermit {
        self.permits
            .clone()
            .acquire_owned()
            .await
            .expect("the reader semaphore is never closed")
    }

    /// Runs `f` on a pooled connection on the blocking pool; query errors
    /// map to API errors (internal ones logged), a panic to a 500. `f` may
    /// run more than once (see [`ReaderPool::run_blocking`]).
    pub async fn run<T, F>(self: &Arc<Self>, f: F) -> Result<T, ApiError>
    where
        T: Send + 'static,
        F: Fn(&Connection, &Path) -> QResult<T> + Send + 'static,
    {
        let permit = self.queued_permit().await?;
        let pool = self.clone();
        let cancel = Cancel::new();
        // Dropped with this future (API timeout, client gone): interrupts.
        let guard = cancel.on_drop();
        let r = tokio::task::spawn_blocking(move || pool.run_blocking(permit, &cancel, f)).await;
        guard.disarm();
        match r {
            Ok(Ok(r)) => r.map_err(ApiError::from),
            Ok(Err(Panicked)) => Err(ApiError::Internal),
            Err(e) => Err(ApiError::internal(&anyhow::Error::from(e))),
        }
    }

    /// Runs `f` on a pooled connection on the current (blocking) thread,
    /// holding `permit` until it returns; `cancel` interrupts it.
    ///
    /// **Cold days.** When `f` fails with [`ColdMissing`] (its range reads
    /// packed days whose copies are not pinned), the listed files are
    /// unpacked and pinned, with no transaction open, and `f` runs again; at
    /// most [`MAX_COLD_ROUNDS`] runs. A day packed between two runs is simply
    /// listed by the next one. The pins are released when this returns.
    pub fn run_blocking<T>(
        &self,
        permit: OwnedSemaphorePermit,
        cancel: &Cancel,
        f: impl Fn(&Connection, &Path) -> QResult<T>,
    ) -> Result<QResult<T>, Panicked> {
        if cancel.is_cancelled() {
            return Ok(Err(
                anyhow::anyhow!("query cancelled before it started").into()
            ));
        }
        let conn = match self.take() {
            Ok(c) => c,
            Err(e) => return Ok(Err(e.into())),
        };
        // Unpinned when this returns (after the last run). `held`: the cold
        // files they pin, the only ones `scan_sql` resolves for `f`.
        let mut pins: Vec<ThawGuard> = Vec::new();
        let mut held: Vec<String> = Vec::new();
        let mut round = 1;
        loop {
            *lock(&cancel.0.running) = Some(conn.interrupt_handle());
            // A cancel that came before the handle was published did not
            // see it: do not start at all. A later one finds the handle.
            if cancel.is_cancelled() {
                *lock(&cancel.0.running) = None;
                // It may have been interrupted meanwhile: never reuse it.
                drop(conn);
                drop(permit);
                return Ok(Err(
                    anyhow::anyhow!("query cancelled before it started").into()
                ));
            }
            let out = with_cold_pins(&held, || {
                catch_unwind(AssertUnwindSafe(|| f(&conn, &self.data_dir)))
            });
            // Not interruptible any more from here on.
            *lock(&cancel.0.running) = None;
            let out = match out {
                Ok(Err(QueryError::Internal(e)))
                    if round < MAX_COLD_ROUNDS && e.downcast_ref::<ColdMissing>().is_some() =>
                {
                    let files = &e.downcast_ref::<ColdMissing>().expect("checked").files;
                    match pin_each(files, cancel, |f| self.thaw.pin(std::slice::from_ref(f))) {
                        Ok(g) => {
                            pins.extend(g);
                            held.extend(files.iter().cloned());
                            round += 1;
                            // Checked at the top of the next round.
                            continue;
                        }
                        Err(e) => Ok(Err(e)),
                    }
                }
                out => out,
            };
            return match out {
                Ok(r) => {
                    if cancel.is_cancelled() {
                        // Its interrupt state is unknown: never reuse it.
                        drop(conn);
                    } else {
                        lock(&self.idle).push(conn);
                    }
                    drop(permit);
                    Ok(r)
                }
                Err(payload) => {
                    let msg = payload
                        .downcast_ref::<&str>()
                        .map(|s| s.to_string())
                        .or_else(|| payload.downcast_ref::<String>().cloned())
                        .unwrap_or_else(|| "panic".into());
                    error!(panic = %msg, "API query panicked; its connection is replaced");
                    drop(conn);
                    drop(permit);
                    Err(Panicked)
                }
            };
        }
    }

    /// An idle connection, or a fresh clone (after a panic dropped one).
    fn take(&self) -> Result<Connection> {
        if let Some(c) = lock(&self.idle).pop() {
            return Ok(c);
        }
        Ok(lock(&self.seed).try_clone()?)
    }
}

/// Unpacks and pins the cold `files` with `pin`, one after another (the
/// cache unpacks one file at a time anyway), checking `cancel` before each:
/// a query given up stops unpacking. An unpack error is a
/// [`QueryError::Unpack`] naming the day.
fn pin_each(
    files: &[String],
    cancel: &Cancel,
    mut pin: impl FnMut(&String) -> Result<ThawGuard>,
) -> QResult<Vec<ThawGuard>> {
    let mut pins = Vec::with_capacity(files.len());
    for f in files {
        if cancel.is_cancelled() {
            return Err(anyhow::anyhow!("query cancelled while unpacking archived days").into());
        }
        let g = pin(f).map_err(|cause| match archived_day(f) {
            Some((table, day)) => QueryError::Unpack { day, table, cause },
            None => QueryError::Internal(cause.context(format!("unpacking {f}"))),
        })?;
        pins.push(g);
    }
    Ok(pins)
}

/// `cold/<table>/dataset=<d>/day=<D>/…` → `(table, D)`.
fn archived_day(cold_rel: &str) -> Option<(String, String)> {
    let mut parts = cold_rel.split('/');
    if parts.next() != Some("cold") {
        return None;
    }
    let table = parts.next()?;
    let day = cold_rel.split('/').find_map(|p| p.strip_prefix("day="))?;
    Some((table.to_owned(), day.to_owned()))
}

/// These mutexes only guard a `Vec` push/pop and a `try_clone`, which cannot
/// leave them inconsistent: a poisoned guard is recovered.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| {
        m.clear_poison();
        e.into_inner()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    const A: &str = "cold/flows/dataset=live/day=2026-11-30/cold-1.parquet.zst";
    const B: &str = "cold/dns/dataset=live/day=2026-12-01/cold-2.parquet.zst";

    #[test]
    fn a_cancel_stops_unpacking_between_files() {
        let cancel = Cancel::new();
        let done = RefCell::new(Vec::new());
        let r = pin_each(&[A.to_string(), B.to_string()], &cancel, |f| {
            done.borrow_mut().push(f.clone());
            // The caller goes away while the first file unpacks.
            cancel.cancel();
            Ok(guard())
        });
        assert!(matches!(r, Err(QueryError::Internal(_))));
        assert_eq!(*done.borrow(), [A.to_string()], "second file unpacked");
    }

    #[test]
    fn an_unpack_error_names_the_day() {
        let r = pin_each(&[B.to_string()], &Cancel::new(), |_| {
            Err(anyhow::anyhow!("opening /data/x: No space left on device"))
        });
        let Err(e @ QueryError::Unpack { .. }) = r else {
            panic!("not an unpack error");
        };
        assert_eq!(
            e.to_string(),
            "impossible de décompresser le jour archivé 2026-12-01 (dns) : \
             opening /data/x: No space left on device"
        );
        assert_eq!(archived_day("thaw/x/day=2026-12-01/a"), None);
    }

    /// A guard pinning nothing.
    fn guard() -> ThawGuard {
        let dir = std::env::temp_dir().join("netmap-pool-test-no-such-dir");
        ThawCache::for_dir(&dir).pin(&[]).unwrap()
    }
}
