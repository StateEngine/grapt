//! Timed quit confirmation for the native backend.
//! Copyright 2025 OpenAI. Apache-2.0; see licenses/openai-codex/
//! Grapt: injected elapsed time and an acknowledged normal Session interrupt.
use std::{sync::mpsc, time::Duration};

pub(crate) const CONFIRM: Duration = Duration::from_millis(1500);
// Quit may wait for an earlier resume stop, then confirm its own stop.
// Include both 60-second requests, identity preflights and reply delivery.
pub(crate) const STOP_TIMEOUT: Duration = Duration::from_secs(135);
// An unavoidable close gets a bounded window to confirm its stop, on every
// platform that can report one: a Windows console event or a Unix signal.
pub(crate) const CONSOLE_GRACE: Duration = Duration::from_secs(4);
pub const HINT: &str = "Press Ctrl+C again to exit";

#[derive(Default)]
pub struct Quit {
    pub(crate) armed: Option<Duration>,
    pub(crate) unattached: bool,
    pub(crate) local_exit: bool,
    pub(crate) closing: Option<Duration>,
    pub(crate) stopping: Option<(Duration, mpsc::Receiver<Result<(), String>>)>,
}

impl Quit {
    pub fn hint(&self) -> Option<&'static str> {
        if self.waiting() {
            Some("Stopping session before exit…")
        } else {
            self.armed.map(|_| HINT)
        }
    }

    pub fn waiting(&self) -> bool {
        self.local_exit || self.stopping.is_some() || self.closing.is_some()
    }

    pub fn disarm(&mut self) {
        self.armed = None;
    }

    pub fn tick(&mut self, now: Duration) -> bool {
        if self.armed.is_some_and(|until| now >= until) {
            self.disarm();
            true
        } else {
            false
        }
    }

    pub fn backend_failed(&mut self, unattached: bool) {
        self.unattached = unattached;
    }

    pub fn closing(&self) -> bool {
        self.closing.is_some()
    }
}

#[cfg(test)]
mod tests;
