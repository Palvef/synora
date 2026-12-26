//! `synora tui` — terminal console: jobs table with status /
//! size / next run, per-job detail (run history), worker panel, proxy panel
//! with in-TUI proxy registration (CF One / WARP auto-detect, manual http/
//! socks5h add), and a log viewer that follows the selected job.
//! Data comes from the manager API; proxy registration appends to the local
//! config file and hot-reloads the manager.

use api::Client;
use config::{CliOverrides, ConfigLoader};
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, Paragraph, Row, Table, TableState};
use ratatui::Frame;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

type UiCompletion = Box<dyn FnOnce(&mut App) + Send>;

fn start_action<F, T, E, C>(
    rt: &tokio::runtime::Runtime,
    app: &mut App,
    sender: &std::sync::mpsc::Sender<UiCompletion>,
    future: F,
    complete: C,
) where
    F: std::future::Future<Output = Result<T, E>> + Send + 'static,
    T: Send + 'static,
    E: Send + 'static,
    C: FnOnce(&mut App, Result<T, E>) + Send + 'static,
{
    if app.action_pending {
        app.notice = Some("an operation is already running".into());
        return;
    }
    app.action_pending = true;
    app.notice = Some("operation in progress…".into());
    let sender = sender.clone();
    rt.spawn(async move {
        let callback: UiCompletion =
            match tokio::time::timeout(Duration::from_secs(30), future).await {
                Ok(result) => Box::new(move |app| {
                    app.action_pending = false;
                    complete(app, result);
                }),
                Err(_) => Box::new(|app| {
                    app.action_pending = false;
                    app.notice = Some("operation timed out; refresh to check its outcome".into());
                }),
            };
        let _ = sender.send(callback);
    });
}

/// Snapshot of the world for one render pass.
#[derive(Default, Clone)]
struct Snapshot {
    revision: u64,
    jobs: Vec<api::JobDTO>,
    workers: Vec<api::WorkerDTO>,
    log_lines: Vec<String>,
    log_job: Option<String>,
    /// Job whose spec is currently loaded (spec re-fetch gate).
    spec_job: Option<String>,
    history: Vec<api::RunDTO>,
    history_job: Option<String>,
    /// Full job spec (structured editor) + its editable field view.
    spec_json: Option<serde_json::Value>,
    spec_fields: Vec<(String, String)>,
    proxies: Vec<serde_json::Value>,
    error: Option<String>,
}

#[derive(PartialEq)]
enum Mode {
    Jobs,
    Workers,
    Proxies,
    Logs,
    JobDetail,
    /// Structured job editor: all fields of the selected job.
    SpecEdit,
    Config,
}

/// Step-by-step input for adding a proxy (name → url → optional expose),
/// creating a job (name → upstream → storage → schedule), or searching.
enum Input {
    None,
    Search,
    ProxyName,
    ProxyUrl {
        name: String,
    },
    ProxyExpose {
        name: String,
        url: String,
    },
    JobName,
    /// Pick which worker a job runs on (TUI: job detail → w).
    WorkerSelect {
        job: String,
        candidates: Vec<String>,
    },
    /// Edit one field of a job's spec (structured editor).
    SpecValue {
        field: String,
    },
    JobUpstream {
        name: String,
        provider: String,
    },
    JobStorage {
        name: String,
        provider: String,
        upstream: String,
    },
    /// Arrow-key pick list used for add/edit (provider, schedule, enums).
    Pick {
        title: String,
        options: Vec<(String, String)>,
        idx: usize,
        kind: PickKind,
    },
    /// Edit a string-array field (rsync `options` / `exclude`) as a list.
    ListEdit {
        field: String,
        items: Vec<String>,
        idx: usize,
    },
}

enum PickKind {
    NewProvider {
        name: String,
    },
    NewSchedule {
        name: String,
        provider: String,
        upstream: String,
        storage: String,
    },
    SpecField {
        field: String,
    },
    /// Append one extra rsync option (or a custom value).
    ListAppend {
        field: String,
    },
}

struct App {
    mode: Mode,
    selected: usize,
    selected_name: Option<String>,
    log_offset: usize,
    /// Field cursor inside SpecEdit (must NOT reuse `selected`, which is the job index).
    spec_field: usize,
    /// Job frozen when entering SpecEdit so arrows cannot switch jobs.
    edit_job: Option<String>,
    jobs_state: TableState,
    workers_state: TableState,
    input: Input,
    input_buf: String,
    /// Config file proxy registration writes to.
    cfg_path: Option<PathBuf>,
    /// One-shot notice line (operation results).
    notice: Option<String>,
    action_pending: bool,
    /// Search filter for the jobs table (entered with `/`).
    search: String,
    /// Config editor state (F6): file list + editable lines of the current
    /// file + cursor.
    config_files: Vec<PathBuf>,
    config_idx: usize,
    file_lines: Vec<String>,
    cur_row: usize,
    cur_col: usize,
    dirty: bool,
}

impl App {
    fn new(cfg_path: Option<PathBuf>) -> App {
        let mut jobs_state = TableState::default();
        jobs_state.select(Some(0));
        App {
            mode: Mode::Jobs,
            selected: 0,
            selected_name: None,
            log_offset: 0,
            spec_field: 0,
            edit_job: None,
            jobs_state,
            workers_state: TableState::default(),
            input: Input::None,
            input_buf: String::new(),
            cfg_path,
            notice: None,
            action_pending: false,
            search: String::new(),
            config_files: Vec::new(),
            config_idx: 0,
            file_lines: Vec::new(),
            cur_row: 0,
            cur_col: 0,
            dirty: false,
        }
    }

    fn selected_job<'a>(&self, snap: &'a Snapshot) -> Option<&'a api::JobDTO> {
        snap.jobs.get(self.selected).filter(|j| {
            self.search.is_empty() || j.name.to_lowercase().contains(&self.search.to_lowercase())
        })
    }

    fn reconcile_selection(&mut self, snap: &Snapshot) {
        let visible = self.visible_jobs(snap);
        let job = self
            .selected_name
            .as_ref()
            .and_then(|name| visible.iter().find(|j| &j.name == name).copied())
            .or_else(|| visible.first().copied());
        self.selected_name = job.map(|j| j.name.clone());
        self.selected = job
            .and_then(|j| snap.jobs.iter().position(|v| v.name == j.name))
            .unwrap_or(usize::MAX);
        self.jobs_state
            .select(job.and_then(|j| visible.iter().position(|v| v.name == j.name)));
    }

    fn move_job(&mut self, snap: &Snapshot, down: bool) {
        let visible = self.visible_jobs(snap);
        if visible.is_empty() {
            return;
        }
        let current = self.jobs_state.selected().unwrap_or(0);
        let next = if down {
            current.saturating_add(1).min(visible.len() - 1)
        } else {
            current.saturating_sub(1)
        };
        self.selected_name = Some(visible[next].name.clone());
        self.log_offset = 0;
        self.reconcile_selection(snap);
    }

    /// Jobs matching the search filter (all when the filter is empty).
    fn visible_jobs<'a>(&self, snap: &'a Snapshot) -> Vec<&'a api::JobDTO> {
        let needle = self.search.to_lowercase();
        snap.jobs
            .iter()
            .filter(|j| needle.is_empty() || j.name.to_lowercase().contains(&needle))
            .collect()
    }
}

fn finish_file_save(
    app: &mut App,
    path: &std::path::Path,
    content: &str,
    result: Result<String, String>,
) {
    if result.is_ok()
        && app
            .config_files
            .get(app.config_idx)
            .is_some_and(|current| current == path)
        && app.file_lines.join("\n") + "\n" == content
    {
        app.dirty = false;
    }
    app.notice = Some(result.unwrap_or_else(|e| format!("error: {e}")));
}

async fn bounded<T, E>(future: impl std::future::Future<Output = Result<T, E>>) -> Option<T> {
    tokio::time::timeout(Duration::from_secs(3), future)
        .await
        .ok()?
        .ok()
}

async fn fetch(client: &Client, snap: &mut Snapshot) {
    snap.error = None;
    match tokio::join!(client.list_jobs(), client.list_workers()) {
        (Ok(jobs), Ok(workers)) => {
            snap.jobs = jobs;
            snap.workers = workers;
        }
        (Err(e), _) | (_, Err(e)) => snap.error = Some(e.to_string()),
    }
}

fn status_label(status: &str) -> String {
    match status.to_ascii_lowercase().as_str() {
        "success_with_warnings" => "done (warn)".into(),
        "starting" | "syncing" | "running" => "syncing".into(),
        other => other.to_string(),
    }
}

fn status_color(status: &str) -> Color {
    match status.to_ascii_lowercase().as_str() {
        "success" => Color::Green,
        "success_with_warnings" => Color::Yellow,
        "failed" | "lost" => Color::Red,
        "running" | "starting" | "syncing" | "retrying" => Color::Yellow,
        "queued" => Color::Blue,
        "cancelled" | "cancelling" => Color::Magenta,
        _ => Color::Gray,
    }
}

fn fmt_ts(ts: Option<i64>) -> String {
    match ts {
        Some(t) if t > 0 => time::OffsetDateTime::from_unix_timestamp(t)
            .map(|t| {
                t.format(&time::format_description::well_known::Rfc3339)
                    .unwrap_or_else(|_| "-".into())
            })
            .unwrap_or_else(|_| "-".into()),
        _ => "-".into(),
    }
}

fn fmt_size(bytes: Option<i64>) -> String {
    match bytes {
        Some(b) if b > 0 => synora_core::human_size(b as u64),
        _ => "-".into(),
    }
}

fn render_jobs(f: &mut Frame, app: &mut App, snap: &Snapshot, area: Rect) {
    let header = Row::new(vec!["JOB", "STATUS", "SIZE", "NEXT RUN", "WORKER"])
        .style(Style::default().add_modifier(Modifier::BOLD));
    let visible = app.visible_jobs(snap);
    let rows: Vec<Row> = visible
        .iter()
        .map(|j| {
            // The worker column shows who ACTUALLY ran it last (a
            // configured worker id / group, else the last run's worker).
            let actual_worker = j
                .last_run
                .as_ref()
                .and_then(|r| r.worker_id.clone())
                .unwrap_or_else(|| j.worker.clone().unwrap_or_else(|| "auto".to_string()));
            Row::new(vec![
                j.name.clone(),
                status_label(&j.status),
                fmt_size(j.size_bytes),
                fmt_ts(j.next_run),
                actual_worker,
            ])
            .style(Style::default().fg(status_color(&j.status)))
        })
        .collect();
    let title = if app.search.is_empty() {
        " Jobs (F1) ".to_string()
    } else {
        format!(
            " Jobs (F1) — filter: \"{}\" ({}/{}) ",
            app.search,
            visible.len(),
            snap.jobs.len()
        )
    };
    let table = Table::new(
        rows,
        [
            Constraint::Percentage(25),
            Constraint::Percentage(15),
            Constraint::Percentage(15),
            Constraint::Percentage(25),
            Constraint::Percentage(20),
        ],
    )
    .header(header)
    .block(Block::default().borders(Borders::ALL).title(title))
    .row_highlight_style(Style::default().add_modifier(Modifier::REVERSED))
    .highlight_symbol("> ");
    f.render_stateful_widget(table, area, &mut app.jobs_state);
}

