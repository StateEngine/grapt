use crate::{bridge::Bridge, config::Config};
use grapt_client::{
    wire::{PermissionReplyChoice, SessionWireId, Spelled},
    Bounds, Client, PermissionAsk, SessionSummary,
};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};

pub(super) mod commands;
mod diff_labels;
mod driver;
use driver::serve;
mod family;
mod first_prompt;
mod followups;
pub use family::{Context, Preview};
mod forms;
mod idle;
mod import;
mod interrupt;
mod rows;
#[cfg(test)]
use idle::{wait, wake_delay};
mod publish;
mod reads;
pub use publish::{heartbeat, CommandId, Handoff, Link, QuitReply, LAG_AFTER};
mod view;
pub use view::{Failure, Outcome, Settled, Update};
mod activity;
mod sessions;
#[cfg(test)]
use activity::{selected_activity, selected_running};
mod catalog;
#[cfg(test)]
pub(super) use catalog::CatalogRefresh;
mod closing;
mod command_lane;
mod pages;
mod setup;
mod step;

#[derive(Debug)]
pub enum Command {
    Form(grapt_tui_forms::Request),
    SessionSearch(String),
    ManageSession(crate::sessions::Request),
    Submit(String),
    SubmitImages(crate::images::Prompt),
    Followup(crate::followups::Request),
    StartupPrompt(String),
    StartupRead,
    Retry(String),
    Select(Selection),
    Reply(PermissionAsk, PermissionReplyChoice),
    RevokeGrant(crate::grants::Request),
    /// Stops the selected Session. It carries the execution the operator saw
    /// running when they pressed the key, so a stop that lands after that
    /// execution ended cannot stop the next one; `None` stops whatever runs.
    Interrupt(Option<grapt_client::wire::ExecutionWireId>),
    /// As `Interrupt`, then resumes admitted input once the execution settles.
    InterruptAndResume(Option<grapt_client::wire::ExecutionWireId>),
    InterruptSession(grapt_client::wire::SessionWireId),
    Quit(SyncSender<Result<(), String>>),
    Models,
    RefreshModels,
    Commands,
    Roster,
    ChooseAgent(grapt_client::wire::AgentWireId),
    Model(grapt_client::wire::ModelRow),
    Browse(grapt_client::client::HistoryMove),
}

#[derive(Debug)]
pub struct Selection {
    pub id: SessionWireId,
}

pub use crate::ids::Agent;

pub struct Backend {
    /// Unbounded: only human-originated commands queue here. The one command
    /// the UI generates on its own, the model refresh, is a coalesced flag.
    pub commands: Sender<(CommandId, Command)>,
    pub updates: Handoff,
    pub wake: SyncSender<()>,
}

/// Hand a human-originated command to the backend. It never waits and never
/// drops: the intake is unbounded, and its depth shows with the footer's lag.
pub fn send(backend: &Backend, command: Command) -> Result<(), String> {
    send_tracked(backend, command).map(|_| ())
}

/// Ask the backend to quit. Quit never queues behind other commands.
pub fn request_quit(backend: &Backend, reply: QuitReply) -> Result<(), String> {
    backend.updates.request_quit(reply)?;
    if let Err(mpsc::TrySendError::Disconnected(())) = backend.wake.try_send(()) {
        return Err("Service worker stopped; draft kept".to_owned());
    }
    Ok(())
}

/// As `send`, returning the identity minted for the command, by which its
/// results are matched when they come back.
pub fn send_tracked(backend: &Backend, command: Command) -> Result<CommandId, String> {
    backend.updates.handed();
    let (id, command) = backend.updates.envelope(command);
    if backend.commands.send((id, command)).is_err() {
        backend.updates.received();
        return Err("Service worker stopped; draft kept".to_owned());
    }
    let _ = backend.wake.try_send(());
    Ok(id)
}

impl Backend {
    pub fn start(config: Config, ui_wake: SyncSender<()>) -> Result<Self, String> {
        let (commands, rx) = mpsc::channel();
        let updates = Handoff::default();
        let (wake, ready) = mpsc::sync_channel(1);
        let worker_wake = wake.clone();
        let handoff = updates.clone();
        let _worker = std::thread::Builder::new()
            .name("tui-r-protocol".into())
            .spawn(move || {
                if let Err(error) = run(config, rx, &handoff, ready, worker_wake, &ui_wake) {
                    handoff.fail(error);
                    let _ = ui_wake.try_send(());
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(Self {
            commands,
            updates,
            wake,
        })
    }

    /// Take the pending view, waking the backend to build the next one.
    pub fn take_update(&self) -> Option<Result<Update, Failure>> {
        let taken = self.updates.take();
        if taken.is_some() {
            let _ = self.wake.try_send(());
        }
        taken
    }
}

fn run(
    config: Config,
    commands: Receiver<(CommandId, Command)>,
    updates: &Handoff,
    ready: Receiver<()>,
    wake: SyncSender<()>,
    ui_wake: &SyncSender<()>,
) -> Result<(), Failure> {
    let bounds = Bounds {
        max_retained_slices: 50_000,
        max_slice_bytes: 65_536,
        max_message_pages: 2_000,
        max_pending_events: 32,
        ..Bounds::PRODUCTION
    };
    let peer = Bridge::open(config.clone(), bounds, wake.clone()).map_err(|message| Failure {
        message,
        unattached: true,
    })?;
    serve(
        config,
        commands,
        updates,
        ready,
        wake,
        ui_wake,
        Client::new(peer, bounds),
    )
    .map_err(|message| Failure {
        message,
        unattached: false,
    })
}

#[cfg(test)]
mod tests;
