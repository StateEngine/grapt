//! One fresh snapshot of the selected backend workspace, never the TUI host.
use super::prepared::{Accepted, Done, Route, Step};
use super::*;
impl<C: Connection> Client<C> {
    pub fn workspace_diff(&self) -> Result<Option<&crate::wire::WorkspaceDiff>, &str> {
        self.workspace_diff
            .as_ref()
            .map(Option::as_ref)
            .map_err(String::as_str)
    }
    /// Build `/diff`'s read as a prepared step. A failure is kept as the
    /// diff's error, which the view shows; the command settles.
    pub fn prepare_workspace_diff(&mut self) -> Accepted {
        let call = (|| {
            let directory = self
                .project
                .as_ref()
                .ok_or(ClientError::NoProject)?
                .worktree
                .clone();
            let route = Route {
                location: Some(&directory),
                ..Route::new(Operation::WorkspaceDiff, None)
            };
            self.prepare_call(Step::WorkspaceDiff, route)
        })();
        match call {
            Ok(call) => Accepted::Next(call),
            Err(error) => self.accept_workspace_diff(Err(error)),
        }
    }

    pub(super) fn accept_workspace_diff(
        &mut self,
        answer: Result<Vec<u8>, ClientError>,
    ) -> Accepted {
        self.workspace_diff = answer
            .and_then(|bytes| Ok(crate::wire::decode_workspace_diff(&bytes)?))
            .map(Some)
            .map_err(|error| error.to_string());
        Accepted::Done(Done::Applied)
    }
}