/// Detail panel: selected job's last runs (Enter from the jobs table).
fn render_job_detail(f: &mut Frame, app: &App, snap: &Snapshot, area: Rect) {
    let Some(job) = app.selected_job(snap) else {
        f.render_widget(
            Paragraph::new("no job selected").block(Block::default().borders(Borders::ALL)),
            area,
        );
        return;
    };
    let lines = vec![
        Line::from(Span::styled(
            format!(" {} — {} ", job.name, status_label(&job.status)),
            Style::default()
                .fg(status_color(&job.status))
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(Span::raw(format!(
            "  upstream:  {}",
            job.upstream.clone().unwrap_or_else(|| "-".into())
        ))),
        Line::from(Span::raw(format!(
            "  storage:   {}   (size {})",
            job.storage_path,
            fmt_size(job.size_bytes)
        ))),
        Line::from(Span::raw(format!(
            "  next run:  {}   provider: {}   worker: {}",
            fmt_ts(job.next_run),
            job.provider,
            job.worker.clone().unwrap_or_else(|| "auto".into())
        ))),
        Line::from(Span::raw("")),
    ];
    let header = Row::new(vec![
        "RUN ID", "STATUS", "DURATION", "EXIT", "BYTES", "MESSAGE",
    ])
    .style(Style::default().add_modifier(Modifier::BOLD));
    let history = if snap.history_job.as_deref() == Some(job.name.as_str()) {
        &snap.history[..]
    } else {
        &[]
    };
    let rows: Vec<Row> = history
        .iter()
        .take(30)
        .map(|r| {
            let msg = r
                .message
                .clone()
                .unwrap_or_default()
                .chars()
                .take(60)
                .collect::<String>();
            Row::new(vec![
                r.id.chars().take(8).collect(),
                status_label(&r.status),
                r.duration_secs
                    .map(|d| format!("{d}s"))
                    .unwrap_or_else(|| "-".into()),
                r.exit_code
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "-".into()),
                fmt_size(r.bytes_transferred),
                msg,
            ])
            .style(Style::default().fg(status_color(&r.status)))
        })
        .collect();
    let table = Table::new(
        rows,
        [
            Constraint::Percentage(12),
            Constraint::Percentage(12),
            Constraint::Percentage(10),
            Constraint::Percentage(8),
            Constraint::Percentage(12),
            Constraint::Percentage(46),
        ],
    )
    .header(header)
    .block(Block::default().borders(Borders::ALL).title(" Last runs "));
    let chunks = Layout::vertical([
        Constraint::Length(lines.len() as u16 + 1),
        Constraint::Min(6),
    ])
    .split(area);
    f.render_widget(Paragraph::new(lines), chunks[0]);
    f.render_widget(table, chunks[1]);
}

fn render_workers(f: &mut Frame, app: &mut App, snap: &Snapshot, area: Rect) {
    let header = Row::new(vec!["ID", "HOST", "STATUS", "RUNNING", "LABELS"])
        .style(Style::default().add_modifier(Modifier::BOLD));
    let rows: Vec<Row> = snap
        .workers
        .iter()
        .map(|w| {
            Row::new(vec![
                w.id.clone(),
                w.hostname.clone(),
                w.status.clone(),
                w.jobs_running.to_string(),
                w.labels.join(","),
            ])
            .style(Style::default().fg(status_color(&w.status)))
        })
        .collect();
    let table = Table::new(
        rows,
        [
            Constraint::Percentage(20),
            Constraint::Percentage(20),
            Constraint::Percentage(15),
            Constraint::Percentage(10),
            Constraint::Percentage(35),
        ],
    )
    .header(header)
    .block(
        Block::default()
            .borders(Borders::ALL)
            .title(" Workers (F2) "),
    )
    .row_highlight_style(Style::default().add_modifier(Modifier::REVERSED))
    .highlight_symbol("> ");
    f.render_stateful_widget(table, area, &mut app.workers_state);
}

fn render_proxies(f: &mut Frame, _app: &App, snap: &Snapshot, area: Rect) {
    let header = Row::new(vec![
        "NAME",
        "TYPE",
        "LATENCY",
        "EGRESS IP",
        "HEALTH",
        "EXPOSE",
    ])
    .style(Style::default().add_modifier(Modifier::BOLD));
    let rows: Vec<Row> = snap
        .proxies
        .iter()
        .map(|p| {
            let get = |k: &str| p.get(k).and_then(|v| v.as_str()).unwrap_or("-").to_string();
            let latency = p
                .get("latency_ms")
                .and_then(|v| v.as_u64())
                .map(|v| format!("{v}ms"))
                .unwrap_or_else(|| "-".into());
            let healthy = p.get("healthy").and_then(|v| v.as_bool()).unwrap_or(false);
            Row::new(vec![
                get("name"),
                get("type"),
                latency,
                get("egress_ip"),
                if healthy { "UP".into() } else { "DOWN".into() },
                get("expose"),
            ])
            .style(Style::default().fg(if healthy {
                Color::Green
            } else {
                Color::Red
            }))
        })
        .collect();
    let table = Table::new(
        rows,
        [
            Constraint::Percentage(16),
            Constraint::Percentage(10),
            Constraint::Percentage(12),
            Constraint::Percentage(18),
            Constraint::Percentage(10),
            Constraint::Percentage(34),
        ],
    )
    .header(header)
    .block(
        Block::default()
            .borders(Borders::ALL)
            .title(" Proxies (F3) — a add, w register CF One/WARP "),
    );
    f.render_widget(table, area);
}

fn render_logs(f: &mut Frame, app: &App, snap: &Snapshot, area: Rect) {
    let job = app.selected_job(snap);
    let title = job
        .map(|j| {
            format!(
                " Logs: {} (F5) — chronological | PgUp/PgDn scroll, End live ",
                j.name
            )
        })
        .unwrap_or_else(|| " Logs (F5) ".to_string());
    let lines = if job.map(|j| j.name.as_str()) == snap.log_job.as_deref() {
        &snap.log_lines[..]
    } else {
        &[]
    };
    let height = usize::from(area.height.saturating_sub(2));
    let offset = app.log_offset.min(lines.len().saturating_sub(height));
    let end = lines.len().saturating_sub(offset);
    let start = end.saturating_sub(height);
    let items: Vec<ListItem> = lines[start..end]
        .iter()
        .map(|l| ListItem::new(Line::from(Span::raw(l.as_str()))))
        .collect();
    let list = List::new(items).block(Block::default().borders(Borders::ALL).title(title));
    f.render_widget(list, area);
}

/// Structured job editor: every field with its current value (unset
/// fields show their default), arrow keys select, Enter edits the value,
/// S writes the whole job back and reloads.
fn render_spec_edit(f: &mut Frame, app: &App, snap: &Snapshot, area: Rect) {
    let job = app
        .edit_job
        .clone()
        .or_else(|| snap.jobs.get(app.selected).map(|j| j.name.clone()))
        .unwrap_or_default();
    let items: Vec<ListItem> = snap
        .spec_fields
        .iter()
        .enumerate()
        .skip(
            app.spec_field
                .saturating_sub(area.height.saturating_sub(3) as usize),
        )
        .map(|(i, (k, v))| {
            let mark = if i == app.spec_field { "> " } else { "  " };
            ListItem::new(format!("{mark}{k:<22} {v}"))
        })
        .collect();
    let title = format!(" Edit job: {job} — Enter change value, S save+reload, Esc back ");
    let list = List::new(items).block(Block::default().borders(Borders::ALL).title(title));
    f.render_widget(list, area);
}

/// Config editor: file list on the left, editable text on the right.
fn render_config(f: &mut Frame, app: &App, area: Rect) {
    let file_items: Vec<ListItem> = app
        .config_files
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let name = p
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let mark = if i == app.config_idx { "> " } else { "  " };
            ListItem::new(format!("{mark}{name}"))
        })
        .collect();
    let files =
        List::new(file_items).block(Block::default().borders(Borders::ALL).title(" Files "));
    let lines: Vec<Line> = app
        .file_lines
        .iter()
        .enumerate()
        .map(|(i, l)| {
            let prefix = if i == app.cur_row { "▌" } else { " " };
            Line::from(Span::raw(format!("{prefix} {l}")))
        })
        .collect();
    let body = Paragraph::new(lines)
        .scroll((
            app.cur_row
                .saturating_sub(area.height.saturating_sub(3) as usize)
                .min(u16::MAX as usize) as u16,
            0,
        ))
        .block(Block::default().borders(Borders::ALL).title(
            " Editor (F6) — arrows move, type to edit, Ctrl+S save, Tab switch file, Esc back ",
        ));
    let chunks =
        Layout::horizontal([Constraint::Percentage(22), Constraint::Percentage(78)]).split(area);
    f.render_widget(files, chunks[0]);
    f.render_widget(body, chunks[1]);
}

/// The input overlay (add-proxy form).
fn render_input(f: &mut Frame, app: &App) {
    let (title, label, done) = match &app.input {
        Input::None => return,
        Input::Search => (" Search ", "keyword (empty = clear filter): ", ""),
        Input::ProxyName => (" Add proxy ", "proxy name (e.g. cf-warp): ", ""),
        Input::ProxyUrl { .. } => (" Add proxy ", "proxy url (http://… or socks5h://…): ", ""),
        Input::ProxyExpose { .. } => (
            " Add proxy ",
            "expose address (optional, e.g. 192.0.2.10:4000): ",
            "Enter = done",
        ),
        Input::JobName => (" New job ", "job name: ", ""),
        Input::WorkerSelect { .. } => (
            " Assign worker ",
            "number of the worker above (Enter confirms): ",
            "",
        ),
        Input::SpecValue { field, .. } => (" Edit field ", field.as_str(), ""),
        Input::JobUpstream { .. } => (
            " New job ",
            "upstream (rsync://… / http://… / git url / path): ",
            "",
        ),
        Input::JobStorage { .. } => (" New job ", "storage path: ", ""),
        Input::Pick { title, .. } => (title.as_str(), "↑/↓ select, Enter confirm: ", ""),
        Input::ListEdit { field, .. } => (
            field.as_str(),
            "↑/↓ item  a add  d delete  Enter add  Esc done: ",
            "",
        ),
    };
    let mut body = format!(
        "{label}{}\n{done}   Esc cancel, Enter confirm",
        app.input_buf
    );
    if let Input::WorkerSelect { candidates, .. } = &app.input {
        for (i, w) in candidates.iter().enumerate() {
            let mark = if i.to_string() == app.input_buf.trim() {
                "> "
            } else {
                "  "
            };
            body.push_str(&format!("\n{mark}{i}: {w}"));
        }
    }
    if let Input::Pick { options, idx, .. } = &app.input {
        body.clear();
        body.push_str("↑/↓ select, Enter confirm   Esc cancel\n");
        for (i, (label, _)) in options.iter().enumerate() {
            let mark = if i == *idx { "> " } else { "  " };
            body.push_str(&format!("{mark}{label}\n"));
        }
    }
    if let Input::ListEdit { items, idx, field } = &app.input {
        body.clear();
        body.push_str(&format!(
            "{field}: extra flags (built-in rsync defaults stay). a/Enter add  d delete  Esc save\n"
        ));
        if items.is_empty() {
            body.push_str("  (none — press a to add)\n");
        }
        for (i, item) in items.iter().enumerate() {
            let mark = if i == *idx { "> " } else { "  " };
            body.push_str(&format!("{mark}{item}\n"));
        }
    }
    let height = 3 + body.lines().count() as u16;
    let chunks = Layout::vertical([Constraint::Min(1), Constraint::Length(height)]).split(f.area());
    f.render_widget(Clear, chunks[1]);
    f.render_widget(
        Paragraph::new(body).block(Block::default().borders(Borders::ALL).title(title)),
        chunks[1],
    );
}

fn render(f: &mut Frame, app: &mut App, snap: &Snapshot) {
    let chunks = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(0),
        Constraint::Length(1),
        Constraint::Length(2),
    ])
    .split(f.area());
    f.render_widget(
        Paragraph::new(format!(
            " Synora | {} jobs | {} workers | {}",
            snap.jobs.len(),
            snap.workers.len(),
            if snap.error.is_some() {
                "refresh failed — cached data"
            } else {
                "auto refresh 2s"
            }
        ))
        .style(Style::default().fg(Color::Cyan)),
        chunks[0],
    );
    let area = chunks[1];
    match app.mode {
        Mode::Jobs => render_jobs(f, app, snap, area),
        Mode::Workers => render_workers(f, app, snap, area),
        Mode::Proxies => render_proxies(f, app, snap, area),
        Mode::Logs => render_logs(f, app, snap, area),
        Mode::JobDetail => render_job_detail(f, app, snap, area),
        Mode::SpecEdit => render_spec_edit(f, app, snap, area),
        Mode::Config => render_config(f, app, area),
    }
    let message = snap
        .error
        .as_deref()
        .or(app.notice.as_deref())
        .unwrap_or("");
    f.render_widget(
        Paragraph::new(message).style(Style::default().fg(if snap.error.is_some() {
            Color::Red
        } else {
            Color::Cyan
        })),
        chunks[2],
    );
    let mode_hint = match app.mode {
        Mode::Jobs => "↑/↓ select  Enter detail  r run  s stop  D delete  / search  n new-job",
        Mode::JobDetail => "Esc back  r run  s stop  w assign worker  e edit config  D delete",
        Mode::SpecEdit => "↑/↓ select  Enter edit  S save+reload  Esc back",
        Mode::Workers => "↑/↓ select  d remove worker",
        Mode::Proxies => "a add-proxy  w register CF-One/WARP  e edit config",
        Mode::Config => "Ctrl+S save  Tab switch file  Esc back",
        Mode::Logs => "↑/↓ select job  PgUp/PgDn scroll  End live",
    };
    f.render_widget(
        Paragraph::new(format!(
            "F1 Jobs  F2 Workers  F3 Proxies  F5 Logs  F6 Config  q/F10 quit\n{mode_hint}"
        ))
        .style(Style::default().fg(Color::DarkGray)),
        chunks[3],
    );
    render_input(f, app);
}

fn detect_local_socks() -> Vec<u16> {
    match netroute::local_warp_url() {
        Some(url) => url
            .rsplit_once(':')
            .and_then(|(_, p)| p.parse::<u16>().ok())
            .map(|p| vec![p])
            .unwrap_or_default(),
        None => Vec::new(),
    }
}

