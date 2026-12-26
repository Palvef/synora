//! REST API surface + worker picker + TLS serving.

use crate::auth::{has_perm, require, AuthUser};
use api::{
    CompleteRequest, HeartbeatRequest, HeartbeatResponse, JobDTO, RegisterRequest,
    RegisterResponse, ReloadResponse, RunAssignment, RunDTO, WorkerDTO, API_V1,
};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::Router;
use config::TlsConfig;
use engine::Engine;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::RwLock;
use synora_core::job::{JobSpec, JobStatus};

#[derive(Clone)]
pub struct AppState {
    pub engine: Arc<Engine>,
    pub picker: WorkerPicker,
}

/// Snapshot of workers for sync dispatch decisions, refreshed by the reaper
/// loop and on register/heartbeat events.
#[derive(Clone)]
pub struct WorkerPicker {
    engine: Arc<Engine>,
    snapshot: Arc<RwLock<HashMap<String, WorkerInfo>>>,
}

#[derive(Clone, Debug)]
pub struct WorkerInfo {
    pub labels: Vec<String>,
    pub jobs_running: u32,
    pub max_concurrency: u32,
    pub status: String,
}

impl WorkerPicker {
    pub fn new(engine: Arc<Engine>) -> Self {
        WorkerPicker {
            engine,
            snapshot: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    pub async fn refresh(&self) {
        let mut map = HashMap::new();
        if let Ok(rows) = self.engine.store.list_workers().await {
            for row in &rows {
                let cell = |n: &str| row.iter().find(|(k, _)| k == n).map(|(_, v)| v.clone());
                let id = cell("id")
                    .and_then(|v| v.as_str().map(String::from))
                    .unwrap_or_default();
                let labels: Vec<String> = cell("labels")
                    .and_then(|v| v.as_str().map(String::from))
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or_default();
                let jobs_running =
                    cell("jobs_running").and_then(|v| v.as_i64()).unwrap_or(0) as u32;
                let status = cell("status")
                    .and_then(|v| v.as_str().map(String::from))
                    .unwrap_or_default();
                let max_concurrency = cell("capabilities")
                    .and_then(|v| v.as_str().map(String::from))
                    .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
                    .and_then(|c| c.get("max_concurrency").and_then(|m| m.as_u64()))
                    .unwrap_or(8) as u32;
                map.insert(
                    id,
                    WorkerInfo {
                        labels,
                        jobs_running,
                        max_concurrency,
                        status,
                    },
                );
            }
        }
        *self.snapshot.write().unwrap_or_else(|e| e.into_inner()) = map;
    }

    /// Pick a worker for a job: explicit worker id, else a
    /// worker-group (label) member, else any worker whose labels cover the
    /// job's resource tags. Least-loaded first; workers at their cap are
    /// skipped. `None` = stay QUEUED (visible, no crash loop).
    pub fn pick(&self, job: &JobSpec) -> Option<String> {
        let snap = self.snapshot.read().unwrap_or_else(|e| e.into_inner());
        let online: Vec<(&String, &WorkerInfo)> = snap
            .iter()
            .filter(|(_, w)| w.status == "ONLINE" && w.jobs_running < w.max_concurrency)
            .collect();
        if online.is_empty() {
            return None;
        }
        match &job.worker {
            Some(name) => {
                // explicit worker id wins; otherwise treat as a group label.
                if online.iter().any(|(id, _)| *id == name) {
                    return Some(name.clone());
                }
                online
                    .iter()
                    .filter(|(_, w)| w.labels.iter().any(|l| l == name))
                    .min_by_key(|(_, w)| w.jobs_running)
                    .map(|(id, _)| (*id).clone())
            }
            None => online
                .iter()
                .filter(|(_, w)| {
                    job.resources
                        .iter()
                        .all(|r| w.labels.iter().any(|l| l == r))
                })
                .min_by_key(|(_, w)| w.jobs_running)
                .map(|(id, _)| (*id).clone()),
        }
    }
}

pub fn build(engine: Arc<Engine>, picker: WorkerPicker) -> (Router, AppState) {
    let state = AppState {
        engine,
        picker: picker.clone(),
    };
    let authed = Router::new()
        .route("/workers/register", post(register))
        .route("/workers/{id}/heartbeat", post(heartbeat))
        .route("/workers/{id}/drain", post(drain))
        .route("/workers/{id}/retire", post(drain))
        .route("/workers/{id}/shutdown", post(worker_shutdown))
        .route("/workers/{id}", axum::routing::delete(unregister))
        .route("/runs/{id}/claim", post(claim))
        .route("/runs/{id}/complete", post(complete))
        .route("/jobs", get(list_jobs))
        .route("/jobs/{name}/run", post(trigger_run))
        .route("/jobs/{name}/stop", post(stop_run))
        .route("/jobs/{name}/history", get(history))
        .route("/jobs/{name}/spec", get(job_spec))
        .route("/jobs/{name}/logs", get(job_logs))
        .route("/jobs/{name}", axum::routing::delete(delete_job))
        .route("/workers", get(list_workers))
        .route("/proxies", get(list_proxies))
        .route("/reload", post(reload))
        .with_state(state.clone())
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            crate::auth::require_auth,
        ));

    let json_paths = (
        state.engine.cfg.api.synora_json_path.clone(),
        state.engine.cfg.api.tunasync_json_path.clone(),
    );
    let mut router = Router::new()
        .nest(API_V1, authed)
        .route("/metrics", get(metrics))
        .route("/healthz", get(|| async { "ok" }));
    // Status JSON for mirror-web frontends (paths configurable, spec
    // §88–§89). `status_format` picks which shape(s) to expose:
    // "synora", "tunasync", or "both" (default).
    let format = state.engine.cfg.api.status_format.as_str();
    if !json_paths.0.is_empty() && matches!(format, "synora" | "both") {
        router = router.route(&json_paths.0, get(synora_json));
    }
    if !json_paths.1.is_empty() && matches!(format, "tunasync" | "both") {
        router = router.route(&json_paths.1, get(tunasync_json));
    }
    (router.with_state(state.clone()), state)
}

/// Native status JSON.
async fn synora_json(State(state): State<AppState>) -> axum::Json<serde_json::Value> {
    axum::Json(serde_json::json!({
        "jobs": status_entries(&state).await,
    }))
}

/// tunasync-compatible JSON for mirror-web drop-in (user requirement).
/// Format mirrors TUNA's /static/tunasync.json (a bare array of mirrors).
async fn tunasync_json(State(state): State<AppState>) -> axum::Json<serde_json::Value> {
    let entries = status_entries(&state).await;
    axum::Json(serde_json::Value::Array(
        entries
            .into_iter()
            .map(|e| {
                let last_success =
                    json_i64(e.get("last_success").unwrap_or(&serde_json::Value::Null));
                let last_ended =
                    json_i64(e.get("last_finished").unwrap_or(&serde_json::Value::Null));
                // last_update is last successful sync. If a job has only
                // failed, keep last_ended so ha-mirrors-web does not force
                // "unknown" (`last_update_ts <= 0`).
                let last_update_ts = synora_core::tunasync_ts(last_success.or(last_ended));
                let last_started_ts = synora_core::tunasync_ts(json_i64(
                    e.get("last_started").unwrap_or(&serde_json::Value::Null),
                ));
                let last_ended_ts = synora_core::tunasync_ts(last_ended);
                let next_schedule_ts = synora_core::tunasync_ts(json_i64(
                    e.get("next_run").unwrap_or(&serde_json::Value::Null),
                ));
                let size = e
                    .get("size_bytes")
                    .and_then(json_u64)
                    .map(synora_core::tunasync_size)
                    .unwrap_or_else(|| "unknown".into());
                serde_json::json!({
                    "name": e.get("name"),
                    "is_master": true,
                    "status": e.get("tunasync_status"),
                    "last_update": synora_core::tunasync_time(last_update_ts),
                    "last_update_ts": last_update_ts,
                    "last_started": synora_core::tunasync_time(last_started_ts),
                    "last_started_ts": last_started_ts,
                    "last_ended": synora_core::tunasync_time(last_ended_ts),
                    "last_ended_ts": last_ended_ts,
                    "next_schedule": synora_core::tunasync_time(next_schedule_ts),
                    "next_schedule_ts": next_schedule_ts,
                    "upstream": e.get("upstream"),
                    "size": size,
                })
            })
            .collect(),
    ))
}

fn json_i64(v: &serde_json::Value) -> Option<i64> {
    v.as_i64()
        .or_else(|| v.as_u64().and_then(|n| i64::try_from(n).ok()))
}

fn json_u64(v: &serde_json::Value) -> Option<u64> {
    v.as_u64()
        .or_else(|| v.as_i64().and_then(|n| u64::try_from(n).ok()))
}

