//! Reader pool: a few DuckDB connections cloned from the store's
//! (`Connection::try_clone`), handed out behind a semaphore. Queries run on
//! the blocking pool, never under the collector's store lock.
//!
//! **Panics.** A query closure runs inside `catch_unwind`: a panic is logged
//! and answered as a 500. The connection it used is dropped (any open
//! transaction rolls back as the panic unwinds) and replaced by a fresh
//! clone, so the next request never sees a half-used connection. No lock is
//! held while the closure runs, so nothing can be poisoned.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use anyhow::Result;
use duckdb::Connection;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tracing::error;

use super::error::ApiError;
use crate::query::QResult;
use crate::store::Store;

/// Connections in the pool (Task 9: 4).
pub const POOL_SIZE: usize = 4;

pub struct ReaderPool {
    /// Source of replacement connections.
    seed: Mutex<Connection>,
    idle: Mutex<Vec<Connection>>,
    permits: Arc<Semaphore>,
    data_dir: PathBuf,
}

/// The query closure panicked (already logged).
#[derive(Debug)]
pub struct Panicked;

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
            data_dir: store.data_dir().to_path_buf(),
        })
    }

    /// Free connections right now (tests, diagnostics).
    pub fn available(&self) -> usize {
        self.permits.available_permits()
    }

    /// Waits for a free connection.
    pub async fn permit(&self) -> OwnedSemaphorePermit {
        self.permits
            .clone()
            .acquire_owned()
            .await
            .expect("the reader semaphore is never closed")
    }

    /// Runs `f` on a pooled connection on the blocking pool; query errors
    /// map to API errors (internal ones logged), a panic to a 500.
    pub async fn run<T, F>(self: &Arc<Self>, f: F) -> Result<T, ApiError>
    where
        T: Send + 'static,
        F: FnOnce(&Connection, &Path) -> QResult<T> + Send + 'static,
    {
        let permit = self.permit().await;
        let pool = self.clone();
        match tokio::task::spawn_blocking(move || pool.run_blocking(permit, f)).await {
            Ok(Ok(r)) => r.map_err(ApiError::from),
            Ok(Err(Panicked)) => Err(ApiError::Internal),
            Err(e) => Err(ApiError::internal(&anyhow::Error::from(e))),
        }
    }

    /// Runs `f` on a pooled connection on the current (blocking) thread,
    /// holding `permit` until it returns.
    pub fn run_blocking<T>(
        &self,
        permit: OwnedSemaphorePermit,
        f: impl FnOnce(&Connection, &Path) -> QResult<T>,
    ) -> Result<QResult<T>, Panicked> {
        let conn = match self.take() {
            Ok(c) => c,
            Err(e) => return Ok(Err(e.into())),
        };
        let out = catch_unwind(AssertUnwindSafe(|| f(&conn, &self.data_dir)));
        match out {
            Ok(r) => {
                lock(&self.idle).push(conn);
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

/// These mutexes only guard a `Vec` push/pop and a `try_clone`, which cannot
/// leave them inconsistent: a poisoned guard is recovered.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| {
        m.clear_poison();
        e.into_inner()
    })
}
