use crate::backend::{request_quit, send, Backend, Command};
use crate::quit::{Quit, CONFIRM, CONSOLE_GRACE, STOP_TIMEOUT};
use crate::ui::{self, Ui};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use std::{sync::mpsc, time::Duration};

pub fn request(quit: &mut Quit, backend: &Backend, now: Duration) -> Result<(), String> {
    if quit.unattached {
        quit.disarm();
        quit.local_exit = true;
        return Ok(());
    }
    if quit.stopping.is_none() {
        let (reply, result) = mpsc::sync_channel(1);
        request_quit(backend, reply)?;
        quit.disarm();
        quit.stopping = Some((now.saturating_add(STOP_TIMEOUT), result));
    }
    Ok(())
}

pub fn close_console(quit: &mut Quit, backend: &Backend, now: Duration) {
    quit.closing
        .get_or_insert(now.saturating_add(CONSOLE_GRACE));
    quit.disarm();
    let _ = request(quit, backend, now);
}

pub fn poll(quit: &mut Quit, backend: &Backend, now: Duration) -> Option<Result<(), String>> {
    if std::mem::take(&mut quit.local_exit) {
        return Some(Ok(()));
    }
    if let Some(until) = quit.closing {
        if now >= until {
            quit.stopping = None;
            return Some(Err(
                "Console closing: session stop acknowledgement timed out".into(),
            ));
        }
        if quit.stopping.is_none() && request(quit, backend, now).is_err() {
            return None;
        }
    }
    let (until, reply) = quit.stopping.as_ref()?;
    let result = match reply.try_recv() {
        Ok(result) => result,
        Err(mpsc::TryRecvError::Empty) if now < *until => return None,
        Err(mpsc::TryRecvError::Empty) => {
            Err("Stopping session timed out; terminal kept open".into())
        }
        Err(mpsc::TryRecvError::Disconnected) => {
            Err("Session stop was not confirmed; terminal kept open".into())
        }
    };
    quit.stopping = None;
    Some(result)
}

pub fn console_interrupt(ui: &mut Ui, backend: &Backend, now: Duration) {
    ui.quit.disarm();
    let event = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
    let _ = key(event, ui, backend, now);
}

/// Consume Ctrl+C before overlay routing. Repeat events never confirm a quit.
pub fn key(key: KeyEvent, ui: &mut Ui, backend: &Backend, now: Duration) -> Option<bool> {
    if ui.quit.waiting() {
        return Some(false);
    }
    let control_c = matches!(key.code, KeyCode::Char('c' | 'C'))
        && key.modifiers.contains(KeyModifiers::CONTROL)
        && !key.modifiers.contains(KeyModifiers::ALT);
    if !control_c {
        ui.quit.disarm();
        return None;
    }
    if key.kind != KeyEventKind::Press {
        return Some(false);
    }
    if ui.connect.visible() {
        ui.clipboard.reset();
        ui.connect
            .key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        return Some(false);
    }
    if ui.command_palette.take().is_some() || ui.settings.take().is_some() {
        ui.clipboard.reset();
        return Some(false);
    }
    ui.launch.cancel();
    if ui.quit.armed.is_some_and(|until| now < until) {
        ui.quit.disarm();
        return Some(true);
    }
    ui.quit.armed = Some(now.saturating_add(CONFIRM));
    if ui.views.loading() {
        return Some(false);
    }
    if ui.running() || ui.pending.is_some() {
        ui.followups.pause();
        if let Err(error) = send(backend, Command::Interrupt(ui.live_execution.clone())) {
            ui.status = error;
        }
    } else {
        ui.recall.cancel(&mut ui.composer);
        if !ui::draft(ui).is_empty() {
            ui.composer.edit(|area| {
                area.clear();
            });
            ui.recall.edited();
        }
    }
    Some(false)
}
