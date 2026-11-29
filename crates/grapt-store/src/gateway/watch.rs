//! Watches one write's callback for a transaction it ended itself.
//!
//! A callback holds the whole connection, so it can `COMMIT`, `ROLLBACK`
//! or trip an `ON CONFLICT ROLLBACK`, and then `BEGIN` again, leaving a
//! transaction open that is no longer the one the gateway began. SQLite's
//! commit and rollback hooks see every such end. They are installed only for
//! the duration of one write, and record anything only while that write's
//! callback runs, so the gateway's own `COMMIT` or `ROLLBACK` and every
//! exclusive job go unobserved.
//!
//! The hooks are removed once the write's transaction has ended: rusqlite
//! frees a hook before SQLite rolls back a transaction left open at close,
//! so a hook must never outlive the transaction it watched.
use crate::EventStore;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

#[derive(Debug, Default)]
struct Seen {
    armed: AtomicBool,
    ended: AtomicBool,
}

#[derive(Debug)]
pub(super) struct Watch(Arc<Seen>);

impl Watch {
    /// Install both hooks, disarmed. Any hook the store had is replaced.
    pub(super) fn install(store: &mut EventStore) -> rusqlite::Result<Self> {
        let seen = Arc::new(Seen::default());
        let on_commit = Arc::clone(&seen);
        let on_rollback = Arc::clone(&seen);
        store.commit_hook(Some(move || {
            on_commit.saw();
            // Never veto: the hook only observes.
            false
        }))?;
        if let Err(error) = store.rollback_hook(Some(move || on_rollback.saw())) {
            let _ = store.commit_hook(None::<fn() -> bool>);
            return Err(error);
        }
        Ok(Self(seen))
    }

    /// Record transaction ends from now until [`Self::disarm`].
    pub(super) fn arm(&self) {
        self.0.armed.store(true, Ordering::SeqCst);
    }

    pub(super) fn disarm(&self) {
        self.0.armed.store(false, Ordering::SeqCst);
    }

    /// Whether a transaction committed or rolled back while armed.
    pub(super) fn saw_an_end(&self) -> bool {
        self.0.ended.load(Ordering::SeqCst)
    }

    /// Remove both hooks. Call once the write's transaction has ended.
    pub(super) fn remove(self, store: &mut EventStore) -> rusqlite::Result<()> {
        let commit = store.commit_hook(None::<fn() -> bool>);
        let rollback = store.rollback_hook(None::<fn()>);
        commit.and(rollback)
    }
}

impl Seen {
    fn saw(&self) {
        if self.armed.load(Ordering::SeqCst) {
            self.ended.store(true, Ordering::SeqCst);
        }
    }
}
