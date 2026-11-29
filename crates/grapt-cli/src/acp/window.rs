//! Window leases on the Sessions this connection has attached.
//!
//! The service stops a Session's turn a grace period after its last window
//! leaves. Holding one window per attached Session for as long as it stays
//! attached lets the service, not this client, stop a turn whose ACP client is
//! gone, however it went: closed stdin, a broken stdout or a killed process.
//! Another client's window keeps the Session running.

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use grapt_types::SessionId;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use super::peer::Peer;
use crate::ApiClient;

/// The first wait before reopening a window that ended, doubled after each
/// failed reopen up to [`MAX_REOPEN_WAIT`]: well inside the service's grace,
/// without hammering a service that refuses.
const FIRST_REOPEN_WAIT: Duration = Duration::from_millis(250);
const MAX_REOPEN_WAIT: Duration = Duration::from_secs(5);

/// One held window per attached Session; dropping it releases them all.
#[derive(Debug, Default)]
pub(super) struct Windows(Mutex<BTreeMap<SessionId, JoinHandle<()>>>);

impl Windows {
    /// Hold a window on `session` until it is released, replacing any older
    /// one. The receiver fires once the first attempt to open it has settled,
    /// admitted or refused; a refusal is reported and retried.
    pub(super) fn hold(
        &self,
        client: &ApiClient,
        peer: Peer,
        session: SessionId,
    ) -> oneshot::Receiver<()> {
        let (opened, admitted) = oneshot::channel();
        let task = tokio::spawn(keep(client.clone(), peer, session.clone(), opened));
        if let Some(older) = self.lock().insert(session, task) {
            older.abort();
        }
        admitted
    }

    pub(super) fn release(&self, session: &SessionId) {
        if let Some(task) = self.lock().remove(session) {
            task.abort();
        }
    }

    pub(super) fn release_all(&self) {
        for task in std::mem::take(&mut *self.lock()).into_values() {
            task.abort();
        }
    }

    fn lock(&self) -> MutexGuard<'_, BTreeMap<SessionId, JoinHandle<()>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Drop for Windows {
    fn drop(&mut self) {
        self.release_all();
    }
}

/// Keep `session`'s window open, reading and discarding its events so the
/// service never drops it as a stalled subscriber, and reopen it whenever it
/// ends. Each loss and each refused reopen is named once per outage.
async fn keep(client: ApiClient, peer: Peer, session: SessionId, opened: oneshot::Sender<()>) {
    let mut opened = Some(opened);
    let mut wait = FIRST_REOPEN_WAIT;
    let mut reported = false;
    loop {
        let attempt = client.session_window(&session).await;
        if let Some(opened) = opened.take() {
            let _waiter_gone = opened.send(());
        }
        match attempt {
            Ok(mut stream) => {
                let ended = loop {
                    if let Err(error) = stream.next().await {
                        break error;
                    }
                    wait = FIRST_REOPEN_WAIT;
                    reported = false;
                };
                if !reported {
                    reported = true;
                    peer.diagnostic(format!(
                        "ACP window on session {session} ended ({ended}); reopening"
                    ));
                }
            }
            Err(error) if !reported => {
                reported = true;
                peer.diagnostic(format!(
                    "ACP window on session {session} could not open ({error}); retrying"
                ));
            }
            Err(_) => {}
        }
        tokio::time::sleep(wait).await;
        wait = (wait * 2).min(MAX_REOPEN_WAIT);
    }
}
