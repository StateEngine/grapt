use crate::clipboard::{Action, Content, Request, Worker};
use crate::ui::Ui;
use std::{sync::mpsc, time::Duration};

pub fn poll(worker: &mut Worker, ui: &mut Ui, now: Duration) -> bool {
    let mut changed = ui.clipboard.tick(now);
    if worker.pasting
        && ((!ui.mentions_enabled() && !(ui.connect.accepts_input() && ui.permission.is_none()))
            || ui.quit.waiting())
    {
        worker.pasting = false;
        ui.clipboard.epoch = ui.clipboard.epoch.saturating_add(1);
        ui.clipboard
            .notice("Paste cancelled: composer is not active", now);
        changed = true;
    }
    let reply = match worker.replies.try_recv() {
        Ok(reply) => Some(reply),
        Err(mpsc::TryRecvError::Disconnected) if worker.busy => {
            worker.busy = false;
            worker.pasting = false;
            ui.clipboard.notice("Clipboard unavailable", now);
            changed = true;
            None
        }
        Err(_) => None,
    };
    if let Some(reply) = reply {
        worker.busy = false;
        worker.pasting = false;
        if reply.epoch == ui.clipboard.epoch {
            match reply.result {
                Ok(None) => ui.clipboard.notice("Copied", now),
                Ok(Some(content))
                    if (ui.mentions_enabled()
                        || (ui.connect.accepts_input() && ui.permission.is_none()))
                        && !ui.quit.waiting() =>
                {
                    match content {
                        Content::Text(text) => {
                            crate::ui::paste(&text, ui);
                        }
                        Content::Literal(text) => {
                            if ui.connect.visible() {
                                ui.connect.paste(&text);
                            } else {
                                crate::ui::insert_paste(&text, ui);
                            }
                        }
                        Content::Image(_, _) if ui.connect.visible() => {
                            ui.clipboard.notice("Paste a text credential here", now)
                        }
                        Content::Image(image, draft) => match ui.images.add(image) {
                            Ok(()) => {
                                if let Some(draft) = draft {
                                    ui.recall.replace_if_unchanged(&draft, "", &mut ui.composer);
                                }
                                ui.clipboard
                                    .notice("Image attached; Up at start selects it", now);
                            }
                            Err(error) => ui.clipboard.notice(error, now),
                        },
                    }
                }
                Ok(Some(_)) => ui
                    .clipboard
                    .notice("Paste cancelled: composer is not active", now),
                Err(error) => ui.clipboard.notice(&error, now),
            }
            changed = true;
        }
    }
    if let Some(action) = ui.clipboard.take_request() {
        if worker.busy {
            ui.clipboard.notice("Clipboard busy; try again", now);
        } else {
            worker.pasting = matches!(
                &action,
                Action::Paste | Action::Attach { .. } | Action::PastedPath { .. }
            );
            if worker
                .requests
                .try_send(Request {
                    epoch: ui.clipboard.epoch,
                    action,
                })
                .is_ok()
            {
                worker.busy = true;
            } else {
                worker.pasting = false;
                ui.clipboard.notice("Clipboard unavailable", now);
            }
        }
        changed = true;
    }
    changed
}