/// Status consumers do not need credentials, signed queries or fragments.
fn upstream_summary(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_string();
    };
    let rest = rest.split(['?', '#']).next().unwrap_or_default();
    let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    format!("{scheme}://{host}{path}")
}

/// Shared status collection for both JSON shapes.
async fn status_entries(state: &AppState) -> Vec<serde_json::Value> {
    let mut out = Vec::new();
    let Ok(statuses) = state.engine.store.job_status_list().await else {
        return out;
    };
    let schedules = state.engine.store.all_schedules().await.unwrap_or_default();
    let run_stats: std::collections::HashMap<String, db::store::JobRunStats> = state
        .engine
        .store
        .latest_run_stats()
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|s| (s.job_id.clone(), s))
        .collect();
    let repo_sizes: std::collections::HashMap<String, i64> = state
        .engine
        .store
        .list_repository_sizes()
        .await
        .unwrap_or_default()
        .into_iter()
        .collect();
    let run_sizes: std::collections::HashMap<String, i64> = state
        .engine
        .store
        .latest_run_sizes()
        .await
        .unwrap_or_default()
        .into_iter()
        .collect();
    for (name, status) in statuses {
        let job = state.engine.job(&name);
        let stats = run_stats.get(&name);
        let next_run = schedules
            .iter()
            .find(|(n, _)| *n == name)
            .and_then(|(_, r)| r.next_run);
        let storage_path = job
            .as_ref()
            .map(|j| j.storage.display().to_string())
            .unwrap_or_default();
        let size = repo_sizes
            .get(&storage_path)
            .copied()
            .or_else(|| run_sizes.get(&name).copied())
            .map(|s| s as u64);
        let last_success = stats.and_then(|s| s.last_success);
        let last_started = stats.and_then(|s| s.last_start);
        let last_finished = stats.and_then(|s| s.last_end);
        let last_finished_status = stats.and_then(|s| s.last_finished_status);
        let enabled = job.as_ref().map(|j| j.enabled).unwrap_or(true);
        let tunasync_status = synora_core::JobStatus::tunasync_status(
            enabled,
            status,
            last_finished_status,
            last_success.is_some(),
        );
        out.push(serde_json::json!({
            "name": name,
            "status": status.as_str().to_string(),
            "tunasync_status": tunasync_status,
            "worker": job
                .as_ref()
                .and_then(|j| j.worker.clone())
                .filter(|s| !s.is_empty())
                .or_else(|| stats.and_then(|s| s.last_worker.clone())),
            "upstream": job
                .as_ref()
                .and_then(|j| j.upstream.as_deref())
                .map(upstream_summary),
            "size_bytes": size,
            "size_human": size.map(synora_core::human_size),
            "last_started": last_started,
            "last_finished": last_finished,
            "last_success": last_success,
            "last_started_human": last_started.map(fmt_local),
            "last_finished_human": last_finished.map(fmt_local),
            "next_run": next_run,
            "next_run_human": next_run.map(fmt_local),
        }));
    }
    out
}

fn local_datetime(ts: i64) -> Option<time::OffsetDateTime> {
    time::OffsetDateTime::from_unix_timestamp(ts).ok().map(|t| {
        t.to_offset(time::UtcOffset::current_local_offset().unwrap_or(time::UtcOffset::UTC))
    })
}

fn fmt_local(ts: i64) -> String {
    local_datetime(ts)
        .and_then(|t| {
            t.format(&time::format_description::well_known::Rfc3339)
                .ok()
        })
        .unwrap_or_else(|| "-".into())
}

fn proxy_env_for(state: &AppState, job: &synora_core::job::JobSpec) -> Vec<(String, String)> {
    state
        .engine
        .netroute
        .read()
        .ok()
        .and_then(|g| {
            g.as_ref().map(|nr| {
                let sel = nr.select_job_proxy(job.proxy.as_deref());
                let cfg = match &sel {
                    netroute::Selection::Forward { name, .. } => nr.proxy_configs().get(name),
                    _ => None,
                };
                netroute::dispatch_proxy_env(cfg, &sel)
            })
        })
        .unwrap_or_default()
}

fn run_assignment(
    state: &AppState,
    run_id: String,
    attempt: u32,
    job: synora_core::job::JobSpec,
) -> RunAssignment {
    let proxy_env = proxy_env_for(state, &job);
    RunAssignment {
        lease_token: String::new(),
        run_id,
        attempt,
        job,
        proxy_env,
    }
}

// ---------------------------------------------------------------------------
// Worker-facing handlers (token name = worker id)
// ---------------------------------------------------------------------------

async fn register(
    State(state): State<AppState>,
    axum::Extension(auth): axum::Extension<AuthUser>,
    axum::Json(body): axum::Json<RegisterRequest>,
) -> Result<axum::Json<RegisterResponse>, StatusCode> {
    require(&auth, "runs.manage")?;
    // Worker id: the requested name, or the token name.
    let worker_id = body
        .name
        .clone()
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| auth.name.clone());
    if let Ok(Some(owner)) = state.engine.store.worker_token(&worker_id).await {
        if !owner.is_empty() && owner != auth.name {
            return Err(StatusCode::CONFLICT);
        }
    }
    let mut capabilities = body.capabilities.clone();
    if capabilities.get("max_concurrency").is_none() {
        capabilities["max_concurrency"] = serde_json::json!(8);
    }
    state
        .engine
        .store
        .upsert_worker(
            &worker_id,
            &body.hostname,
            &body.address,
            &body.version,
            &body.labels,
            &auth.name,
        )
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    // Registration is not evidence that an old process stopped. Only the
    // assignment lease reaper may release its run for redispatch.
    // Persist capabilities (incl. max_concurrency).
    let _ = state
        .engine
        .store
        .db()
        .execute(
            "UPDATE workers SET capabilities = ? WHERE id = ?",
            &[capabilities.to_string().into(), worker_id.clone().into()],
        )
        .await;
    state.picker.refresh().await;
    tracing::info!("worker `{worker_id}` registered ({})", body.hostname);
    Ok(axum::Json(RegisterResponse {
        worker_id,
        heartbeat_interval_secs: 15,
    }))
}

/// Identity gate: the calling token must have registered this worker.
/// A worker token whose name equals the worker id is always accepted
/// (self-identity), so a renamed/reissued token can still heartbeat.
async fn token_owns_worker(state: &AppState, auth: &AuthUser, worker_id: &str) -> bool {
    if auth.name == worker_id {
        return true;
    }
    match state.engine.store.worker_token(worker_id).await {
        Ok(Some(t)) => t.is_empty() || t == auth.name,
        Ok(None) => false,
        Err(_) => false,
    }
}

fn size_keys_for(state: &AppState, job: &synora_core::job::JobSpec) -> Vec<String> {
    let raw = job.storage.display().to_string();
    let resolved = state
        .engine
        .run_storage
        .as_ref()
        .map(|c| c.resolve_storage_path(job).display().to_string())
        .unwrap_or_else(|| raw.clone());
    let mut keys = vec![job.name.clone(), raw.clone(), resolved.clone()];
    if let Some(file) = std::path::Path::new(&resolved)
        .file_name()
        .and_then(|s| s.to_str())
    {
        keys.push(file.to_string());
    }
    keys.sort();
    keys.dedup();
    keys
}

async fn persist_repository_size(state: &AppState, job: &synora_core::job::JobSpec, size: i64) {
    for key in size_keys_for(state, job) {
        let _ = state.engine.store.set_repository_size(&key, size).await;
    }
    state.engine.metrics.set_gauge(
        "synora_repository_size_bytes",
        &[("job", job.name.as_str())],
        size as f64,
    );
}

