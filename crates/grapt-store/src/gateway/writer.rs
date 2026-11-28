//! The writer thread: owns the store, groups queued units of one durability
//! into a transaction, and answers each unit only after that transaction
//! committed or failed.
use super::checkpoint::{self, Worker};
use super::{Committed, Durability, GatewayError, WriteFailure};
use crate::notify::PendingNotices;
use crate::{EventStore, GovernedTransaction};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Arc;
use std::thread::JoinHandle;
use tokio::sync::{mpsc, oneshot};

pub(super) enum Job {
    Unit(Durability, Box<dyn Work>),
    Exclusive(Box<dyn Run>),
    /// Refuse new work; drain what is queued, then stop.
    Close,
}

impl std::fmt::Debug for Job {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unit(durability, _) => f.debug_tuple("Unit").field(durability).finish(),
            Self::Exclusive(_) => f.write_str("Exclusive"),
            Self::Close => f.write_str("Close"),
        }
    }
}

/// One unit of a grouped transaction.
pub(super) trait Work: Send {
    /// Its caller stopped waiting, so it need not run.
    fn abandoned(&self) -> bool;
    /// Answer without running.
    fn refuse(self: Box<Self>, error: GatewayError);
    /// Run under its own savepoint. A refused unit is answered at once; a kept
    /// one waits for the commit. `Err` means the transaction is unusable.
    fn run(
        self: Box<Self>,
        tx: &GovernedTransaction<'_>,
    ) -> rusqlite::Result<Option<Box<dyn Settle>>>;
}

/// A unit that ran and is waiting for its transaction's outcome.
pub(super) trait Settle {
    fn settle(self: Box<Self>, committed: Result<(), GatewayError>);
}

/// A job that takes the whole store, outside any transaction.
pub(super) trait Run: Send {
    fn run(self: Box<Self>, store: &mut EventStore);
}

type WriteReply<R, E> = oneshot::Sender<Result<Committed<R>, WriteFailure<E>>>;

pub(super) struct Unit<F, R, E> {
    work: F,
    reply: WriteReply<R, E>,
}

impl<F, R, E> Unit<F, R, E> {
    pub(super) fn new(work: F, reply: WriteReply<R, E>) -> Self {
        Self { work, reply }
    }
}

impl<F, R, E> Work for Unit<F, R, E>
where
    F: FnOnce(&GovernedTransaction<'_>) -> Result<R, E> + Send + 'static,
    R: Send + 'static,
    E: Send + 'static,
{
    fn abandoned(&self) -> bool {
        self.reply.is_closed()
    }

    fn refuse(self: Box<Self>, error: GatewayError) {
        let _ = self.reply.send(Err(WriteFailure::Gateway(error)));
    }

    fn run(
        self: Box<Self>,
        tx: &GovernedTransaction<'_>,
    ) -> rusqlite::Result<Option<Box<dyn Settle>>> {
        let Self { work, reply } = *self;
        let ran = tx.unit(|tx| match catch_unwind(AssertUnwindSafe(|| work(tx))) {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(error)) => Err(WriteFailure::Refused(error)),
            Err(_) => Err(WriteFailure::Gateway(GatewayError::Panicked)),
        });
        match ran {
            Ok(Ok((value, notices))) => Ok(Some(Box::new(Kept {
                value,
                notices,
                reply,
            }))),
            Ok(Err(failure)) => {
                let _ = reply.send(Err(failure));
                Ok(None)
            }
            Err(error) => {
                let failure = WriteFailure::Gateway(GatewayError::sqlite(&error));
                let _ = reply.send(Err(failure));
                Err(error)
            }
        }
    }
}

struct Kept<R, E> {
    value: R,
    notices: PendingNotices,
    reply: WriteReply<R, E>,
}

impl<R, E> Settle for Kept<R, E> {
    fn settle(self: Box<Self>, committed: Result<(), GatewayError>) {
        let Self {
            value,
            notices,
            reply,
        } = *self;
        let answer = match committed {
            Ok(()) => Ok(Committed {
                value,
                notices: notices.into_committed(),
            }),
            Err(error) => Err(WriteFailure::Gateway(error)),
        };
        let _ = reply.send(answer);
    }
}

pub(super) struct Exclusive<F, R> {
    work: F,
    reply: oneshot::Sender<Result<R, GatewayError>>,
}

