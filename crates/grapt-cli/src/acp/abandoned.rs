//! Prompt turns a closed connection leaves behind on a shared service.
//!
//! A turn keeps running on the service after its ACP client goes away, so a
//! client replaced mid-turn would leave its turn active beside its successor.
//! The connection owns each turn from the moment the service admits its
//! prompt until the client sees it settle, and stops what it still owns as it
//! closes.

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use grapt_types::{ExecutionId, SessionId};
use serde_json::Value;
use tokio::task::JoinSet;
use tokio::time::Instant;

use super::diagnostics::DiagnosticOutput;
use crate::ApiClient;

/// How long a closing connection waits for all of its stops together. An
/// unreachable service must not hold the exit.
const STOP_WAIT: Duration = Duration::from_secs(5);

/// One admitted turn: its input, once the admission named it, and its
/// execution, once the service started one for that input.
#[derive(Debug)]
pub(super) struct OwnedTurn {
    input: Option<String>,
    execution: Option<ExecutionId>,
}

/// The turns this connection's prompts were admitted for and have not seen
/// settle. A prompt that fails after admission keeps its turn here: it may
/// still be running on the service.
#[derive(Debug, Default)]
pub(super) struct OwnedTurns(Mutex<BTreeMap<SessionId, OwnedTurn>>);

impl OwnedTurns {
    /// The service admitted a prompt on `session`; `input` is absent when the
    /// admission could not be read.
    pub(super) fn admitted(&self, session: &SessionId, input: Option<&str>) {
        let turn = OwnedTurn {
            input: input.map(str::to_owned),
            execution: None,
        };
        self.lock().insert(session.clone(), turn);
    }

    /// Record the execution a `session.execution.started` event names for
    /// `input`'s turn.
    pub(super) fn started(&self, session: &SessionId, input: &str, data: &BTreeMap<String, Value>) {
        let execution = data
            .get("executionID")
            .and_then(Value::as_str)
            .and_then(|id| ExecutionId::new(id.to_owned()));
        if let Some(turn) = self.lock().get_mut(session) {
            if turn.input.as_deref() == Some(input) && execution.is_some() {
                turn.execution = execution;
            }
        }
    }

    /// `input`'s turn settled where the client saw it.
    pub(super) fn settled(&self, session: &SessionId, input: &str) {
        let mut turns = self.lock();
        if turns.get(session).and_then(|turn| turn.input.as_deref()) == Some(input) {
            turns.remove(session);
        }
    }

    pub(super) fn take(&self) -> Vec<(SessionId, Option<ExecutionId>)> {
        std::mem::take(&mut *self.lock())
            .into_iter()
            .map(|(session, turn)| (session, turn.execution))
            .collect()
    }

    fn lock(&self) -> MutexGuard<'_, BTreeMap<SessionId, OwnedTurn>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Stop every owned turn at once, so one stalled stop cannot starve another,
/// within [`STOP_WAIT`] in total. A turn whose execution is known is stopped
/// by that execution alone; one admitted but not yet started, by its session.
/// Every stop that fails or does not finish is named on `diagnostics`.
pub(super) async fn stop(
    client: &ApiClient,
    diagnostics: &DiagnosticOutput,
    turns: Vec<(SessionId, Option<ExecutionId>)>,
) {
    let deadline = Instant::now() + STOP_WAIT;
    let mut pending = BTreeMap::new();
    let mut stops = JoinSet::new();
    for (session, execution) in turns {
        let client = client.clone();
        let id = stops
            .spawn({
                let session = session.clone();
                async move { client.interrupt_turn(&session, execution.as_ref()).await }
            })
            .id();
        pending.insert(id, session);
    }
    while !stops.is_empty() {
        let Ok(joined) = tokio::time::timeout_at(deadline, stops.join_next_with_id()).await else {
            break;
        };
        let (id, outcome) = match joined {
            Some(Ok((id, outcome))) => (id, outcome.map_err(|error| error.to_string())),
            Some(Err(error)) => (error.id(), Err("the stop task ended abnormally".to_owned())),
            None => break,
        };
        let session = pending.remove(&id);
        if let (Some(session), Err(reason)) = (session, outcome) {
            diagnostics.send(format!(
                "ACP connection closed; stopping session {session} failed: {reason}"
            ));
        }
    }
    stops.abort_all();
    for session in pending.into_values() {
        diagnostics.send(format!(
            "ACP connection closed; session {session} was not stopped within {}s",
            STOP_WAIT.as_secs()
        ));
    }
}

#[cfg(all(test, feature = "loopback-testkit"))]
#[path = "abandoned_tests.rs"]
mod tests;
