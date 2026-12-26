use super::*;
use std::cmp::Reverse;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Filter {
    #[default]
    All,
    Attention,
    Active,
    Waiting,
}

impl Filter {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Attention => "Attention",
            Self::Active => "Active",
            Self::Waiting => "Queued",
        }
    }

    pub(super) fn matches(self, status: &str) -> bool {
        match self {
            Self::All => true,
            Self::Attention => matches!(
                status,
                "failed" | "lost" | "cancelled" | "success_with_warnings" | "retrying"
            ),
            Self::Active => matches!(status, "running" | "starting" | "syncing" | "cancelling"),
            Self::Waiting => matches!(status, "queued" | "retrying"),
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq)]
pub(super) enum Order {
    #[default]
    Name,
    Recent,
    Next,
    Size,
}

impl Order {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Name => "name",
            Self::Recent => "recent",
            Self::Next => "next run",
            Self::Size => "size",
        }
    }

    pub(super) fn cycle(self) -> Self {
        match self {
            Self::Name => Self::Recent,
            Self::Recent => Self::Next,
            Self::Next => Self::Size,
            Self::Size => Self::Name,
        }
    }
}

pub(super) fn job_worker(job: &api::JobDTO) -> &str {
    job.last_run
        .as_ref()
        .and_then(|r| r.worker_id.as_deref())
        .or(job.worker.as_deref())
        .unwrap_or("auto")
}

pub(super) fn position(key: KeyCode, current: usize, count: usize, page: usize) -> Option<usize> {
    let last = count.saturating_sub(1);
    Some(
        match key {
            KeyCode::Home => 0,
            KeyCode::End => last,
            KeyCode::Up | KeyCode::Char('k') => current.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => current.saturating_add(1),
            KeyCode::PageUp => current.saturating_sub(page),
            KeyCode::PageDown => current.saturating_add(page),
            _ => return None,
        }
        .min(last),
    )
}

fn reconcile<'a>(
    table: &mut TableState,
    id: &mut Option<String>,
    mut names: impl Iterator<Item = &'a str> + Clone,
) {
    let index = id
        .as_deref()
        .and_then(|id| names.clone().position(|s| s == id))
        .unwrap_or(0);
    *id = names.nth(index).map(str::to_owned);
    table.select(id.as_ref().map(|_| index));
}

impl Snapshot {
    pub(super) fn history_matches(&self, app: &App) -> bool {
        self.history_job == app.selected_name
            && self.history_before.as_ref() == app.history_pages.last()
    }

    pub(super) fn history_for(&self, app: &App) -> &[api::RunDTO] {
        if self.history_matches(app) {
            &self.history[..self.history.len().min(api::HISTORY_PAGE_SIZE as usize)]
        } else {
            &[]
        }
    }

    pub(super) fn has_older_runs(&self, app: &App) -> bool {
        self.history_matches(app) && self.history.len() > api::HISTORY_PAGE_SIZE as usize
    }
}

impl App {
    fn reset_history_selection(&mut self) {
        self.history_state = TableState::default();
        self.history_id = None;
    }