/// Update only the requested keys. In particular, preserve a configured
/// listener, credentials, health check, environment and operator comments.
fn upsert_proxy_section(
    path: &std::path::Path,
    name: &str,
    kind: &str,
    url: &str,
    expose: Option<&str>,
) -> Result<(), String> {
    let text =
        std::fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let mut doc = text
        .parse::<toml_edit::DocumentMut>()
        .map_err(|_| format!("invalid TOML in {}", path.display()))?;
    let mut table = doc.as_table_mut();
    for key in ["proxy", name] {
        let entry = table.entry(key).or_insert_with(|| {
            let mut next = toml_edit::Table::new();
            next.set_implicit(true);
            toml_edit::Item::Table(next)
        });
        table = entry
            .as_table_mut()
            .ok_or_else(|| format!("invalid proxy table {key}"))?;
    }
    if table.get("type").and_then(|v| v.as_str()) != Some(kind) {
        table["type"] = toml_edit::value(kind);
    }
    if table.get("url").and_then(|v| v.as_str()) != Some(url) {
        table["url"] = toml_edit::value(url);
    }
    if let Some(bind) = expose {
        table["expose"] = toml_edit::value(bind);
    } else if kind == "socks5h" && !table.contains_key("expose") {
        table["expose"] = toml_edit::value(config::DEFAULT_WARP_EXPOSE);
    }
    let new_text = doc.to_string();
    if text != new_text {
        std::fs::write(path, new_text).map_err(|e| format!("write {}: {e}", path.display()))?;
    }
    Ok(())
}

/// Append a `[[jobs]]` entry to the config file (TUI "new job" form).
fn upsert_job_section(
    path: &PathBuf,
    name: &str,
    provider: &str,
    upstream: &str,
    storage: &str,
    schedule: &str,
) -> Result<(), String> {
    let text =
        std::fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let needle = format!("name = \"{name}\"");
    if text.contains(&needle) {
        return Err(format!("job `{name}` already exists in the config"));
    }
    // Schedule → config fields: cron / daily HH:MM / interval Nh / manual.
    let schedule_line = if schedule.contains('*') || schedule.split_whitespace().count() == 5 {
        format!("schedule = \"cron\"\ncron = \"{schedule}\"")
    } else if schedule.starts_with("daily") {
        let at = schedule.split_whitespace().nth(1).unwrap_or("03:00");
        format!("schedule = \"daily\"\nat = \"{at}\"")
    } else if schedule.starts_with("interval") {
        let every = schedule.split_whitespace().nth(1).unwrap_or("6h");
        format!("schedule = \"interval\"\nevery = \"{every}\"")
    } else if schedule.starts_with("manual") {
        "schedule = \"manual\"".to_string()
    } else {
        format!("schedule = \"cron\"\ncron = \"{schedule}\"")
    };
    let entry = format!(
        "\n[[jobs]]\nname = \"{name}\"\n{schedule_line}\nprovider = \"{provider}\"\nupstream = \"{upstream}\"\nstorage = \"{storage}\"\n"
    );
    std::fs::write(path, format!("{text}{entry}"))
        .map_err(|e| format!("write {}: {e}", path.display()))
}

/// Build the config editor file list: the main config, its include globs,
/// and the worker config when present next to it.
fn load_config_files(app: &mut App) {
    let mut files = if let Some(main) = &app.cfg_path {
        match config_sources(main) {
            Ok(files) => files,
            Err(e) => {
                app.notice = Some(e);
                vec![main.clone()]
            }
        }
    } else {
        Vec::new()
    };
    if let Some(worker) = app
        .cfg_path
        .as_ref()
        .and_then(|p| p.parent())
        .map(|p| p.join("worker.toml"))
        .filter(|p| p.exists())
    {
        files.push(worker);
    }
    files.sort();
    files.dedup();
    app.config_files = files;
    app.config_idx = 0;
    load_config_file(app);
}

fn load_config_file(app: &mut App) {
    app.file_lines = app
        .config_files
        .get(app.config_idx)
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map(|t| t.lines().map(String::from).collect())
        .unwrap_or_default();
    if app.file_lines.is_empty() {
        app.file_lines.push(String::new());
    }
    app.cur_row = 0;
    app.cur_col = 0;
    app.dirty = false;
}

/// Set the `worker` field of an existing job in its config file.
fn upsert_job_worker(
    config_path: &std::path::Path,
    job_name: &str,
    worker: &str,
) -> Result<(), String> {
    let dir = config_path.parent().unwrap_or(std::path::Path::new("."));
    let mut done = false;
    for entry in glob::glob(&format!("{}/**/*.toml", dir.display()))
        .map_err(|e| e.to_string())?
        .flatten()
    {
        let text = std::fs::read_to_string(&entry).map_err(|e| e.to_string())?;
        if !text.contains(&format!("name = \"{job_name}\"")) {
            continue;
        }
        let mut out = String::new();
        let mut in_job = false;
        let mut handled = false;
        for line in text.lines() {
            if line.trim() == "[[jobs]]" {
                in_job = true;
            } else if in_job && line.trim().starts_with("name =") {
                in_job = line.contains(job_name);
            }
            if in_job
                && !handled
                && (line.trim().starts_with("worker =") || line.trim() == "enabled")
            {
                // Replace an existing worker line; keep enabled as anchor.
            }
            if in_job && !handled && line.trim().starts_with("worker =") {
                out.push_str(&format!("worker = \"{worker}\"\n"));
                handled = true;
                continue;
            }
            out.push_str(line);
            out.push('\n');
        }
        if !handled {
            // No worker line: insert right after the name line.
            let name_line = format!("name = \"{job_name}\"\n");
            let pos = out.find(&name_line).map(|i| i + name_line.len());
            if let Some(pos) = pos {
                out.insert_str(pos, &format!("worker = \"{worker}\"\n"));
                handled = true;
            }
        }
        if handled {
            std::fs::write(&entry, out).map_err(|e| e.to_string())?;
            done = true;
        }
    }
    if done {
        Ok(())
    } else {
        Err(format!("job `{job_name}` not found in any config file"))
    }
}

/// Flatten a JobSpec JSON into (field, value) rows for the structured
/// editor; nested tables (hooks/safety/snapshot/verify) are rendered as
/// their own rows. Fields not set show their default.
fn spec_to_editor(json: &serde_json::Value) -> serde_json::Value {
    let Some(obj) = json.as_object() else {
        return json.clone();
    };
    let mut out = serde_json::Map::new();
    let copy_keys = [
        "name",
        "enabled",
        "worker",
        "upstream",
        "storage",
        "storage_name",
        "mirror_subdir",
        "proxy",
        "egress",
        "family",
        "retry",
        "retry_backoff",
        "fail_on_match",
        "max_concurrency",
        "misfire_policy",
        "on_worker_lost",
        "timezone",
        "statistics",
        "priority",
        "cpu_limit",
        "image",
        "keep_container",
        "docker_network",
        "parser",
        "delete",
        "threads",
        "stage1_profile",
        "command",
        "branch",
        "every",
        "at",
        "cron",
        "weekday",
    ];
    for key in copy_keys {
        if let Some(v) = obj.get(key) {
            if !v.is_object() {
                out.insert(key.to_string(), v.clone());
            }
        }
    }
    for key in [
        "options",
        "exclude",
        "env",
        "volumes",
        "docker_command",
        "success_exit_codes",
        "depends_on",
        "resources",
    ] {
        if let Some(v) = obj.get(key) {
            out.insert(key.to_string(), v.clone());
        }
    }
    if let Some(p) = obj.get("provider") {
        if let Some(s) = p.as_str() {
            out.insert("provider".into(), serde_json::Value::String(s.to_string()));
        } else if let Some(po) = p.as_object() {
            if let Some(ty) = po.get("type").and_then(|v| v.as_str()) {
                out.insert("provider".into(), serde_json::Value::String(ty.to_string()));
            }
            for (k, v) in po {
                if k == "type" {
                    continue;
                }
                let dest = if po.get("type").and_then(|v| v.as_str()) == Some("docker") {
                    match k.as_str() {
                        "command" => "docker_command",
                        "options" => "docker_options",
                        "network" => "docker_network",
                        other => other,
                    }
                } else {
                    k.as_str()
                };
                out.insert(dest.to_string(), v.clone());
            }
        }
    }
    if let Some(s) = obj.get("schedule") {
        if s.is_string() {
            out.insert("schedule".into(), s.clone());
        } else {
            for (k, v) in schedule_to_editor(s) {
                out.insert(k, v);
            }
        }
    }
    if let Some(v) = obj.get("memory_limit") {
        out.insert("memory_limit".into(), format_memory_field(v));
    }
    if let Some(v) = obj.get("timeout") {
        out.insert("timeout".into(), format_duration_field(v));
    }
    if let Some(v) = obj.get("retry_delay") {
        out.insert("retry_delay".into(), format_duration_field(v));
    }
    for key in ["hooks", "safety", "verify"] {
        if let Some(value) = obj.get(key) {
            out.insert(key.into(), value.clone());
        }
    }
    if let Some(policy) = obj.get("snapshot_policy") {
        out.insert("snapshot".into(), serde_json::json!({"policy": policy, "failure": obj.get("snapshot_failure").cloned().unwrap_or(serde_json::json!("fail"))}));
    }
    let provider = out
        .get("provider")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if matches!(provider.as_str(), "rsync" | "two-stage-rsync") {
        out.entry("options".to_string())
            .or_insert_with(|| serde_json::Value::Array(vec![]));
        out.entry("exclude".to_string())
            .or_insert_with(|| serde_json::Value::Array(vec![]));
    }
    if provider == "two-stage-rsync" {
        out.entry("stage1_profile".to_string())
            .or_insert_with(|| serde_json::Value::String("debian".into()));
    }
    serde_json::Value::Object(out)
}

fn schedule_to_editor(v: &serde_json::Value) -> Vec<(String, serde_json::Value)> {
    let kind = v
        .get("kind")
        .and_then(|k| k.get("kind").or(Some(k)))
        .and_then(|k| k.as_str())
        .unwrap_or("manual");
    let mut out = vec![(
        "schedule".into(),
        serde_json::Value::String(kind.to_string()),
    )];
    match kind {
        "interval" => {
            if let Some(every) = v.pointer("/kind/every").or_else(|| v.get("every")) {
                out.push(("every".into(), format_duration_field(every)));
            }
        }
        "daily" => {
            if let Some(at) = v.pointer("/kind/at").or_else(|| v.get("at")) {
                out.push(("at".into(), serde_json::Value::String(json_scalar(at))));
            }
        }
        "cron" => {
            if let Some(expr) = v.pointer("/kind/expr").or_else(|| v.get("cron")) {
                out.push(("cron".into(), serde_json::Value::String(json_scalar(expr))));
            }
        }
        "weekly" => {
            if let Some(w) = v.pointer("/kind/weekday").or_else(|| v.get("weekday")) {
                out.push(("weekday".into(), serde_json::Value::String(json_scalar(w))));
            }
            if let Some(at) = v.pointer("/kind/at").or_else(|| v.get("at")) {
                out.push(("at".into(), serde_json::Value::String(json_scalar(at))));
            }
        }
        _ => {}
    }
    out
}

fn duration_secs(v: &serde_json::Value) -> Option<i64> {
    if let Some(n) = v.as_i64() {
        return Some(n);
    }
    if let Some(n) = v.as_u64() {
        return Some(n as i64);
    }
    if let Some(arr) = v.as_array() {
        return arr
            .first()
            .and_then(|x| x.as_i64().or_else(|| x.as_u64().map(|n| n as i64)));
    }
    if let Some(obj) = v.as_object() {
        return obj
            .get("secs")
            .or_else(|| obj.get("whole_seconds"))
            .and_then(|x| x.as_i64().or_else(|| x.as_u64().map(|n| n as i64)));
    }
    None
}

fn format_duration_field(v: &serde_json::Value) -> serde_json::Value {
    if v.is_null() {
        return serde_json::Value::Null;
    }
    if let Some(s) = v.as_str() {
        return serde_json::Value::String(s.to_string());
    }
    let Some(secs) = duration_secs(v) else {
        return serde_json::Value::String(json_scalar(v));
    };
    if secs <= 0 || secs > 3600 * 24 * 365 * 10 {
        return serde_json::Value::String(String::new());
    }
    let text = if secs % 86400 == 0 {
        format!("{}d", secs / 86400)
    } else if secs % 3600 == 0 {
        format!("{}h", secs / 3600)
    } else if secs % 60 == 0 {
        format!("{}m", secs / 60)
    } else {
        format!("{secs}s")
    };
    serde_json::Value::String(text)
}

