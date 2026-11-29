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
//! queue and the read admission have no timer, so either refuses at once
//! when full.
use crate::notify::CommittedNotices;
use crate::read_pool::{ReadPoolError, READ_CAPACITY};
use crate::{EventStore, GovernedTransaction};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot};

mod checkpoint;
mod job;
mod read;
mod writer;

pub use checkpoint::CheckpointStats;
use job::{Exclusive, Job, Unit};
use read::Readers;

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
    /// File reads admitted at once, running or waiting for a blocking thread.
    pub reads: usize,
}

impl Default for GatewayConfig {
    fn default() -> Self {
        Self {
            queue: 256,
            group: 64,
            reads: 4 * READ_CAPACITY,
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
    /// The gateway is closing or closed, or the writer stopped; the work
    /// never ran.
    #[error("the store gateway is closed")]
    Closed,
    /// The work panicked. A write unit was rolled back; a read changed
    /// nothing.
    #[error("the work panicked and was rolled back")]
    Panicked,
    /// An exclusive job panicked. Anything it committed before panicking
    /// stays committed; a transaction it left open was rolled back.
    #[error("the exclusive job panicked; what it committed before that stays committed")]
    ExclusivePanicked,
    /// An exclusive job returned with a transaction still open. That
    /// transaction was rolled back; anything it committed earlier stays.
    #[error("the exclusive job left a transaction open; it was rolled back")]
    LeftOpen,
    /// A transaction ended inside a unit. Whether the units that ran in it
    /// committed is not known; read the store before retrying.
    #[error("the transaction ended inside a write; whether it committed is unknown")]
    OutcomeUnknown,
    /// Another unit in the same transaction broke it. This one never ran;
    /// retrying is safe.
    #[error("another write broke the shared transaction; this one never ran")]
    GroupAborted,
    /// A unit rolled back or released its own savepoint. Nothing in its
    /// transaction was committed.
    #[error("a write changed its transaction's savepoints; nothing in it was committed")]
    Tampered,
    /// SQLite refused the transaction; nothing in it was committed.
    #[error("storage failed; nothing was committed: {0}")]
    Storage(String),
    /// The writer could not return its connection to a clean state and
    /// stopped. What earlier jobs committed stays committed; queued work
    /// is answered with [`GatewayError::Closed`].
    #[error("the store writer stopped: {0}")]
    WriterStopped(String),
    /// The writer finished but could not hand the store back as it arrived.
    #[error("the store could not be handed back: {0}")]
    Close(String),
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
    readers: Option<Readers>,
    checkpoints: Arc<checkpoint::State>,
    /// Raised once by `close` and never lowered: every handle refuses new
    /// work from then on, even if the `close` call itself is cancelled.
    closing: Arc<AtomicBool>,
}

impl StoreGateway {
    /// Take ownership of the writer store and start its threads. Turns off
    /// the store's automatic checkpoint; the checkpoint thread replaces it.
    pub fn start(store: EventStore, config: GatewayConfig) -> Result<Self, GatewayError> {
        if config.queue == 0 || config.group == 0 || config.reads == 0 {
            return Err(GatewayError::Start(
                "queue, group and read bounds must be at least one".into(),
            ));
        }
        let closing = Arc::new(AtomicBool::new(false));
        let readers = store
            .read_pool()?
            .map(|pool| Readers::new(pool, config.reads, Arc::clone(&closing)))
            .transpose()?;
        let checkpoints = Arc::new(checkpoint::State::default());
        let (jobs, queue) = mpsc::channel(config.queue);
        let writer = writer::Thread::spawn(
            store,
            queue,
            config.group,
            readers.as_ref().map(Readers::pool),
            Arc::clone(&checkpoints),
        )?;
        Ok(Self {
            handle: GatewayHandle {
                jobs,
                readers,
                checkpoints,
                closing,
            },
            writer,
        })
    }

    pub fn handle(&self) -> GatewayHandle {
        self.handle.clone()
    }

    /// Stop admitting work, wait for admitted reads, let the writes already
    /// queued finish, and return the store with its automatic checkpoint
    /// restored. Every handle is refused with [`GatewayError::Closed`] from
    /// the moment this starts, and stays refused even if this call is
    /// cancelled; the writer then stops once the last handle drops.
    /// Dropping the gateway without closing keeps the writer serving until
    /// the last handle drops.
    pub async fn close(self) -> Result<EventStore, GatewayError> {
        let Self { handle, writer } = self;
        handle.closing.store(true, Ordering::Release);
        if let Some(readers) = &handle.readers {
            readers.fence().await;
        }
        // Waits for queue room rather than refusing: closing is not new work.
        // A writer that already stopped still reports why through `join`.
        let _ = handle.jobs.send(Job::Close).await;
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
    /// pool, admitted under [`GatewayConfig::reads`]; a full admission
    /// refuses with [`GatewayError::StorageStalled`]. A read whose caller
    /// stopped waiting before it began is skipped. A memory store has no independent readers, so its reads queue
    /// on the writer like an exclusive job.
    pub async fn read<R, F>(&self, work: F) -> Result<R, GatewayError>
    where
        F: FnOnce(&mut EventStore) -> R + Send + 'static,
        R: Send + 'static,
    {
        match &self.readers {
            Some(readers) => readers.read(work).await,
            None => self.exclusive(work).await,
        }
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
        if self.closing.load(Ordering::Acquire) {
            return Err(GatewayError::Closed);
        }
        self.jobs.try_send(job).map_err(|error| match error {
            mpsc::error::TrySendError::Full(_) => GatewayError::StorageStalled,
            mpsc::error::TrySendError::Closed(_) => GatewayError::Closed,
        })
    }
}
