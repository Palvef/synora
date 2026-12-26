//! `synora tui` — terminal console: jobs table with status /
//! size / next run, per-job detail (run history), worker panel, proxy panel
//! with in-TUI proxy registration (CF One / WARP auto-detect, manual http/
//! socks5h add), and a log viewer that follows the selected job.
//! Data comes from the manager API; proxy registration appends to the local
//! config file and hot-reloads the manager.

mod editing;
mod logs;
mod navigation;
mod view;
use api::Client;
use config::{CliOverrides, ConfigLoader};
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use logs::render_logs;
use navigation::{job_worker, position, Filter, Order};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, List, ListItem, Paragraph, Row, Table, TableState};
use ratatui::Frame;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use view::*;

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

type HistoryCursor = (i64, String);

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
    history_before: Option<HistoryCursor>,
    /// Full job spec (structured editor) + its editable field view.
    spec_json: Option<serde_json::Value>,
    spec_fields: Vec<(String, String)>,
    proxies: Vec<serde_json::Value>,
    error: Option<String>,
    loaded: bool,
    worker_error: Option<String>,
    proxy_error: Option<String>,
    proxy_loaded: bool,
    panel_error: Option<(Panel, String)>,
}

#[derive(PartialEq, Clone, Copy, Default)]
enum Mode {
    #[default]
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
#[derive(Default)]
enum Input {
    #[default]
    None,
    Search,
    HistoryDate,
    FindLog,
    FindSetting,
    Confirm(Confirmation),
    Help(usize),
    Run(Box<api::RunDTO>, usize),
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

enum Confirmation {
    Stop { name: String, run: Option<String> },
    Delete(String),
    Remove(String),
    DiscardFile,
    DiscardSpec,
    Warp,
}

#[derive(Default)]
struct App {
    filter: Filter,
    order: Order,
    worker_filter: Option<String>,
    previous_job: Option<String>,
    worker_id: Option<String>,
    proxy_id: Option<String>,
    history_id: Option<String>,
    history_state: TableState,
    history_pages: Vec<HistoryCursor>,
    proxies_state: TableState,
    page: usize,
    log_source: Option<String>,
    log_from: Mode,
    log_wrap: bool,
    log_width: usize,
    log_x: usize,
    log_paused: Option<Vec<String>>,
    log_search: String,
    input_cursor: usize,
    spec_original: Option<serde_json::Value>,
    spec_source: Option<config::JobSource>,
    spec_origin: Mode,
    file_original: Option<String>,
    config_from: Mode,
    match_index: usize,
    reveal: bool,
    overlay_limit: usize,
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
            jobs_state,
            cfg_path,
            page: 1,
            ..Default::default()
        }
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
    {
        app.file_original = Some(content.to_owned());
        app.dirty = app.file_lines.join("\n") + "\n" != content;
    }
    app.notice = Some(result.unwrap_or_else(|e| format!("error: {e}")));
}

async fn request<T>(
    future: impl std::future::Future<Output = Result<T, api::ApiError>>,
) -> Result<T, String> {
    tokio::time::timeout(Duration::from_secs(3), future)
        .await
        .map_err(|_| "manager request timed out".to_string())?
        .map_err(|e| e.to_string())
}

fn update_data<T: PartialEq>(
    data: &mut T,
    error: &mut Option<String>,
    result: Result<T, String>,
) -> bool {
    match result {
        Ok(value) => {
            let changed = error.take().is_some() || *data != value;
            if changed {
                *data = value;
            }
            changed
        }
        Err(e) => {
            let changed = error.as_ref() != Some(&e);
            *error = Some(e);
            changed
        }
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
        "success" | "online" => Color::Green,
        "success_with_warnings" => Color::Yellow,
        "failed" | "lost" | "offline" => Color::Red,
        "running" | "starting" | "syncing" | "retrying" => Color::Yellow,
        "queued" => Color::Cyan,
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
        Some(b) if b >= 0 => synora_core::human_size(b as u64),
        _ => "-".into(),
    }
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
        config::save_edit(path, path, &text, &new_text)?;
    }
    Ok(())
}

/// Append a `[[jobs]]` entry to the config file (TUI "new job" form).
fn upsert_job_section(
    path: &std::path::Path,
    name: &str,
    provider: &str,
    upstream: &str,
    storage: &str,
    schedule: &str,
) -> Result<(), String> {
    let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    let mut candidate = serde_json::json!({"name":name,"provider":provider,"storage":storage});
    let field = match provider {
        "script" => "command",
        "docker" => "image",
        "http" => {
            candidate["parser"] = "nginx".into();
            "upstream"
        }
        _ => "upstream",
    };
    candidate[field] = upstream.into();
    set_json_field(&mut candidate, "schedule", schedule);
    let entry = toml::to_string(&candidate).map_err(|_| "invalid job")?;
    config::save_edit(path, path, &text, &format!("{text}\n[[jobs]]\n{entry}"))
}

