//! Conversation branching uses the normal selection and history owners.
// Copyright 2025 OpenAI. Licensed under the Apache License, Version 2.0.
// Modified by Grapt: selected-prompt forks through the typed native API.
use super::prepared::{Accepted, Branch, Done, PreparedCall, Route, Step};
use super::*;

impl<C: Connection> Client<C> {
    /// Build `/fork`. None forks the latest history; Some(n) first previews
    /// the nth most recent initial prompt, forks before it and stages it for
    /// editing, without submitting it. The child is opened as a separate
    /// command once the fork is confirmed.
    pub fn prepare_fork(&mut self, prompts: Option<u64>) -> Result<PreparedCall, ClientError> {
        let parent = self.selected.clone().ok_or(ClientError::NoSelection)?;
        if self.pending.contains_key(&parent) {
            return Err(ClientError::Unconfirmed);
        }
        let Some(prompts) = prompts else {
            if self.view().is_some_and(|view| {
                matches!(
                    view.execution,
                    crate::projection::ExecutionState::Running { .. }
                )
            }) {
                return Err(ClientError::Body {
                    operation: Operation::SessionFork.operation_id(),
                    reason: "Wait for the response, or use /fork n to select an earlier prompt."
                        .into(),
                });
            }
            let body = crate::wire::encode_fork(None)?;
            return self.fork_step(
                Branch {
                    parent,
                    prompt: None,
                },
                body,
            );
        };
        let route = Route {
            body: Some(crate::wire::encode_rewind_preview(prompts)?),
            ..Route::new(Operation::SessionRewindPreview, Some(&parent))
        };
        self.prepare_call(Step::ForkPreview(parent.clone()), route)
    }

    /// Apply the preview: next, the fork before the previewed prompt.
    pub(super) fn accept_fork_preview(
        &mut self,
        parent: SessionWireId,
        answer: Result<Vec<u8>, ClientError>,
    ) -> Result<Accepted, ClientError> {
        let bytes = answer?;
        self.still_selected(
            &parent,
            "The Session changed before the fork; nothing was forked.",
        )?;
        let selected = crate::wire::decode_rewind_preview(&bytes)?;
        if selected.session != parent || selected.prompt.len() > self.bounds.max_prompt_bytes {
            return Err(ClientError::Body {
                operation: Operation::SessionFork.operation_id(),
                reason: "fork selection is foreign or exceeds the composer bound".into(),
            });
        }
        let body = crate::wire::encode_fork(Some(&selected.before))?;
        let branch = Branch {
            parent,
            prompt: Some(selected.prompt),
        };
        self.fork_step(branch, body).map(Accepted::Next)
    }

    /// Apply the fork's receipt. Once a child is known it is reported even
    /// if opening it later fails, so a retry never forks twice.
    pub(super) fn accept_fork(
        &mut self,
        branch: Branch,
        answer: Result<Vec<u8>, ClientError>,
    ) -> Result<Accepted, ClientError> {
        let row = crate::wire::decode_session(&answer?)?;
        if row.id == branch.parent || row.parent.as_ref() != Some(&branch.parent) {
            return Err(ClientError::Body {
                operation: Operation::SessionFork.operation_id(),
                reason: "fork receipt names a different parent or reuses its Session".into(),
            });
        }
        Ok(Accepted::Done(Done::Forked {
            session: row.id,
            parent: branch.parent,
            prompt: branch.prompt,
        }))
    }

    fn fork_step(&mut self, branch: Branch, body: Vec<u8>) -> Result<PreparedCall, ClientError> {
        let parent = branch.parent.clone();
        let route = Route {
            body: Some(body),
            ..Route::new(Operation::SessionFork, Some(&parent))
        };
        self.prepare_call(Step::Fork(Box::new(branch)), route)
    }
}
