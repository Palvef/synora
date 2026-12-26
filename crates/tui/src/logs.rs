use super::*;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

// Keep the position relative to the tail. Once the operator scrolls away,
// pin the displayed lines even when the server's rolling window advances.
impl App {
    pub(super) fn reset_log(&mut self) {
        self.follow_log();
        self.log_search.clear();
    }

    pub(super) fn follow_log(&mut self) {
        self.log_paused = None;
        self.log_offset = 0;
        self.log_x = 0;
    }

    fn source<'a>(&'a self, snap: &'a Snapshot) -> &'a [String] {
        if self.selected_name.is_some() && self.selected_name == snap.log_job {
            self.log_paused.as_deref().unwrap_or(&snap.log_lines)
        } else {
            &[]
        }
    }

    fn log_query(&self) -> &str {
        if matches!(self.input, Input::FindLog) {
            self.input_buf.trim()
        } else {
            &self.log_search
        }
    }

    fn log_rows<'a>(&'a self, snap: &'a Snapshot) -> Vec<&'a str> {
        let pattern = self.log_query().to_lowercase();
        let mut rows = Vec::new();
        for line in self.source(snap) {
            if !pattern.is_empty() && !line.to_lowercase().contains(&pattern) {
                continue;
            }
            if self.log_wrap {
                wrap_line(line, self.log_width.max(2), &mut rows);
            } else {
                rows.push(line.as_str());
            }
        }
        rows
    }

    pub(super) fn scroll_log(&mut self, key: KeyCode, snap: &Snapshot) {
        if key == KeyCode::End || (key == KeyCode::Char(' ') && self.log_paused.is_some()) {
            self.follow_log();
            return;
        }
        if self.source(snap).is_empty() {
            return;
        }
        if self.log_paused.is_none() {
            self.log_paused = Some(snap.log_lines.clone());
        }
        let max_offset = self.log_rows(snap).len().saturating_sub(self.page);
        let old = self.log_offset.min(max_offset);
        self.log_offset = match key {
            KeyCode::Home => max_offset,
            KeyCode::PageUp => old.saturating_add(self.page.saturating_sub(1).max(1)),
            KeyCode::PageDown => old.saturating_sub(self.page.saturating_sub(1).max(1)),
            KeyCode::Char('k') => old.saturating_add(1),
            KeyCode::Char('j') => old.saturating_sub(1),
            KeyCode::Left | KeyCode::Right => {
                self.log_wrap = false;
                let end = self
                    .source(snap)
                    .iter()
                    .map(|s| s.width())
                    .max()
                    .unwrap_or_default()
                    .saturating_sub(self.log_width);
                let step = (self.log_width / 2).max(1);
                self.log_x = if key == KeyCode::Right {
                    (self.log_x + step).min(end)
                } else {
                    self.log_x.saturating_sub(step)
                };
                old
            }
            _ => old,
        }
        .min(max_offset);
        if self.log_offset == 0 && matches!(key, KeyCode::PageDown | KeyCode::Char('j')) {
            self.follow_log();
        }
    }
}

pub(super) fn render_logs(f: &mut Frame, app: &App, snap: &Snapshot, area: Rect) {
    let Some(job) = app.selected_job(snap) else {
        empty(f, area, "Logs", "No job selected. Esc returns to jobs.");
        return;
    };
    let rows = app.log_rows(snap);
    let height = usize::from(area.height.saturating_sub(2));
    let offset = app.log_offset.min(rows.len().saturating_sub(height));
    let end = rows.len().saturating_sub(offset);
    let start = end.saturating_sub(height);
    let error = snap.panel_failure(&Panel::Logs(job.name.clone()));
    let mode = if error.is_some() {
        "STALE"
    } else if app.log_paused.is_some() {
        "PAUSED"
    } else {
        "LIVE"
    };
    let mut title = format!("Logs  {}  {mode}", job.name);
    if app.log_wrap {
        title.push_str("  wrap");
    }
    if app.log_x > 0 {
        title.push_str(&format!("  col {}", app.log_x + 1));
    }
    if !app.log_query().is_empty() {
        title.push_str(&format!("  /{}", app.log_query()));
    }
    if rows.is_empty() {
        empty(
            f,
            area,
            &title,
            error.unwrap_or_else(|| {
                if snap.log_job.as_ref() != Some(&job.name) {
                    "Fetching the latest log…"
                } else if !app.log_query().is_empty() {
                    "No matching lines. Esc clears the filter."
                } else {
                    "No log lines yet."
                }
            }),
        );
        return;
    }
    let mut lines = Vec::with_capacity(height);
    for line in &rows[start..end] {
        let label = if line.contains("ERROR") || line.contains("failed:") || line.contains("fatal:")
        {
            Style::default().fg(Color::LightRed)
        } else if line.contains("WARN") || line.contains("warning:") {
            Style::default().fg(Color::Yellow)
        } else {
            Style::default()
        };
        let text = skip_columns(line, app.log_x);
        lines.push(Line::styled(text, label));
    }
    let block = panel(&title).title_bottom(
        Line::from(format!(" {}–{}/{} ", start + 1, end, rows.len())).right_aligned(),
    );
    f.render_widget(Paragraph::new(lines).block(block), area);
}

/// Wrap at whitespace when possible, otherwise split long paths at a
/// character boundary. Retain the entire line, including indentation.
pub(super) fn wrap_line<'a>(text: &'a str, width: usize, rows: &mut Vec<&'a str>) {
    let mut from = 0;
    let mut used = 0;
    let mut last_space = None;
    for (i, ch) in text.char_indices() {
        let cols = ch.width().unwrap_or(0);
        if used + cols > width.max(2) {
            let (end, consumed) = last_space.take().unwrap_or((i, used));
            rows.push(&text[from..end]);
            from = end;
            used -= consumed;
        }
        used += cols;
        if ch.is_whitespace() {
            last_space = Some((i + ch.len_utf8(), used));
        }
    }
    rows.push(&text[from..]);
}

pub(super) fn skip_columns(text: &str, count: usize) -> &str {
    if count == 0 {
        return text;
    }
    let mut col = 0;
    for (i, c) in text.char_indices() {
        if col >= count {
            return &text[i..];
        }
        col += c.width().unwrap_or(0);
    }
    ""
}