impl<F, R> Exclusive<F, R> {
    pub(super) fn new(work: F, reply: oneshot::Sender<Result<R, GatewayError>>) -> Self {
        Self { work, reply }
    }
}

impl<F, R> Run for Exclusive<F, R>
where
    F: FnOnce(&mut EventStore) -> R + Send + 'static,
    R: Send + 'static,
{
    fn run(self: Box<Self>, store: &mut EventStore) {
        let Self { work, reply } = *self;
        if reply.is_closed() {
            return;
        }
        let answer =
            catch_unwind(AssertUnwindSafe(|| work(store))).map_err(|_| GatewayError::Panicked);
        let _ = reply.send(answer);
    }
}

/// The running writer thread. It ends once every handle has dropped and the
/// queue is drained, and hands the store back.
#[derive(Debug)]
pub(super) struct Thread(JoinHandle<EventStore>);

impl Thread {
    pub(super) fn spawn(
        store: EventStore,
        queue: mpsc::Receiver<Job>,
        group: usize,
        checkpoints: Arc<checkpoint::State>,
    ) -> Result<Self, GatewayError> {
        let start = |error: &dyn std::fmt::Display| GatewayError::Start(error.to_string());
        store
            .connection()
            .pragma_update(None, "wal_autocheckpoint", 0)
            .map_err(|error| start(&error))?;
        let worker = Worker::start(store.connection(), checkpoints)?;
        std::thread::Builder::new()
            .name("grapt-store-writer".into())
            .spawn(move || serve(store, queue, group, worker))
            .map(Self)
            .map_err(|error| start(&error))
    }

    pub(super) fn join(self) -> Result<EventStore, GatewayError> {
        self.0.join().map_err(|_| GatewayError::Panicked)
    }
}

fn serve(
    mut store: EventStore,
    mut queue: mpsc::Receiver<Job>,
    group: usize,
    worker: Worker,
) -> EventStore {
    let mut carried = None;
    while let Some(job) = carried.take().or_else(|| queue.blocking_recv()) {
        match job {
            Job::Exclusive(run) => run.run(&mut store),
            Job::Close => queue.close(),
            Job::Unit(durability, first) => {
                let mut units = vec![first];
                while units.len() < group {
                    match queue.try_recv() {
                        Ok(Job::Unit(next, unit)) if next == durability => units.push(unit),
                        Ok(other) => {
                            carried = Some(other);
                            break;
                        }
                        Err(_) => break,
                    }
                }
                if commit(&mut store, durability, units) {
                    worker.nudge();
                }
            }
        }
    }
    drop(worker);
    store
}

/// Run `units` in one transaction. True when it committed.
fn commit(store: &mut EventStore, durability: Durability, units: Vec<Box<dyn Work>>) -> bool {
    let mut units = units.into_iter().filter(|unit| !unit.abandoned());
    let Some(first) = units.next() else {
        return false;
    };
    let units = std::iter::once(first).chain(units);
    let begun = match durability {
        Durability::Full => store.governed_transaction(),
        Durability::Normal => store.stream_transaction(),
    };
    let tx = match begun {
        Ok(tx) => tx,
        Err(error) => {
            abort(GatewayError::sqlite(&error), Vec::new(), units);
            return false;
        }
    };
    let mut kept = Vec::new();
    let mut units = units.into_iter();
    while let Some(unit) = units.next() {
        match unit.run(&tx) {
            Ok(Some(settle)) => kept.push(settle),
            Ok(None) => {}
            Err(error) => {
                drop(tx);
                abort(GatewayError::sqlite(&error), kept, units);
                return false;
            }
        }
    }
    if kept.is_empty() {
        return false;
    }
    match tx.commit() {
        Ok(notices) => {
            // Every unit took its own notices; the transaction keeps none.
            notices.discard();
            for settle in kept {
                settle.settle(Ok(()));
            }
            true
        }
        Err(error) => {
            abort(GatewayError::sqlite(&error), kept, std::iter::empty());
            false
        }
    }
}

/// Fail every unit of a transaction that did not commit.
fn abort(
    error: GatewayError,
    kept: Vec<Box<dyn Settle>>,
    waiting: impl Iterator<Item = Box<dyn Work>>,
) {
    for settle in kept {
        settle.settle(Err(error.clone()));
    }
    for unit in waiting {
        unit.refuse(error.clone());
    }
}