    pub(super) fn history_date(&mut self, date: &str) -> Result<(), &'static str> {
        let boundary = if date.is_empty() {
            None
        } else {
            let date = time::Date::parse(
                date,
                time::macros::format_description!("[year]-[month]-[day]"),
            )
            .ok()
            .and_then(time::Date::next_day)
            .ok_or("Enter a valid UTC date (YYYY-MM-DD).")?;
            Some((date.midnight().assume_utc().unix_timestamp(), String::new()))
        };
        self.history_pages.clear();
        self.history_pages.extend(boundary);
        self.reset_history_selection();
        Ok(())
    }

    pub(super) fn selected_job<'a>(&self, snap: &'a Snapshot) -> Option<&'a api::JobDTO> {
        snap.jobs
            .get(self.selected)
            .filter(|j| Some(&j.name) == self.selected_name.as_ref())
    }

    pub(super) fn query(&self) -> &str {
        if matches!(self.input, Input::Search) {
            self.input_buf.trim()
        } else {
            &self.search
        }
    }

    pub(super) fn visible_jobs<'a>(&self, snap: &'a Snapshot) -> Vec<&'a api::JobDTO> {
        let needle = self.query().to_lowercase();
        let mut jobs: Vec<_> = snap
            .jobs
            .iter()
            .filter(|j| {
                (self.filter == Filter::All || self.filter.matches(&j.status.to_ascii_lowercase()))
                    && self
                        .worker_filter
                        .as_deref()
                        .is_none_or(|id| job_worker(j) == id)
                    && (needle.is_empty() || j.name.to_lowercase().contains(&needle))
            })
            .collect();
        match self.order {
            Order::Name => jobs.sort_by_key(|j| &j.name),
            Order::Next => jobs.sort_by_key(|j| j.next_run.unwrap_or(i64::MAX)),
            Order::Size => jobs.sort_by_key(|j| Reverse(j.size_bytes)),
            Order::Recent => {
                jobs.sort_by_key(|j| Reverse(j.last_run.as_ref().map(|r| r.created_at)))
            }
        }
        jobs
    }

    pub(super) fn reconcile_selection(&mut self, snap: &Snapshot) {
        let jobs = self.visible_jobs(snap);
        let old = self.selected_name.clone();
        reconcile(
            &mut self.jobs_state,
            &mut self.selected_name,
            jobs.iter().map(|j| j.name.as_str()),
        );
        // A job can stop matching a live filter as soon as it completes. Stay
        // on its detail/log view until the operator deliberately navigates.
        if matches!(self.mode, Mode::JobDetail | Mode::Logs | Mode::SpecEdit)
            && old.is_some()
            && old != self.selected_name
        {
            self.selected_name = old;
            self.jobs_state.select(None);
        }
        if self.log_source != self.selected_name {
            self.history_pages.clear();
            self.reset_history_selection();
            self.reset_log();
            self.log_source.clone_from(&self.selected_name);
        }
        self.selected = self
            .selected_name
            .as_deref()
            .and_then(|id| snap.jobs.iter().position(|j| j.name == id))
            .unwrap_or(usize::MAX);
        reconcile(
            &mut self.workers_state,
            &mut self.worker_id,
            snap.workers.iter().map(|w| w.id.as_str()),
        );
        reconcile(
            &mut self.proxies_state,
            &mut self.proxy_id,
            snap.proxies
                .iter()
                .map(|p| p["name"].as_str().unwrap_or("-")),
        );
        let history = snap.history_for(self);
        if self.history_state.selected() == Some(0) {
            self.history_id = None;
        }
        reconcile(
            &mut self.history_state,
            &mut self.history_id,
            history.iter().map(|r| r.id.as_str()),
        );
    }

    pub(super) fn move_job(&mut self, snap: &Snapshot, down: bool) {
        self.navigate_job(snap, if down { KeyCode::Down } else { KeyCode::Up });
    }

    pub(super) fn navigate_job(&mut self, snap: &Snapshot, key: KeyCode) {
        let jobs = self.visible_jobs(snap);
        let Some(mut i) = position(
            key,
            self.jobs_state.selected().unwrap_or(0),
            jobs.len(),
            self.page,
        ) else {
            return;
        };
        if self.jobs_state.selected().is_none() {
            i = 0;
        }
        if let Some(next) = jobs.get(i) {
            self.selected_name = Some(next.name.clone());
            self.reconcile_selection(snap);
        }
    }

    pub(super) fn navigate(&mut self, snap: &Snapshot, key: KeyCode) -> bool {
        if self.mode == Mode::JobDetail {
            match key {
                KeyCode::Right => {
                    if snap.has_older_runs(self) {
                        if let Some(last) = snap.history_for(self).last() {
                            self.history_pages.push((last.created_at, last.id.clone()));
                            self.reset_history_selection();
                        }
                    }
                    return true;
                }
                KeyCode::Left => {
                    if self.history_pages.pop().is_some() {
                        self.reset_history_selection();
                    }
                    return true;
                }
                KeyCode::Home if !self.history_pages.is_empty() => {
                    self.history_pages.clear();
                    self.reset_history_selection();
                    return true;
                }
                _ => {}
            }
        }
        if position(key, 0, 0, 1).is_none() {
            return false;
        }
        let state = match self.mode {
            Mode::Workers => Some(&mut self.workers_state),
            Mode::Proxies => Some(&mut self.proxies_state),
            Mode::JobDetail => Some(&mut self.history_state),
            Mode::Jobs => Some(&mut self.jobs_state),
            _ => None,
        };
        if let Some(state) = state {
            *state.offset_mut() = match key {
                KeyCode::Home => 0,
                KeyCode::PageUp => state.offset().saturating_sub(self.page),
                KeyCode::PageDown => state.offset().saturating_add(self.page),
                _ => state.offset(),
            };
        }
        match self.mode {
            Mode::Workers => {
                let idx = position(
                    key,
                    self.workers_state.selected().unwrap_or(0),
                    snap.workers.len(),
                    self.page,
                );
                self.worker_id = idx.and_then(|i| snap.workers.get(i)).map(|w| w.id.clone());
            }
            Mode::Proxies => {
                let idx = position(
                    key,
                    self.proxies_state.selected().unwrap_or(0),
                    snap.proxies.len(),
                    self.page,
                );
                self.proxy_id = idx
                    .and_then(|i| snap.proxies.get(i))
                    .and_then(|p| p["name"].as_str())
                    .map(str::to_owned);
            }
            Mode::JobDetail => {
                let list = snap.history_for(self);
                let idx = position(
                    key,
                    self.history_state.selected().unwrap_or(0),
                    list.len(),
                    self.page,
                );
                self.history_state.select(idx);
                self.history_id = idx.and_then(|i| list.get(i)).map(|r| r.id.clone());
            }
            Mode::Logs
                if matches!(
                    key,
                    KeyCode::PageUp
                        | KeyCode::PageDown
                        | KeyCode::Home
                        | KeyCode::End
                        | KeyCode::Char('j' | 'k')
                ) =>
            {
                self.scroll_log(key, snap);
            }
            Mode::Logs | Mode::Jobs => match key {
                KeyCode::Up => self.move_job(snap, false),
                KeyCode::Down => self.move_job(snap, true),
                _ => self.navigate_job(snap, key),
            },
            _ => return false,
        }
        true
    }

    pub(super) fn clear_filters(&mut self) {
        self.filter = Filter::All;
        self.worker_filter = None;
        self.search.clear();
    }
}