async fn heartbeat(
    State(state): State<AppState>,
    axum::Extension(auth): axum::Extension<AuthUser>,
    Path(worker_id): Path<String>,
    axum::Json(body): axum::Json<HeartbeatRequest>,
) -> Result<axum::Json<HeartbeatResponse>, StatusCode> {
    require(&auth, "runs.manage")?;
    let _metrics = state.engine.metrics_gate.read().await;
    if !token_owns_worker(&state, &auth, &worker_id).await {
        return Err(StatusCode::FORBIDDEN);
    }
    let worker_lock = state.engine.worker_metrics_lock(&worker_id);
    let _worker = worker_lock.lock().await;
    state
        .engine
        .store
        .touch_heartbeat(
            &worker_id,
            body.jobs_running,
            &body.status,
            &body.active_jobs,
        )
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let mut valid_runs = HashMap::new();
    for lease in body.active_runs.iter().take(256) {
        if let Some(job) = state
            .engine
            .store
            .renew_run_lease_job(&lease.run_id, &worker_id, &lease.lease_token)
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        {
            valid_runs.insert(lease.run_id.as_str(), (lease.lease_token.as_str(), job));
        }
    }
    let valid_jobs: std::collections::HashSet<_> =
        valid_runs.values().map(|(_, job)| job.as_str()).collect();
    let invalid_runs = body
        .active_runs
        .iter()
        .filter(|r| !valid_runs.contains_key(r.run_id.as_str()))
        .map(|r| r.run_id.clone())
        .collect();
    // Resource samples are a snapshot, not historical gauges. Clear the
    // previous heartbeat for this worker first so finished jobs disappear
    // from Prometheus even if their completion callback was interrupted.
    state.engine.metrics.remove_worker_metrics(
        &[
            "synora_job_memory_bytes",
            "synora_job_cpu_seconds",
            "synora_job_cpu_percent",
            "synora_job_bandwidth_bytes",
        ],
        &worker_id,
    );
    for sample in &body.resources {
        if !valid_jobs.contains(sample.job.as_str()) {
            continue;
        }
        if let Some(mem) = sample.memory_bytes {
            state.engine.metrics.set_gauge(
                "synora_job_memory_bytes",
                &[("job", sample.job.as_str()), ("worker", worker_id.as_str())],
                mem as f64,
            );
        }
        if let Some(cpu) = sample.cpu_seconds {
            state.engine.metrics.set_gauge(
                "synora_job_cpu_seconds",
                &[("job", sample.job.as_str()), ("worker", worker_id.as_str())],
                cpu,
            );
        }
        if let Some(pct) = sample.cpu_percent {
            state.engine.metrics.set_gauge(
                "synora_job_cpu_percent",
                &[("job", sample.job.as_str()), ("worker", worker_id.as_str())],
                pct,
            );
        }
        if let Some(bps) = sample.bandwidth_bytes {
            if bps.is_finite() && (0.0..=20_000_000_000.0).contains(&bps) {
                state.engine.metrics.set_job_gauge(
                    "synora_job_bandwidth_bytes",
                    &sample.job,
                    &[("job", sample.job.as_str()), ("worker", worker_id.as_str())],
                    bps,
                );
            }
        }
    }
    // Persist bounded live log tails only for runs actually owned by this
    // worker. Completion later upserts the final tail into the same row.
    for sample in body.logs.iter().take(32) {
        let Some((token, job)) = valid_runs.get(sample.run_id.as_str()) else {
            continue;
        };
        if *job != sample.job || sample.content.len() > 512 * 1024 {
            continue;
        }
        if let Err(error) = state
            .engine
            .store
            .insert_log_fenced(&sample.run_id, &worker_id, token, job, &sample.content)
            .await
        {
            tracing::warn!(run = %sample.run_id, %error, "could not persist live log");
        }
    }
    // Unfenced repository inventory must not overwrite completion sizes.
    let mut response = HeartbeatResponse {
        cancel_runs: invalid_runs,
        assignment: None,
        assignments: Vec::new(),
        cancel_run: None,
        offline_grace_secs: 45,
    };
    // A draining/maintenance worker keeps heartbeating its active runs but
    // must never receive new assignments. Without this gate a restarted
    // draining worker immediately filled its slots again and could never
    // complete a graceful upgrade.
    let accepts_assignments = state
        .engine
        .store
        .get_worker(&worker_id)
        .await
        .ok()
        .flatten()
        .and_then(|row| {
            row.into_iter()
                .find(|(name, _)| name == "status")
                .and_then(|(_, value)| value.as_str().map(str::to_owned))
        })
        .is_some_and(|status| status == "ONLINE");
    if accepts_assignments {
        // Offer enough queued runs to fill free slots in one beat (old
        // workers still claim `assignment` only).
        if let Ok(runs) = state.engine.store.assigned_runs(&worker_id).await {
            for run in runs.into_iter().take(32) {
                let Some(job) = state.engine.job(&run.job_id) else {
                    continue;
                };
                let offered = run_assignment(&state, run.id.clone(), run.retry_count, job);
                if response.assignment.is_none() {
                    response.assignment = Some(offered.clone());
                }
                response.assignments.push(offered);
            }
        }
    }
    // Ask the worker to cancel any CANCELLING runs it holds.
    if let Ok(runs) = state.engine.store.cancelling_runs_of(&worker_id).await {
        if let Some(run) = runs.first() {
            response.cancel_run = Some(run.id.clone());
        }
    }
    let _ = state.engine.refresh_worker_metrics(Some(&worker_id)).await;
    Ok(axum::Json(response))
}

