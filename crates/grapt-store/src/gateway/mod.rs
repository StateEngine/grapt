//! The async face of the one writer. A dedicated OS thread owns the writer
//! [`EventStore`]; async callers hand it `Send + 'static` closures through a
//! bounded queue and await the answer, so no SQLite transaction or store
//! borrow ever lives on an async task.
//!
//! Queued units that share a durability run as SAVEPOINTs inside one
//! `BEGIN IMMEDIATE .. COMMIT`. A unit that fails rolls back alone; a commit
//! that fails fails every unit in it. Every answer, and every live notice, is
//! released only after its transaction committed. `wal_autocheckpoint` is off
//! on the writer; a separate thread copies the WAL back with PASSIVE
//! checkpoints so commits never pay for it. Reads use the store's
//! [`crate::read_pool::ReadPool`] on Tokio's blocking pool.
//!
//! Async entrypoints need a Tokio runtime only for `spawn_blocking`; the
//! queue itself has no timer, so a full queue refuses at once.
use crate::notify::CommittedNotices;
use crate::read_pool::{ReadPool, ReadPoolError};
use crate::{EventStore, GovernedTransaction};
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot};

mod checkpoint;
mod writer;

pub use checkpoint::CheckpointStats;
use writer::{Exclusive, Job, Unit};

/// How a write's transaction commits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Durability {
    /// `synchronous=FULL`: the commit survives power loss before it answers.
    /// Effect intents and authority writes require this.
    Full,
    /// `synchronous=NORMAL`: streaming content, block openings and usage only;
    /// the store refuses an intent written here.
    Normal,
}

/// Bounds the gateway admits work under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GatewayConfig {
    /// Writes and exclusive jobs waiting for the writer at once.
    pub queue: usize,
    /// The most units one transaction groups.
    pub group: usize,
}

impl Default for GatewayConfig {
    fn default() -> Self {
        Self {
            queue: 256,
            group: 64,
        }
    }
}

/// Why the gateway did not deliver an answer.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GatewayError {
    /// The writer's queue is full: storage is not keeping up. Nothing was
    /// queued; retry after backing off.
    #[error("storage is stalled: the writer queue is full; nothing was queued")]
    StorageStalled,
    /// Another connection holds the database lock, or every reader is lent
    /// out. Nothing was committed; retry the request.
    #[error("database is busy; nothing was committed")]
    Busy,
    /// The writer has stopped; nothing more will commit through it.
    #[error("the store writer has stopped")]
    Closed,
    /// The work panicked. Its unit was rolled back.
    #[error("the write panicked and was rolled back")]
    Panicked,
    /// SQLite refused the transaction; nothing in it was committed.
    #[error("storage failed; nothing was committed: {0}")]
    Storage(String),
    /// A read could not be served.
    #[error("read failed: {0}")]
    Read(String),
    /// The writer could not be started.
    #[error("store gateway did not start: {0}")]
    Start(String),
}

impl GatewayError {
    pub(crate) fn sqlite(error: &rusqlite::Error) -> Self {
        match error.sqlite_error_code() {
            Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked) => {
                Self::Busy
            }
            _ => Self::Storage(error.to_string()),
        }
    }
}

impl From<ReadPoolError> for GatewayError {
    fn from(error: ReadPoolError) -> Self {
        match error {
            ReadPoolError::Busy => Self::Busy,
            error => Self::Read(error.to_string()),
        }
    }
}

/// A write that did not commit.
#[derive(Debug, thiserror::Error)]
pub enum WriteFailure<E> {
    /// The work returned `Err`; its unit was rolled back.
    #[error("write refused: {0}")]
    Refused(E),
    #[error(transparent)]
    Gateway(GatewayError),
}

/// A committed write: the work's value and the live notices its facts
/// minted, publishable because the commit has happened.
#[derive(Debug)]
pub struct Committed<R> {
    pub value: R,
    pub notices: CommittedNotices,
}

/// Owns the writer and checkpoint threads. Drop or [`Self::close`] stops
/// them after the queued work has run.
#[derive(Debug)]
pub struct StoreGateway {
    handle: GatewayHandle,
    writer: writer::Thread,
}

/// A cheap, cloneable way to submit work to a running [`StoreGateway`].
#[derive(Debug, Clone)]
pub struct GatewayHandle {
    jobs: mpsc::Sender<Job>,
    readers: Option<ReadPool>,
    checkpoints: Arc<checkpoint::State>,
}