impl App {
    pub(super) fn input_text(&mut self, input: Input, text: String) {
        self.input = input;
        self.input_cursor = text.chars().count();
        self.input_buf = text;
    }

    pub(super) fn confirmation(&mut self, action: Confirmation) {
        if !self.action_pending {
            self.input = Input::Confirm(action);
        }
    }

    pub(super) fn back(&mut self) {
        self.reveal = false;
        match self.mode {
            Mode::Jobs => self.clear_filters(),
            Mode::Logs if !self.log_search.is_empty() => {
                self.log_search.clear();
                self.log_offset = 0;
            }
            Mode::Logs => self.mode = self.log_from,
            Mode::Config => {
                self.file_original = None;
                self.file_lines.clear();
                self.dirty = false;
                self.mode = self.config_from;
            }
            Mode::SpecEdit => {
                self.edit_job = None;
                self.spec_original = None;
                self.spec_source = None;
                self.mode = self.spec_origin;
            }
            _ => self.mode = Mode::Jobs,
        }
    }

    pub(super) fn open_mode(&mut self, mode: Mode, snap: &Snapshot) {
        if matches!(mode, Mode::JobDetail | Mode::Logs) && self.selected_job(snap).is_none() {
            self.notice = Some("Select a job first.".into());
            return;
        }
        if mode == Mode::Logs && self.mode != Mode::Logs {
            self.log_from = if self.mode == Mode::JobDetail {
                Mode::JobDetail
            } else {
                Mode::Jobs
            };
            self.reset_log();
        }
        if mode == Mode::Config {
            if self.cfg_path.is_none() {
                self.notice = Some("Editing requires a local manager configuration.".into());
                return;
            }
            self.config_from = self.mode;
            load_config_files(self);
            if self.config_files.is_empty() {
                return;
            }
        }
        self.mode = mode;
    }

    pub(super) fn switch(&mut self, snap: &Snapshot, key: KeyCode) -> bool {
        let mode = match key {
            KeyCode::F(1) | KeyCode::Char('1') => Mode::Jobs,
            KeyCode::F(2) | KeyCode::Char('2') => Mode::Workers,
            KeyCode::F(3) | KeyCode::Char('3') => Mode::Proxies,
            KeyCode::F(4) | KeyCode::Char('4') => Mode::JobDetail,
            KeyCode::F(5) | KeyCode::Char('5' | 'l') => Mode::Logs,
            KeyCode::F(6) | KeyCode::Char('6') => Mode::Config,
            KeyCode::Tab | KeyCode::BackTab => {
                let pages = [
                    Mode::Jobs,
                    Mode::Workers,
                    Mode::Proxies,
                    Mode::JobDetail,
                    Mode::Logs,
                ];
                let len = if self.selected_job(snap).is_some() {
                    pages.len()
                } else {
                    3
                };
                let current = pages.iter().position(|m| *m == self.mode).unwrap_or(0);
                let delta = if key == KeyCode::Tab { 1 } else { len - 1 };
                pages[(current + delta) % len]
            }
            _ => return false,
        };
        self.open_mode(mode, snap);
        true
    }

    pub(super) fn filter_key(&mut self, key: KeyCode) {
        let selected = match key {
            KeyCode::Char('f') => Filter::Attention,
            KeyCode::Char('a') => Filter::Active,
            _ => Filter::Waiting,
        };
        self.filter = if self.filter == selected {
            Filter::All
        } else {
            selected
        };
    }
}