/// Build the config editor file list: the main config, its include globs,
/// and the worker config when present next to it.
fn load_config_files(app: &mut App) {
    let mut files = if let Some(main) = &app.cfg_path {
        match ConfigLoader::sources(main) {
            Ok(files) => files,
            Err(e) => {
                app.notice = Some(e.to_string());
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
    let mut seen = std::collections::HashSet::new();
    files.retain(|path| seen.insert(path.clone()));
    app.config_files = files;
    app.config_idx = 0;
    load_config_file(app);
}

fn load_config_file(app: &mut App) {
    app.reveal = false;
    app.file_original = None;
    app.file_lines.clear();
    app.cur_row = 0;
    app.cur_col = 0;
    app.dirty = false;
    let Some(path) = app.config_files.get(app.config_idx) else {
        return;
    };
    match std::fs::read_to_string(path) {
        Ok(content) => {
            app.file_lines = content.lines().map(str::to_owned).collect();
            if app.file_lines.is_empty() {
                app.file_lines.push(String::new());
            }
            app.file_original = Some(content);
        }
        Err(e) => app.notice = Some(format!("error: cannot read {} ({e})", path.display())),
    }
}

fn upsert_job_worker(root: &std::path::Path, name: &str, worker: &str) -> Result<(), String> {
    let mut job = config::job_source(root, name)?.ok_or("job not found in active configuration")?;
    if worker.is_empty() {
        job.table_mut()?.remove("worker");
    } else {
        job.table_mut()?["worker"] = toml_edit::value(worker);
    }
    job.save(root)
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

#[cfg(test)]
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

/// Only change edited keys in the original source. The API includes resolved
/// defaults and secrets; neither belongs in place of a literal environment reference.
fn apply_changes(
    table: &mut dyn toml_edit::TableLike,
    before: &serde_json::Value,
    after: &serde_json::Value,
) -> Result<(), String> {
    let fields = after.as_object().ok_or("expected an object")?;
    for (key, value) in fields {
        if key == "name" || before.get(key) == Some(value) {
            continue;
        }
        if value.is_null() {
            table.remove(key);
            continue;
        }
        if value.is_object() {
            if !table.contains_key(key) {
                table.insert(key, toml_edit::Item::Table(toml_edit::Table::new()));
            }
            let inner = table
                .get_mut(key)
                .and_then(|v| v.as_table_like_mut())
                .ok_or("field is not a TOML table")?;
            apply_changes(inner, &before[key], value)?;
        } else {
            let encoded = toml::to_string(&serde_json::json!({"v":value}))
                .map_err(|_| "invalid field value")?;
            let mut doc = encoded
                .parse::<toml_edit::DocumentMut>()
                .map_err(|_| "cannot serialize value")?;
            let mut next = doc.remove("v").ok_or("missing field")?;
            if let (Some(existing), Some(updated)) = (
                table.get(key).and_then(|v| v.as_value()),
                next.as_value_mut(),
            ) {
                *updated.decor_mut() = existing.decor().clone();
            }
            table.insert(key, next);
        }
    }
    Ok(())
}

fn job_editor(
    path: &std::path::Path,
    name: &str,
    mut defaults: serde_json::Value,
) -> Result<(config::JobSource, serde_json::Value), String> {
    let mut source =
        config::job_source(path, name)?.ok_or("job missing from local configuration")?;
    let mut doc = toml_edit::DocumentMut::new();
    *doc.as_table_mut() = source.table_mut()?.clone();
    let original =
        toml::from_str::<serde_json::Value>(&doc.to_string()).map_err(|_| "invalid job source")?;
    if let (Some(dst), Some(src)) = (defaults.as_object_mut(), original.as_object()) {
        dst.extend(src.clone());
    }
    Ok((source, defaults))
}

fn save_spec(
    path: &std::path::Path,
    mut source: config::JobSource,
    before: &serde_json::Value,
    after: &serde_json::Value,
) -> Result<(), String> {
    apply_changes(source.table_mut()?, before, after)?;
    source.reorder_tables();
    source.save(path)
}

#[cfg(test)]
fn upsert_job_block(
    path: &std::path::Path,
    name: &str,
    json: &serde_json::Value,
) -> Result<(), String> {
    let (source, before) = job_editor(path, name, serde_json::json!({}))?;
    save_spec(path, source, &before, &without_nulls(json))
}

/// Set a top-level field of the spec JSON, guessing the value type from
/// the current value (numbers stay numbers, arrays parse as arrays of
/// strings, booleans stay booleans; everything else is a string).
fn set_json_field(json: &mut serde_json::Value, field: &str, value: &str) {
    if field == "schedule" {
        let (kind, parameter) = value.split_once(' ').unwrap_or((value, ""));
        if let Some(obj) = json.as_object_mut() {
            for key in ["every", "at", "cron", "weekday"] {
                if obj.contains_key(key) {
                    obj.insert(key.into(), serde_json::Value::Null);
                }
            }
            obj.insert("schedule".into(), kind.into());
            match kind {
                "interval" => {
                    obj.insert("every".into(), parameter.into());
                }
                "daily" => {
                    obj.insert("at".into(), parameter.into());
                }
                "cron" => {
                    obj.insert("cron".into(), parameter.into());
                }
                _ => {}
            }
        }
        return;
    }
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
        "enabled" | "warn_on_forbidden_files" => Some(vec![
            ("true".into(), "true".into()),
            ("false".into(), "false".into()),
        ]),
        "family" => Some(vec![
            ("ipv4".into(), "ipv4".into()),
            ("ipv6".into(), "ipv6".into()),
            ("any".into(), "any".into()),
        ]),
        "parser" => Some(
            [
                "nginx",
                "apache",
                "caddy",
                "s3",
                "directory-listing",
                "fallback",
            ]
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
    reload_saved(client).await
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
        let _ = crossterm::execute!(std::io::stdout(), event::DisableBracketedPaste);
        ratatui::restore();
    }
}

#[derive(Clone, PartialEq, Eq)]
enum Panel {
    Proxies,
    Logs(String),
    Detail(String, Option<HistoryCursor>),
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

impl App {
    fn panel(&self) -> Option<Panel> {
        match self.mode {
            Mode::Logs if self.log_paused.is_none() => self.selected_name.clone().map(Panel::Logs),
            Mode::JobDetail => self
                .selected_name
                .clone()
                .map(|job| Panel::Detail(job, self.history_pages.last().cloned())),
            Mode::Proxies | Mode::SpecEdit => Some(Panel::Proxies),
            _ => None,
        }
    }
}

impl Snapshot {
    fn panel_failure(&self, desired: &Panel) -> Option<&str> {
        self.panel_error
            .as_ref()
            .filter(|(panel, _)| panel == desired)
            .map(|(_, e)| e.as_str())
    }
}

async fn refresh_panel(client: &Client, snap: &Mutex<Snapshot>, panel: &Panel) {
    let result = match panel {
        Panel::Proxies => {
            let proxies = request(client.list_proxies())
                .await
                .and_then(|mut response| match response["proxies"].take() {
                    serde_json::Value::Array(items) => Ok(items),
                    _ => Err("invalid proxy response".into()),
                });
            let mut guard = snap.lock().unwrap_or_else(|e| e.into_inner());
            let current = &mut *guard;
            if update_data(&mut current.proxies, &mut current.proxy_error, proxies)
                || !current.proxy_loaded
            {
                current.proxy_loaded = true;
                current.revision = current.revision.wrapping_add(1);
            }
            return;
        }
        Panel::Logs(job) => request(client.job_logs(job, 200)).await.map(|log| {
            let mut current = snap.lock().unwrap_or_else(|e| e.into_inner());
            if current.log_job.as_ref() != Some(job)
                || !current.log_lines.iter().map(String::as_str).eq(log.lines())
            {
                current.log_job = Some(job.clone());
                current.log_lines = log.lines().map(String::from).collect();
                current.revision = current.revision.wrapping_add(1);
            }
        }),
        Panel::Detail(job, before) => request(client.job_history_page(
            job,
            api::HISTORY_PAGE_SIZE + 1,
            before.as_ref().map(|(ts, id)| (*ts, id.as_str())),
        ))
        .await
        .map(|history| {
            let mut current = snap.lock().unwrap_or_else(|e| e.into_inner());
            if current.history_job.as_ref() != Some(job)
                || current.history_before != *before
                || current.history != history
            {
                current.history_job = Some(job.clone());
                current.history_before.clone_from(before);
                current.history = history;
                current.revision = current.revision.wrapping_add(1);
            }
        }),
    };
    let mut current = snap.lock().unwrap_or_else(|e| e.into_inner());
    let error = result.err().map(|e| (panel.clone(), e));
    if current.panel_error != error {
        current.panel_error = error;
        current.revision = current.revision.wrapping_add(1);
    }
}

pub fn run(
    config: Option<PathBuf>,
    manager: Option<String>,
    token: Option<String>,
) -> Result<(), String> {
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

    let refresh = Arc::new(tokio::sync::Notify::new());
    {
        let refresh = refresh.clone();
        let snap = snap.clone();
        let client = client.clone();
        rt.spawn(async move {
            loop {
                let (jobs, workers) =
                    tokio::join!(request(client.list_jobs()), request(client.list_workers()));
                {
                    let mut guard = snap.lock().unwrap_or_else(|e| e.into_inner());
                    let current = &mut *guard;
                    let jobs_changed = update_data(&mut current.jobs, &mut current.error, jobs);
                    let workers_changed =
                        update_data(&mut current.workers, &mut current.worker_error, workers);
                    if jobs_changed || workers_changed || !current.loaded {
                        current.loaded = true;
                        current.revision = current.revision.wrapping_add(1);
                    }
                }
                tokio::select! {
                    _=refresh.notified()=>{},
                    _=tokio::time::sleep(Duration::from_secs(2))=>{},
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
                        tokio::time::sleep(Duration::from_secs(if *panel == Panel::Proxies {10} else {2})).await;
                        Some(())
                    } => {}
                }
            }
        });
    }

    let mut app = App::new(cfg_path);
    let mut terminal = ratatui::try_init().map_err(|e| {
        format!(
            "cannot initialize the terminal ({e}). Is TERM set? The TUI needs a real terminal — try `export TERM=xterm-256color` and avoid dumb terminals."
        )
    })?;
    let _restore = TerminalRestore;
    crossterm::execute!(std::io::stdout(), event::EnableBracketedPaste)
        .map_err(|e| e.to_string())?;
    let mut redraw = true;
    let mut snap_view = Snapshot::default();
    loop {
        for complete in action_rx.try_iter() {
            complete(&mut app);
            refresh.notify_one();
            panel_tx.send_modify(|_| {});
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
            let panel = app.panel();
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
        if let Event::Paste(text) = ev {
            app.paste(&text);
            redraw = true;
            continue;
        }
        let Event::Key(key) = ev else {
            redraw |= matches!(ev, Event::Resize(_, _));
            continue;
        };
        if key.kind == KeyEventKind::Release {
            continue;
        }

        redraw = true;
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        if !app.action_pending {
            app.notice = None;
        }
        if control
            && key.code == KeyCode::Char('t')
            && (matches!(app.mode, Mode::Config | Mode::SpecEdit)
                || matches!(app.input, Input::ProxyUrl { .. }))
        {
            app.reveal = !app.reveal;
            continue;
        }
        if let Input::Help(scroll) | Input::Run(_, scroll) = &mut app.input {
            match key.code {
                KeyCode::Esc | KeyCode::Enter | KeyCode::Char('?' | 'q') => app.input = Input::None,
                _ => {
                    *scroll = position(key.code, *scroll, app.overlay_limit + 1, app.page)
                        .unwrap_or(*scroll)
                }
            }
            continue;
        }
        if matches!(app.input, Input::Confirm(_)) {
            if matches!(key.code, KeyCode::Esc | KeyCode::Char('n' | 'N' | 'q')) {
                app.input = Input::None;
            }
            if key.code != KeyCode::Char('y') || key.kind == KeyEventKind::Repeat || control {
                continue;
            }
            let Input::Confirm(action) = std::mem::take(&mut app.input) else {
                continue;
            };
            match action {
                Confirmation::DiscardFile => app.back(),
                Confirmation::DiscardSpec => {
                    snap.lock().unwrap_or_else(|e| e.into_inner()).close_spec();
                    app.back();
                }
                action => {
                    if !action.still_valid(&snap_view) {
                        app.notice = Some(
                            "Target changed or unavailable. Check it before confirming again."
                                .into(),
                        );
                        continue;
                    }
                    let client = client.clone();
                    let cfg = app.cfg_path.clone();
                    let deleted = if let Confirmation::Delete(name) = &action {
                        Some(name.clone())
                    } else {
                        None
                    };
                    start_action(
                        &rt,
                        &mut app,
                        &action_tx,
                        async move { action.submit(&client, &cfg).await },
                        move |app, result| {
                            if result.is_ok()
                                && deleted.is_some()
                                && deleted == app.selected_name
                                && app.mode == Mode::JobDetail
                            {
                                app.mode = Mode::Jobs;
                            }
                            app.notice = Some(result.unwrap_or_else(|e| format!("error: {e}")));
                        },
                    );
                }
            }
            continue;
        }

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
                        // Preserve removals when adding another item before closing the list.
                        {
                            let mut current = snap.lock().unwrap_or_else(|e| e.into_inner());
                            if let Some(json) = current.spec_json.as_mut() {
                                set_json_array(json, &field, items.clone());
                                current.spec_fields = flatten_spec(json);
                                current.revision = current.revision.wrapping_add(1);
                            }
                        }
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
                        if matches!(app.input, Input::Search) {
                            app.selected_name = app.previous_job.take();
                        }
                        app.reveal = false;
                        app.input_text(Input::None, String::new());
                    }
                    KeyCode::Enter => {
                        if app.input_buf.trim().is_empty()
                            && matches!(
                                app.input,
                                Input::ProxyName
                                    | Input::ProxyUrl { .. }
                                    | Input::JobName
                                    | Input::JobUpstream { .. }
                                    | Input::JobStorage { .. }
                            )
                        {
                            app.notice = Some("A value is required.".into());
                            continue;
                        }
                        let choice = if matches!(app.input, Input::FindSetting) {
                            app.matches_in_editor(&snap_view)
                                .get(app.match_index)
                                .copied()
                        } else {
                            None
                        };
                        let buf = std::mem::take(&mut app.input_buf);
                        app.input_cursor = 0;
                        match std::mem::replace(&mut app.input, Input::None) {
                            Input::Search => {
                                app.search = buf.trim().to_string();
                                app.previous_job = None;
                            }
                            Input::HistoryDate => {
                                if let Err(message) = app.history_date(buf.trim()) {
                                    app.notice = Some(message.into());
                                    app.input_text(Input::HistoryDate, buf);
                                }
                            }
                            Input::FindSetting => {
                                if let Some(i) = choice {
                                    if app.mode == Mode::SpecEdit {
                                        app.spec_field = i;
                                    } else {
                                        app.switch_file(i);
                                    }
                                } else {
                                    app.notice = Some("No matches.".into());
                                }
                            }
                            Input::FindLog => {
                                app.log_search = buf.trim().to_string();
                                app.log_offset = 0;
                                app.log_x = 0;
                            }
                            Input::Help(_) | Input::Run(..) | Input::Confirm(_) => {}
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
                                let sel = buf.trim().parse::<usize>().unwrap_or(usize::MAX);
                                if let Some(worker) = candidates.get(sel).cloned() {
                                    let worker = if worker == "(auto)" {
                                        String::new()
                                    } else {
                                        worker
                                    };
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
                                            reload_saved(&client).await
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
                                app.reveal = false;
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
                                        reload_saved(&client).await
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
                                                reload_saved(&client).await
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
                                        if snap_view
                                            .spec_fields
                                            .iter()
                                            .any(|(key, old)| key == &field && old == &value)
                                        {
                                            continue;
                                        }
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
                                            app.input_cursor = value.chars().count();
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
                    KeyCode::Up
                    | KeyCode::Down
                    | KeyCode::PageUp
                    | KeyCode::PageDown
                    | KeyCode::Home
                    | KeyCode::End
                        if matches!(
                            app.input,
                            Input::WorkerSelect { .. } | Input::Pick { .. } | Input::FindSetting
                        ) =>
                    {
                        match &mut app.input {
                            Input::WorkerSelect { candidates, .. } => {
                                let cur = app.input_buf.parse().unwrap_or(0);
                                app.input_buf = position(key.code, cur, candidates.len(), 8)
                                    .unwrap_or(0)
                                    .to_string();
                            }
                            Input::Pick { options, idx, .. } => {
                                *idx = position(key.code, *idx, options.len(), 8).unwrap_or(*idx)
                            }
                            Input::FindSetting => {
                                app.match_index = position(
                                    key.code,
                                    app.match_index,
                                    app.matches_in_editor(&snap_view).len(),
                                    8,
                                )
                                .unwrap_or(0)
                            }
                            _ => {}
                        }
                    }
                    KeyCode::Char('j' | 'k') if matches!(app.input, Input::Pick { .. }) => {
                        if let Input::Pick { options, idx, .. } = &mut app.input {
                            *idx = position(key.code, *idx, options.len(), 8).unwrap_or(*idx);
                        }
                    }
                    _ if matches!(app.input, Input::WorkerSelect { .. } | Input::Pick { .. }) => {}
                    _ => app.edit_input(key),
                }
                continue;
            }
        }

        // Structured job editor: arrows select a field, Enter edits its
        // value, S rewrites the whole job block and reloads.
        if app.mode == Mode::SpecEdit {
            if app.action_pending {
                continue;
            }
            if key.code != KeyCode::Esc
                && (snap_view.spec_job.as_deref() != app.edit_job.as_deref()
                    || snap_view.spec_json.is_none())
            {
                app.notice = Some("waiting for selected job configuration".into());
                continue;
            }
            match key.code {
                KeyCode::Esc => {
                    if app.spec_original != snap_view.spec_json {
                        app.confirmation(Confirmation::DiscardSpec);
                    } else {
                        snap.lock().unwrap_or_else(|e| e.into_inner()).close_spec();
                        app.back();
                    }
                }
                KeyCode::Char('/') => app.find_setting(),
                k if position(k, 0, 0, 1).is_some() => {
                    app.spec_field =
                        position(k, app.spec_field, snap_view.spec_fields.len(), app.page)
                            .unwrap_or(0);
                }
                KeyCode::Enter => {
                    if let Some((field, value)) = snap_view.spec_fields.get(app.spec_field) {
                        if field == "name" {
                            app.notice = Some("Job names are read-only.".into());
                        } else if matches!(
                            field.as_str(),
                            "options"
                                | "exclude"
                                | "env"
                                | "volumes"
                                | "docker_options"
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
                        } else if let Some(mut options) = pick_options_for_field(field, &snap_view)
                        {
                            let idx =
                                options
                                    .iter()
                                    .position(|(_, v)| v == value)
                                    .unwrap_or_else(|| {
                                        options.insert(
                                            0,
                                            (format!("Keep current ({value})"), value.clone()),
                                        );
                                        0
                                    });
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
                            app.input_cursor = value.chars().count();
                            app.input_buf = value.clone();
                        }
                    }
                }
                KeyCode::Char('S' | 's') if control || key.code == KeyCode::Char('S') => {
                    if app.spec_original == snap_view.spec_json {
                        app.notice = Some("No changes.".into());
                        continue;
                    }
                    if let (Some(source), Some(original), Some(json), Some(path)) = (
                        app.spec_source.clone(),
                        app.spec_original.clone(),
                        snap_view.spec_json.clone(),
                        app.cfg_path.clone(),
                    ) {
                        let client = client.clone();
                        let snap = snap.clone();
                        start_action(
                            &rt,
                            &mut app,
                            &action_tx,
                            async move {
                                save_spec(&path, source, &original, &json)?;
                                reload_saved(&client).await
                            },
                            move |app, result| {
                                if result.is_ok() {
                                    snap.lock().unwrap_or_else(|e| e.into_inner()).close_spec();
                                    app.back();
                                }
                                app.notice = Some(result.unwrap_or_else(|e| format!("error: {e}")));
                            },
                        );
                    }
                }
                _ => {}
            }
            continue;
        }

        if app.mode == Mode::Config {
            match key.code {
                KeyCode::Esc if app.dirty => app.confirmation(Confirmation::DiscardFile),
                KeyCode::Esc => app.back(),
                KeyCode::Tab | KeyCode::BackTab if !app.config_files.is_empty() => {
                    let count = app.config_files.len();
                    let next = (app.config_idx
                        + if key.code == KeyCode::Tab {
                            1
                        } else {
                            count - 1
                        })
                        % count;
                    app.switch_file(next);
                }
                KeyCode::Char('p') if control => app.find_setting(),
                KeyCode::Char('s') if control => {
                    if !app.dirty {
                        app.notice = Some("No changes.".into());
                        continue;
                    }
                    if let (Some(path), Some(original), Some(root)) = (
                        app.config_files.get(app.config_idx).cloned(),
                        app.file_original.clone(),
                        app.cfg_path.clone(),
                    ) {
                        let content = app.file_lines.join("\n") + "\n";
                        let saved_path = path.clone();
                        let saved_content = content.clone();
                        let client = client.clone();
                        start_action(
                            &rt,
                            &mut app,
                            &action_tx,
                            async move {
                                let worker =
                                    path.file_name().is_some_and(|name| name == "worker.toml")
                                        && path.parent()
                                            == root
                                                .canonicalize()
                                                .ok()
                                                .as_ref()
                                                .and_then(|p| p.parent());
                                config::save_edit(
                                    if worker { &path } else { &root },
                                    &path,
                                    &original,
                                    &content,
                                )?;
                                if worker {
                                    Ok("Saved. Restart the worker to apply.".into())
                                } else {
                                    reload_saved(&client).await
                                }
                            },
                            move |app, result| {
                                finish_file_save(app, &saved_path, &saved_content, result)
                            },
                        );
                    }
                }
                _ => app.edit_file(key),
            }
            continue;
        }

        if control && key.code == KeyCode::Char('c') {
            break Ok(());
        }
        if control && key.code != KeyCode::Char('r') {
            continue;
        }
        if app.switch(&snap_view, key.code) || app.navigate(&snap_view, key.code) {
            continue;
        }
        let job_view = matches!(app.mode, Mode::Jobs | Mode::JobDetail);
        let local_edit = matches!(key.code, KeyCode::Char('e'))
            || matches!(
                (app.mode, key.code),
                (Mode::Jobs, KeyCode::Char('n'))
                    | (Mode::JobDetail, KeyCode::Char('w'))
                    | (Mode::Proxies, KeyCode::Char('a' | 'w'))
            );
        if local_edit && app.cfg_path.is_none() {
            app.notice = Some("Editing requires a local manager configuration.".into());
            continue;
        }
        match key.code {
            KeyCode::Char('q') | KeyCode::F(10) => break Ok(()),
            KeyCode::Esc => app.back(),
            KeyCode::Char('?') => app.input = Input::Help(0),
            KeyCode::Char('R' | 'r') if control || key.code == KeyCode::Char('R') => {
                refresh.notify_one();
                panel_tx.send_modify(|_| {});
            }
            KeyCode::Char('f' | 'a' | 'p') if app.mode == Mode::Jobs => app.filter_key(key.code),
            KeyCode::Char('o') if app.mode == Mode::Jobs => app.order = app.order.cycle(),
            KeyCode::Char('[' | ']') if matches!(app.mode, Mode::Logs | Mode::JobDetail) => {
                app.move_job(&snap_view, key.code == KeyCode::Char(']'))
            }
            KeyCode::Char('w') if app.mode == Mode::Logs => {
                app.log_wrap = !app.log_wrap;
                app.log_x = 0;
            }
            KeyCode::Char(' ') | KeyCode::Left | KeyCode::Right if app.mode == Mode::Logs => {
                app.scroll_log(key.code, &snap_view)
            }
            KeyCode::Char('/') if app.mode == Mode::Logs => {
                app.input_text(Input::FindLog, app.log_search.clone())
            }
            KeyCode::Char('/') if app.mode == Mode::JobDetail => {
                app.input_text(Input::HistoryDate, String::new())
            }
            KeyCode::Enter if app.mode == Mode::Workers => {
                if let Some(worker) = app.worker_id.clone() {
                    app.clear_filters();
                    app.worker_filter = Some(worker);
                    app.mode = Mode::Jobs;
                }
            }
            KeyCode::Enter if app.mode == Mode::JobDetail => {
                if let Some(run) = app
                    .history_state
                    .selected()
                    .and_then(|i| snap_view.history_for(&app).get(i))
                {
                    app.input = Input::Run(Box::new(run.clone()), 0);
                }
            }
            KeyCode::Char('e') if app.mode == Mode::Proxies => {
                app.open_mode(Mode::Config, &snap_view)
            }
            KeyCode::Char('e') if job_view => {
                // The spec may contain credentials. Fetch it only on an
                // explicit edit and never render it over a different job.
                if let Some(name) = app.selected_name.clone() {
                    let selected = name.clone();
                    let origin = app.mode;
                    let Some(path) = app.cfg_path.clone() else {
                        continue;
                    };
                    let client = client.clone();
                    let snap = snap.clone();
                    start_action(
                        &rt,
                        &mut app,
                        &action_tx,
                        async move {
                            let spec = client.job_spec(&name).await.map_err(|e| e.to_string())?;
                            let raw = serde_json::to_value(spec)
                                .map_err(|_| "invalid job specification")?;
                            job_editor(&path, &name, spec_to_editor(&raw))
                        },
                        move |app, result| {
                            app.notice = None;
                            if app.mode != origin
                                || !matches!(app.input, Input::None)
                                || app.selected_name.as_ref() != Some(&selected)
                            {
                                return;
                            }
                            match result {
                                Ok((source, json)) => {
                                    let mut current =
                                        snap.lock().unwrap_or_else(|e| e.into_inner());
                                    app.spec_original = Some(json.clone());
                                    app.spec_origin = origin;
                                    app.spec_source = Some(source);
                                    current.load_spec(&selected, json);
                                    app.edit_job = Some(selected);
                                    app.spec_field = 0;
                                    app.mode = Mode::SpecEdit;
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
            KeyCode::Char('d') if app.mode == Mode::Workers => {
                if let Some(id) = app.worker_id.clone() {
                    app.confirmation(Confirmation::Remove(id));
                }
            }
            KeyCode::Enter if app.mode == Mode::Jobs => app.open_mode(Mode::JobDetail, &snap_view),
            KeyCode::Char('w') if app.mode == Mode::JobDetail => {
                if let Some(job) = app.selected_job(&snap_view) {
                    let mut candidates: Vec<_> = snap_view
                        .workers
                        .iter()
                        .filter(|w| w.status.eq_ignore_ascii_case("ONLINE"))
                        .map(|w| w.id.clone())
                        .collect();
                    if let Some(target) = &job.configured_worker {
                        if !candidates.contains(target) {
                            candidates.push(target.clone());
                        }
                    }
                    candidates.push("(auto)".into());
                    let idx = job
                        .configured_worker
                        .as_ref()
                        .and_then(|id| candidates.iter().position(|v| v == id))
                        .unwrap_or(candidates.len() - 1);
                    app.input_text(
                        Input::WorkerSelect {
                            job: job.name.clone(),
                            candidates,
                        },
                        idx.to_string(),
                    );
                }
            }
            KeyCode::Char('r') if job_view && key.kind != KeyEventKind::Repeat => {
                if let Some(job) = app.selected_job(&snap_view) {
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
                                    id.chars().take(8).collect::<String>()
                                ),
                                Err(e) => format!("error: {e}"),
                            });
                        },
                    );
                }
            }
            KeyCode::Char('s') if job_view => {
                if let Some(job) = app.selected_job(&snap_view) {
                    let status = job.status.to_ascii_lowercase();
                    if Filter::Active.matches(&status) || Filter::Waiting.matches(&status) {
                        app.confirmation(Confirmation::Stop {
                            name: job.name.clone(),
                            run: job.last_run.as_ref().map(|r| r.id.clone()),
                        });
                    } else {
                        app.notice = Some("No active sync for this job.".into());
                    }
                }
            }
            KeyCode::Char('/') if app.mode == Mode::Jobs => {
                app.previous_job = app.selected_name.clone();
                app.input_text(Input::Search, app.search.clone());
            }
            KeyCode::Char('D') if job_view => {
                if let Some(job) = app.selected_job(&snap_view) {
                    app.confirmation(Confirmation::Delete(job.name.clone()));
                }
            }
            KeyCode::Char('n') if app.mode == Mode::Jobs => {
                app.input_text(Input::JobName, String::new())
            }
            KeyCode::Char('a') if app.mode == Mode::Proxies => {
                app.input_text(Input::ProxyName, String::new())
            }
            KeyCode::Char('w') if app.mode == Mode::Proxies => app.confirmation(Confirmation::Warp),
            _ => {}
        }
    }
}

async fn reload_saved(client: &Client) -> Result<String, String> {
    match client.reload().await {
        Ok(0) => Ok("Saved and reloaded. No jobs changed.".into()),
        Ok(1) => Ok("Saved and reloaded 1 job.".into()),
        Ok(n) => Ok(format!("Saved and reloaded {n} jobs.")),
        Err(e) => Ok(format!("error: Saved to disk. Reload failed ({e}).")),
    }
}

impl Confirmation {
    fn still_valid(&self, snap: &Snapshot) -> bool {
        match self {
            Self::Remove(id) => {
                snap.worker_error.is_none()
                    && snap
                        .workers
                        .iter()
                        .any(|w| &w.id == id && w.jobs_running == 0)
            }
            Self::Stop { name, run } => {
                snap.error.is_none()
                    && snap.jobs.iter().any(|j| {
                        &j.name == name && j.last_run.as_ref().map(|r| &r.id) == run.as_ref()
                    })
            }
            Self::Delete(name) => snap.error.is_none() && snap.jobs.iter().any(|j| &j.name == name),
            _ => true,
        }
    }

    async fn submit(self, client: &Client, cfg: &Option<PathBuf>) -> Result<String, String> {
        match self {
            Self::Remove(id) => {
                client.unregister(&id).await.map_err(|e| e.to_string())?;
                Ok(format!("Removed worker {id}."))
            }
            Self::Delete(name) => {
                client.delete_job(&name).await.map_err(|e| e.to_string())?;
                Ok(format!("Deleted {name} and its history."))
            }
            Self::Stop { name, .. } => {
                client.stop_run(&name).await.map_err(|e| e.to_string())?;
                Ok(format!("Stop requested for {name}."))
            }
            Self::Warp => register_cf_warp(client, cfg).await,
            _ => Err("No manager action selected.".into()),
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
    // An explicit remote can be used from a laptop with no manager config.
    if let (None, Some(url), Some(token)) = (&config, &manager, &token) {
        return Ok(ConsoleConnection {
            url: url.clone(),
            token: token.clone(),
            ca_cert: None,
            editable_config: None,
        });
    }
    let path = find_config(config)?;
    if path.file_name().is_some_and(|f| f == "worker.toml") {
        // Reuse config expansion and include handling. A worker connection
        // grants no access to a local manager configuration editor.
        let cfg = ConfigLoader::load(&path, &CliOverrides::default()).map_err(|e| e.to_string())?;
        let worker = cfg.worker.ok_or("worker.toml needs a [worker] section")?;
        let assigned = worker.manager;
        let url = manager.unwrap_or_else(|| assigned.clone());
        let same_manager = url.trim_end_matches('/') == assigned.trim_end_matches('/');
        if !same_manager && token.is_none() {
            return Err("pass --token when overriding the worker manager".into());
        }
        return Ok(ConsoleConnection {
            url,
            token: token.unwrap_or(worker.token),
            ca_cert: worker
                .ca_cert
                .filter(|path| same_manager && !path.is_empty())
                .map(PathBuf::from),
            editable_config: None,
        });
    }
    let cfg = ConfigLoader::load_api(&path).map_err(|e| e.to_string())?;
    let (url, token) = cfg.client_credentials(manager, token)?;
    let same_host = url.trim_end_matches('/') == cfg.local_url();
    let can_edit = same_host
        && cfg
            .tokens
            .iter()
            .any(|entry| entry.token == token && entry.role == "admin");
    Ok(ConsoleConnection {
        url,
        token,
        ca_cert: None,
        editable_config: can_edit.then_some(path),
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
    #[test]
    fn history_paging_hides_stale_responses_and_resets_on_job_change() {
        let mut app = App::new(None);
        let mut snap = jobs(&["a", "b"]);
        app.reconcile_selection(&snap);
        app.open_mode(Mode::JobDetail, &snap);
        snap.history_job = Some("a".into());
        snap.history = (0..21).map(|i| serde_json::from_value(serde_json::json!({
            "id":format!("id-{i}"),"job_id":"a","status":"success","created_at":200-i,"retry_count":0
        })).unwrap()).collect();
        app.reconcile_selection(&snap);
        assert_eq!(snap.history_for(&app).len(), 20);
        app.navigate(&snap, KeyCode::Right);
        assert_eq!(app.history_pages, [(181, "id-19".to_owned())]);
        assert!(snap.history_for(&app).is_empty());
        app.navigate(&snap, KeyCode::Right);
        assert_eq!(app.history_pages.len(), 1);
        app.navigate(&snap, KeyCode::Left);
        assert_eq!(snap.history_for(&app).len(), 20);
        assert!(app.history_date("2026-02-29").is_err());
        assert!(app.history_pages.is_empty());
        app.history_date("2024-02-29").unwrap();
        assert_eq!(app.history_pages, [(1709251200, String::new())]);
        assert!(screen(&mut app, &snap, 80, 20).contains("Loading runs"));
        app.navigate(&snap, KeyCode::Home);
        assert!(app.history_pages.is_empty());
        app.navigate(&snap, KeyCode::Right);
        app.move_job(&snap, true);
        app.reconcile_selection(&snap);
        assert!(app.history_pages.is_empty());
        assert!(snap.history_for(&app).is_empty());
    }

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
    fn pasted_text_is_never_a_shortcut_and_sensitive_values_are_hidden() {
        let mut app = App::new(Some("console.toml".into()));
        let snap = jobs(&["git"]);
        app.reconcile_selection(&snap);
        app.paste("Dyr");
        assert!(matches!(app.input, Input::None) && !app.action_pending && app.mode == Mode::Jobs);
        app.mode = Mode::Config;
        app.file_original = Some("".into());
        app.file_lines = vec![String::new()];
        app.paste("token = 'sensitive-text'\r\n# 新增");
        assert_eq!(app.cur_row, 1);
        assert_eq!(app.cur_col, 4);
        let view = screen(&mut app, &snap, 90, 22);
        assert!(view.contains("token") && !view.contains("sensitive-text"));
        app.reveal = true;
        assert!(screen(&mut app, &snap, 90, 22).contains("sensitive-text"));
        app.back();
        assert!(!app.reveal && app.file_lines.is_empty());
        app.input_text(Input::Search, "新任务".into());
        app.input_cursor = 1;
        app.paste("的");
        assert_eq!(app.input_buf, "新的任务");
    }

    #[test]
    fn warnings_and_empty_panels_remain_usable_at_small_sizes() {
        let mut snap = jobs(&["one"]);
        snap.jobs[0].status = "success_with_warnings".into();
        let mut app = App::new(None);
        app.reconcile_selection(&snap);
        app.mode = Mode::Logs;
        snap.log_job = Some("one".into());
        snap.log_lines = vec!["INFO: 镜像".repeat(32) + " /end"];
        app.log_wrap = true;
        let view = screen(&mut app, &snap, 48, 11);
        assert!(view.contains("/end"), "{view}");
        for (w, h) in [(1, 1), (8, 4), (25, 6), (54, 16)] {
            for input in [
                Input::Help(999),
                Input::Search,
                Input::FindLog,
                Input::Confirm(Confirmation::Delete("one".into())),
            ] {
                app.input = input;
                screen(&mut app, &snap, w, h);
            }
        }
    }

    fn screen(app: &mut App, snap: &Snapshot, width: u16, height: u16) -> String {
        let mut term =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
        term.draw(|frame| render(frame, app, snap)).unwrap();
        let buffer = term.backend().buffer();
        (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn paging_moves_the_viewport_and_filtering_preserves_the_current_job() {
        let mut snap = jobs(&["j"]);
        snap.jobs = (0..135)
            .map(|i| {
                let mut job = snap.jobs[0].clone();
                job.name = format!("job{i:03}");
                job.status = if i == 72 { "FAILED" } else { "success" }.into();
                job
            })
            .collect();
        let mut app = App::new(None);
        app.reconcile_selection(&snap);
        let initial = screen(&mut app, &snap, 80, 24);
        assert!(initial.contains("job000") && initial.contains("1 failed"));
        app.navigate(&snap, KeyCode::PageDown);
        let page = screen(&mut app, &snap, 80, 24);
        assert!(page.contains("job025") && !page.contains("job001"));
        app.filter_key(KeyCode::Char('f'));
        app.reconcile_selection(&snap);
        assert_eq!(app.selected_name.as_deref(), Some("job072"));
        app.open_mode(Mode::Logs, &snap);
        snap.jobs[72].status = "success".into();
        app.reconcile_selection(&snap);
        assert_eq!(app.selected_name.as_deref(), Some("job072"));
        app.back();
        app.reconcile_selection(&snap);
        assert!(app.selected_job(&snap).is_none());
    }

    #[test]
    fn proxy_and_worker_selections_are_independent_and_bound_by_id() {
        let mut snap = jobs(&["first", "second"]);
        snap.workers=serde_json::from_value(serde_json::json!([
            {"id":"w1","hostname":"zfs","address":"local","version":"1","labels":[],"capabilities":{},"status":"ONLINE","jobs_running":0,"last_heartbeat":1},
            {"id":"w2","hostname":"web","address":"local","version":"1","labels":[],"capabilities":{},"status":"ONLINE","jobs_running":0,"last_heartbeat":1}
        ])).unwrap();
        snap.proxies = vec![
            serde_json::json!({"name":"local"}),
            serde_json::json!({"name":"remote"}),
        ];
        let mut app = App::new(None);
        app.reconcile_selection(&snap);
        assert_eq!(app.workers_state.selected(), Some(0));
        app.mode = Mode::Workers;
        app.navigate(&snap, KeyCode::Down);
        app.reconcile_selection(&snap);
        assert_eq!(app.worker_id.as_deref(), Some("w2"));
        let confirmed = Confirmation::Remove("w2".to_owned());
        snap.workers.reverse();
        app.mode = Mode::Proxies;
        app.navigate(&snap, KeyCode::End);
        app.reconcile_selection(&snap);
        assert_eq!(app.proxies_state.selected(), Some(1));
        assert_eq!(app.workers_state.selected(), Some(0));
        assert_eq!(app.selected_job(&snap).unwrap().name, "first");
        assert!(confirmed.still_valid(&snap));
        snap.workers.remove(0);
        assert!(!confirmed.still_valid(&snap));
    }

    #[test]
    fn paused_logs_hold_the_window_until_end_and_errors_are_visible() {
        let mut snap = jobs(&["git", "other"]);
        let mut app = App::new(None);
        app.reconcile_selection(&snap);
        app.open_mode(Mode::Logs, &snap);
        snap.log_job = Some("git".into());
        snap.log_lines = (0..50).map(|i| format!("item-{i:02}")).collect();
        assert!(screen(&mut app, &snap, 80, 20).contains("item-49"));
        app.navigate(&snap, KeyCode::PageUp);
        assert!(app.panel().is_none());
        let paused = screen(&mut app, &snap, 80, 20);
        assert!(paused.contains("PAUSED") && !paused.contains("item-49"));
        snap.log_lines = vec!["new content".into()];
        assert_eq!(paused, screen(&mut app, &snap, 80, 20));
        app.navigate(&snap, KeyCode::End);
        assert!(screen(&mut app, &snap, 80, 20).contains("new content"));
        app.navigate(&snap, KeyCode::Down);
        snap.panel_error = Some((Panel::Logs("other".into()), "HTTP 403 Forbidden".into()));
        let other = screen(&mut app, &snap, 80, 20);
        assert!(other.contains("403") && !other.contains("new content"));
    }

    #[test]
    fn editing_fields_preserves_literals_and_skips_unused_files() {
        let dir = std::env::temp_dir().join(synora_core::RunId::new().to_string());
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("synora.toml");
        let live = dir.join("a.toml");
        let copy = dir.join("a-backup.toml");
        std::fs::write(&path, "include=['a.toml']\n").unwrap();
        let original="[[jobs]]\nname='a'\nprovider='script'\ncommand='test -d \"${HOME}\"' # keep\nstorage='/repo'\nschedule='manual'\n";
        std::fs::write(&live, original).unwrap();
        std::fs::write(&copy, original).unwrap();
        upsert_job_worker(&path, "a", "worker-1").unwrap();
        let (source, before) = job_editor(
            &path,
            "a",
            serde_json::json!({"command":"EXPANDED","extra_default":"keep off disk"}),
        )
        .unwrap();
        let mut after = before.clone();
        set_json_field(&mut after, "schedule", "interval 6h");
        save_spec(&path, source, &before, &after).unwrap();
        let changed = std::fs::read_to_string(&live).unwrap();
        assert!(
            changed.contains("${HOME}")
                && changed.contains("# keep")
                && !changed.contains("extra_default")
        );
        assert!(changed.contains("worker-1") && changed.contains("every = \"6h\""));
        assert_eq!(std::fs::read_to_string(&copy).unwrap(), original);
        assert!(config::save_edit(&path, &live, original, "").is_err());
        assert!(config::save_edit(&path, &live, &changed, "[[jobs]]\nname='a'\n").is_err());
        assert_eq!(std::fs::read_to_string(&live).unwrap(), changed);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn explicit_remote_requires_own_credentials_and_never_edits_local_files() {
        let dir = std::env::temp_dir().join(synora_core::RunId::new().to_string());
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("synora.toml");
        std::fs::write(&path,"[api]\nlisten='0.0.0.0:8999'\n[[api.tokens]]\nrole='admin'\nname='local'\ntoken='local-unit-test-token-value-123456789'\n").unwrap();
        let remote = Some("https://manager.example".into());
        let local = resolve_creds(Some(path.clone()), None, None).unwrap();
        assert_eq!(local.url, "http://127.0.0.1:8999");
        assert!(resolve_creds(Some(path.clone()), remote.clone(), None).is_err());
        let other = resolve_creds(Some(path), remote.clone(), Some("other".into())).unwrap();
        assert!(other.editable_config.is_none());
        assert_eq!(
            resolve_creds(None, remote, Some("other".into()))
                .unwrap()
                .token,
            "other"
        );
        std::fs::remove_dir_all(dir).unwrap();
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
