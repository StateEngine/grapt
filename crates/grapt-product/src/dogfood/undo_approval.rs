//! Attribute exact native file-restore consent to its sealed actor.
use std::path::{Path, PathBuf};

use grapt_api::{u3a::SessionUndoRequestDto, SealedPrincipal};
use grapt_types::{MessageId, PermissionId, WorkspaceCheckpointId};
use serde_json::json;

/// Consent for one reviewed checkpoint in one native workspace.
pub(crate) struct ApprovedUndo {
    root: PathBuf,
    target: WorkspaceCheckpointId,
    input: MessageId,
    principal: SealedPrincipal,
}
impl ApprovedUndo {
    pub(super) fn from_review(
        root: PathBuf,
        request: &SessionUndoRequestDto,
        principal: SealedPrincipal,
    ) -> Result<Self, &'static str> {
        let target = request.target().get().as_str();
        let target = (target.len() <= 256)
            .then(|| WorkspaceCheckpointId::new(target))
            .flatten()
            .ok_or("file undo requires its reviewed target")?;
        Ok(Self {
            root,
            target,
            input: request.input_id().get().as_inner().clone(),
            principal,
        })
    }

    pub(super) fn input(&self) -> &MessageId {
        &self.input
    }

    pub(crate) fn permission(
        &self,
        plan: &grapt_types::SettledRestorePlan,
    ) -> Option<PermissionId> {
        let principal = self.principal.principal();
        // This is the identity of a native command consent, not a model-tool
        // permission request. Bind the journal's evidence to its sealed actor
        // and the exact settled restore capability.
        let digest = grapt_event::canonical_hash_hex(&json!({
            "subject":principal.receipt().subject().as_str(),
            "policy":principal.receipt().policy().as_str(),
            "directoryGeneration":principal.generation().value(),
            "client":principal.client().as_str(),
            "recipient":principal.recipient().as_str(),
            "capability":plan.required_capability().as_str(),
        }));
        format!("per_native_undo_{digest}").parse().ok()
    }

    pub(crate) fn permits(
        &self,
        root: &Path,
        target: &WorkspaceCheckpointId,
        input: &MessageId,
    ) -> bool {
        self.root == root && &self.target == target && &self.input == input
    }
}