fn format_memory_field(v: &serde_json::Value) -> serde_json::Value {
    if v.is_null() {
        return serde_json::Value::Null;
    }
    if let Some(s) = v.as_str() {
        return serde_json::Value::String(s.to_string());
    }
    let Some(bytes) = v.as_u64().or_else(|| v.as_i64().map(|n| n as u64)) else {
        return serde_json::Value::String(json_scalar(v));
    };
    if bytes == 0 {
        return serde_json::Value::String(String::new());
    }
    const G: u64 = 1024 * 1024 * 1024;
    const M: u64 = 1024 * 1024;
    let text = if bytes % G == 0 {
        format!("{}G", bytes / G)
    } else if bytes % M == 0 {
        format!("{}M", bytes / M)
    } else {
        bytes.to_string()
    };
    serde_json::Value::String(text)
}

fn json_array_strings(v: &serde_json::Value) -> Vec<String> {
    match v {
        serde_json::Value::Array(a) => a
            .iter()
            .map(json_scalar)
            .filter(|s| !s.is_empty())
            .collect(),
        serde_json::Value::String(s) if !s.is_empty() => vec![s.clone()],
        _ => Vec::new(),
    }
}

fn set_json_array(json: &mut serde_json::Value, field: &str, items: Vec<String>) {
    if let Some(obj) = json.as_object_mut() {
        obj.insert(
            field.to_string(),
            serde_json::Value::Array(items.into_iter().map(serde_json::Value::String).collect()),
        );
    }
}

fn rsync_extra_options() -> Vec<(String, String)> {
    [
        "--delete-excluded",
        "--timeout=1800",
        "--timeout=3600",
        "--contimeout=120",
        "--bwlimit=10240",
        "--bwlimit=20480",
        "--password-file=/etc/synora/syncpassword/",
        "--exclude-from=/etc/synora/excludes/",
        "--exclude=",
        "--include=",
        "--chmod=o+r,Do+x,Fa-x",
        "--partial",
        "--inplace",
        "--checksum",
        "--no-motd",
        "--ignore-existing",
        "--max-delete=10000",
    ]
    .into_iter()
    .map(|s| (s.to_string(), s.to_string()))
    .chain(std::iter::once(("自定义…".into(), String::new())))
    .collect()
}

fn flatten_spec(json: &serde_json::Value) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if let Some(obj) = json.as_object() {
        for (k, v) in obj {
            let val = match v {
                serde_json::Value::Null => "".to_string(),
                serde_json::Value::String(s) => s.clone(),
                serde_json::Value::Array(a) => {
                    let items: Vec<String> = a.iter().map(json_scalar).collect();
                    format!("[{}]", items.join(", "))
                }
                serde_json::Value::Object(_) => {
                    out.extend(
                        flatten_spec(v)
                            .into_iter()
                            .map(|(field, value)| (format!("{k}.{field}"), value)),
                    );
                    continue;
                }
                other => other.to_string(),
            };
            out.push((k.clone(), val));
        }
    }
    out.sort();
    out
}

/// Rewrite a job's whole [[jobs]] block from its spec JSON (the
/// structured editor's save path). Nested tables (hooks/safety/snapshot/
/// verify) render as [jobs.xxx] subtables.
fn config_sources(path: &std::path::Path) -> Result<Vec<PathBuf>, String> {
    let mut pending = vec![(path.to_path_buf(), 0usize)];
    let mut seen = std::collections::HashSet::new();
    let mut sources = Vec::new();
    while let Some((path, depth)) = pending.pop() {
        if depth > 32 || sources.len() >= 1024 {
            return Err("configuration include limit exceeded".into());
        }
        let path = path.canonicalize().map_err(|e| e.to_string())?;
        if !seen.insert(path.clone()) {
            continue;
        }
        let text = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
        let doc = text
            .parse::<toml_edit::DocumentMut>()
            .map_err(|_| "invalid TOML in config source".to_string())?;
        let patterns: Vec<&str> = match doc.get("include") {
            Some(item) if item.is_str() => item.as_str().into_iter().collect(),
            Some(item) => item
                .as_array()
                .map(|a| a.iter().filter_map(|v| v.as_str()).collect())
                .unwrap_or_default(),
            None => Vec::new(),
        };
        for pattern in patterns {
            if pattern.contains("${") {
                return Err("edit configuration with variable-based includes through F6".into());
            }
            let full = path
                .parent()
                .unwrap_or(std::path::Path::new("."))
                .join(pattern);
            for entry in glob::glob(&full.to_string_lossy())
                .map_err(|e| e.to_string())?
                .take(1025)
            {
                pending.push((entry.map_err(|e| e.to_string())?, depth + 1));
            }
        }
        sources.push(path);
    }
    Ok(sources)
}

fn without_nulls(value: &serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => serde_json::Value::Object(
            map.iter()
                .filter(|(_, v)| !v.is_null())
                .map(|(k, v)| (k.clone(), without_nulls(v)))
                .collect(),
        ),
        serde_json::Value::Array(values) => {
            serde_json::Value::Array(values.iter().map(without_nulls).collect())
        }
        _ => value.clone(),
    }
}

fn order_tables(table: &mut toml_edit::Table, position: &mut usize) {
    table.set_position(*position);
    *position += 1;
    for (_, item) in table.iter_mut() {
        match item {
            toml_edit::Item::Table(child) => order_tables(child, position),
            toml_edit::Item::ArrayOfTables(tables) => {
                for child in tables.iter_mut() {
                    order_tables(child, position);
                }
            }
            _ => {}
        }
    }
}

fn upsert_job_block(
    config_path: &std::path::Path,
    job_name: &str,
    json: &serde_json::Value,
) -> Result<(), String> {
    let mut clean = without_nulls(json);
    clean["name"] = serde_json::Value::String(job_name.to_string());
    let serialized = toml::to_string(&clean).map_err(|e| e.to_string())?;
    config::validate_job_text(&serialized).map_err(|e| e.to_string())?;
    let replacement = serialized
        .parse::<toml_edit::DocumentMut>()
        .map_err(|_| "invalid edited job".to_string())?;
    let mut updates = Vec::new();
    for path in config_sources(config_path)? {
        let text = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
        let mut doc = text
            .parse::<toml_edit::DocumentMut>()
            .map_err(|_| "invalid TOML".to_string())?;
        let mut found = false;
        if doc.get("name").and_then(|v| v.as_str()) == Some(job_name)
            && doc.get("provider").is_some()
        {
            *doc.as_table_mut() = replacement.as_table().clone();
            found = true;
        } else if let Some(jobs) = doc.get_mut("jobs").and_then(|v| v.as_array_of_tables_mut()) {
            for job in jobs.iter_mut() {
                if job.get("name").and_then(|v| v.as_str()) == Some(job_name) {
                    if found {
                        return Err("duplicate job definitions; edit aborted".into());
                    }
                    *job = replacement.as_table().clone();
                    found = true;
                }
            }
        }
        if found {
            order_tables(doc.as_table_mut(), &mut 0);
            updates.push((path, doc.to_string()));
        }
    }
    if updates.len() != 1 {
        return Err(format!(
            "expected one config definition of `{job_name}`, found {}",
            updates.len()
        ));
    }
    let (path, text) = updates.remove(0);
    let temp = path.with_extension(format!("tmp-{}", synora_core::RunId::new()));
    let metadata = std::fs::metadata(&path).map_err(|e| e.to_string())?;
    use std::io::Write;
    let result = (|| -> std::io::Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.set_permissions(metadata.permissions())?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&temp, &path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(temp);
    }
    result.map_err(|e| e.to_string())
}

/// Set a top-level field of the spec JSON, guessing the value type from
/// the current value (numbers stay numbers, arrays parse as arrays of
/// strings, booleans stay booleans; everything else is a string).
fn set_json_field(json: &mut serde_json::Value, field: &str, value: &str) {
    if let Some((parent, child)) = field.split_once('.') {
        if let Some(nested) = json.get_mut(parent) {
            set_json_field(nested, child, value);
        }
        return;
    }
    let Some(obj) = json.as_object_mut() else {
        return;
    };
    if value.is_empty() && !matches!(obj.get(field), Some(serde_json::Value::Array(_))) {
        obj.insert(field.to_string(), serde_json::Value::Null);
        return;
    }
    let new_value = match obj.get(field) {
        Some(serde_json::Value::Number(_)) => value
            .parse::<i64>()
            .map(serde_json::Value::from)
            .unwrap_or_else(|_| {
                value
                    .parse::<f64>()
                    .map(serde_json::Value::from)
                    .unwrap_or_else(|_| serde_json::Value::String(value.to_string()))
            }),
        Some(serde_json::Value::Bool(_)) => serde_json::Value::Bool(value == "true"),
        Some(serde_json::Value::Array(_)) => serde_json::from_str(value).unwrap_or_else(|_| {
            serde_json::Value::Array(
                value
                    .split(',')
                    .map(|s| serde_json::Value::String(s.trim().to_string()))
                    .collect(),
            )
        }),
        _ => serde_json::Value::String(value.to_string()),
    };
    obj.insert(field.to_string(), new_value);
}

