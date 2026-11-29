//! Reads on independent WAL snapshots, admitted under a bound before they
//! reach Tokio's blocking pool. A read whose caller stopped waiting, or that
//! reaches its reader after the gateway began closing, never runs; closing
//! waits for every admitted read, so none runs after `close` returns.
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
    admitted: u32,
    closing: Arc<AtomicBool>,
}

impl Readers {
    pub(super) fn new(
        pool: ReadPool,
        admitted: usize,
        closing: Arc<AtomicBool>,
    ) -> Result<Self, GatewayError> {
        let admitted = u32::try_from(admitted)
            .ok()
            .filter(|admitted| (*admitted as usize) <= Semaphore::MAX_PERMITS)
            .ok_or_else(|| GatewayError::Start("the read bound is too large".into()))?;
        Ok(Self {
            pool,
            permits: Arc::new(Semaphore::new(admitted as usize)),
            admitted,
            closing,
        })
    }

    pub(super) fn pool(&self) -> &ReadPool {
        &self.pool
    }

    /// Wait until every admitted read has finished or been skipped. Call
    /// after the closing flag is raised, so nothing new is admitted.
    pub(super) async fn fence(&self) {
        // The semaphore is never closed, so this only waits.
        let _all = self.permits.acquire_many(self.admitted).await;
    }

    pub(super) async fn read<R, F>(&self, work: F) -> Result<R, GatewayError>
    where
        F: FnOnce(&mut EventStore) -> R + Send + 'static,
        R: Send + 'static,
    {
        if self.closing.load(Ordering::Acquire) {
            return Err(GatewayError::Closed);
        }
        let permit = Arc::clone(&self.permits)
            .try_acquire_owned()
            .map_err(|_| GatewayError::StorageStalled)?;
        let (reply, answer) = oneshot::channel();
        let pool = self.pool.clone();
        let closing = Arc::clone(&self.closing);
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let read = (|| {
                let mut lease = pool.checkout()?;
                // Checked with the reader in hand: the checkout may have
                // waited while the caller left or the gateway began closing.
                if reply.is_closed() {
                    lease.finish()?;
                    return Ok(None);
                }
                if closing.load(Ordering::Acquire) {
                    lease.finish()?;
                    return Err(GatewayError::Closed);
                }
                let value = work(lease.store_mut());
                lease.finish()?;
                Ok(Some(value))
            })();
            match read {
                Ok(None) => {}
                Ok(Some(value)) => {
                    let _ = reply.send(Ok(value));
                }
                Err(error) => {
                    let _ = reply.send(Err(error));
                }
            }
        });
        // The reply drops unsent only when the work unwound.
        answer.await.map_err(|_| GatewayError::Panicked)?
    }
}
