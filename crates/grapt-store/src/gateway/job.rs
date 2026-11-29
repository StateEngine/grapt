//! The work the writer thread runs: grouped units, answered only once their
//! transaction's outcome is known, and exclusive jobs that take the store.
use super::{Committed, Durability, GatewayError, WriteFailure};
use crate::governed::Broken;
use crate::notify::PendingNotices;
use crate::{EventStore, GovernedTransaction};
use std::panic::{catch_unwind, AssertUnwindSafe};
use tokio::sync::oneshot;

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
    /// one waits for the commit. `Err` means the transaction is unusable; the
    /// unit has already been answered.
    fn run(
        self: Box<Self>,
        tx: &GovernedTransaction<'_>,
    ) -> Result<Option<Box<dyn Settle>>, Broken>;
}

/// A unit that ran and is waiting for its transaction's outcome.
pub(super) trait Settle {
    fn settle(self: Box<Self>, committed: Result<(), GatewayError>);
}

/// A job that takes the whole store, outside any transaction.
pub(super) trait Run: Send {
    /// `Err` means the job left a transaction open that could not be rolled
    /// back, so the writer cannot safely run anything else.
    fn run(self: Box<Self>, store: &mut EventStore) -> Result<(), String>;
}

/// What a broken transaction means for every unit in it.
pub(super) fn broken(error: &Broken) -> GatewayError {
    match error {
        Broken::Sqlite(error) => GatewayError::sqlite(error),
        Broken::Ended => GatewayError::OutcomeUnknown,
        Broken::Tampered => GatewayError::Tampered,
    }
}

/// Return the connection to autocommit so the next job starts clean. True
/// when a transaction was still open and has been rolled back; `Err` when
/// that rollback failed, which leaves the writer unable to continue.
pub(super) fn leave_transaction(store: &EventStore) -> Result<bool, String> {
    if store.connection().is_autocommit() {
        return Ok(false);
    }
    store
        .connection()
        .execute_batch("ROLLBACK")
        .map(|()| true)
        .map_err(|error| error.to_string())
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
    ) -> Result<Option<Box<dyn Settle>>, Broken> {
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
                let _ = reply.send(Err(WriteFailure::Gateway(broken(&error))));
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
    fn run(self: Box<Self>, store: &mut EventStore) -> Result<(), String> {
        let Self { work, reply } = *self;
        if reply.is_closed() {
            return Ok(());
        }
        let ran = catch_unwind(AssertUnwindSafe(|| work(store)));
        // Whatever the job did, the next job starts outside a transaction.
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