fn json_scalar(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn provider_options() -> Vec<(String, String)> {
    [
        "rsync",
        "two-stage-rsync",
        "http",
        "git",
        "docker",
        "script",
    ]
    .into_iter()
    .map(|s| (s.to_string(), s.to_string()))
    .collect()
}

fn schedule_options() -> Vec<(String, String)> {
    [
        ("manual", "manual"),
        ("interval 6h", "interval 6h"),
        ("interval 12h", "interval 12h"),
        ("daily 03:00", "daily 03:00"),
        ("interval 1d", "interval 1d"),
    ]
    .into_iter()
    .map(|(l, v)| (l.to_string(), v.to_string()))
    .collect()
}

fn pick_options_for_field(field: &str, snap: &Snapshot) -> Option<Vec<(String, String)>> {
    match field {
        "enabled" => Some(vec![
            ("true".into(), "true".into()),
            ("false".into(), "false".into()),
        ]),
        "family" => Some(vec![
            ("ipv4".into(), "ipv4".into()),
            ("ipv6".into(), "ipv6".into()),
            ("any".into(), "any".into()),
        ]),
        "parser" => Some(
            ["nginx", "apache", "caddy", "s3", "debian"]
                .into_iter()
                .map(|s| (s.to_string(), s.to_string()))
                .collect(),
        ),
        "provider" => Some(provider_options()),
        "schedule" => Some(schedule_options()),
        "memory_limit" => Some(
            ["(none)", "1G", "2G", "4G", "8G", "16G"]
                .into_iter()
                .map(|s| {
                    let v = if s == "(none)" { "" } else { s };
                    (s.to_string(), v.to_string())
                })
                .collect(),
        ),
        "proxy" => {
            let mut opts = vec![("(none)".into(), "".into())];
            for p in &snap.proxies {
                if let Some(name) = p.get("name").and_then(|v| v.as_str()) {
                    if !opts.iter().any(|(_, v)| v == name) {
                        opts.push((name.to_string(), name.to_string()));
                    }
                }
            }
            Some(opts)
        }
        "worker" => {
            let mut opts = vec![("auto".into(), "".into())];
            for w in &snap.workers {
                opts.push((w.id.clone(), w.id.clone()));
            }
            Some(opts)
        }
        "stage1_profile" => Some(
            ["debian", "debian-oldstyle"]
                .into_iter()
                .map(|s| (s.to_string(), s.to_string()))
                .collect(),
        ),
        "statistics" => Some(vec![
            ("provider".into(), "provider".into()),
            ("filesystem".into(), "filesystem".into()),
        ]),
        "misfire_policy" => Some(vec![
            ("skip".into(), "skip".into()),
            ("run-immediately".into(), "run-immediately".into()),
            ("run-next".into(), "run-next".into()),
        ]),
        "on_worker_lost" => Some(vec![
            ("retry".into(), "retry".into()),
            ("fail".into(), "fail".into()),
        ]),
        "keep_container" | "delete" => Some(vec![
            ("true".into(), "true".into()),
            ("false".into(), "false".into()),
        ]),
        "docker_network" => Some(vec![
            ("bridge".into(), "bridge".into()),
            ("host".into(), "host".into()),
            ("none".into(), "none".into()),
        ]),
        _ => None,
    }
}

/// Register CF One / WARP: detect the local proxy port and add it to config.
async fn register_cf_warp(client: &Client, cfg_path: &Option<PathBuf>) -> Result<String, String> {
    let ports = detect_local_socks();
    if ports.is_empty() {
        return Err(
            "no local proxy port found (checked 40000/1080/7890/…); is CF One/WARP running?".into(),
        );
    }
    let port = ports[0];
    let path = cfg_path
        .clone()
        .ok_or("TUI needs -c <config> to register proxies".to_string())?;
    upsert_proxy_section(
        &path,
        "cf-warp",
        "socks5h",
        &format!("socks5h://127.0.0.1:{port}"),
        None,
    )?;
    let applied = client.reload().await.map_err(|e| e.to_string())?;
    Ok(format!(
        "registered cf-warp at socks5h://127.0.0.1:{port} (reload applied {applied} job(s))"
    ))
}

fn char_byte(line: &str, column: usize) -> usize {
    line.char_indices()
        .nth(column)
        .map(|(i, _)| i)
        .unwrap_or(line.len())
}

struct TerminalRestore;
impl Drop for TerminalRestore {
    fn drop(&mut self) {
        ratatui::restore();
    }
}

#[derive(Clone, PartialEq, Eq)]
enum Panel {
    Logs(String),
    Detail(String),
}

impl Snapshot {
    fn needs_spec(&self, job: &str) -> bool {
        self.spec_job.as_deref() != Some(job) || self.spec_json.is_none()
    }

    fn load_spec(&mut self, job: &str, json: serde_json::Value) {
        // A late response must not replace edits to an already loaded job.
        if self.needs_spec(job) {
            self.spec_fields = flatten_spec(&json);
            self.spec_json = Some(json);
            self.spec_job = Some(job.to_owned());
            self.revision = self.revision.wrapping_add(1);
        }
    }

    fn close_spec(&mut self) {
        self.spec_fields.clear();
        self.spec_job = None;
        self.spec_json = None;
        self.revision = self.revision.wrapping_add(1);
    }
}

async fn refresh_panel(client: &Client, snap: &Mutex<Snapshot>, panel: &Panel) {
    match panel {
        Panel::Logs(job) => {
            if let Some(log) = bounded(client.job_logs(job, 200)).await {
                let mut current = snap.lock().unwrap_or_else(|e| e.into_inner());
                if current.log_job.as_ref() != Some(job)
                    || !current.log_lines.iter().map(String::as_str).eq(log.lines())
                {
                    current.log_job = Some(job.clone());
                    current.log_lines = log.lines().map(String::from).collect();
                    current.revision = current.revision.wrapping_add(1);
                }
            }
        }
        Panel::Detail(job) => {
            if let Some(history) = bounded(client.job_history(job)).await {
                let mut current = snap.lock().unwrap_or_else(|e| e.into_inner());
                if current.history_job.as_ref() != Some(job) || current.history != history {
                    current.history_job = Some(job.clone());
                    current.history = history;
                    current.revision = current.revision.wrapping_add(1);
                }
            }
        }
    }
}

pub fn run(
    config: Option<PathBuf>,
    manager: Option<String>,
    token: Option<String>,
) -> Result<(), String> {
    let local_config = manager.is_none();
    let connection = resolve_creds(config, manager, token)?;
    let cfg_path = connection.editable_config;
    let client = match connection.ca_cert {
        Some(path) => {
            let pem = std::fs::read(&path).map_err(|e| format!("cannot read ca_cert: {e}"))?;
            Client::new_with_ca(&connection.url, &connection.token, &pem)
        }
        None => Client::new(&connection.url, &connection.token),
    }
    .map_err(|e| e.to_string())?;

    // Only a few network refreshes run concurrently, even on large servers.
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    let snap = Arc::new(Mutex::new(Snapshot::default()));
    let (action_tx, action_rx) = std::sync::mpsc::channel::<UiCompletion>();

    {
        let snap = snap.clone();
        let client = client.clone();
        rt.spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(2));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                let mut fetched = Snapshot::default();
                match tokio::time::timeout(Duration::from_secs(3), fetch(&client, &mut fetched))
                    .await
                {
                    Ok(()) => {
                        let mut current = snap.lock().unwrap_or_else(|e| e.into_inner());
                        if current.error != fetched.error
                            || (fetched.error.is_none()
                                && (current.jobs != fetched.jobs
                                    || current.workers != fetched.workers))
                        {
                            if fetched.error.is_none() {
                                current.jobs = fetched.jobs;
                                current.workers = fetched.workers;
                            }
                            current.error = fetched.error;
                            current.revision = current.revision.wrapping_add(1);
                        }
                    }
                    Err(_) => {
                        let mut current = snap.lock().unwrap_or_else(|e| e.into_inner());
                        current.error = Some("manager refresh timed out".into());
                        current.revision = current.revision.wrapping_add(1);
                    }
                }
            }
        });
    }
    {
        let snap = snap.clone();
        let client = client.clone();
        rt.spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(10));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                if let Ok(Ok(proxies)) =
                    tokio::time::timeout(Duration::from_secs(3), client.list_proxies()).await
                {
                    let mut current = snap.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(proxies) = proxies["proxies"].as_array() {
                        if current.proxies != *proxies {
                            current.proxies.clone_from(proxies);
                            current.revision = current.revision.wrapping_add(1);
                        }
                    }
                }
            }
        });
    }

    // A single selection change cancels the old request and starts the new
    // one immediately. Hidden panels do no work and never copy the job list.
    let (panel_tx, mut panel_rx) = tokio::sync::watch::channel(None::<Panel>);
    {
        let snap = snap.clone();
        let client = client.clone();
        rt.spawn(async move {
            loop {
                let selected = panel_rx.borrow_and_update().clone();
                tokio::select! {
                    biased;
                    changed = panel_rx.changed() => {
                        if changed.is_err() { break; }
                    }
                    Some(()) = async {
                        let panel = selected.as_ref()?;
                        refresh_panel(&client, &snap, panel).await;
                        tokio::time::sleep(Duration::from_secs(2)).await;
                        Some(())
                    } => {}
                }
            }
        });
    }

    let mut app = App::new(cfg_path);
    // Discover a new local WARP installation only. Opening the console must
    // never replace an existing route (including one defined by an include).
    if let Some(cfg) = app.cfg_path.clone().filter(|_| local_config) {
        let client = client.clone();
        rt.spawn(async move {
            let configured = std::fs::read_to_string(&cfg)
                .ok()
                .and_then(|s| s.parse::<toml::Value>().ok())
                .is_none_or(|doc| doc.get("proxy").and_then(|p| p.get("cf-warp")).is_some());
            if configured {
                return;
            }
            if let Some(routes) = bounded(client.list_proxies()).await {
                if routes["proxies"]
                    .as_array()
                    .is_some_and(|list| !list.iter().any(|p| p["name"] == "cf-warp"))
                {
                    let _ = register_cf_warp(&client, &Some(cfg)).await;
                }
            }
        });
    }

    let mut terminal = ratatui::try_init().map_err(|e| {
        format!(
            "cannot initialize the terminal ({e}). Is TERM set? The TUI needs a real terminal — try `export TERM=xterm-256color` and avoid dumb terminals."
        )
    })?;
    let _restore = TerminalRestore;
    let mut redraw = true;
    let mut snap_view = Snapshot::default();
    loop {
        for complete in action_rx.try_iter() {
            complete(&mut app);
            redraw = true;
        }
        if let Ok(current) = snap.try_lock() {
            if current.revision != snap_view.revision {
                snap_view.clone_from(&current);
                redraw = true;
            }
        }
        if redraw {
            if let Some(name) = &app.edit_job {
                app.selected_name = Some(name.clone());
            }
            app.reconcile_selection(&snap_view);
            let panel = match app.mode {
                Mode::Logs => app.selected_name.clone().map(Panel::Logs),
                Mode::JobDetail => app.selected_name.clone().map(Panel::Detail),
                _ => None,
            };
            panel_tx.send_if_modified(|previous| {
                if *previous == panel {
                    return false;
                }
                *previous = panel;
                true
            });
            terminal
                .draw(|f| render(f, &mut app, &snap_view))
                .map_err(|e| e.to_string())?;
            redraw = false;
        }
        if !event::poll(Duration::from_millis(50)).map_err(|e| e.to_string())? {
            continue;
        }
        let ev = event::read().map_err(|e| e.to_string())?;
        let Event::Key(key) = ev else {
            redraw |= matches!(ev, Event::Resize(_, _));
            continue;
        };
        if key.kind != KeyEventKind::Press {
            continue;
        }

        redraw = true;
        // Input overlay first: characters fill the buffer, Enter advances.
        match &mut app.input {
            Input::None => {}
            Input::ListEdit { .. } => {
                let (field, mut items, mut idx) = match &app.input {
                    Input::ListEdit { field, items, idx } => (field.clone(), items.clone(), *idx),
                    _ => unreachable!(),
                };
                let mut reopen = None;
                match key.code {
                    KeyCode::Esc => {
                        let mut s = snap.lock().unwrap_or_else(|e| e.into_inner());
                        s.revision = s.revision.wrapping_add(1);
                        if let Some(json) = s.spec_json.as_mut() {
                            set_json_array(json, &field, items);
                            s.spec_fields = flatten_spec(json);
                        }
                        app.input = Input::None;
                        continue;
                    }
                    KeyCode::Up => idx = idx.saturating_sub(1),
                    KeyCode::Down => {
                        if !items.is_empty() {
                            idx = (idx + 1).min(items.len().saturating_sub(1));
                        }
                    }
                    KeyCode::Char('d') | KeyCode::Delete | KeyCode::Backspace => {
                        if idx < items.len() {
                            items.remove(idx);
                            if idx >= items.len() {
                                idx = items.len().saturating_sub(1);
                            }
                        }
                    }
                    KeyCode::Char('a') | KeyCode::Enter => {
                        let options = if field == "options" {
                            rsync_extra_options()
                        } else if field == "exclude" {
                            vec![
                                ("lost+found".into(), "lost+found".into()),
                                (".~tmp~/".into(), ".~tmp~/".into()),
                                ("自定义…".into(), String::new()),
                            ]
                        } else {
                            vec![("自定义…".into(), String::new())]
                        };
                        reopen = Some(Input::Pick {
                            title: format!(" add {field} "),
                            options,
                            idx: 0,
                            kind: PickKind::ListAppend {
                                field: field.clone(),
                            },
                        });
                    }
                    _ => {}
                }
                app.input = reopen.unwrap_or(Input::ListEdit { field, items, idx });
                continue;
            }
            _ => {
                match key.code {
                    KeyCode::Esc => {
                        app.input = Input::None;
                        app.input_buf.clear();
                    }
                    KeyCode::Backspace => {
                        app.input_buf.pop();
                    }
                    KeyCode::Enter => {
                        let buf = std::mem::take(&mut app.input_buf);
                        match std::mem::replace(&mut app.input, Input::None) {
                            Input::Search => {
                                app.search = buf.trim().to_string();
                            }
                            Input::SpecValue { field } => {
                                // Merge into the snapshot spec JSON (saved
                                // via S in the SpecEdit view).
                                {
                                    let mut s = snap.lock().unwrap_or_else(|e| e.into_inner());
                                    s.revision = s.revision.wrapping_add(1);
                                    if let Some(json) = s.spec_json.as_mut() {
                                        if let Some(name) = field.strip_suffix("[]") {
                                            let mut items = json
                                                .get(name)
                                                .map(json_array_strings)
                                                .unwrap_or_default();
                                            let item = buf.trim();
                                            if !item.is_empty() && !items.iter().any(|x| x == item)
                                            {
                                                items.push(item.to_string());
                                            }
                                            set_json_array(json, name, items.clone());
                                            s.spec_fields = flatten_spec(json);
                                            app.input = Input::ListEdit {
                                                field: name.to_string(),
                                                items,
                                                idx: 0,
                                            };
                                        } else {
                                            set_json_field(json, &field, buf.trim());
                                            s.spec_fields = flatten_spec(json);
                                        }
                                    }
                                }
                                app.mode = Mode::SpecEdit;
                            }
                            Input::WorkerSelect { job, candidates } => {
                                let sel = buf.trim().parse::<usize>().unwrap_or(0);
                                let worker = candidates.get(sel).cloned().unwrap_or_default();
                                if !worker.is_empty() {
                                    let cfg = app.cfg_path.clone();
                                    let client = client.clone();
                                    let job2 = job.clone();
                                    start_action(
                                        &rt,
                                        &mut app,
                                        &action_tx,
                                        async move {
                                            let path = cfg.ok_or(
                                                "TUI needs -c <config> to assign workers"
                                                    .to_string(),
                                            )?;
                                            upsert_job_worker(&path, &job2, &worker)?;
                                            let applied =
                                                client.reload().await.map_err(|e| e.to_string())?;
                                            Ok::<String, String>(format!("job `{job2}` pinned to worker `{worker}`, reload applied {applied} job(s)"))
                                        },
                                        move |app, result| {
                                            app.notice = Some(match result {
                                                Ok(m) => m,
                                                Err(e) => format!("error: {e}"),
                                            });
                                        },
                                    );
                                }
                            }
                            Input::ProxyName => {
                                app.input = Input::ProxyUrl { name: buf };
                            }
                            Input::ProxyUrl { name } => {
                                app.input = Input::ProxyExpose { name, url: buf };
                            }
                            Input::ProxyExpose { name, url } => {
                                // Commit: write config + reload.
                                let kind = if url.starts_with("socks5h://") {
                                    "socks5h"
                                } else {
                                    "http"
                                };
                                let expose = if buf.trim().is_empty() {
                                    None
                                } else {
                                    Some(buf.trim().to_string())
                                };
                                let cfg = app.cfg_path.clone();
                                let client = client.clone();
                                start_action(
                                    &rt,
                                    &mut app,
                                    &action_tx,
                                    async move {
                                        let path = cfg.ok_or(
                                            "TUI needs -c <config> to add proxies".to_string(),
                                        )?;
                                        upsert_proxy_section(
                                            &path,
                                            &name,
                                            kind,
                                            &url,
                                            expose.as_deref(),
                                        )?;
                                        let applied =
                                            client.reload().await.map_err(|e| e.to_string())?;
                                        Ok::<String, String>(format!(
                                            "proxy `{name}` added, reload applied {applied} job(s)"
                                        ))
                                    },
                                    move |app, result| {
                                        app.notice = match result {
                                            Ok(m) => Some(m),
                                            Err(e) => Some(format!("error: {e}")),
                                        };
                                    },
                                );
                            }
                            Input::JobName => {
                                app.input = Input::Pick {
                                    title: " Provider ".into(),
                                    options: provider_options(),
                                    idx: 0,
                                    kind: PickKind::NewProvider { name: buf },
                                };
                            }
                            Input::JobUpstream { name, provider } => {
                                app.input = Input::JobStorage {
                                    name,
                                    provider,
                                    upstream: buf,
                                };
                            }
                            Input::JobStorage {
                                name,
                                provider,
                                upstream,
                            } => {
                                app.input = Input::Pick {
                                    title: " Schedule ".into(),
                                    options: schedule_options(),
                                    idx: 0,
                                    kind: PickKind::NewSchedule {
                                        name,
                                        provider,
                                        upstream,
                                        storage: buf,
                                    },
                                };
                            }
                            Input::Pick {
                                options, idx, kind, ..
                            } => {
                                let value =
                                    options.get(idx).map(|(_, v)| v.clone()).unwrap_or_default();
                                match kind {
                                    PickKind::NewProvider { name } => {
                                        app.input = Input::JobUpstream {
                                            name,
                                            provider: value,
                                        };
                                    }
                                    PickKind::NewSchedule {
                                        name,
                                        provider,
                                        upstream,
                                        storage,
                                    } => {
                                        let schedule = value;
                                        let cfg = app.cfg_path.clone();
                                        let client = client.clone();
                                        start_action(
                                            &rt,
                                            &mut app,
                                            &action_tx,
                                            async move {
                                                let path = cfg.ok_or(
                                                    "TUI needs -c <config> to add jobs".to_string(),
                                                )?;
                                                upsert_job_section(
                                                    &path, &name, &provider, &upstream, &storage,
                                                    &schedule,
                                                )?;
                                                let applied = client
                                                    .reload()
                                                    .await
                                                    .map_err(|e| e.to_string())?;
                                                Ok::<String, String>(format!("job `{name}` created ({provider}, schedule {schedule}), reload applied {applied} job(s)"))
                                            },
                                            move |app, result| {
                                                app.notice = match result {
                                                    Ok(m) => Some(m),
                                                    Err(e) => Some(format!("error: {e}")),
                                                };
                                            },
                                        );
                                    }
                                    PickKind::SpecField { field } => {
                                        {
                                            let mut s =
                                                snap.lock().unwrap_or_else(|e| e.into_inner());
                                            s.revision = s.revision.wrapping_add(1);
                                            if let Some(json) = s.spec_json.as_mut() {
                                                set_json_field(json, &field, value.trim());
                                                s.spec_fields = flatten_spec(json);
                                            }
                                        }
                                        app.mode = Mode::SpecEdit;
                                    }
                                    PickKind::ListAppend { field } => {
                                        if value.is_empty() {
                                            app.input = Input::SpecValue {
                                                field: format!("{field}[]"),
                                            };
                                            app.input_buf.clear();
                                        } else if value.ends_with('=') || value.ends_with('/') {
                                            app.input = Input::SpecValue {
                                                field: format!("{field}[]"),
                                            };
                                            app.input_buf = value;
                                        } else {
                                            let mut s =
                                                snap.lock().unwrap_or_else(|e| e.into_inner());
                                            s.revision = s.revision.wrapping_add(1);
                                            if let Some(json) = s.spec_json.as_mut() {
                                                let mut items = json
                                                    .get(&field)
                                                    .map(json_array_strings)
                                                    .unwrap_or_default();
                                                if !items.contains(&value) {
                                                    items.push(value);
                                                }
                                                set_json_array(json, &field, items.clone());
                                                s.spec_fields = flatten_spec(json);
                                                app.input = Input::ListEdit {
                                                    field,
                                                    items,
                                                    idx: 0,
                                                };
                                            }
                                        }
                                        app.mode = Mode::SpecEdit;
                                    }
                                }
                            }
                            Input::None => {}
                            Input::ListEdit { .. } => {}
                        }
                    }
                    KeyCode::Up | KeyCode::Down => {
                        if let Input::WorkerSelect { candidates, .. } = &app.input {
                            let cur = app.input_buf.trim().parse::<usize>().unwrap_or(0);
                            let next = match key.code {
                                KeyCode::Up => cur.saturating_sub(1),
                                _ => (cur + 1).min(candidates.len().saturating_sub(1)),
                            };
                            app.input_buf = next.to_string();
                        }
                        if let Input::Pick { options, idx, .. } = &mut app.input {
                            *idx = match key.code {
                                KeyCode::Up => idx.saturating_sub(1),
                                _ => (*idx + 1).min(options.len().saturating_sub(1)),
                            };
                        }
                    }
                    KeyCode::Char(c) => app.input_buf.push(c),
                    _ => {}
                }
                continue;
            }
        }

        // Structured job editor: arrows select a field, Enter edits its
        // value, S rewrites the whole job block and reloads.
        if app.mode == Mode::SpecEdit {
            if key.code != KeyCode::Esc
                && (snap_view.spec_job.as_deref() != app.edit_job.as_deref()
                    || snap_view.spec_json.is_none())
            {
                app.notice = Some("waiting for selected job configuration".into());
                continue;
            }
            match key.code {
                KeyCode::Esc => {
                    snap.lock().unwrap_or_else(|e| e.into_inner()).close_spec();
                    app.mode = Mode::JobDetail;
                    app.edit_job = None;
                }
                KeyCode::Up => app.spec_field = app.spec_field.saturating_sub(1),
                KeyCode::Down => {
                    app.spec_field =
                        (app.spec_field + 1).min(snap_view.spec_fields.len().saturating_sub(1));
                }
                KeyCode::Enter => {
                    if let Some((field, value)) = snap_view.spec_fields.get(app.spec_field) {
                        if matches!(
                            field.as_str(),
                            "options"
                                | "exclude"
                                | "env"
                                | "volumes"
                                | "docker_command"
                                | "depends_on"
                        ) {
                            let items = snap_view
                                .spec_json
                                .as_ref()
                                .and_then(|j| j.get(field))
                                .map(json_array_strings)
                                .unwrap_or_default();
                            app.input = Input::ListEdit {
                                field: field.clone(),
                                items,
                                idx: 0,
                            };
                        } else if let Some(options) = pick_options_for_field(field, &snap_view) {
                            let idx = options.iter().position(|(_, v)| v == value).unwrap_or(0);
                            app.input = Input::Pick {
                                title: format!(" {field} "),
                                options,
                                idx,
                                kind: PickKind::SpecField {
                                    field: field.clone(),
                                },
                            };
                        } else {
                            app.input = Input::SpecValue {
                                field: field.clone(),
                            };
                            app.input_buf = value.clone();
                        }
                    }
                }
                KeyCode::Char('S') => {
                    if let Some(job) = app
                        .edit_job
                        .clone()
                        .or_else(|| snap_view.jobs.get(app.selected).map(|j| j.name.clone()))
                    {
                        let json = snap_view.spec_json.clone();
                        let cfg = app.cfg_path.clone();
                        let client = client.clone();
                        start_action(
                            &rt,
                            &mut app,
                            &action_tx,
                            async move {
                                let path = cfg.ok_or("no config path".to_string())?;
                                let json = json.ok_or("no job spec loaded".to_string())?;
                                upsert_job_block(&path, &job, &json)?;
                                let applied = client.reload().await.map_err(|e| e.to_string())?;
                                Ok::<String, String>(format!(
                                    "job `{job}` saved, reload applied {applied} job(s)"
                                ))
                            },
                            move |app, result| {
                                app.notice = Some(match result {
                                    Ok(m) => m,
                                    Err(e) => format!("error: {e}"),
                                });
                            },
                        );
                        snap.lock().unwrap_or_else(|e| e.into_inner()).close_spec();
                        app.edit_job = None;
                        app.mode = Mode::JobDetail;
                    }
                }
                _ => {}
            }
            continue;
        }

        // Config editor mode: full editing keys.
        if app.mode == Mode::Config {
            match key.code {
                KeyCode::Esc => {
                    if app.dirty {
                        app.notice = Some("unsaved changes discarded".to_string());
                    }
                    app.dirty = false;
                    app.mode = Mode::Jobs;
                }
                KeyCode::Tab => {
                    if app.dirty {
                        app.notice = Some(
                            "save changes before switching files (Ctrl+S), or Esc to discard"
                                .into(),
                        );
                        continue;
                    }
                    if !app.config_files.is_empty() {
                        app.config_idx = (app.config_idx + 1) % app.config_files.len();
                        load_config_file(&mut app);
                    }
                }
                KeyCode::Char('s') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    if let Some(path) = app.config_files.get(app.config_idx).cloned() {
                        let content = app.file_lines.join("\n") + "\n";
                        let saved_path = path.clone();
                        let saved_content = content.clone();
                        let client = client.clone();
                        start_action(
                            &rt,
                            &mut app,
                            &action_tx,
                            async move {
                                std::fs::write(&path, &content).map_err(|e| e.to_string())?;
                                if path.file_name().is_some_and(|name| name == "worker.toml") {
                                    return Ok::<_, String>(format!(
                                        "{} saved (restart the worker to apply)",
                                        path.display()
                                    ));
                                }
                                match client.reload().await {
                                    Ok(n) => Ok(format!(
                                        "{} saved, reload applied {n} job(s)",
                                        path.display()
                                    )),
                                    Err(e) => {
                                        Ok(format!("{} saved, reload failed: {e}", path.display()))
                                    }
                                }
                            },
                            move |app, result| {
                                finish_file_save(app, &saved_path, &saved_content, result)
                            },
                        );
                    }
                }
                KeyCode::Up => app.cur_row = app.cur_row.saturating_sub(1),
                KeyCode::Down => {
                    app.cur_row = (app.cur_row + 1).min(app.file_lines.len().saturating_sub(1));
                }
                KeyCode::Left => app.cur_col = app.cur_col.saturating_sub(1),
                KeyCode::Right => app.cur_col += 1,
                KeyCode::Enter => {
                    let line = app.file_lines.get(app.cur_row).cloned().unwrap_or_default();
                    let col = char_byte(&line, app.cur_col);
                    let (head, tail) = line.split_at(col);
                    app.file_lines[app.cur_row] = head.to_string();
                    app.file_lines.insert(app.cur_row + 1, tail.to_string());
                    app.cur_row += 1;
                    app.cur_col = 0;
                    app.dirty = true;
                }
                KeyCode::Backspace => {
                    let line = app.file_lines.get(app.cur_row).cloned().unwrap_or_default();
                    if app.cur_col > 0 {
                        let position = app.cur_col.min(line.chars().count()).saturating_sub(1);
                        let col = char_byte(&line, position);
                        let mut l = line;
                        if col < l.len() {
                            l.remove(col);
                        }
                        app.file_lines[app.cur_row] = l;
                        app.cur_col = position;
                    } else if app.cur_row > 0 {
                        let removed = app.file_lines.remove(app.cur_row);
                        app.cur_row -= 1;
                        let cur = &app.file_lines[app.cur_row];
                        app.cur_col = cur.chars().count();
                        app.file_lines[app.cur_row] = format!("{cur}{removed}");
                    }
                    app.dirty = true;
                }
                KeyCode::Delete => {
                    if let Some(line) = app.file_lines.get(app.cur_row).cloned() {
                        if app.cur_col < line.chars().count() && !line.is_empty() {
                            let mut l = line;
                            l.remove(char_byte(&l, app.cur_col));
                            app.file_lines[app.cur_row] = l;
                            app.dirty = true;
                        }
                    }
                }
                KeyCode::Char(c) => {
                    let line = app.file_lines.get(app.cur_row).cloned().unwrap_or_default();
                    let col = char_byte(&line, app.cur_col);
                    let mut l = line;
                    l.insert(col, c);
                    app.file_lines[app.cur_row] = l;
                    app.cur_col = app.cur_col.min(
                        app.file_lines[app.cur_row]
                            .chars()
                            .count()
                            .saturating_sub(1),
                    ) + 1;
                    app.dirty = true;
                }
                _ => {}
            }
            continue;
        }

        match key.code {
            KeyCode::PageUp if app.mode == Mode::Logs => {
                app.log_offset = app
                    .log_offset
                    .saturating_add(10)
                    .min(snap_view.log_lines.len().saturating_sub(1))
            }
            KeyCode::PageDown if app.mode == Mode::Logs => {
                app.log_offset = app.log_offset.saturating_sub(10)
            }
            KeyCode::End if app.mode == Mode::Logs => app.log_offset = 0,
            KeyCode::Char('q') | KeyCode::F(10) => break Ok(()),
            KeyCode::F(1) => app.mode = Mode::Jobs,
            KeyCode::F(2) => app.mode = Mode::Workers,
            KeyCode::F(3) => app.mode = Mode::Proxies,
            KeyCode::F(5) => app.mode = Mode::Logs,
            KeyCode::F(6) | KeyCode::Char('e') if app.cfg_path.is_none() => {
                app.notice = Some("Configuration editing requires a local manager config".into());
            }
            KeyCode::F(6) => {
                load_config_files(&mut app);
                app.mode = Mode::Config;
            }
            KeyCode::Char('e') if app.mode == Mode::Proxies => {
                load_config_files(&mut app);
                app.mode = Mode::Config;
            }
            KeyCode::Char('e') if app.mode == Mode::JobDetail => {
                // The spec may contain credentials. Fetch it only on an
                // explicit edit and never render it over a different job.
                if let Some(name) = app.selected_name.clone() {
                    let selected = name.clone();
                    let client = client.clone();
                    let snap = snap.clone();
                    start_action(
                        &rt,
                        &mut app,
                        &action_tx,
                        async move { client.job_spec(&name).await },
                        move |app, result| {
                            app.notice = None;
                            if app.mode != Mode::JobDetail
                                || app.selected_name.as_ref() != Some(&selected)
                            {
                                return;
                            }
                            match result {
                                Ok(spec) => {
                                    if let Ok(json) = serde_json::to_value(spec) {
                                        let mut current =
                                            snap.lock().unwrap_or_else(|e| e.into_inner());
                                        current.load_spec(&selected, spec_to_editor(&json));
                                        app.edit_job = Some(selected);
                                        app.spec_field = 0;
                                        app.mode = Mode::SpecEdit;
                                    }
                                }
                                Err(error) => {
                                    app.notice =
                                        Some(format!("Cannot load job configuration: {error}"))
                                }
                            }
                        },
                    );
                }
            }
            KeyCode::Up => {
                if app.mode == Mode::Workers {
                    let cur = app.workers_state.selected().unwrap_or(0);
                    let next = cur.saturating_sub(1);
                    app.workers_state.select(Some(next));
                } else {
                    app.move_job(&snap_view, false);
                }
            }
            KeyCode::Down => {
                if app.mode == Mode::Workers {
                    let cur = app.workers_state.selected().unwrap_or(0);
                    let next = (cur + 1).min(snap_view.workers.len().saturating_sub(1));
                    app.workers_state.select(Some(next));
                } else {
                    app.move_job(&snap_view, true);
                }
            }
            KeyCode::Char('d') if app.mode == Mode::Workers => {
                let idx = app.workers_state.selected().unwrap_or(0);
                if let Some(w) = snap_view.workers.get(idx) {
                    let client = client.clone();
                    let id = w.id.clone();
                    let for_async = id.clone();
                    start_action(
                        &rt,
                        &mut app,
                        &action_tx,
                        async move { client.unregister(&for_async).await },
                        move |app, result| {
                            app.notice = Some(match result {
                                Ok(()) => format!("worker `{id}` removed"),
                                Err(e) => format!("error: {e}"),
                            });
                        },
                    );
                }
            }
            KeyCode::Enter if app.mode == Mode::Jobs => app.mode = Mode::JobDetail,
            KeyCode::Char('w') if app.mode == Mode::JobDetail => {
                if let Some(job) = snap_view.jobs.get(app.selected) {
                    let candidates: Vec<String> = snap_view
                        .workers
                        .iter()
                        .filter(|w| w.status == "ONLINE")
                        .map(|w| w.id.clone())
                        .collect();
                    if candidates.is_empty() {
                        app.notice = Some("no ONLINE workers to choose from".to_string());
                    } else {
                        app.input = Input::WorkerSelect {
                            job: job.name.clone(),
                            candidates,
                        };
                        app.input_buf = "0".to_string();
                    }
                }
            }
            KeyCode::Esc if app.mode == Mode::JobDetail => app.mode = Mode::Jobs,
            KeyCode::Char('r') if app.mode == Mode::Jobs || app.mode == Mode::JobDetail => {
                if let Some(job) = snap_view.jobs.get(app.selected) {
                    let client = client.clone();
                    let name = job.name.clone();
                    let for_async = name.clone();
                    start_action(
                        &rt,
                        &mut app,
                        &action_tx,
                        async move { client.trigger_run(&for_async).await },
                        move |app, result| {
                            app.notice = Some(match result {
                                Ok(id) => format!(
                                    "run triggered for `{name}`: {}",
                                    &id[..id.len().min(8)]
                                ),
                                Err(e) => format!("error: {e}"),
                            });
                        },
                    );
                }
            }
            KeyCode::Char('s') if app.mode == Mode::Jobs || app.mode == Mode::JobDetail => {
                if let Some(job) = snap_view.jobs.get(app.selected) {
                    let client = client.clone();
                    let name = job.name.clone();
                    let for_async = name.clone();
                    start_action(
                        &rt,
                        &mut app,
                        &action_tx,
                        async move { client.stop_run(&for_async).await },
                        move |app, result| {
                            app.notice = Some(match result {
                                Ok(()) => format!("stop requested for `{name}`"),
                                Err(e) => format!("error: {e}"),
                            });
                        },
                    );
                }
            }
            KeyCode::Char('/') if app.mode == Mode::Jobs => {
                app.input = Input::Search;
                app.input_buf = app.search.clone();
            }
            KeyCode::Char('D') if app.mode == Mode::Jobs || app.mode == Mode::JobDetail => {
                if let Some(job) = app.selected_job(&snap_view).map(|j| j.name.clone()) {
                    let client = client.clone();
                    let name = job.clone();
                    start_action(
                        &rt,
                        &mut app,
                        &action_tx,
                        async move { client.delete_job(&job).await },
                        move |app, result| {
                            app.notice = Some(match result {
                                Ok(()) => {
                                    app.mode = Mode::Jobs;
                                    format!("deleted job `{name}` (config + database)")
                                }
                                Err(e) => format!("delete `{name}` failed: {e}"),
                            });
                        },
                    );
                    // Force the next tick to refresh jobs; the deleted name
                    // must not stay selected.
                    if app.selected > 0 {
                        app.selected -= 1;
                        app.jobs_state.select(Some(app.selected));
                    }
                }
            }
            KeyCode::Char('n') if app.mode == Mode::Jobs => {
                app.input = Input::JobName;
                app.input_buf.clear();
            }
            KeyCode::Char('a') if app.mode == Mode::Proxies => {
                app.input = Input::ProxyName;
                app.input_buf.clear();
            }
            KeyCode::Char('w') if app.mode == Mode::Proxies => {
                let client = client.clone();
                let cfg = app.cfg_path.clone();
                start_action(
                    &rt,
                    &mut app,
                    &action_tx,
                    async move { register_cf_warp(&client, &cfg).await },
                    move |app, result| {
                        app.notice = Some(match result {
                            Ok(m) => m,
                            Err(e) => format!("error: {e}"),
                        });
                    },
                );
            }
            _ => {}
        }
    }
}

