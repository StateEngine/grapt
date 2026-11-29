//! Reads on independent WAL snapshots, admitted under a bound before they
//! reach Tokio's blocking pool, refused once the gateway closes, and skipped
//! when their caller stopped waiting before they began.
use super::GatewayError;
use crate::read_pool::ReadPool;
use crate::EventStore;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::{oneshot, Semaphore};

#[derive(Debug, Clone)]
pub(super) struct Readers {
    pool: ReadPool,
    permits: Arc<Semaphore>,
    closed: Arc<AtomicBool>,
}

impl Readers {
    pub(super) fn new(pool: ReadPool, admitted: usize) -> Self {
        Self {
            pool,
            permits: Arc::new(Semaphore::new(admitted)),
            closed: Arc::new(AtomicBool::new(false)),
        }
    }

    pub(super) fn pool(&self) -> &ReadPool {
        &self.pool
    }

    /// Refuse every read not yet begun, on every handle.
    pub(super) fn close(&self) {
        self.closed.store(true, Ordering::Release);
    }

    pub(super) async fn read<R, F>(&self, work: F) -> Result<R, GatewayError>
    where
        F: FnOnce(&mut EventStore) -> R + Send + 'static,
        R: Send + 'static,
    {
        if self.closed.load(Ordering::Acquire) {
            return Err(GatewayError::Closed);
        }
        let permit = Arc::clone(&self.permits)
            .try_acquire_owned()
            .map_err(|_| GatewayError::StorageStalled)?;
        let (reply, answer) = oneshot::channel();
        let pool = self.pool.clone();
        let closed = Arc::clone(&self.closed);
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            if reply.is_closed() {
                return;
            }
            if closed.load(Ordering::Acquire) {
                let _ = reply.send(Err(GatewayError::Closed));
                return;
            }
            let read = (|| {
                let mut lease = pool.checkout()?;
                let value = work(lease.store_mut());
                lease.finish()?;
                Ok(value)
            })();
            let _ = reply.send(read);
        });
        // The reply drops unsent only when the work unwound.
        answer.await.map_err(|_| GatewayError::Panicked)?
    }
}
