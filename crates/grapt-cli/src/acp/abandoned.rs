//! Prompt turns a closed connection leaves behind on a shared service.
//!
//! A turn keeps running on the service after its ACP client goes away, so a
//! client replaced mid-turn would leave its turn active beside its successor.
//! The connection interrupts every turn it still has in flight as it closes.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use grapt_types::SessionId;

use super::peer::Peer;
use super::AcpService;

/// How long a closing connection waits for its interrupts in total. An
/// unreachable service must not hold the exit.
const INTERRUPT_WAIT: Duration = Duration::from_secs(5);

/// The sessions with a prompt in flight on one connection.
#[derive(Clone, Default)]
pub(super) struct InFlightPrompts(Arc<Mutex<BTreeMap<SessionId, usize>>>);

/// One prompt's claim on its session; released when the prompt ends,
/// including when its task is aborted.
pub(super) struct PromptClaim {
    prompts: InFlightPrompts,
    session: SessionId,
}

impl InFlightPrompts {
    pub(super) fn claim(&self, session: SessionId) -> PromptClaim {
        *self.lock().entry(session.clone()).or_default() += 1;
        PromptClaim {
            prompts: self.clone(),
            session,
        }
    }

    /// The sessions whose prompts have not ended.
    pub(super) fn sessions(&self) -> Vec<SessionId> {
        self.lock().keys().cloned().collect()
    }

    fn lock(&self) -> MutexGuard<'_, BTreeMap<SessionId, usize>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Drop for PromptClaim {
    fn drop(&mut self) {
        let mut prompts = self.prompts.lock();
        if let Some(count) = prompts.get_mut(&self.session) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                prompts.remove(&self.session);
            }
        }
    }
}

/// Interrupt the turn of each abandoned session this connection attached,
/// within [`INTERRUPT_WAIT`], naming every session left uninterrupted and why.
/// A prompt naming a session the client never attached interrupts nothing.
pub(super) async fn interrupt(service: &AcpService, peer: &Peer, mut sessions: Vec<SessionId>) {
    if sessions.is_empty() {
        return;
    }
    {
        let attached = service.sessions.lock().await;
        sessions.retain(|session| attached.contains_key(session));
    }
    let client = service.client();
    let mut settled = 0;
    let finished = tokio::time::timeout(INTERRUPT_WAIT, async {
        for session in &sessions {
            if let Err(error) = client.interrupt(session).await {
                peer.diagnostic(format!(
                    "ACP connection closed; interrupting session {session} failed: {error}"
                ));
            }
            settled += 1;
        }
    })
    .await;
    if finished.is_err() {
        for session in sessions.iter().skip(settled) {
            peer.diagnostic(format!(
                "ACP connection closed; session {session} was not interrupted within {}s",
                INTERRUPT_WAIT.as_secs()
            ));
        }
    }
}
