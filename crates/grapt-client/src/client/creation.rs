//! Delay a cached new conversation's write until the user sends its draft.
use super::prepared::{Accepted, Done, Made, PreparedCall, Route, Step};
use super::*;

#[derive(Debug, Default)]
pub(super) enum Draft {
    #[default]
    Inactive,
    Ready,
    Unconfirmed,
}

impl<C: Connection> Client<C> {
    /// Start a NEW session at an explicit backend directory on the independent
    /// operator lane. Poll with `poll_worktree`; never relocate a saved session.
    pub fn create_session_in(
        &mut self,
        directory: &str,
    ) -> Result<Option<Vec<String>>, ClientError> {
        if directory.is_empty() || directory.len() > 4096 || directory.chars().any(char::is_control)
        {
            return Err(ClientError::InvalidInput(
                "Use /worktree open <absolute backend checkout path>, within 4096 bytes.",
            ));
        }
        // The backend may run on another OS: validate spelling only, never
        // canonicalize or join against the TUI host's current directory.
        if !absolute_backend_directory(directory) {
            return Err(ClientError::InvalidInput(
                "/worktree open requires an absolute backend path; use the path printed by create.",
            ));
        }
        let body = self.session_create_body_in(directory)?;
        self.begin_worktree_request(Operation::SessionCreate, body, None)
    }

    pub(super) fn session_create_body_in(&self, directory: &str) -> Result<Vec<u8>, ClientError> {
        if !self.ready_to_chat() {
            return Err(ClientError::SelectionIncomplete);
        }
        let (Some(agent), Some(model)) = (self.agent.as_ref(), self.model.as_ref()) else {
            return Err(ClientError::SelectionIncomplete);
        };
        Ok(crate::wire::encode_session_create_choice(
            agent,
            &model.id,
            &model.provider_id,
            directory,
            model.variant.as_ref(),
        )?)
    }

    pub(super) fn select_created_session(
        &mut self,
        bytes: &[u8],
    ) -> Result<SessionWireId, ClientError> {
        let id = crate::wire::decode_session(bytes)?.id;
        self.refresh_sessions()?;
        // Creation already saved the exact current model and effort atomically.
        let effort = self.launch_effort.take();
        let result = self.select(&id);
        self.launch_effort = effort;
        result?;
        Ok(id)
    }

    pub fn create_draft_session(&mut self) -> Result<(), String> {
        if !self.draft_ready()? {
            return Ok(());
        }
        self.create_session().map_err(draft_unfinished)?;
        self.draft_creation = Draft::Inactive;
        Ok(())
    }

    /// Build the draft's Session creation as prepared steps: the create, the
    /// Session list, then the open. Settled at once when no draft waits. A
    /// refusal before the create is the draft's notice; a step's failure is
    /// told through [`draft_unfinished`].
    pub fn prepare_draft_session(&mut self) -> Result<Accepted, String> {
        if !self.draft_ready()? {
            return Ok(Accepted::Done(Done::Applied));
        }
        // The draft stays ready until the creation is answered: a step the
        // host never sends leaves nothing uncertain.
        self.prepare_create_session()
            .map(Accepted::Next)
            .map_err(draft_unfinished)
    }

    /// Build `/new`: the create, the Session list, then entering the new
    /// Session with the current project, agent and model.
    pub fn prepare_create_session(&mut self) -> Result<PreparedCall, ClientError> {
        let body = self.launch_create_body()?;
        if self.worktree.creation_uncertain {
            return Err(ClientError::Worktree(self.worktree_uncertainty()));
        }
        let route = Route {
            body: Some(body),
            ..Route::new(Operation::SessionCreate, None)
        };
        let generation = self.selection_generation;
        self.prepare_call(Step::Create(generation), route)
    }

    /// Whether the draft still needs its Session, refused with the draft's
    /// notice when it cannot be created now.
    fn draft_ready(&mut self) -> Result<bool, String> {
        if self.selected.is_some() || matches!(self.draft_creation, Draft::Inactive) {
            return Ok(false);
        }
        if matches!(self.draft_creation, Draft::Unconfirmed) {
            return Err("Session creation is unconfirmed. Draft kept; open Sessions to choose it before sending.".into());
        }
        if !self.ready_to_chat() {
            return Err("Draft kept. Choose an agent and model after the catalog loads.".into());
        }
        // Resolve an explicit launch override against the cached offers before
        // encoding the creation. An unsupported choice keeps the draft and may
        // become available when the background catalog arrives.
        self.apply_launch_effort()
            .map_err(|error| error.to_string())?;
        Ok(true)
    }

    /// Apply a creation's answer: next, the Session list. Until the
    /// open installs the Session, the creation stays unconfirmed.
    pub(super) fn accept_create(
        &mut self,
        generation: u64,
        answer: Result<Vec<u8>, ClientError>,
    ) -> Result<Accepted, ClientError> {
        // This classification belongs to the creation request itself. A failed
        // list or attachment AFTER a successful create cannot make it unsent.
        let unsent = answer.as_ref().is_err_and(definitely_unsent);
        if matches!(self.draft_creation, Draft::Ready) && !unsent {
            self.draft_creation = Draft::Unconfirmed;
        }
        let session = crate::wire::decode_session(&answer?)?.id;
        let made = Made {
            session,
            generation,
        };
        self.unmoved(&made)?;
        self.enter_made(made).map(Accepted::Next)
    }

