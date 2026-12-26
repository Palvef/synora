use super::*;
use crossterm::event::KeyEvent;

impl App {
    pub(super) fn edit_input(&mut self, key: KeyEvent) {
        let buf = &mut self.input_buf;
        let cursor = &mut self.input_cursor;
        let len = buf.chars().count();
        *cursor = (*cursor).min(len);
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Left => *cursor = cursor.saturating_sub(1),
            KeyCode::Right => *cursor = (*cursor + 1).min(len),
            KeyCode::Home => *cursor = 0,
            KeyCode::End => *cursor = len,
            KeyCode::Backspace if *cursor > 0 => {
                *cursor -= 1;
                buf.remove(char_byte(buf, *cursor));
            }
            KeyCode::Delete if *cursor < len => {
                buf.remove(char_byte(buf, *cursor));
            }
            KeyCode::Char('u') if control => {
                buf.clear();
                *cursor = 0;
            }
            KeyCode::Char(c) if !control && !c.is_control() => {
                buf.insert(char_byte(buf, *cursor), c);
                *cursor += 1;
            }
            _ => return,
        }
        self.match_index = 0;
    }

    pub(super) fn matches_in_editor(&self, snap: &Snapshot) -> Vec<usize> {
        let query = self.input_buf.trim().to_lowercase();
        if self.mode == Mode::SpecEdit {
            return snap
                .spec_fields
                .iter()
                .enumerate()
                .filter_map(|(i, (key, _))| key.to_lowercase().contains(&query).then_some(i))
                .collect();
        }
        self.config_files
            .iter()
            .enumerate()
            .filter(|(_, path)| {
                path.file_name()
                    .is_some_and(|name| name.to_string_lossy().to_lowercase().contains(&query))
            })
            .map(|(i, _)| i)
            .collect()
    }

    pub(super) fn find_setting(&mut self) {
        if self.dirty {
            self.notice =
                Some("Save with Ctrl+S or press Esc to discard before switching files.".into());
            return;
        }
        self.match_index = 0;
        self.input_text(Input::FindSetting, String::new());
    }
}

impl App {
    pub(super) fn switch_file(&mut self, idx: usize) {
        if self.dirty {
            self.notice =
                Some("Save with Ctrl+S or press Esc to discard before switching files.".into());
        } else if idx < self.config_files.len() {
            self.config_idx = idx;
            load_config_file(self);
        }
    }

    pub(super) fn edit_file(&mut self, key: KeyEvent) {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        if self.file_original.is_none() {
            return;
        }
        let Some(line) = self.file_lines.get_mut(self.cur_row) else {
            return;
        };
        let len = line.chars().count();
        self.cur_col = self.cur_col.min(len);
        match key.code {
            KeyCode::Up | KeyCode::Down | KeyCode::PageUp | KeyCode::PageDown => {
                self.cur_row = position(key.code, self.cur_row, self.file_lines.len(), self.page)
                    .unwrap_or(self.cur_row);
                self.cur_col = self
                    .cur_col
                    .min(self.file_lines[self.cur_row].chars().count());
                return;
            }
            KeyCode::Home => {
                if control {
                    self.cur_row = 0;
                }
                self.cur_col = 0;
                return;
            }
            KeyCode::End => {
                if control {
                    self.cur_row = self.file_lines.len() - 1;
                }
                self.cur_col = self.file_lines[self.cur_row].chars().count();
                return;
            }
            KeyCode::Left => {
                if self.cur_col > 0 {
                    self.cur_col -= 1;
                } else if self.cur_row > 0 {
                    self.cur_row -= 1;
                    self.cur_col = self.file_lines[self.cur_row].chars().count();
                }
                return;
            }
            KeyCode::Right => {
                if self.cur_col < len {
                    self.cur_col += 1;
                } else if self.cur_row + 1 < self.file_lines.len() {
                    self.cur_row += 1;
                    self.cur_col = 0;
                }
                return;
            }
            KeyCode::Enter => {
                let tail = line.split_off(char_byte(line, self.cur_col));
                self.cur_row += 1;
                self.cur_col = 0;
                self.file_lines.insert(self.cur_row, tail);
            }
            KeyCode::Backspace if self.cur_col > 0 => {
                self.cur_col -= 1;
                line.remove(char_byte(line, self.cur_col));
            }
            KeyCode::Backspace if self.cur_row > 0 => {
                let removed = self.file_lines.remove(self.cur_row);
                self.cur_row -= 1;
                self.cur_col = self.file_lines[self.cur_row].chars().count();
                self.file_lines[self.cur_row].push_str(&removed);
            }
            KeyCode::Delete if self.cur_col < len => {
                line.remove(char_byte(line, self.cur_col));
            }
            KeyCode::Delete => {
                if self.cur_row + 1 >= self.file_lines.len() {
                    return;
                }
                let next = self.file_lines.remove(self.cur_row + 1);
                self.file_lines[self.cur_row].push_str(&next);
            }
            KeyCode::Char(c) if !control && !c.is_control() => {
                line.insert(char_byte(line, self.cur_col), c);
                self.cur_col += 1;
            }
            _ => return,
        }
        self.dirty = true;
    }
}

impl App {
    // Bracketed paste is text only. Pasting log excerpts into the jobs page
    // must never run commands embedded in the clipboard.
    pub(super) fn paste(&mut self, text: &str) {
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        match self.input {
            Input::None if self.mode == Mode::Config && self.file_original.is_some() => {
                let Some(line) = self.file_lines.get_mut(self.cur_row) else {
                    return;
                };
                let filtered: String = text
                    .chars()
                    .filter(|&c| !c.is_control() || c == '\n' || c == '\t')
                    .collect();
                let col = char_byte(line, self.cur_col);
                let mut parts = filtered.split('\n');
                let tail = line.split_off(col);
                line.push_str(parts.next().unwrap_or_default());
                let remaining: Vec<_> = parts.map(str::to_owned).collect();
                let at = self.cur_row + 1;
                self.cur_row += remaining.len();
                self.file_lines.splice(at..at, remaining);
                let current = &mut self.file_lines[self.cur_row];
                self.cur_col = current.chars().count();
                current.push_str(&tail);
                self.dirty = true;
            }
            Input::None
            | Input::Help(_)
            | Input::Confirm(_)
            | Input::Pick { .. }
            | Input::ListEdit { .. }
            | Input::WorkerSelect { .. }
            | Input::Run(..) => {}
            _ => {
                let filtered: String = text.chars().filter(|c| !c.is_control()).collect();
                self.input_buf
                    .insert_str(char_byte(&self.input_buf, self.input_cursor), &filtered);
                self.input_cursor += filtered.chars().count();
                self.match_index = 0;
            }
        }
    }
}

pub(super) fn sensitive(key: &str, value: &str) -> bool {
    let key = key.to_ascii_lowercase();
    [
        "token",
        "secret",
        "password",
        "credential",
        "auth",
        "private_key",
        "env",
        "command",
        "hook",
        "url",
        "options",
    ]
    .iter()
    .any(|part| key.contains(part))
        || value.contains("://") && (value.contains('@') || value.contains('?'))
        || value.to_ascii_lowercase().contains("bearer ")
}
