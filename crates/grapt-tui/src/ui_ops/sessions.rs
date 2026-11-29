use crate::{
    backend::{Backend, Command},
    sessions::{Edit, Group, Request},
    ui::Ui,
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui_textarea::TextArea;
use std::time::Duration;

pub fn poll_search(ui: &mut Ui, backend: &Backend, now: Duration) -> bool {
    let Some(picker) = &mut ui.picker else {
        return false;
    };
    let Some(query) = picker.search_due(now) else {
        return false;
    };
    match crate::backend::send(backend, Command::SessionSearch(query.clone())) {
        Ok(()) => picker.requested = Some(query),
        Err(error) => {
            picker.changed = now;
            ui.status = error;
            return true;
        }
    }
    false
}

fn handle_edit(
    key: KeyEvent,
    picker: &mut crate::sessions::Picker,
    ui: &mut Ui,
    backend: &Backend,
) {
    if key.code == KeyCode::Enter
        && !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SHIFT)
    {
        let request = match &picker.edit {
            Some(Edit::Rename { id, input }) if !input.lines()[0].trim().is_empty() => {
                Some(Request::Rename {
                    id: id.clone(),
                    title: input.lines()[0].trim().to_owned(),
                })
            }
            Some(Edit::Delete { id }) => Some(Request::Delete { id: id.clone() }),
            _ => None,
        };
        if let Some(request) = request {
            match crate::backend::send(backend, Command::ManageSession(request.clone())) {
                Ok(()) => picker.pending = Some(request),
                Err(error) => ui.status = error,
            }
        } else {
            ui.status = "Enter a session title".into();
        }
    } else if let Some(Edit::Rename { input, .. }) = &mut picker.edit {
        if key.code != KeyCode::Enter {
            let mut edited = input.clone();
            edited.input(key);
            if edited.lines().len() == 1
                && edited.lines()[0].chars().count() <= 100
                && !edited.lines()[0].chars().any(char::is_control)
            {
                *input = edited;
            }
        }
    }
}

pub fn handle(
    key: KeyEvent,
    ui: &mut Ui,
    backend: &Backend,
    now: Duration,
) -> Result<bool, String> {
    let Some(mut picker) = ui.picker.take() else {
        return Ok(false);
    };
    if picker.pending.is_some() {
        if key.code != KeyCode::Esc {
            ui.picker = Some(picker);
        }
        return Ok(false);
    }
    if key.code == KeyCode::Esc {
        if picker.edit.take().is_some() {
            ui.picker = Some(picker);
        }
        return Ok(false);
    }
    if picker.edit.is_some() {
        handle_edit(key, &mut picker, ui, backend);
        ui.picker = Some(picker);
        return Ok(false);
    }
    let selected = picker.selected(&ui.agents, &ui.session_pins).cloned();
    let previous_query = picker.query.clone();
    match key.code {
        KeyCode::Char('b') if key.modifiers == KeyModifiers::CONTROL => {
            if let Some(id) = selected {
                if let Err(error) = ui.session_pins.toggle(id) {
                    ui.status = error;
                }
            }
        }
        KeyCode::Char('g') if key.modifiers == KeyModifiers::CONTROL => {
            picker.group = match picker.group {
                Group::Date => Group::Directory,
                Group::Directory => Group::Date,
            };
            picker.offset = 0;
        }
        KeyCode::Char('r' | 'd') if key.modifiers == KeyModifiers::CONTROL => {
            if let Some(id) = selected {
                let row = picker
                    .entries(&ui.agents, &ui.session_pins)
                    .into_iter()
                    .find(|a| a.row.id == id);
                if key.code == KeyCode::Char('r') {
                    if let Some(row) = row {
                        let mut input = TextArea::new(vec![row.row.title.clone()]);
                        input.select_all();
                        picker.edit = Some(Edit::Rename {
                            id,
                            input: Box::new(input),
                        });
                    }
                } else {
                    picker.edit = Some(Edit::Delete { id });
                }
            }
        }
        KeyCode::Char('u') if key.modifiers == KeyModifiers::CONTROL => {
            picker.clear_filter(&ui.agents, &ui.session_pins)
        }
        KeyCode::Enter => {
            if let Some(id) = selected {
                match ui.select_view(backend, id) {
                    Ok(()) => {
                        ui.navigation.reset();
                        return Ok(false);
                    }
                    Err(error) => ui.status = error,
                }
            } else {
                ui.status = "Selected session is no longer available".into();
            }
        }
        _ if !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
        {
            picker.key(key.code, &ui.agents, &ui.session_pins)
        }
        _ => {}
    }
    if picker.query != previous_query {
        picker.schedule(now);
    }
    ui.picker = Some(picker);
    Ok(false)
}
