//! The work the writer thread runs. A write runs in a transaction of its
//! own and is answered from that transaction's outcome; an exclusive job
//! takes the whole store. Either way the next job starts outside any
//! transaction, or the writer stops.
use super::{Committed, Durability, GatewayError, WriteFailure};
use crate::{EventStore, GovernedTransaction};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::oneshot;

pub(super) enum Job {
    Run(Box<dyn Run>),
    /// Wakes an idle writer so it sees the closing flag.
    Close,
}

impl std::fmt::Debug for Job {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Run(_) => f.write_str("Run"),
            Self::Close => f.write_str("Close"),
        }
    }
}

/// One job on the writer thread.
pub(super) trait Run: Send {
    /// `rolled_back` is raised by the connection's rollback hook whenever
    /// SQLite rolls a transaction back. `Err` means the job left a
    /// transaction open that could not be rolled back, so the writer cannot
    /// safely run anything else; the job has already been answered.
    fn run(self: Box<Self>, store: &mut EventStore, rolled_back: &AtomicBool)
        -> Result<(), String>;
}

/// Return the connection to autocommit so the next job starts clean. True
/// when a transaction was still open and has been rolled back.
pub(super) fn leave_transaction(store: &EventStore) -> Result<bool, String> {
    if store.connection().is_autocommit() {
        return Ok(false);
    }
    #[cfg(test)]
    if super::tests::ROLLBACK_FAILS.load(Ordering::SeqCst) {
        return Err("injected rollback failure".into());
    }
    store
        .connection()
        .execute_batch("ROLLBACK")
        .map(|()| true)
        .map_err(|error| error.to_string())
}

type WriteReply<R, E> = oneshot::Sender<Result<Committed<R>, WriteFailure<E>>>;

pub(super) struct Write<F, R, E> {
    durability: Durability,
    work: F,
    reply: WriteReply<R, E>,
}

impl<F, R, E> Write<F, R, E> {
    pub(super) fn new(durability: Durability, work: F, reply: WriteReply<R, E>) -> Self {
        Self {
            durability,
            work,
            reply,
        }
    }
}

impl<F, R, E> Run for Write<F, R, E>
where
    F: FnOnce(&GovernedTransaction<'_>) -> Result<R, E> + Send + 'static,
    R: Send + 'static,
    E: Send + 'static,
{
    fn run(
        self: Box<Self>,
        store: &mut EventStore,
        rolled_back: &AtomicBool,
    ) -> Result<(), String> {
        let Self {
            durability,
            work,
            reply,
        } = *self;
        // A caller that stopped waiting before its write began is skipped.
        if reply.is_closed() {
            return Ok(());
        }
        let answer = transact(store, durability, work, rolled_back, || reply.is_closed());
        let left = leave_transaction(store);
        let answer = match (&left, answer) {
            (Err(error), _) => Some(Err(WriteFailure::Gateway(GatewayError::WriterStopped(
                format!("the write's transaction could not be rolled back: {error}"),
            )))),
            (Ok(_), answer) => answer,
        };
        if let Some(answer) = answer {
            let _ = reply.send(answer);
        }
        left.map(drop)
    }
}

/// Run `work` in one transaction and commit it. `None` when the caller left
/// while `BEGIN IMMEDIATE` waited for the lock: the work never ran. The work
/// holds the whole connection, so if its transaction ended or was rolled
/// back while it ran, what it left behind is unknown and nothing it minted
/// is published.
fn transact<F, R, E>(
    store: &mut EventStore,
    durability: Durability,
    work: F,
    rolled_back: &AtomicBool,
    abandoned: impl Fn() -> bool,
) -> Option<Result<Committed<R>, WriteFailure<E>>>
where
    F: FnOnce(&GovernedTransaction<'_>) -> Result<R, E>,
{
    rolled_back.store(false, Ordering::SeqCst);
    let begun = match durability {
        Durability::Full => store.governed_transaction(),
        Durability::Normal => store.stream_transaction(),
    };
    let tx = match begun {
        Ok(tx) => tx,
        Err(error) => return Some(Err(WriteFailure::Gateway(GatewayError::sqlite(&error)))),
    };
    if abandoned() {
        return None;
    }
    let ran = catch_unwind(AssertUnwindSafe(|| work(&tx)));
    if tx.is_autocommit() || rolled_back.load(Ordering::SeqCst) {
        return Some(Err(WriteFailure::Gateway(GatewayError::OutcomeUnknown)));
    }
    Some(match ran {
        Err(_) => Err(WriteFailure::Gateway(GatewayError::Panicked)),
        Ok(Err(error)) => Err(WriteFailure::Refused(error)),
        Ok(Ok(value)) => tx
            .commit()
            .map(|notices| Committed { value, notices })
            .map_err(|error| WriteFailure::Gateway(GatewayError::sqlite(&error))),
    })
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
    fn run(self: Box<Self>, store: &mut EventStore, _: &AtomicBool) -> Result<(), String> {
        let Self { work, reply } = *self;
        if reply.is_closed() {
            return Ok(());
        }
        let ran = catch_unwind(AssertUnwindSafe(|| work(store)));
        let left = leave_transaction(store);
        let answer = match (ran, &left) {
            (_, Err(error)) => Err(GatewayError::WriterStopped(format!(
                "the job left a transaction open that could not be rolled back: {error}"
            ))),
            (Err(_), Ok(_)) => Err(GatewayError::ExclusivePanicked),
            (Ok(_), Ok(true)) => Err(GatewayError::LeftOpen),
            (Ok(value), Ok(false)) => Ok(value),
        };
        let _ = reply.send(answer);
        left.map(drop)
    }
}