impl StoreGateway {
    /// Take ownership of the writer store and start its threads. Turns off
    /// the store's automatic checkpoint; the checkpoint thread replaces it.
    pub fn start(store: EventStore, config: GatewayConfig) -> Result<Self, GatewayError> {
        if config.queue == 0 || config.group == 0 {
            return Err(GatewayError::Start(
                "queue and group bounds must be at least one".into(),
            ));
        }
        let readers = store.read_pool()?;
        let checkpoints = Arc::new(checkpoint::State::default());
        let (jobs, queue) = mpsc::channel(config.queue);
        let writer = writer::Thread::spawn(store, queue, config.group, Arc::clone(&checkpoints))?;
        Ok(Self {
            handle: GatewayHandle {
                jobs,
                readers,
                checkpoints,
            },
            writer,
        })
    }

    pub fn handle(&self) -> GatewayHandle {
        self.handle.clone()
    }

    /// Stop admitting work, let the work already queued finish, and return
    /// the store. Handles still alive are refused with
    /// [`GatewayError::Closed`] from then on. Dropping the gateway instead
    /// keeps the writer serving until the last handle drops.
    pub async fn close(self) -> Result<EventStore, GatewayError> {
        let Self { handle, writer } = self;
        // Waits for queue room rather than refusing: closing is not new work.
        if handle.jobs.send(Job::Close).await.is_err() {
            return Err(GatewayError::Closed);
        }
        drop(handle);
        tokio::task::spawn_blocking(move || writer.join())
            .await
            .map_err(|_| GatewayError::Panicked)?
    }
}

impl GatewayHandle {
    /// Commit `work` with [`Durability::Full`].
    pub async fn write_full<R, E, F>(&self, work: F) -> Result<Committed<R>, WriteFailure<E>>
    where
        F: FnOnce(&GovernedTransaction<'_>) -> Result<R, E> + Send + 'static,
        R: Send + 'static,
        E: Send + 'static,
    {
        self.write(Durability::Full, work).await
    }

    /// Commit `work` with [`Durability::Normal`].
    pub async fn write_normal<R, E, F>(&self, work: F) -> Result<Committed<R>, WriteFailure<E>>
    where
        F: FnOnce(&GovernedTransaction<'_>) -> Result<R, E> + Send + 'static,
        R: Send + 'static,
        E: Send + 'static,
    {
        self.write(Durability::Normal, work).await
    }

    /// Run `work` as one unit of a grouped transaction. A unit whose caller
    /// stopped waiting before it began is skipped, never run.
    pub async fn write<R, E, F>(
        &self,
        durability: Durability,
        work: F,
    ) -> Result<Committed<R>, WriteFailure<E>>
    where
        F: FnOnce(&GovernedTransaction<'_>) -> Result<R, E> + Send + 'static,
        R: Send + 'static,
        E: Send + 'static,
    {
        let (reply, answer) = oneshot::channel();
        let job = Job::Unit(durability, Box::new(Unit::new(work, reply)));
        self.admit(job).map_err(WriteFailure::Gateway)?;
        answer
            .await
            .map_err(|_| WriteFailure::Gateway(GatewayError::Closed))?
    }

    /// Run `work` alone on the writer thread with the store itself, outside
    /// any transaction: election, migration, configuration.
    pub async fn exclusive<R, F>(&self, work: F) -> Result<R, GatewayError>
    where
        F: FnOnce(&mut EventStore) -> R + Send + 'static,
        R: Send + 'static,
    {
        let (reply, answer) = oneshot::channel();
        self.admit(Job::Exclusive(Box::new(Exclusive::new(work, reply))))?;
        answer.await.map_err(|_| GatewayError::Closed)?
    }

    /// Run `work` against an independent WAL snapshot on Tokio's blocking
    /// pool. A memory store has no independent readers, so its reads queue
    /// on the writer like an exclusive job.
    pub async fn read<R, F>(&self, work: F) -> Result<R, GatewayError>
    where
        F: FnOnce(&mut EventStore) -> R + Send + 'static,
        R: Send + 'static,
    {
        let Some(pool) = self.readers.clone() else {
            return self.exclusive(work).await;
        };
        tokio::task::spawn_blocking(move || {
            let mut lease = pool.checkout()?;
            let value = work(lease.store_mut());
            lease.finish()?;
            Ok(value)
        })
        .await
        .map_err(|_| GatewayError::Panicked)?
    }

    /// What the checkpoint thread has done so far.
    pub fn checkpoints(&self) -> CheckpointStats {
        self.checkpoints.stats()
    }

    /// Jobs waiting for the writer now.
    pub fn queued(&self) -> usize {
        self.jobs.max_capacity() - self.jobs.capacity()
    }

    fn admit(&self, job: Job) -> Result<(), GatewayError> {
        self.jobs.try_send(job).map_err(|error| match error {
            mpsc::error::TrySendError::Full(_) => GatewayError::StorageStalled,
            mpsc::error::TrySendError::Closed(_) => GatewayError::Closed,
        })
    }
}