async fn claim(
    State(state): State<AppState>,
    axum::Extension(auth): axum::Extension<AuthUser>,
    Path(run_id): Path<String>,
    Query(params): Query<std::collections::HashMap<String, String>>,
) -> Result<axum::Json<RunAssignment>, StatusCode> {
    if params.get("protocol").map(String::as_str) != Some("2") {
        return Err(StatusCode::UPGRADE_REQUIRED);
    }
    let _config = state.engine.config_gate.read().await;
    let _metrics = state.engine.metrics_gate.read().await;
    require(&auth, "runs.manage")?;
    // Worker id: registered name via ?worker= (must be owned by this
    // token), else the token's own name.
    let worker = params
        .get("worker")
        .cloned()
        .filter(|w| !w.is_empty())
        .unwrap_or_else(|| auth.name.clone());
    if !token_owns_worker(&state, &auth, &worker).await {
        return Err(StatusCode::FORBIDDEN);
    }
    let worker_lock = state.engine.worker_metrics_lock(&worker);
    let _worker = worker_lock.lock().await;
    let queued = state
        .engine
        .store
        .get_run(&run_id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .ok_or(StatusCode::NOT_FOUND)?;
    let job_lock = state
        .engine
        .job_projection_lock(&queued.job_id)
        .ok_or(StatusCode::NOT_FOUND)?;
    let _job = job_lock.lock().await;
    if !state
        .engine
        .store
        .active_runs_of_job(&queued.job_id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .is_empty()
    {
        return Err(StatusCode::CONFLICT);
    }
    let claimed = state
        .engine
        .store
        .claim_run(&run_id, &worker)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    if !claimed {
        return Err(StatusCode::CONFLICT);
    }
    let run = state
        .engine
        .store
        .get_run(&run_id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .ok_or(StatusCode::NOT_FOUND)?;
    let job = state.engine.job(&run.job_id).ok_or(StatusCode::NOT_FOUND)?;
    let proxy_env = proxy_env_for(&state, &job);
    state
        .engine
        .metrics
        .inc_counter("synora_job_runs_total", &[("job", job.name.as_str())], 1.0);
    state.engine.metrics.set_gauge(
        "synora_job_last_start_timestamp",
        &[("job", job.name.as_str())],
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as f64)
            .unwrap_or(0.0),
    );
    state.engine.metrics.set_job_gauge(
        "synora_job_status",
        &job.name,
        &[("job", job.name.as_str()), ("worker", worker.as_str())],
        engine::status_value(JobStatus::Syncing),
    );
    let _ = state.engine.refresh_worker_metrics(Some(&worker)).await;
    Ok(axum::Json(RunAssignment {
        lease_token: run.lease_token.unwrap_or_default(),
        run_id,
        attempt: run.retry_count,
        job,
        proxy_env,
    }))
}

async fn complete(
    State(state): State<AppState>,
    axum::Extension(auth): axum::Extension<AuthUser>,
    Path(run_id): Path<String>,
    axum::Json(body): axum::Json<CompleteRequest>,
) -> Result<StatusCode, StatusCode> {
    require(&auth, "runs.manage")?;
    let _metrics = state.engine.metrics_gate.read().await;
    if !token_owns_worker(&state, &auth, &body.worker_id).await {
        return Err(StatusCode::FORBIDDEN);
    }
    let worker_lock = state.engine.worker_metrics_lock(&body.worker_id);
    let _worker = worker_lock.lock().await;
    let run = state
        .engine
        .store
        .get_run(&run_id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .ok_or(StatusCode::NOT_FOUND)?;
    let job_lock = state
        .engine
        .job_projection_lock(&run.job_id)
        .ok_or(StatusCode::NOT_FOUND)?;
    let _job = job_lock.lock().await;
    // Identity: the calling token must own the worker this run is
    // assigned to (register-time binding, verified against the DB).
    let run_worker = run.worker_id.clone().unwrap_or_default();
    if !token_owns_worker(&state, &auth, &run_worker).await {
        return Err(StatusCode::FORBIDDEN);
    }
    if body.worker_id != run_worker
        || body.lease_token.is_empty()
        || run.lease_token.as_deref() != Some(body.lease_token.as_str())
        || body.attempt != Some(run.retry_count)
    {
        return Err(StatusCode::CONFLICT);
    }
    let Some(job) = state.engine.job(&run.job_id) else {
        return Err(StatusCode::NOT_FOUND);
    };
    let ended = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let duration = ended.saturating_sub(run.started_at.unwrap_or(run.created_at));
    // Metric labels use the run's worker (named workers register as their
    // own id; auth.name is only the token name).
    let worker_label = run.worker_id.clone().unwrap_or_else(|| auth.name.clone());
    let mut new_status;
    // Treat the process exit status as authoritative at the manager boundary too.
    // This protects the database from old, buggy, or custom workers that report
    // `status=success` together with a failed process exit code.
    let completion_validation_error =
        matches!(body.status.as_str(), "success" | "success_with_warnings")
            .then(|| {
                engine::reported_completion_failure_reason(
                    &job,
                    body.exit_code.map(|value| value as i32),
                    Some(body.status.as_str()),
                )
            })
            .flatten();
    let effective_status = if completion_validation_error.is_some() {
        "failed"
    } else {
        body.status.as_str()
    };
    let completion_message = completion_validation_error
        .as_deref()
        .or(body.message.as_deref());
    // New workers bind completion to the retry generation they claimed.
    // Legacy workers omit it and remain accepted during rolling upgrades.
    let expected_attempt = run.retry_count;
    if body
        .attempt
        .is_some_and(|attempt| attempt != run.retry_count)
    {
        return Ok(StatusCode::OK);
    }
    let applied = match effective_status {
        "lost" => {
            // The worker has stopped its provider after its local heartbeat
            // safety deadline. Only this fenced owner may release the run;
            // unlike an unacknowledged worker loss, it is safe to retry now.
            new_status = JobStatus::Lost;
            let applied = state
                .engine
                .store
                .finish_active_run_fenced(
                    &run_id,
                    expected_attempt,
                    JobStatus::Lost,
                    None,
                    None,
                    None,
                    None,
                    completion_message,
                    duration,
                    Some((&body.worker_id, &body.lease_token)),
                )
                .await
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
            if applied {
                state.engine.metrics.inc_counter(
                    "synora_job_lost_total",
                    &[("job", job.name.as_str())],
                    1.0,
                );
                let worker = state.picker.pick(&job);
                match state
                    .engine
                    .store
                    .create_lost_requeue(&run_id, &job.name, worker.as_deref())
                    .await
                {
                    Ok(Some(new_id)) => {
                        tracing::info!(
                            "job `{}`: re-queued as {new_id} after safe worker stop",
                            job.name
                        );
                        new_status = JobStatus::Queued;
                    }
                    Ok(None) => tracing::warn!("job `{}`: safe-stop requeue was skipped", job.name),
                    Err(e) => tracing::error!("job `{}`: safe-stop requeue failed: {e}", job.name),
                }
            }
            applied
        }
        "cancelled" => {
            new_status = JobStatus::Cancelled;
            state
                .engine
                .store
                .finish_active_run_fenced(
                    &run_id,
                    expected_attempt,
                    JobStatus::Cancelled,
                    None,
                    None,
                    None,
                    None,
                    completion_message,
                    duration,
                    Some((&body.worker_id, &body.lease_token)),
                )
                .await
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        }
        "success" | "success_with_warnings" => {
            new_status = if effective_status == "success_with_warnings" {
                JobStatus::SuccessWithWarnings
            } else {
                JobStatus::Success
            };
            let applied = state
                .engine
                .store
                .finish_active_run_fenced(
                    &run_id,
                    expected_attempt,
                    new_status,
                    body.exit_code.map(|v| v as i32),
                    body.size_before,
                    body.size_after,
                    body.bytes_transferred,
                    completion_message,
                    duration,
                    Some((&body.worker_id, &body.lease_token)),
                )
                .await
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
            if applied {
                if let Some(size) = body.size_after {
                    persist_repository_size(&state, &job, size).await;
                }
                if let Some(bytes) = body.bytes_transferred {
                    state.engine.metrics.inc_counter(
                        "synora_job_bytes_transferred_total",
                        &[
                            ("job", job.name.as_str()),
                            ("worker", worker_label.as_str()),
                        ],
                        bytes as f64,
                    );
                }
                state.engine.metrics.set_gauge(
                    "synora_job_last_success_timestamp",
                    &[("job", job.name.as_str())],
                    ended as f64,
                );
                state.engine.metrics.inc_counter(
                    "synora_job_success_total",
                    &[("job", job.name.as_str())],
                    1.0,
                );
            }
            applied
        }
        "failed" => {
            let kind = synora_core::ErrorKind::ProviderError; // worker-reported failure
            let decision = synora_core::state::retry_decision(
                kind,
                run.retry_count,
                job.retry,
                job.retry_delay.whole_seconds().max(1) as u64,
                job.retry_backoff,
            );
            match decision {
                synora_core::RetryDecision::Retry { delay_secs } => {
                    new_status = JobStatus::Retrying;
                    let applied = state
                        .engine
                        .store
                        .set_retry_from_active_fenced(
                            &run_id,
                            expected_attempt,
                            ended + delay_secs as i64,
                            run.retry_count + 1,
                            Some((&body.worker_id, &body.lease_token)),
                        )
                        .await
                        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
                    if applied {
                        state.engine.metrics.inc_counter(
                            "synora_job_retries_total",
                            &[("job", job.name.as_str())],
                            1.0,
                        );
                    }
                    applied
                }
                synora_core::RetryDecision::NoRetry => {
                    new_status = JobStatus::Failed;
                    let applied = state
                        .engine
                        .store
                        .finish_active_run_fenced(
                            &run_id,
                            expected_attempt,
                            JobStatus::Failed,
                            body.exit_code.map(|v| v as i32),
                            None,
                            None,
                            None,
                            completion_message,
                            duration,
                            Some((&body.worker_id, &body.lease_token)),
                        )
                        .await
                        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
                    if applied {
                        state.engine.metrics.inc_counter(
                            "synora_job_failures_total",
                            &[("job", job.name.as_str())],
                            1.0,
                        );
                    }
                    applied
                }
            }
        }
        _ => return Err(StatusCode::BAD_REQUEST),
    };
    if !applied {
        // Acknowledge duplicate/late completion so the worker stops retrying,
        // but do not overwrite state or double-count metrics.
        return Ok(StatusCode::OK);
    }
    // Store the worker-reported log only after winning the active -> finished
    // transition. A stale completion from an earlier retry must not replace
    // the live attempt's log.
    if let Some(log) = body.log.as_deref().filter(|l| !l.is_empty()) {
        let _ = state
            .engine
            .store
            .insert_log_with(
                &run_id,
                &job.name,
                &format!("/var/log/synora/{}/current.log", job.name),
                log,
            )
            .await;
    }
    if body.memory_bytes.is_some() || body.cpu_seconds.is_some() {
        let _ = state
            .engine
            .store
            .set_run_resources(&run_id, body.memory_bytes, body.cpu_seconds)
            .await;
    }
    if let Some(cpu) = body.cpu_seconds {
        state.engine.metrics.inc_counter(
            "synora_job_cpu_usage_seconds_total",
            &[
                ("job", job.name.as_str()),
                ("worker", worker_label.as_str()),
            ],
            cpu,
        );
    }
    for metric in [
        "synora_job_memory_bytes",
        "synora_job_cpu_seconds",
        "synora_job_cpu_percent",
        "synora_job_bandwidth_bytes",
    ] {
        state
            .engine
            .metrics
            .remove_job_worker_metric(metric, &job.name, &worker_label);
    }
    state.engine.metrics.set_job_gauge(
        "synora_job_status",
        &job.name,
        &[
            ("job", job.name.as_str()),
            ("worker", worker_label.as_str()),
        ],
        engine::status_value(new_status),
    );
    state.engine.metrics.set_gauge(
        "synora_job_duration_seconds",
        &[("job", job.name.as_str())],
        duration as f64,
    );
    state.engine.metrics.set_gauge(
        "synora_job_last_end_timestamp",
        &[("job", job.name.as_str())],
        ended as f64,
    );
    let _ = state
        .engine
        .refresh_worker_metrics(Some(&worker_label))
        .await;
    state.picker.refresh().await;
    Ok(StatusCode::OK)
}

async fn drain(
    State(state): State<AppState>,
    axum::Extension(auth): axum::Extension<AuthUser>,
    Path(worker_id): Path<String>,
) -> Result<axum::Json<serde_json::Value>, StatusCode> {
    if !has_perm(&auth, "workers.write") && !token_owns_worker(&state, &auth, &worker_id).await {
        return Err(StatusCode::FORBIDDEN);
    }
    state
        .engine
        .store
        .set_worker_status(&worker_id, "DRAINING")
        .await
        .map_err(|_| StatusCode::NOT_FOUND)?;
    state.picker.refresh().await;
    tracing::info!("worker `{worker_id}` stopped accepting new runs");
    Ok(axum::Json(serde_json::json!({"ok": true})))
}

async fn worker_shutdown(
    State(state): State<AppState>,
    axum::Extension(auth): axum::Extension<AuthUser>,
    Path(worker_id): Path<String>,
) -> Result<axum::Json<serde_json::Value>, StatusCode> {
    if !has_perm(&auth, "workers.write") && !token_owns_worker(&state, &auth, &worker_id).await {
        return Err(StatusCode::FORBIDDEN);
    }
    state
        .engine
        .store
        .begin_worker_shutdown(&worker_id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    state.picker.refresh().await;
    tracing::info!("worker `{worker_id}` preparing for shutdown");
    Ok(axum::Json(serde_json::json!({"ok": true})))
}

async fn unregister(
    State(state): State<AppState>,
    axum::Extension(auth): axum::Extension<AuthUser>,
    Path(worker_id): Path<String>,
) -> Result<axum::Json<serde_json::Value>, StatusCode> {
    // Operators use workers.write; a worker token (runs.manage) may
    // unregister itself on shutdown.
    if !has_perm(&auth, "workers.write") {
        require(&auth, "runs.manage")?;
        if !token_owns_worker(&state, &auth, &worker_id).await {
            return Err(StatusCode::FORBIDDEN);
        }
    }
    // Only unregister when nothing is running on it.
    if let Ok(runs) = state.engine.store.active_runs_of(&worker_id).await {
        if !runs.is_empty() {
            return Err(StatusCode::CONFLICT);
        }
    }
    state
        .engine
        .store
        .unregister_worker(&worker_id)
        .await
        .map_err(|_| StatusCode::NOT_FOUND)?;
    state.picker.refresh().await;
    tracing::info!("worker `{worker_id}` unregistered (history retained)");
    Ok(axum::Json(serde_json::json!({"ok": true})))
}

// ---------------------------------------------------------------------------
// Operator-facing handlers
// ---------------------------------------------------------------------------

async fn list_jobs(
    State(state): State<AppState>,
    axum::Extension(auth): axum::Extension<AuthUser>,
) -> Result<axum::Json<Vec<JobDTO>>, StatusCode> {
    require(&auth, "jobs.read")?;
    let _config = state.engine.config_gate.read().await;
    let store = &state.engine.store;
    let statuses = store
        .job_status_list()
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let schedules = store
        .all_schedules()
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let latest: std::collections::HashMap<_, _> = store
        .latest_runs()
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .into_iter()
        .map(|run| (run.job_id.clone(), run))
        .collect();
    let sizes: std::collections::HashMap<_, _> = store
        .list_repository_sizes()
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .into_iter()
        .collect();
    let schedules: std::collections::HashMap<_, _> = schedules.into_iter().collect();
    let mut out = Vec::new();
    for (name, status) in statuses {
        let job = state.engine.job(&name);
        let next_run = schedules.get(&name).and_then(|schedule| schedule.next_run);
        let last_run = latest.get(&name).cloned().map(run_dto);
        let size_bytes = job.as_ref().and_then(|j| {
            size_keys_for(&state, j)
                .iter()
                .find_map(|key| sizes.get(key).copied())
        });
        out.push(JobDTO {
            name: name.clone(),
            configured_worker: job.as_ref().and_then(|j| j.worker.clone()),
            enabled: job.as_ref().map(|j| j.enabled).unwrap_or(false),
            status: status.as_str().to_string(),
            worker: latest
                .get(&name)
                .and_then(|run| run.worker_id.clone())
                .or_else(|| job.as_ref().and_then(|j| j.worker.clone())),
            provider: job
                .as_ref()
                .map(|j| match &j.provider {
                    synora_core::ProviderConfig::Rsync { .. } => "rsync",
                    synora_core::ProviderConfig::TwoStageRsync { .. } => "two-stage-rsync",
                    synora_core::ProviderConfig::Script { .. } => "script",
                    synora_core::ProviderConfig::Docker { .. } => "docker",
                    synora_core::ProviderConfig::Git { .. } => "git",
                    synora_core::ProviderConfig::Http { .. } => "http",
                })
                .unwrap_or("")
                .to_string(),
            upstream: job
                .as_ref()
                .and_then(|j| j.upstream.as_deref())
                .map(upstream_summary),
            storage_path: job
                .as_ref()
                .map(|j| j.storage.display().to_string())
                .unwrap_or_default(),
            schedule: job
                .as_ref()
                .map(|j| j.schedule.describe())
                .unwrap_or_default(),
            next_run,
            last_run,
            size_bytes,
        });
    }
    Ok(axum::Json(out))
}

async fn delete_job(
    State(state): State<AppState>,
    axum::Extension(auth): axum::Extension<AuthUser>,
    Path(name): Path<String>,
) -> Result<axum::Json<serde_json::Value>, StatusCode> {
    require(&auth, "jobs.delete")?;
    if name.is_empty()
        || name == "."
        || name.contains("..")
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
    {
        return Err(StatusCode::BAD_REQUEST);
    }

    if state.engine.job(&name).is_none()
        && state
            .engine
            .store
            .job_status_list()
            .await
            .map(|rows| !rows.iter().any(|(n, _)| n == &name))
            .unwrap_or(true)
    {
        return Err(StatusCode::NOT_FOUND);
    }
    state
        .engine
        .delete_configured_job(&name)
        .await
        .map_err(|e| {
            tracing::error!("purge `{name}`: {e}");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;
    Ok(axum::Json(serde_json::json!({"ok": true, "deleted": name})))
}

async fn trigger_run(
    State(state): State<AppState>,
    axum::Extension(auth): axum::Extension<AuthUser>,
    Path(name): Path<String>,
) -> Result<axum::Json<String>, StatusCode> {
    require(&auth, "jobs.write")?;
    state
        .engine
        .dispatch(&name, true)
        .await
        .map_err(|_| StatusCode::NOT_FOUND)
        .map(axum::Json)
}

async fn stop_run(
    State(state): State<AppState>,
    axum::Extension(auth): axum::Extension<AuthUser>,
    Path(name): Path<String>,
) -> Result<StatusCode, StatusCode> {
    require(&auth, "jobs.write")?;
    // Local runs (standalone-mode manager) cancel via the engine; remote runs
    // get marked CANCELLING and the worker cancels on its next heartbeat.
    if let Ok(runs) = state
        .engine
        .store
        .active_runs_of(engine::LOCAL_WORKER)
        .await
    {
        if runs.iter().any(|r| r.job_id == name) {
            let _ = state.engine.stop_job(&name).await;
            return Ok(StatusCode::OK);
        }
    }
    state
        .engine
        .store
        .set_cancelling_by_job(&name)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(StatusCode::OK)
}

/// Full job definition (for the TUI's structured editor).
async fn job_spec(
    State(state): State<AppState>,
    axum::Extension(auth): axum::Extension<AuthUser>,
    Path(name): Path<String>,
) -> Result<axum::Json<JobSpec>, StatusCode> {
    require(&auth, "jobs.spec.read")?;
    state
        .engine
        .job(&name)
        .map(axum::Json)
        .ok_or(StatusCode::NOT_FOUND)
}

#[derive(serde::Deserialize)]
struct HistoryQuery {
    limit: Option<u32>,
    before: Option<i64>,
    before_id: Option<String>,
}

async fn history(
    State(state): State<AppState>,
    axum::Extension(auth): axum::Extension<AuthUser>,
    Path(name): Path<String>,
    Query(query): Query<HistoryQuery>,
) -> Result<axum::Json<Vec<RunDTO>>, StatusCode> {
    require(&auth, "jobs.read")?;
    let limit = query.limit.unwrap_or(api::HISTORY_PAGE_SIZE);
    if !(1..=100).contains(&limit)
        || (query.before.is_none() && query.before_id.is_some())
        || query.before_id.as_ref().is_some_and(|id| id.len() > 128)
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    let before = query
        .before
        .map(|ts| (ts, query.before_id.as_deref().unwrap_or_default()));
    let runs = state
        .engine
        .store
        .run_history_before(&name, limit, before)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(axum::Json(runs.into_iter().map(run_dto).collect()))
}

async fn job_logs(
    State(state): State<AppState>,
    axum::Extension(auth): axum::Extension<AuthUser>,
    Path(name): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Result<String, StatusCode> {
    require(&auth, "logs.read")?;
    if name.is_empty()
        || name == "."
        || name.contains("..")
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
    {
        return Err(StatusCode::BAD_REQUEST);
    }

    // The name must be a configured job — a raw path segment must never
    // reach log_dir.join (path traversal).
    if state.engine.job(&name).is_none() {
        return Err(StatusCode::NOT_FOUND);
    }
    // Cap the tail at 10_000 lines: the caller wants the tail, not the
    // whole file replayed.
    let tail: usize = params
        .get("tail")
        .and_then(|t| t.parse().ok())
        .unwrap_or(50)
        .min(10_000);
    let path = state
        .engine
        .cfg
        .daemon
        .log_dir
        .join(&name)
        .join("current.log");
    // current.log is a symlink, so validate the resolved target as well as
    // the job name. A log link must not expose files outside this job's logs.
    let mut content = match (
        state.engine.cfg.daemon.log_dir.canonicalize(),
        path.canonicalize(),
    ) {
        (Ok(root), Ok(path)) => {
            if !path.starts_with(&root) || !path.starts_with(root.join(&name)) {
                return Err(StatusCode::FORBIDDEN);
            }
            tail_of_file(&path, tail)
        }
        _ => None,
    };
    if content.as_deref().unwrap_or("").trim().is_empty() {
        // Distributed runs: worker logs arrive with `complete` and are
        // stored in job_logs.content.
        match state.engine.store.latest_log_content(&name).await {
            Ok(Some(c)) if !c.is_empty() => content = Some(tail_of_str(&c, tail)),
            _ => return Err(StatusCode::NOT_FOUND),
        }
    }
    match content {
        Some(c) => Ok(c),
        None => Err(StatusCode::NOT_FOUND),
    }
}

/// Read the last `n` lines of a file without loading the whole thing:
/// seek to the end, walk back over at most the final 4 MiB.
fn tail_of_file(path: &std::path::Path, n: usize) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path).ok()?;
    let size = f.metadata().ok()?.len();
    let want = size.min(4 * 1024 * 1024);
    f.seek(SeekFrom::End(-(want as i64))).ok()?;
    let mut buf = Vec::with_capacity(want as usize);
    f.read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf);
    // The window starts mid-line; drop the first partial line.
    let skip = usize::from(size > want);
    Some(tail_of_str_skip(&text, n, skip))
}

fn tail_of_str(s: &str, n: usize) -> String {
    tail_of_str_skip(s, n, 0)
}

fn tail_of_str_skip(s: &str, n: usize, skip_first: usize) -> String {
    let mut lines: Vec<&str> = s.lines().collect();
    if skip_first > 0 && !lines.is_empty() {
        let drop_n = skip_first.min(lines.len());
        lines.drain(0..drop_n);
    }
    let start = lines.len().saturating_sub(n);
    lines[start..].join("\n")
}

async fn list_workers(
    State(state): State<AppState>,
    axum::Extension(auth): axum::Extension<AuthUser>,
) -> Result<axum::Json<Vec<WorkerDTO>>, StatusCode> {
    require(&auth, "workers.read")?;
    let rows = state
        .engine
        .store
        .list_workers()
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let cell = |row: &Vec<(String, db::DbValue)>, n: &str| {
        row.iter().find(|(k, _)| k == n).map(|(_, v)| v.clone())
    };
    let mut out = Vec::new();
    for row in &rows {
        out.push(WorkerDTO {
            id: cell(row, "id")
                .and_then(|v| v.as_str().map(String::from))
                .unwrap_or_default(),
            hostname: cell(row, "hostname")
                .and_then(|v| v.as_str().map(String::from))
                .unwrap_or_default(),
            address: cell(row, "address")
                .and_then(|v| v.as_str().map(String::from))
                .unwrap_or_default(),
            version: cell(row, "version")
                .and_then(|v| v.as_str().map(String::from))
                .unwrap_or_default(),
            labels: cell(row, "labels")
                .and_then(|v| v.as_str().map(String::from))
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default(),
            capabilities: cell(row, "capabilities")
                .and_then(|v| v.as_str().map(String::from))
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or(serde_json::Value::Null),
            status: cell(row, "status")
                .and_then(|v| v.as_str().map(String::from))
                .unwrap_or_default(),
            jobs_running: cell(row, "jobs_running")
                .and_then(|v| v.as_i64())
                .unwrap_or(0) as u32,
            last_heartbeat: cell(row, "last_heartbeat")
                .and_then(|v| v.as_i64())
                .unwrap_or(0),
        });
    }
    Ok(axum::Json(out))
}

/// Proxy list with probe results (latency + detected egress IP), for the TUI
/// and operator tooling.
async fn list_proxies(
    State(state): State<AppState>,
    axum::Extension(auth): axum::Extension<AuthUser>,
) -> Result<axum::Json<serde_json::Value>, StatusCode> {
    require(&auth, "workers.read")?;
    let route = state
        .engine
        .netroute
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let Some(route) = route else {
        return Ok(axum::Json(serde_json::json!({"proxies": []})));
    };
    let mut proxies: Vec<_> = route.proxy_configs().iter()
        .map(|(name, p)| {
            let probe = route.last_probe(name).unwrap_or_default();
            serde_json::json!({
                "name": name,
                "type": match &p.kind {
                    config::ProxyKind::Direct => "direct",
                    config::ProxyKind::Forward { url, .. } if url.starts_with("socks5h://") => "socks5h",
                    config::ProxyKind::Forward { .. } => "http",
                    config::ProxyKind::Command { .. } => "command",
                },
                "expose": p.expose,
                "healthcheck": p.healthcheck.as_deref().map(upstream_summary),
                "latency_ms": probe.latency_ms,
                "egress_ip": probe.egress_ip,
                "healthy": probe.healthy,
                "last_probe_at": probe.last_probe_at,
            })
        })
        .collect();
    proxies.sort_unstable_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    Ok(axum::Json(serde_json::json!({ "proxies": proxies })))
}

async fn reload(
    State(state): State<AppState>,
    axum::Extension(auth): axum::Extension<AuthUser>,
) -> Result<axum::Json<ReloadResponse>, StatusCode> {
    require(&auth, "config.reload")?;
    let applied = state
        .engine
        .reload()
        .await
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    Ok(axum::Json(ReloadResponse { applied }))
}

async fn metrics(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
) -> Result<String, StatusCode> {
    if state.engine.cfg.api.metrics_auth {
        let user = crate::auth::authenticate(&state.engine.cfg.api, &headers)?;
        require(&user, "metrics.read")?;
    }
    Ok(state.engine.metrics().render())
}

fn run_dto(run: db::store::RunRow) -> RunDTO {
    RunDTO {
        id: run.id,
        job_id: run.job_id,
        worker_id: run.worker_id,
        status: run.status.as_str().to_string(),
        retry_count: run.retry_count,
        started_at: run.started_at,
        finished_at: run.finished_at,
        duration_secs: run.duration_secs,
        exit_code: run.exit_code.map(|v| v as i64),
        size_before: None,
        size_after: None,
        bytes_transferred: None,
        message: run.message,
        created_at: run.created_at,
    }
}

// ---------------------------------------------------------------------------
// Serving (plain HTTP or TLS / mTLS, tunasync-style)
// ---------------------------------------------------------------------------

pub async fn serve(
    router: Router,
    listen: std::net::SocketAddr,
    tls: &TlsConfig,
    _state: AppState,
) -> Result<(), String> {
    match (&tls.cert, &tls.key) {
        (Some(cert), Some(key)) => {
            let config = if let Some(ca) = &tls.client_ca {
                // mTLS: build the server config manually so the client
                // certificate verifier can be attached.
                use rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer};
                let certs = CertificateDer::pem_file_iter(cert)
                    .map_err(|e| e.to_string())?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| e.to_string())?;
                let key_der = PrivateKeyDer::from_pem_file(key).map_err(|e| e.to_string())?;
                let mut roots = rustls::RootCertStore::empty();
                for cert in CertificateDer::pem_file_iter(ca).map_err(|e| e.to_string())? {
                    let cert = cert.map_err(|e| e.to_string())?;
                    roots.add(cert).map_err(|e| e.to_string())?;
                }
                let verifier = rustls::server::WebPkiClientVerifier::builder(Arc::new(roots))
                    .build()
                    .map_err(|e| e.to_string())?;
                let inner = rustls::ServerConfig::builder()
                    .with_client_cert_verifier(verifier)
                    .with_single_cert(certs, key_der)
                    .map_err(|e| e.to_string())?;
                axum_server::tls_rustls::RustlsConfig::from_config(Arc::new(inner))
            } else {
                axum_server::tls_rustls::RustlsConfig::from_pem_file(cert, key)
                    .await
                    .map_err(|e| e.to_string())?
            };
            tracing::info!(
                "serving https://{listen} (mTLS: {})",
                tls.client_ca.is_some()
            );
            axum_server::bind_rustls(listen, config)
                .serve(router.into_make_service())
                .await
                .map_err(|e| e.to_string())
        }
        // Plain-HTTP path: bound by the caller so bind failures fail
        // startup loudly.
        _ => Err("plain-HTTP path needs a pre-bound listener".to_string()),
    }
}

/// Plain-HTTP serving on a listener the caller already bound.
pub async fn serve_plain(
    router: Router,
    listener: tokio::net::TcpListener,
    listen: std::net::SocketAddr,
) -> Result<(), String> {
    tracing::info!("serving http://{listen}");
    axum::serve(listener, router)
        .await
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::{tail_of_file, tail_of_str_skip};

    #[test]
    fn tail_of_str_skip_drops_partial_first_line() {
        let text = "l1\nl2\nl3\nl4\nl5\n";
        assert_eq!(tail_of_str_skip(text, 2, 0), "l4\nl5");
        assert_eq!(tail_of_str_skip(text, 2, 1), "l4\nl5");
        // tail larger than the file: everything
        assert_eq!(tail_of_str_skip(text, 99, 0), "l1\nl2\nl3\nl4\nl5");
    }

    #[test]
    fn tail_of_file_reads_last_lines_only() {
        let dir = std::env::temp_dir().join("synora-tail-test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("log.txt");
        let big = (0..100_000)
            .map(|i| format!("line-{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(&path, big).unwrap();
        let tail = tail_of_file(&path, 3).unwrap();
        assert_eq!(tail, "line-99997\nline-99998\nline-99999");
        std::fs::remove_dir_all(&dir).ok();
    }
}

#[cfg(test)]
mod protocol_tests {
    use super::*;
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;
    async fn request(
        router: &Router,
        method: &str,
        uri: &str,
        token: Option<&str>,
        body: serde_json::Value,
    ) -> axum::response::Response {
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json");
        if let Some(token) = token {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        router
            .clone()
            .oneshot(request.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap()
    }
    #[test]
    fn upstream_summaries_remove_credentials_but_keep_package_paths() {
        for (source, display) in [
            (
                "https://token@mirror.test/repo/@scope?token=private#fragment",
                "https://mirror.test/repo/@scope",
            ),
            (
                "rsync://user:p@ss@mirror.test:873/repo",
                "rsync://mirror.test:873/repo",
            ),
            ("https://[::1]:4443/@scope", "https://[::1]:4443/@scope"),
            ("/data/@repo", "/data/@repo"),
        ] {
            assert_eq!(upstream_summary(source), display);
        }
    }
    #[tokio::test]
    async fn authenticated_metrics_and_fenced_worker_protocol() {
        let dir = std::env::temp_dir().join(format!("synora-api-{}", synora_core::RunId::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let token = synora_core::RunId::new().to_string();
        let operator = synora_core::RunId::new().to_string();
        let path = dir.join("synora.toml");
        std::fs::write(
            &path,
            format!(
                r#"
[daemon]
log_dir = "{}/logs"
[daemon.db]
path = "{}"
[api]
listen = "127.0.0.1:0"
[[api.tokens]]
name = "admin"
token = "{token}"
role = "admin"
[[api.tokens]]
name = "operator"
token = "{operator}"
role = "operator"
[[jobs]]
name = "test"
provider = "script"
command = "true"
schedule = "manual"
storage = "/tmp/test"
retry = 0
"#,
                dir.display(),
                dir.join("db.sqlite").display()
            ),
        )
        .unwrap();
        let cfg = config::ConfigLoader::load(&path, &config::CliOverrides::default()).unwrap();
        let engine = Engine::new(cfg, std::path::Path::new("/embedded"), false)
            .await
            .unwrap();
        engine.sync_config().await.unwrap();

        // Engine callers must not bypass the HTTP path validation, even when
        // stale database rows contain names that are no longer configured.
        for name in [
            "",
            ".",
            "..",
            "../outside",
            "/tmp/outside",
            "a/b",
            "a\\b",
            "a\0b",
        ] {
            assert!(engine.forget_job(name).await.is_err(), "accepted {name:?}");
        }
        let (router, _) = build(engine.clone(), WorkerPicker::new(engine.clone()));
        assert_eq!(
            request(
                &router,
                "DELETE",
                "/api/v1/jobs/test",
                Some(&operator),
                serde_json::Value::Null
            )
            .await
            .status(),
            StatusCode::FORBIDDEN
        );
        assert!(engine.job("test").is_some());
        for (query, expected) in [
            ("limit=21", StatusCode::OK),
            ("limit=0", StatusCode::BAD_REQUEST),
            ("limit=101", StatusCode::BAD_REQUEST),
            ("before_id=invalid", StatusCode::BAD_REQUEST),
            ("before=2026-02-29", StatusCode::BAD_REQUEST),
        ] {
            assert_eq!(
                request(
                    &router,
                    "GET",
                    &format!("/api/v1/jobs/test/history?{query}"),
                    Some(&operator),
                    serde_json::Value::Null
                )
                .await
                .status(),
                expected
            );
        }
        for (credential, expected) in [(&operator, StatusCode::FORBIDDEN), (&token, StatusCode::OK)]
        {
            assert_eq!(
                request(
                    &router,
                    "GET",
                    "/api/v1/jobs/test/spec",
                    Some(credential),
                    serde_json::Value::Null,
                )
                .await
                .status(),
                expected
            );
        }

        for name in [
            ".",
            "%2e%2e",
            "%2e%2e%2foutside",
            "%2ftmp%2foutside",
            "a%5cb",
            "a%00b",
        ] {
            for (method, suffix) in [("GET", "/logs"), ("DELETE", "")] {
                let uri = format!("/api/v1/jobs/{name}{suffix}");
                assert_eq!(
                    request(&router, method, &uri, Some(&token), serde_json::Value::Null)
                        .await
                        .status(),
                    StatusCode::BAD_REQUEST,
                    "{method} {uri}"
                );
            }
        }

        let logs = dir.join("logs");
        let job_logs = logs.join("test");
        std::fs::create_dir_all(&job_logs).unwrap();
        std::fs::write(job_logs.join("run.log"), "safe log").unwrap();
        std::os::unix::fs::symlink("run.log", job_logs.join("current.log")).unwrap();
        let response = request(
            &router,
            "GET",
            "/api/v1/jobs/test/logs",
            Some(&token),
            serde_json::Value::Null,
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            axum::body::to_bytes(response.into_body(), 1024)
                .await
                .unwrap()
                .as_ref(),
            b"safe log"
        );
        let outside = dir.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret"), "private").unwrap();
        std::fs::remove_file(job_logs.join("current.log")).unwrap();
        std::os::unix::fs::symlink(outside.join("secret"), job_logs.join("current.log")).unwrap();
        assert_eq!(
            request(
                &router,
                "GET",
                "/api/v1/jobs/test/logs",
                Some(&token),
                serde_json::Value::Null
            )
            .await
            .status(),
            StatusCode::FORBIDDEN
        );
        // Even a directory symlink must not make recursive job cleanup delete
        // another job's logs or files outside the configured root.
        std::os::unix::fs::symlink(&outside, logs.join("outside-link")).unwrap();
        std::os::unix::fs::symlink(&job_logs, logs.join("other-job-link")).unwrap();
        engine.forget_job("outside-link").await.unwrap();
        engine.forget_job("other-job-link").await.unwrap();
        assert!(outside.join("secret").is_file());
        assert!(job_logs.join("run.log").is_file());
        std::fs::create_dir_all(logs.join("disposable")).unwrap();
        std::fs::write(logs.join("disposable/run.log"), "old log").unwrap();
        engine.forget_job("disposable").await.unwrap();
        assert!(!logs.join("disposable").exists());
        assert_eq!(
            request(&router, "GET", "/metrics", None, serde_json::Value::Null)
                .await
                .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            request(
                &router,
                "GET",
                "/metrics",
                Some(&token),
                serde_json::Value::Null
            )
            .await
            .status(),
            StatusCode::OK
        );
        assert_eq!(
            request(
                &router,
                "POST",
                "/api/v1/reload",
                Some(&operator),
                serde_json::Value::Null
            )
            .await
            .status(),
            StatusCode::FORBIDDEN
        );
        engine
            .store
            .upsert_worker("worker", "host", "", "test", &[], "admin")
            .await
            .unwrap();
        assert_eq!(
            request(
                &router,
                "POST",
                "/api/v1/workers/worker/shutdown",
                None,
                serde_json::Value::Null
            )
            .await
            .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            request(
                &router,
                "POST",
                "/api/v1/workers/worker/shutdown",
                Some(&token),
                serde_json::Value::Null
            )
            .await
            .status(),
            StatusCode::OK
        );
        assert!(engine.store.eligible_workers(8).await.unwrap().is_empty());
        engine
            .store
            .upsert_worker("worker", "host", "", "test", &[], "admin")
            .await
            .unwrap();
        assert_eq!(engine.store.eligible_workers(8).await.unwrap().len(), 1);
        engine
            .store
            .create_run("run", "test", None, JobStatus::Queued, 0)
            .await
            .unwrap();
        assert_eq!(
            request(
                &router,
                "POST",
                "/api/v1/runs/run/claim?worker=worker",
                Some(&token),
                serde_json::Value::Null
            )
            .await
            .status(),
            StatusCode::UPGRADE_REQUIRED
        );
        let response = request(
            &router,
            "POST",
            "/api/v1/runs/run/claim?worker=worker&protocol=2",
            Some(&token),
            serde_json::Value::Null,
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        let assignment: RunAssignment = serde_json::from_slice(&body).unwrap();
        assert!(!assignment.lease_token.is_empty());
        let mut completion = serde_json::json!({"worker_id":"worker", "attempt":0,"status":"success", "exit_code":0,"lease_token":"wrong"});
        assert_eq!(
            request(
                &router,
                "POST",
                "/api/v1/runs/run/complete",
                Some(&token),
                completion.clone()
            )
            .await
            .status(),
            StatusCode::CONFLICT
        );
        completion["lease_token"] = serde_json::json!(assignment.lease_token);
        assert_eq!(
            request(
                &router,
                "POST",
                "/api/v1/runs/run/complete",
                Some(&token),
                completion.clone()
            )
            .await
            .status(),
            StatusCode::OK
        );
        let response = request(
            &router,
            "GET",
            "/api/v1/jobs",
            Some(&operator),
            serde_json::Value::Null,
        )
        .await;
        let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        let jobs: Vec<JobDTO> = serde_json::from_slice(&body).unwrap();
        let job = jobs.iter().find(|j| j.name == "test").unwrap();
        assert_eq!(job.worker.as_deref(), Some("worker"));
        assert!(job.configured_worker.is_none());
        completion["status"] = serde_json::json!("failed");
        assert_eq!(
            request(
                &router,
                "POST",
                "/api/v1/runs/run/complete",
                Some(&token),
                completion
            )
            .await
            .status(),
            StatusCode::OK
        );
        assert_eq!(
            engine.store.get_run("run").await.unwrap().unwrap().status,
            JobStatus::Success
        );
        for (id, exit_code) in [("warned", 0), ("invalid-warning", 1)] {
            engine
                .store
                .create_run(id, "test", None, JobStatus::Queued, 0)
                .await
                .unwrap();
            assert!(engine.store.claim_run(id, "worker").await.unwrap());
            let claimed = engine.store.get_run(id).await.unwrap().unwrap();
            let response = request(&router, "POST", &format!("/api/v1/runs/{id}/complete"), Some(&token),
                serde_json::json!({"worker_id":"worker", "attempt":0, "status":"success_with_warnings",
                    "exit_code":exit_code, "lease_token":claimed.lease_token,
                    "message":"completed with warnings: 1 missing file; paths: /mirror/missing.rpm"})).await;
            assert_eq!(response.status(), StatusCode::OK);
            let finished = engine.store.get_run(id).await.unwrap().unwrap();
            if exit_code == 0 {
                assert_eq!(finished.status, JobStatus::SuccessWithWarnings);
                assert_eq!(finished.retry_count, 0);
                assert!(finished.message.unwrap().contains("/mirror/missing.rpm"));
            } else {
                assert!(!finished.status.is_success());
            }
        }
        engine
            .store
            .create_run("operator-stop", "test", None, JobStatus::Queued, 0)
            .await
            .unwrap();
        assert!(engine
            .store
            .claim_run("operator-stop", "worker")
            .await
            .unwrap());
        let stopped = engine
            .store
            .get_run("operator-stop")
            .await
            .unwrap()
            .unwrap();
        let response = request(
            &router,
            "POST",
            "/api/v1/runs/operator-stop/complete",
            Some(&token),
            serde_json::json!({"worker_id":"worker", "attempt":0, "status":"cancelled",
                "lease_token":stopped.lease_token}),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(engine
            .store
            .inflight_runs_of_job("test")
            .await
            .unwrap()
            .is_empty());
        engine
            .store
            .create_run("safe-stop", "test", None, JobStatus::Queued, 0)
            .await
            .unwrap();
        assert!(engine.store.claim_run("safe-stop", "worker").await.unwrap());
        let safe_stop = engine.store.get_run("safe-stop").await.unwrap().unwrap();
        let response = request(
            &router,
            "POST",
            "/api/v1/runs/safe-stop/complete",
            Some(&token),
            serde_json::json!({"worker_id":"worker", "attempt":0, "status":"lost",
                "lease_token":safe_stop.lease_token, "message":"worker heartbeat safety deadline expired"}),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            engine
                .store
                .get_run("safe-stop")
                .await
                .unwrap()
                .unwrap()
                .status,
            JobStatus::Lost
        );
        assert!(engine
            .store
            .inflight_runs_of_job("test")
            .await
            .unwrap()
            .iter()
            .any(|r| r.status == JobStatus::Queued));
        let response = request(&router, "POST", "/api/v1/workers/worker/heartbeat", Some(&token), serde_json::json!({"status":"running","jobs_running":1,"active_runs":[{"run_id":"run","lease_token":assignment.lease_token}]})).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        let heartbeat: HeartbeatResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(heartbeat.cancel_runs, vec!["run"]);
        assert!(engine
            .metrics
            .render()
            .contains("synora_worker_jobs_running{worker=\"worker\"} 0"));
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn completion_cannot_overwrite_a_new_claim_on_another_worker() {
        let dir =
            std::env::temp_dir().join(format!("synora-projection-{}", synora_core::RunId::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("synora.toml");
        let token = "projection-test-token-with-32-bytes-minimum";
        std::fs::write(
            &path,
            format!(
                r#"
[daemon]
log_dir = "{}/logs"
[daemon.db]
path = "{}/db.sqlite"
[api]
[[api.tokens]]
name = "admin"
token = "{token}"
role = "admin"
[[jobs]]
name = "test"
provider = "script"
command = "true"
schedule = "manual"
storage = "/tmp/projection-test"
"#,
                dir.display(),
                dir.display()
            ),
        )
        .unwrap();
        let cfg = config::ConfigLoader::load(&path, &config::CliOverrides::default()).unwrap();
        let engine = Engine::new(cfg, std::path::Path::new("/embedded"), false)
            .await
            .unwrap();
        engine.sync_config().await.unwrap();
        for worker in ["worker-a", "worker-b"] {
            engine
                .store
                .upsert_worker(worker, worker, "", "test", &[], "admin")
                .await
                .unwrap();
        }
        let (router, _) = build(engine.clone(), WorkerPicker::new(engine.clone()));
        engine
            .store
            .create_run("old-run", "test", Some("worker-a"), JobStatus::Queued, 0)
            .await
            .unwrap();
        let first = request(
            &router,
            "POST",
            "/api/v1/runs/old-run/claim?worker=worker-a&protocol=2",
            Some(token),
            serde_json::Value::Null,
        )
        .await;
        assert_eq!(first.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(first.into_body(), 64 * 1024)
            .await
            .unwrap();
        let assignment: RunAssignment = serde_json::from_slice(&bytes).unwrap();
        engine
            .store
            .create_run("new-run", "test", Some("worker-b"), JobStatus::Queued, 0)
            .await
            .unwrap();
        let first_router = router.clone();
        let completed = tokio::spawn(async move {
            request(&first_router, "POST", "/api/v1/runs/old-run/complete", Some(token), serde_json::json!({"worker_id":"worker-a","lease_token":assignment.lease_token,"attempt":0,"status":"success","exit_code":0,"size_after":42,"memory_bytes":64,"cpu_seconds":2.5,"log":"last log line\n".repeat(5000)})).await
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while engine
                .store
                .get_run("old-run")
                .await
                .unwrap()
                .unwrap()
                .status
                != JobStatus::Success
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let claimed = request(
            &router,
            "POST",
            "/api/v1/runs/new-run/claim?worker=worker-b&protocol=2",
            Some(token),
            serde_json::Value::Null,
        )
        .await;
        assert_eq!(completed.await.unwrap().status(), StatusCode::OK);
        assert_eq!(claimed.status(), StatusCode::OK);
        assert_eq!(
            engine
                .store
                .get_run("new-run")
                .await
                .unwrap()
                .unwrap()
                .status,
            JobStatus::Syncing
        );
        let metrics = engine.metrics.render();
        assert!(
            metrics.contains("synora_job_status{job=\"test\",worker=\"worker-b\"} 3"),
            "{metrics}"
        );
        assert!(!metrics.contains("synora_job_status{job=\"test\",worker=\"worker-a\"}"));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
