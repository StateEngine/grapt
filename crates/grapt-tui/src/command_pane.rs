//! Bounded read-only command results; no editor or protocol ownership.
use crate::transcript::palette::Palette;
use crossterm::event::KeyCode;
use ratatui::{
    layout::Rect,
    widgets::{Block, Borders, Clear, Paragraph},
    Frame,
};

const MAX_BYTES: usize = 262_144;
const MAX_ROWS: usize = 8_192;
const MAX_WRAPPED: usize = 65_536;
/// Safety details are bounded by bytes alone: each retained row costs at
/// least its line break in the text it came from, and wraps to at most its
/// bytes plus one physical row.
const MAX_SAFETY_ROWS: usize = MAX_BYTES;
const MAX_SAFETY_WRAPPED: usize = 2 * MAX_BYTES;
const TRUNCATED: &str = "[Result truncated in this view]";

pub struct Pane {
    rows: Vec<String>,
    /// The most logical rows this pane keeps, and physical rows it wraps to.
    max_rows: usize,
    max_wrapped: usize,
    wrapped: Vec<String>,
    width: usize,
    scroll: usize,
    page: usize,
}
impl Pane {
    pub fn new(rows: Vec<String>) -> Self {
        Self::bounded(rows, MAX_ROWS, MAX_WRAPPED)
    }

    /// The safety details of an effect that cannot be undone, such as a
    /// rewind's reopened prompt. Bounded by bytes alone, so text within the
    /// byte bound, which every prompt is, is never cut by its line count.
    pub fn safety(rows: Vec<String>) -> Self {
        Self::bounded(rows, MAX_SAFETY_ROWS, MAX_SAFETY_WRAPPED)
    }

    fn bounded(rows: Vec<String>, max_rows: usize, max_wrapped: usize) -> Self {
        let mut kept = Vec::new();
        let mut bytes = 0;
        let mut rows = rows.into_iter().peekable();
        while let Some(row) = rows.next() {
            let mut row = crate::transcript::markdown::literal(&row);
            let remaining = MAX_BYTES.saturating_sub(bytes);
            let truncated = row.len() > remaining;
            if truncated {
                let mut end = remaining;
                while !row.is_char_boundary(end) {
                    end = end.saturating_sub(1);
                }
                row.truncate(end);
            }
            bytes += row.len();
            kept.push(row);
            if truncated
                || ((kept.len() >= max_rows || bytes >= MAX_BYTES) && rows.peek().is_some())
            {
                kept.push(TRUNCATED.into());
                break;
            }
        }
        Self {
            rows: kept,
            max_rows,
            max_wrapped,
            wrapped: Vec::new(),
            width: 0,
            scroll: 0,
            page: 1,
        }
    }
    pub fn replace(&mut self, rows: Vec<String>) -> bool {
        let mut next = Self::bounded(rows, self.max_rows, self.max_wrapped);
        if next.rows == self.rows {
            return false;
        }
        next.scroll = self.scroll;
        *self = next;
        true
    }
    pub fn key(&mut self, key: KeyCode) -> bool {
        match key {
            KeyCode::Esc => return true,
            KeyCode::PageDown => self.scroll = self.scroll.saturating_add(self.page),
            KeyCode::PageUp => self.scroll = self.scroll.saturating_sub(self.page),
            KeyCode::Down => self.scroll = self.scroll.saturating_add(1),
            KeyCode::Up => self.scroll = self.scroll.saturating_sub(1),
            KeyCode::Home => self.scroll = 0,
            KeyCode::End => self.scroll = usize::MAX,
            _ => {}
        }
        false
    }
    pub fn draw(&mut self, frame: &mut Frame<'_>, mut area: Rect, p: Palette) {
        if area.width < 30 || area.height < 7 {
            area = frame.area();
        }
        frame.render_widget(Clear, area);
        let block = Block::default()
            .borders(Borders::ALL)
            .title(" Command result ")
            .style(p.normal());
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let content = Rect {
            height: inner.height.saturating_sub(2),
            ..inner
        };
        let width = usize::from(content.width.max(1));
        if self.width != width {
            self.width = width;
            self.wrapped.clear();
            for row in &self.rows {
                // Each logical row is already bounded. Bound physical rows too
                // so a one-column terminal cannot multiply retained output.
                let wrapped = grapt_client::cells::wrap(row, width);
                self.wrapped.extend(
                    wrapped
                        .into_iter()
                        .take(self.max_wrapped.saturating_sub(self.wrapped.len())),
                );
                if self.wrapped.len() >= self.max_wrapped {
                    self.wrapped.push(TRUNCATED.into());
                    break;
                }
            }
        }
        self.page = usize::from(content.height).saturating_sub(1).max(1);
        self.scroll = self.scroll.min(
            self.wrapped
                .len()
                .saturating_sub(usize::from(content.height)),
        );
        let end = self
            .scroll
            .saturating_add(usize::from(content.height))
            .min(self.wrapped.len());
        frame.render_widget(
            Paragraph::new(self.wrapped[self.scroll..end].join("\n")),
            content,
        );
        frame.render_widget(
            Paragraph::new(format!(
                "Rows {}-{}/{} · PgUp/PgDn\nHome/End · Esc close",
                self.scroll + usize::from(end > self.scroll),
                end,
                self.wrapped.len()
            ))
            .style(p.normal().fg(p.accent)),
            Rect {
                y: content.bottom(),
                height: inner.height.min(2),
                ..inner
            },
        );
    }
}

#[cfg(test)]
mod tests;
