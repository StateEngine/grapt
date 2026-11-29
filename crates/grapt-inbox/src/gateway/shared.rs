//! Strangler-transitional: the inbox gateway over a shared `Mutex<Inbox>`,
//! for callers migrating off that mutex before the writer thread takes the
//! store. Every call takes the lock, runs its work and releases it before
//! returning; nothing here awaits, so the guard never crosses an `.await`.
//! Deleted, with the mutex, when the store moves to the writer thread.
use super::{LentInbox, ReadInbox};
use crate::admission::Inbox;
use grapt_store::gateway::{Committed, Durability, GatewayError, WriteFailure};
use grapt_store::GovernedTransaction;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

#[derive(Debug, Clone)]
pub(super) struct Shared(Arc<Mutex<Inbox>>);

impl Shared {
    pub(super) fn new(inbox: Arc<Mutex<Inbox>>) -> Self {
        Self(inbox)
    }

    /// A poisoned lock means a panic inside earlier inbox work; that work's
    /// transaction rolled back when it unwound, so the inbox is usable.
    fn lock(&self) -> MutexGuard<'_, Inbox> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn exclusive<R>(&self, work: impl for<'s> FnOnce(&mut LentInbox<'s>) -> R) -> R {
        let mut inbox = self.lock();
        work(&mut Inbox::lent(inbox.store_mut()))
    }

    pub(super) fn read<R>(&self, work: impl for<'s> FnOnce(&ReadInbox<'s>) -> R) -> R {
        let mut inbox = self.lock();
        work(&Inbox::read_only(inbox.store_mut()))
    }

    pub(super) fn write<R, E>(
        &self,
        durability: Durability,
        work: impl FnOnce(&GovernedTransaction<'_>) -> Result<R, E>,
    ) -> Result<Committed<R>, WriteFailure<E>> {
        let mut inbox = self.lock();
        let store = inbox.store_mut();
        let tx = match durability {
            Durability::Full => store.governed_transaction(),
            Durability::Normal => store.stream_transaction(),
        }
        .map_err(|error| WriteFailure::Gateway(storage(&error)))?;
        // A refusal drops `tx`, which rolls it back.
        let value = work(&tx).map_err(WriteFailure::Refused)?;
        let notices = tx
            .commit()
            .map_err(|error| WriteFailure::Gateway(storage(&error)))?;
        Ok(Committed { value, notices })
    }
}

fn storage(error: &rusqlite::Error) -> GatewayError {
    match error.sqlite_error_code() {
        Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked) => {
            GatewayError::Busy
        }
        _ => GatewayError::Storage(error.to_string()),
    }
}
