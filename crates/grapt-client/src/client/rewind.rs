//! Conversation editing is separate from prompt submission and file undo.
// Copyright 2025 OpenAI. Licensed under the Apache License, Version 2.0.
// Modified by Grapt: adapted app_backtrack.rs prompt reopening to the typed
// native API, exact-source reconciliation and bounded durable history reload.
use super::prepared::{Accepted, Cut, Done, PreparedCall, Route, Step};
use super::*;

impl<C: Connection> Client<C> {
    /// Build `/rewind`: the preview of the `prompts`th most recent prompt,
    /// then the cut it selects. Nothing changes before the cut is answered.
    pub fn prepare_rewind(&mut self, prompts: u64) -> Result<PreparedCall, ClientError> {
        let session = self.selected.clone().ok_or(ClientError::NoSelection)?;
        if self.undo.uncertain {
            return Err(ClientError::UndoUnconfirmed);
        }
        if self.rewind_uncertain.is_some() {
            return Err(ClientError::RewindUnconfirmed);
        }
        if self.pending.contains_key(&session) {
            return Err(ClientError::Unconfirmed);
        }
        let route = Route {
            body: Some(crate::wire::encode_rewind_preview(prompts)?),
            ..Route::new(Operation::SessionRewindPreview, Some(&session))
        };
        self.prepare_call(Step::RewindPreview(session.clone()), route)
    }

    /// Apply the preview: next, the cut of exactly the previewed prompt.
    pub(super) fn accept_rewind_preview(
        &mut self,
        session: SessionWireId,
        answer: Result<Vec<u8>, ClientError>,
    ) -> Result<Accepted, ClientError> {
        let bytes = answer?;
        self.still_selected(
            &session,
            "The Session changed before the rewind; nothing was cut.",
        )?;
        let selection = crate::wire::decode_rewind_preview(&bytes)?;
        if selection.session != session || selection.prompt.len() > self.bounds.max_prompt_bytes {
            return Err(ClientError::Body {
                operation: Operation::SessionRewindPreview.operation_id(),
                reason: "selected prompt is foreign or exceeds the composer bound".into(),
            });
        }
        let cut = Cut {
            body: crate::wire::encode_rewind(&selection)?,
            session,
            selection,
            generation: self.selection_generation,
            retried: false,
        };
        self.cut_step(cut).map(Accepted::Next)
    }

    /// Apply the cut. One uncertain answer retries the identical cut, which
    /// the service reconciles; it cannot select another prompt or remove
    /// another exchange. No retry is sent once another selection followed.
    /// Until a verified receipt arrives the rewind stays unconfirmed, even
    /// when the retry is never sent.
    pub(super) fn accept_rewind(
        &mut self,
        mut cut: Cut,
        answer: Result<Vec<u8>, ClientError>,
    ) -> Result<Accepted, ClientError> {
        let bytes = match answer {
            Ok(bytes) => bytes,
            Err(error) if !cut.retried && submission::uncertain(&error) => {
                self.rewind_uncertain = Some(cut.session.clone());
                if self.selection_generation != cut.generation {
                    return Err(ClientError::RewindUnconfirmed);
                }
                cut.retried = true;
                return self.cut_step(cut).map(Accepted::Next);
            }
            Err(_) if cut.retried => return Err(ClientError::RewindUnconfirmed),
            Err(error) => return Err(error),
        };
        if crate::wire::decode_rewound(&bytes, &cut.selection).is_err() {
            self.rewind_uncertain = Some(cut.session);
            return Err(ClientError::RewindUnconfirmed);
        }
        self.rewind_uncertain = None;
        if self.selected.as_ref() != Some(&cut.session) {
            // The cut landed in a Session no longer shown: its stale view
            // goes, and it is rebuilt when that Session is opened again. The
            // reopened prompt is still handed back, never dropped.
            self.views.remove(&cut.session);
            return Ok(Accepted::Done(Done::Rewound(cut.selection.prompt)));
        }
        // Drop buffered frames from the old conversation before rebuilding it.
        self.connection.cancel_read();
        self.recovery.history = None;
        self.reset_history_window();
        self.views.remove(&cut.session);
        // The rebuilt conversation subscribes afresh, never as a resume.
        self.drop_resume();
        self.offer_resume();
        self.connection.resubscribe();
        // The recovery owner reloads the committed cut off the loop, once
        // the stream is proven, without replaying it or losing the prompt.
        self.request_history();
        Ok(Accepted::Done(Done::Rewound(cut.selection.prompt)))
    }

    fn cut_step(&mut self, cut: Cut) -> Result<PreparedCall, ClientError> {
        let session = cut.session.clone();
        let route = Route {
            body: Some(cut.body.clone()),
            ..Route::new(Operation::SessionRewind, Some(&session))
        };
        self.prepare_call(Step::Rewind(Box::new(cut)), route)
    }
}