struct ConsoleConnection {
    url: String,
    token: String,
    ca_cert: Option<PathBuf>,
    editable_config: Option<PathBuf>,
}

fn resolve_creds(
    config: Option<PathBuf>,
    manager: Option<String>,
    token: Option<String>,
) -> Result<ConsoleConnection, String> {
    let path = find_config(config)?;
    if path.file_name().is_some_and(|f| f == "worker.toml") {
        // Reuse config expansion and include handling. A worker connection
        // grants no access to a local manager configuration editor.
        let cfg = ConfigLoader::load(&path, &CliOverrides::default()).map_err(|e| e.to_string())?;
        let worker = cfg
            .extras
            .get("worker")
            .and_then(|v| v.as_table())
            .ok_or("worker.toml needs a [worker] section")?;
        let field = |k: &str| {
            worker
                .get(k)
                .and_then(|v| v.as_str())
                .filter(|v| !v.is_empty())
        };
        let assigned = field("manager").ok_or("missing worker.manager")?;
        let url = manager.unwrap_or_else(|| assigned.to_owned());
        let same_manager = url.trim_end_matches('/') == assigned.trim_end_matches('/');
        if !same_manager && token.is_none() {
            return Err("pass --token when overriding the worker manager".into());
        }
        return Ok(ConsoleConnection {
            url,
            token: token
                .or_else(|| field("token").map(str::to_owned))
                .ok_or("missing worker.token")?,
            ca_cert: field("ca_cert").filter(|_| same_manager).map(PathBuf::from),
            editable_config: None,
        });
    }
    let cfg = ConfigLoader::load_api(&path).map_err(|e| e.to_string())?;
    let url = manager.unwrap_or_else(|| {
        let scheme = if cfg.tls.cert.is_some() {
            "https"
        } else {
            "http"
        };
        format!("{scheme}://{}", cfg.listen)
    });
    let token = token
        .or_else(|| cfg.tokens.first().map(|t| t.token.clone()))
        .ok_or("no api token configured (set [api.tokens] or pass --token)")?;
    Ok(ConsoleConnection {
        url,
        token,
        ca_cert: None,
        editable_config: Some(path),
    })
}

