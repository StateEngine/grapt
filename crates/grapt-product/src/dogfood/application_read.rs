//! Read-only routes borrow the writer or a caller-owned WAL snapshot.
use super::{Inbox, ServerApplication};
use std::cell::{RefCell, RefMut};
use std::sync::MutexGuard;

/// Read methods share a pinned inbox when a WAL reader is available.
#[derive(Clone, Copy)]
pub(crate) struct ApplicationRead<'a> {
    application: &'a ServerApplication,
    snapshot: Option<&'a RefCell<Inbox>>,
}

impl<'a> ApplicationRead<'a> {
    pub(crate) fn live(application: &'a ServerApplication) -> Self {
        Self {
            application,
            snapshot: None,
        }
    }

    pub(super) fn pinned(application: &'a ServerApplication, snapshot: &'a RefCell<Inbox>) -> Self {
        Self {
            application,
            snapshot: Some(snapshot),
        }
    }

    pub(crate) fn lock_inbox(&self) -> ReadInbox<'_> {
        match self.snapshot {
            Some(snapshot) => ReadInbox::Pinned(snapshot.borrow_mut()),
            None => ReadInbox::Live(self.application.lock_inbox()),
        }
    }

    pub(super) fn verify_session_carry_for_read(
        &self,
        session: &grapt_types::SessionId,
    ) -> Result<(), String> {
        self.verified_carries.check(
            || self.lock_inbox(),
            self.executor.artifacts(),
            session,
            super::carry::Depth::Structure,
        )
    }

    pub(super) fn get_record(
        &self,
        session: &grapt_types::SessionId,
    ) -> Result<grapt_session::SessionRecord, String> {
        let record = grapt_session::SessionStore::over(self.lock_inbox().store())
            .record(session)
            .map_err(|error| error.to_string())?;
        if let Some(launch) = record.launch {
            self.launches.remember(session, launch);
        }
        Ok(record)
    }

    pub(super) fn is_pinned(self) -> bool {
        self.snapshot.is_some()
    }
}

impl std::ops::Deref for ApplicationRead<'_> {
    type Target = ServerApplication;
    fn deref(&self) -> &Self::Target {
        self.application
    }
}

pub(crate) enum ReadInbox<'a> {
    Pinned(RefMut<'a, Inbox>),
    Live(MutexGuard<'a, Inbox>),
}

impl std::ops::Deref for ReadInbox<'_> {
    type Target = Inbox;
    fn deref(&self) -> &Self::Target {
        match self {
            Self::Pinned(inbox) => inbox,
            Self::Live(inbox) => inbox,
        }
    }
}

impl std::ops::DerefMut for ReadInbox<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        match self {
            Self::Pinned(inbox) => inbox,
            Self::Live(inbox) => inbox,
        }
    }
}
