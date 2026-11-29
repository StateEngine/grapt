//! Fresh account metadata; usage remains owned by the session projection.
use super::prepared::{Accepted, Done, Route, Step};
use super::*;

impl<C: Connection> Client<C> {
    pub fn status_account(&self) -> Result<Option<&str>, &str> {
        self.status_account
            .as_ref()
            .map(|value| value.as_deref())
            .map_err(String::as_str)
    }

    /// Build `/status`'s reads as prepared steps: the selected Session's
    /// model, then the provider account. Each failure is kept as the
    /// account's error, which the status view shows; the command settles.
    pub fn prepare_status(&mut self) -> Result<Accepted, ClientError> {
        self.request_repository_status();
        match self.selected.clone() {
            Some(session) => {
                let route = Route::new(Operation::SessionGet, Some(&session));
                self.prepare_call(Step::StatusModel(session.clone()), route)
                    .map(Accepted::Next)
            }
            None => Ok(self.prepare_status_account()),
        }
    }

    /// A Session's model is adopted only while that Session is selected.
    pub(super) fn accept_status_model(
        &mut self,
        session: &SessionWireId,
        answer: Result<Vec<u8>, ClientError>,
    ) -> Accepted {
        let installed = answer.and_then(|bytes| {
            if self.selected.as_ref() != Some(session) {
                return Err(ClientError::InvalidInput(
                    "The Session changed before its status was read; run /status again.",
                ));
            }
            self.install_session_model(&bytes)
        });
        match installed {
            Ok(()) => self.prepare_status_account(),
            Err(error) => self.status_failed(&error),
        }
    }

    pub(super) fn accept_status_account(
        &mut self,
        provider: &crate::wire::ProviderWireId,
        answer: Result<Vec<u8>, ClientError>,
    ) -> Accepted {
        self.status_account = answer
            .and_then(|bytes| Ok(crate::wire::decode_provider_account(&bytes, provider)?))
            .map_err(|error| error.to_string());
        Accepted::Done(Done::Applied)
    }

    /// The provider account read, for the project and the chosen model.
    fn prepare_status_account(&mut self) -> Accepted {
        let call = (|| {
            let directory = self
                .project
                .as_ref()
                .ok_or(ClientError::NoProject)?
                .worktree
                .clone();
            let provider = self
                .model
                .as_ref()
                .ok_or(ClientError::SelectionIncomplete)?
                .provider_id
                .clone();
            let route = Route {
                location: Some(&directory),
                ..Route::new(Operation::ProviderList, None)
            };
            self.prepare_call(Step::StatusAccount(provider), route)
        })();
        match call {
            Ok(call) => Accepted::Next(call),
            Err(error) => self.status_failed(&error),
        }
    }

    fn status_failed(&mut self, error: &ClientError) -> Accepted {
        self.status_account = Err(error.to_string());
        Accepted::Done(Done::Applied)
    }
}