fn find_config(explicit: Option<PathBuf>) -> Result<PathBuf, String> {
    if let Some(p) = explicit {
        if p.exists() {
            return Ok(p);
        }
        return Err(format!("config file not found: {}", p.display()));
    }
    for candidate in [
        "synora.toml",
        "config/synora.toml",
        "/etc/synora/synora.toml",
        "/etc/synora/worker.toml",
    ] {
        let p = PathBuf::from(candidate);
        if p.exists() {
            return Ok(p);
        }
    }
    Err("no config file found (use -c PATH)".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_only_console_uses_the_assigned_manager_and_token() {
        let dir = std::env::temp_dir().join(synora_core::RunId::new().to_string());
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("worker.toml");
        std::fs::write(
            &path,
            r#"[worker]
name = "test"
manager = "http://192.0.2.3:9290"
token = "sample-worker-token-for-loopback-test"
"#,
        )
        .unwrap();
        let ConsoleConnection {
            url,
            token,
            editable_config,
            ..
        } = resolve_creds(Some(path.clone()), None, None).unwrap();
        assert!(editable_config.is_none());
        assert_eq!(url, "http://192.0.2.3:9290");
        assert_eq!(token, "sample-worker-token-for-loopback-test");
        assert!(resolve_creds(Some(path), Some("http://other".into()), None).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn async_file_save_never_clears_newer_unsaved_edits() {
        let mut app = App::new(None);
        app.config_files = vec![PathBuf::from("one.toml"), PathBuf::from("two.toml")];
        app.file_lines = vec!["new edits".into()];
        app.dirty = true;
        finish_file_save(
            &mut app,
            std::path::Path::new("one.toml"),
            "saved\n",
            Ok("saved".into()),
        );
        assert!(app.dirty);
        app.config_idx = 1;
        app.file_lines = vec!["saved".into()];
        finish_file_save(
            &mut app,
            std::path::Path::new("one.toml"),
            "saved\n",
            Ok("saved".into()),
        );
        assert!(app.dirty);
        app.config_idx = 0;
        finish_file_save(
            &mut app,
            std::path::Path::new("one.toml"),
            "saved\n",
            Ok("saved".into()),
        );
        assert!(!app.dirty);
    }

    #[test]
    fn pending_command_does_not_block_navigation_or_allow_duplicate_actions() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut app = App::new(None);
        let (tx, rx) = std::sync::mpsc::channel::<UiCompletion>();
        let (release, wait) = tokio::sync::oneshot::channel::<()>();
        start_action(
            &rt,
            &mut app,
            &tx,
            async move {
                wait.await.map_err(|e| e.to_string())?;
                Ok::<_, String>("done".to_string())
            },
            |app, result| app.notice = Some(result.unwrap()),
        );
        assert!(app.action_pending);
        app.mode = Mode::Logs;
        app.search = "still responsive".into();
        assert!(rx.try_recv().is_err());
        start_action(
            &rt,
            &mut app,
            &tx,
            async {
                panic!("duplicate must not execute");
                #[allow(unreachable_code)]
                Ok::<_, String>(())
            },
            |_, _| {},
        );
        release.send(()).unwrap();
        let complete = rx.recv_timeout(Duration::from_secs(3)).unwrap();
        complete(&mut app);
        assert!(!app.action_pending);
        assert_eq!(app.search, "still responsive");
        assert_eq!(app.notice.as_deref(), Some("done"));
    }

    #[test]
    fn warning_completion_has_a_distinct_visible_status() {
        assert_eq!(status_label("SUCCESS_WITH_WARNINGS"), "done (warn)");
        assert_eq!(status_color("success_with_warnings"), Color::Yellow);
        assert_ne!(
            status_color("success_with_warnings"),
            status_color("failed")
        );
    }

    #[test]
    fn proxy_section_add_and_replace() {
        let dir = std::env::temp_dir().join(format!("synora-console-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("synora.toml");
        std::fs::write(&path, "[daemon]\nlog_dir = \"/tmp\"\n").unwrap();

        // Add a new section.
        upsert_proxy_section(
            &path,
            "cf-warp",
            "socks5h",
            "socks5h://127.0.0.1:40000",
            None,
        )
        .unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("[proxy.cf-warp]"));
        assert!(text.contains("socks5h://127.0.0.1:40000"));
        assert!(text.contains("expose = \"127.0.0.1:14000\""));
        assert!(!text.contains("expose_auth"));

        // Replace it (re-register with a different port + expose).
        upsert_proxy_section(
            &path,
            "cf-warp",
            "socks5h",
            "socks5h://127.0.0.1:40001",
            Some("0.0.0.0:4000"),
        )
        .unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("socks5h://127.0.0.1:40001"));
        assert!(text.contains("expose = \"0.0.0.0:4000\""));
        assert!(!text.contains("40000"));
        assert_eq!(text.matches("[proxy.cf-warp]").count(), 1);
        // Other sections survive.
        assert!(text.contains("[daemon]"));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn proxy_updates_preserve_auth_health_checks_and_comments() {
        let dir = std::env::temp_dir().join(synora_core::RunId::new().to_string());
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("synora.toml");
        std::fs::write(
            &path,
            r#"[proxy.cf-warp]
type = "socks5h"
url = "socks5h://127.0.0.1:40000"
expose = "192.0.2.10:14000"  # worker LAN
expose_auth = 'example:secret'
healthcheck = "https://example.com/"
timeout = "8s"
"#,
        )
        .unwrap();
        upsert_proxy_section(
            &path,
            "cf-warp",
            "socks5h",
            "socks5h://127.0.0.1:40001",
            None,
        )
        .unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("# worker LAN"));
        let cfg: toml::Value = toml::from_str(&text).unwrap();
        let proxy = &cfg["proxy"]["cf-warp"];
        assert_eq!(proxy["expose"].as_str(), Some("192.0.2.10:14000"));
        assert_eq!(proxy["expose_auth"].as_str(), Some("example:secret"));
        assert_eq!(proxy["timeout"].as_str(), Some("8s"));
        assert_eq!(proxy["healthcheck"].as_str(), Some("https://example.com/"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn proxy_section_upsert_is_idempotent() {
        let dir = std::env::temp_dir().join(format!("synora-console-idem-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("synora.toml");
        let seed = "[proxy.a]\ntype = \"socks5h\"\nurl = \"u1\"\n\n[proxy.b]\ntype = \"http\"\nurl = \"u2\"\n";
        std::fs::write(&path, seed).unwrap();

        // Existing section: two consecutive upserts must leave the file
        // unchanged.
        upsert_proxy_section(&path, "a", "socks5h", "u1", None).unwrap();
        let once = std::fs::read_to_string(&path).unwrap();
        upsert_proxy_section(&path, "a", "socks5h", "u1", None).unwrap();
        let twice = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            once, twice,
            "replace must be idempotent:\n{once}\nvs\n{twice}"
        );

        // New section: one call adds it with exactly one blank-line
        // separator; a second call (which takes the replace path) must
        // leave the file unchanged.
        upsert_proxy_section(&path, "c", "http", "u3", None).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("\n\n[proxy.c]\n"),
            "new section needs one blank line separator: {text}"
        );
        assert_eq!(text.matches("[proxy.c]").count(), 1);
        upsert_proxy_section(&path, "c", "http", "u3", None).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            text,
            "add-then-replace must be idempotent"
        );

        std::fs::remove_dir_all(&dir).ok();
    }
}

#[cfg(test)]
mod block_tests {
    use super::*;

    #[test]
    fn job_block_replace() {
        let dir = std::env::temp_dir().join(format!("synora-block-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("jobs.toml");
        std::fs::write(
            &path,
            "[[jobs]]\nname = \"a\"\nschedule = \"manual\"\nprovider = \"rsync\"\nupstream = \"u\"\nstorage = \"/s\"\n\n[[jobs]]\nname = \"b\"\nschedule = \"manual\"\nprovider = \"rsync\"\nupstream = \"u2\"\nstorage = \"/s2\"\n",
        )
        .unwrap();
        let json = serde_json::json!({
            "name": "a",
            "schedule": "interval",
            "every": "6h",
            "provider": "rsync",
            "upstream": "u",
            "storage": "/s",
            "enabled": true
        });
        upsert_job_block(&path, "a", &json).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("every = \"6h\""), "text: {text}");
        assert!(text.contains("name = \"b\""), "job b must survive: {text}");
        assert!(
            !text.contains("name = \"a\"\nschedule = \"manual\""),
            "old block must be gone"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn spec_editor_shows_rsync_options() {
        let spec = serde_json::json!({
            "name": "GXDE",
            "provider": {
                "type": "rsync",
                "options": ["--password-file=/etc/synora/syncpassword/gxde", "--delete-excluded", "--timeout=1800"],
                "exclude": []
            },
            "schedule": {"kind": {"kind": "interval", "every": [14400, 0]}},
            "enabled": true
        });
        let editor = spec_to_editor(&spec);
        assert_eq!(editor["provider"], "rsync");
        let fields = flatten_spec(&editor);
        let map: std::collections::HashMap<_, _> = fields.into_iter().collect();
        assert!(map["options"].contains("--timeout=1800"), "{map:?}");
        assert!(map["options"].contains("--delete-excluded"), "{map:?}");
        assert_eq!(map["schedule"], "interval");
        assert_eq!(map["every"], "4h");
    }
}

#[cfg(test)]
mod interaction_tests {
    use super::*;
    fn jobs(names: &[&str]) -> Snapshot {
        Snapshot {
            jobs: names
                .iter()
                .map(|name| {
                    serde_json::from_value(serde_json::json!({
                        "name": name, "enabled": true, "status": "SUCCESS", "provider": "rsync",
                        "storage_path": "/mirror", "schedule": "manual"
                    }))
                    .unwrap()
                })
                .collect(),
            ..Default::default()
        }
    }
    #[test]
    fn filtering_and_refresh_keep_action_target_on_highlighted_job() {
        let mut app = App::new(None);
        let snap = jobs(&["alpha", "beta", "gamma"]);
        app.search = "beta".into();
        app.reconcile_selection(&snap);
        assert_eq!(app.selected_job(&snap).unwrap().name, "beta");
        assert_eq!(app.jobs_state.selected(), Some(0));
        app.move_job(&snap, true);
        assert_eq!(app.selected_job(&snap).unwrap().name, "beta");
        let refreshed = jobs(&["beta", "alpha"]);
        app.reconcile_selection(&refreshed);
        assert_eq!(app.selected_job(&refreshed).unwrap().name, "beta");
        app.search = "missing".into();
        app.reconcile_selection(&refreshed);
        assert!(app.selected_job(&refreshed).is_none());
        assert_eq!(app.jobs_state.selected(), None);
    }
    #[test]
    fn background_refresh_preserves_unsaved_spec() {
        let mut current = Snapshot {
            spec_job: Some("job".into()),
            spec_json: Some(serde_json::json!({"upstream":"edited"})),
            ..Default::default()
        };
        current.load_spec("job", serde_json::json!({"upstream":"old"}));
        assert_eq!(current.spec_json.as_ref().unwrap()["upstream"], "edited");
        assert_eq!(current.revision, 0);
        current.load_spec("different", serde_json::json!({"upstream":"new"}));
        assert_eq!(current.spec_json.as_ref().unwrap()["upstream"], "new");
        assert_eq!(current.revision, 1);
        current.close_spec();
        assert!(current.spec_json.is_none() && current.spec_fields.is_empty());
        assert!(current.needs_spec("different"));
        assert_eq!(char_byte("镜像站", 1), 3);
        assert_eq!(char_byte("镜像站", 99), 9);
    }
    #[test]
    fn logs_are_chronological_and_follow_tail() {
        let backend = ratatui::backend::TestBackend::new(90, 5);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        let mut app = App::new(None);
        let mut snap = jobs(&["alpha"]);
        app.reconcile_selection(&snap);
        snap.log_job = Some("alpha".into());
        snap.log_lines = (1..=6).map(|n| format!("event-{n}")).collect();
        for (offset, expected) in [
            (0, ["event-4", "event-5", "event-6"]),
            (2, ["event-2", "event-3", "event-4"]),
        ] {
            app.log_offset = offset;
            terminal
                .draw(|f| render_logs(f, &app, &snap, f.area()))
                .unwrap();
            let buffer = terminal.backend().buffer();
            for (row, value) in expected.iter().enumerate() {
                let rendered: String = (1..89)
                    .map(|x| buffer[(x, row as u16 + 1)].symbol())
                    .collect();
                assert!(rendered.starts_with(value), "{rendered}");
            }
        }
    }

    #[test]
    fn rendering_small_terminals_does_not_overlap_chrome_or_panic() {
        for (w, h) in [(1, 1), (20, 5), (80, 24)] {
            let backend = ratatui::backend::TestBackend::new(w, h);
            let mut terminal = ratatui::Terminal::new(backend).unwrap();
            let mut app = App::new(None);
            let snap = jobs(&["alpha", "beta"]);
            app.reconcile_selection(&snap);
            for mode in [
                Mode::Jobs,
                Mode::Workers,
                Mode::Logs,
                Mode::SpecEdit,
                Mode::Config,
            ] {
                app.mode = mode;
                terminal.draw(|f| render(f, &mut app, &snap)).unwrap();
            }
        }
    }
}

#[cfg(test)]
mod editor_roundtrip_tests {
    use super::*;
    #[test]
    fn nested_settings_and_quoted_commands_survive_save() {
        let dir = std::env::temp_dir().join(format!("synora-editor-{}", synora_core::RunId::new()));
        std::fs::create_dir_all(dir.join("jobs")).unwrap();
        let root = dir.join("synora.toml");
        std::fs::write(
            &root,
            "include = [\"jobs/*.toml\"]\n[daemon]\nlog_dir = \"/tmp/retained\"\n",
        )
        .unwrap();
        std::fs::write(dir.join("jobs/a.toml"), "[[jobs]]\nname = \"a\"\nschedule = \"manual\"\nprovider = \"script\"\ncommand = \"true\"\nstorage = \"/tmp/a\"\n\n[[jobs]]\nname = \"b\"\nschedule = \"manual\"\nprovider = \"script\"\ncommand = \"true\"\nstorage = \"/tmp/b\"\n").unwrap();
        let original = ConfigLoader::load(&root, &CliOverrides::default()).unwrap();
        let mut editor = spec_to_editor(&serde_json::to_value(&original.jobs[0]).unwrap());
        editor["command"] = serde_json::json!("printf '%s' \"quoted\\path\"");
        editor["hooks"] = serde_json::json!({"on_success":["printf 'done'"], "before_sync":[], "after_sync":[], "on_failure":[]});
        editor["snapshot"] = serde_json::json!({"policy":"before-sync", "failure":"warn"});
        upsert_job_block(&root, "a", &editor).unwrap();
        let after = ConfigLoader::load(&root, &CliOverrides::default()).unwrap();
        let a = after.jobs.iter().find(|j| j.name == "a").unwrap();
        assert_eq!(a.hooks.on_success, vec!["printf 'done'"]);
        assert_eq!(a.snapshot_policy, synora_core::SnapshotPolicy::BeforeSync);
        assert_eq!(a.snapshot_failure, synora_core::job::SnapshotFailure::Warn);
        assert!(
            matches!(&a.provider, synora_core::ProviderConfig::Script { command, .. } if command == "printf '%s' \"quoted\\path\"")
        );
        assert_eq!(after.jobs.len(), 2);
        assert_eq!(after.daemon.log_dir, PathBuf::from("/tmp/retained"));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
