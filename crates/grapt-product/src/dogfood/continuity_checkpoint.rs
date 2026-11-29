//! The authenticated cursor and context retained for one continuity binding.
use std::sync::Arc;

use grapt_types::{AgentId, ContextWindowId, Secret};

use super::mcp::LaunchIdentity;

#[derive(Debug)]
pub(super) struct Checkpoint {
    pub(super) binding: String,
    pub(super) agent: AgentId,
    pub(super) window: Option<ContextWindowId>,
    pub(super) launch: LaunchIdentity,
    pub(super) principal: Principal,
    pub(super) cursor: Secret<String>,
    pub(super) context: Secret<String>,
    pub(super) packet_prefix_bytes: usize,
    pub(super) packet: Option<Arc<super::continuity_packet::Verified>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Principal {
    NodeFingerprint(String),
    RustSession(EngineSession),
}

/// The remote session is distinct from this harness's local Session identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct EngineSession(pub(super) String);
