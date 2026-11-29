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
use tokio::sync::watch;
use tokio::task::JoinHandle;

use super::peer::Peer;
use crate::ApiClient;

/// The first wait before reopening a window that ended, doubled after each
/// failed reopen up to [`MAX_REOPEN_WAIT`]: well inside the service's grace,
/// without hammering a service that refuses.
const FIRST_REOPEN_WAIT: Duration = Duration::from_millis(250);
const MAX_REOPEN_WAIT: Duration = Duration::from_secs(5);

/// Where one Session's window stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Lease {
    /// The first attempt has not settled.
    Opening,
    /// The service holds the window.
    Held,
    /// The window was refused or ended, for this reason; it is being reopened.
    Lost(String),
}

#[derive(Debug)]
struct Holder {
    task: JoinHandle<()>,
    lease: watch::Receiver<Lease>,
}

/// One held window per attached Session; dropping it releases them all.
#[derive(Debug, Default)]
pub(super) struct Windows(Mutex<BTreeMap<SessionId, Holder>>);

impl Windows {
    /// Hold a window on `session` until it is released. A window this
    /// connection already keeps for it is reused, never replaced, so a second
    /// attach cannot drop a healthy lease. Also returns whether the window is
    /// new, which is the one a failed attach releases.
    pub(super) fn hold(
        &self,
        client: &ApiClient,
        peer: Peer,
        session: &SessionId,
    ) -> (watch::Receiver<Lease>, bool) {
        let mut holders = self.lock();
        if let Some(holder) = holders
            .get(session)
            .filter(|holder| !holder.task.is_finished())
        {
            return (holder.lease.clone(), false);
        }
        let (state, lease) = watch::channel(Lease::Opening);
        let task = tokio::spawn(keep(client.clone(), peer, session.clone(), state));
        let holder = Holder {
            task,
            lease: lease.clone(),
        };
        if let Some(finished) = holders.insert(session.clone(), holder) {
            finished.task.abort();
        }
        (lease, true)
    }

    pub(super) fn release(&self, session: &SessionId) {
        if let Some(holder) = self.lock().remove(session) {
            holder.task.abort();
        }
    }

    pub(super) fn release_all(&self) {
        for holder in std::mem::take(&mut *self.lock()).into_values() {
            holder.task.abort();
        }
    }

    fn lock(&self) -> MutexGuard<'_, BTreeMap<SessionId, Holder>> {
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
/// ends, publishing each change on `lease`. Each loss and each refused reopen
/// is named once per outage.
async fn keep(client: ApiClient, peer: Peer, session: SessionId, lease: watch::Sender<Lease>) {
    let mut wait = FIRST_REOPEN_WAIT;
    let mut reported = false;
    loop {
        let lost = match client.session_window(&session).await {
            Ok(mut stream) => {
                lease.send_replace(Lease::Held);
                let ended = loop {
                    if let Err(error) = stream.next().await {
                        break error;
                    }
                    wait = FIRST_REOPEN_WAIT;
                    reported = false;
                };
                format!("ended ({ended})")
            }
            Err(error) => format!("could not open ({error})"),
        };
        if !reported {
            reported = true;
            peer.diagnostic(format!("ACP window on session {session} {lost}; retrying"));
        }
        lease.send_replace(Lease::Lost(lost));
        tokio::time::sleep(wait).await;
        wait = (wait * 2).min(MAX_REOPEN_WAIT);
    }
}
