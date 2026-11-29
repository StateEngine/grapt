//! External notice authorization rechecked before promoting its queued input.
use std::sync::{Arc, Mutex};

use grapt_types::{EventId, MessageId, SessionId};

use super::session_capabilities::SessionCapabilities;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub(in crate::dogfood) enum NativeWakeRefusal {
    #[error("Native inbox binding or capability changed; rebind before resuming its input.")]
    Binding,
    #[error("Native inbox connection is unavailable; its input remains queued.")]
    Connection,
}

/// A notice can wait for execution custody, but cannot outlive its authorization.
#[derive(Clone)]
pub(in crate::dogfood) struct ExternalNoticeFence {
    pub(super) inbox: Arc<Mutex<grapt_inbox::Inbox>>,
    pub(super) custody: Arc<Mutex<SessionCapabilities>>,
    pub(super) session: SessionId,
    pub(super) input: MessageId,
    pub(super) target: EventId,
    pub(super) binding: String,
    pub(super) capability: Arc<grapt_types::Secret<String>>,
}

impl std::fmt::Debug for ExternalNoticeFence {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("ExternalNoticeFence(<redacted>)")
    }
}

impl ExternalNoticeFence {
    pub(in crate::dogfood) async fn validate_after_wait(&self) -> Result<(), NativeWakeRefusal> {
        let inbox = self.inbox.lock().map_err(|_| NativeWakeRefusal::Binding)?;
        self.validate_within(&inbox)
    }

    /// The caller holds the Inbox lock through authorization and promotion.
    /// Capability mutation follows the same Inbox-then-custody lock order.
    pub(in crate::dogfood) fn validate_within(
        &self,
        inbox: &grapt_inbox::Inbox,
    ) -> Result<(), NativeWakeRefusal> {
        use NativeWakeRefusal as E;
        let custody = self.custody.lock().map_err(|_| E::Binding)?;
        if custody
            .values
            .get(&self.session)
            .is_none_or(|current| !Arc::ptr_eq(current, &self.capability))
            || !custody.native_principals.contains_key(&self.session)
        {
            return Err(E::Binding);
        }
        let Some((target, binding, held)) = inbox
            .native_notice_target(&self.session)
            .map_err(|_| E::Binding)?
        else {
            return Err(E::Binding);
        };
        if held || target != self.target || binding != self.binding {
            return Err(E::Binding);
        }
        let pending = inbox
            .pending_inputs(&self.session)
            .map_err(|_| E::Binding)?;
        let input = pending
            .iter()
            .find(|input| input.input == self.input)
            .ok_or(E::Binding)?;
        if !grapt_inbox::Inbox::native_mail_input_eligible_within(
            inbox.store().connection(),
            &self.session,
            input,
        )
        .map_err(|_| E::Binding)?
        {
            return Err(E::Binding);
        }
        Ok(())
    }
}