    /// Enter a Session the service made from the current choices, such as
    /// a fork of the selected one: the Session list, then its subagent
    /// model. The current project, agent and model are kept.
    /// It is entered only while the selection it began from holds.
    pub fn prepare_enter_created(
        &mut self,
        session: &SessionWireId,
    ) -> Result<PreparedCall, ClientError> {
        let made = Made {
            session: session.clone(),
            generation: self.selection_generation,
        };
        self.enter_made(made)
    }

    fn enter_made(&mut self, made: Made) -> Result<PreparedCall, ClientError> {
        let route = Route::new(Operation::SessionList, None);
        self.prepare_call(Step::Created(made), route)
    }

    /// A made Session is entered only in the selection generation it began
    /// in: a Session, worktree or project chosen meanwhile, even the same one
    /// again, is never replaced, and its catalog is never overwritten.
    fn unmoved(&self, made: &Made) -> Result<(), ClientError> {
        if self.selection_generation == made.generation {
            Ok(())
        } else {
            Err(ClientError::InvalidInput(
                "The selection changed before the new Session was entered; open it from Sessions.",
            ))
        }
    }

    /// Apply the Session list read after a creation: next, its subagent
    /// model.
    pub(super) fn accept_created(
        &mut self,
        made: Made,
        answer: Result<Vec<u8>, ClientError>,
    ) -> Result<Accepted, ClientError> {
        let bytes = answer?;
        self.unmoved(&made)?;
        self.accept_sessions(&bytes)?;
        let session = made.session.clone();
        let route = Route::new(Operation::SessionSubagentModelGet, Some(&session));
        self.prepare_call(Step::CreatedSubagents(made), route)
            .map(Accepted::Next)
    }

    /// Enter the created Session. Creation saved the current project, agent
    /// and model, so they are kept as they are: a saved Session's open
    /// would rebind the catalog and could drop them.
    pub(super) fn accept_created_subagents(
        &mut self,
        made: Made,
        answer: Result<Vec<u8>, ClientError>,
    ) -> Result<Accepted, ClientError> {
        self.unmoved(&made)?;
        let session = &made.session;
        let subagents = answer.and_then(|bytes| Ok(crate::wire::decode_subagent_model(&bytes)?));
        // Entering clears the model; the creation saved exactly this one.
        let model = self.model.clone();
        let entered = match subagents {
            Ok(subagents) => self.enter_opened(session, subagents),
            // The Session exists: enter it anyway, as a failed optional read
            // never keeps the user out of what was created.
            Err(error) => self.enter_session(session).and_then(|()| {
                self.request_history();
                Err(error)
            }),
        };
        if self.selected.as_ref() == Some(session) {
            self.model = model;
        }
        entered?;
        self.draft_creation = Draft::Inactive;
        Ok(Accepted::Done(Done::Applied))
    }

    /// The creation body for the launch directory, or the project's own.
    pub(super) fn launch_create_body(&self) -> Result<Vec<u8>, ClientError> {
        if !self.ready_to_chat() {
            return Err(ClientError::SelectionIncomplete);
        }
        let project = self.project.as_ref().ok_or(ClientError::NoProject)?;
        let directory = self
            .launch_directory
            .as_ref()
            .filter(|_| self.launch_project.as_ref() == Some(project))
            .unwrap_or(&project.worktree);
        self.session_create_body_in(directory)
    }

    pub(super) fn create_request(&mut self, body: Vec<u8>) -> Result<Vec<u8>, ClientError> {
        if self.worktree.creation_uncertain {
            return Err(ClientError::Worktree(self.worktree_uncertainty()));
        }
        let draft = matches!(self.draft_creation, Draft::Ready);
        if draft {
            self.draft_creation = Draft::Unconfirmed;
        }
        let result = self.ingest(Operation::SessionCreate, None, None, Some(body), None, None);
        // This classification belongs to the creation request itself. A failed
        // list or attachment AFTER a successful create cannot make it unsent.
        if draft && result.as_ref().is_err_and(definitely_unsent) {
            self.draft_creation = Draft::Ready;
        }
        result
    }
}

pub(super) fn absolute_backend_directory(directory: &str) -> bool {
    let bytes = directory.as_bytes();
    directory.starts_with('/')
        || directory.starts_with("\\\\")
        || (bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && matches!(bytes[2], b'/' | b'\\'))
}

/// The notice a draft's Session creation leaves when one of its steps fails.
pub fn draft_unfinished(error: ClientError) -> String {
    format!("Draft kept; session creation could not finish: {error}")
}

fn definitely_unsent(error: &ClientError) -> bool {
    matches!(
        error,
        ClientError::Transport(
            TransportError::NotConnected
                | TransportError::Unavailable { .. }
                | TransportError::Io { .. }
                | TransportError::Contract(_)
        )
    )
}
