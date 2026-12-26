//! Engine: owns config, DB, metrics, and the run loop.

use config::{CliOverrides, ConfigLoader, DbKind, ResolvedConfig};
use db::migrator::Migrator;
use db::store::Store;
use db::SqliteDb;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use synora_core::job::{JobSpec, JobStatus};
use synora_core::Metrics;

/// Storage/snapshot context passed to every run (built from config).
#[derive(Clone)]
pub struct RunStorageCtx {
    pub manager: Option<std::sync::Arc<storage::StorageManager>>,
    pub storages: std::collections::HashMap<String, config::StorageConfig>,
    pub retention: synora_core::RetentionPolicy,
    pub min_free_bytes: Option<u64>,
    /// cgroup v2 base path from `[cgroup] base_path` (default
    /// /sys/fs/cgroup/synora).
    pub cgroup_base: std::path::PathBuf,
}

impl RunStorageCtx {
    pub fn from_config(cfg: &ResolvedConfig) -> Option<RunStorageCtx> {
        if cfg.storages.is_empty()
            && cfg.snapshot_retention == synora_core::RetentionPolicy::default()
            && cfg.min_free_bytes.is_none()
            && cfg.cgroup.is_none()
        {
            return None;
        }
        Some(RunStorageCtx {
            manager: Some(std::sync::Arc::new(storage::StorageManager::new(
                &cfg.storages,
            ))),
            storages: cfg.storages.clone(),
            retention: cfg.snapshot_retention.clone(),
            min_free_bytes: cfg.min_free_bytes,
            cgroup_base: cfg
                .cgroup
                .as_ref()
                .map(|c| c.base_path.clone())
                .unwrap_or_else(|| std::path::PathBuf::from("/sys/fs/cgroup/synora")),
        })
    }

    /// The storage entry whose mountpoint matches the job's storage path.
    pub fn storage_for(&self, job: &JobSpec) -> Option<(&String, &config::StorageConfig)> {
        if let Some(name) = &job.storage_name {
            if let Some((n, c)) = self.storages.get_key_value(name) {
                return Some((n, c));
            }
        }
        let path = job.storage.to_string_lossy();
        self.storages.iter().find(|(_, c)| {
            c.mountpoint
                .as_ref()
                .map(|m| m.to_string_lossy() == path)
                .unwrap_or(false)
        })
    }

    /// Resolve the job's actual storage path on THIS machine: a job that
    /// references a `[storage.<name>]` section uses the local section's
    /// mountpoint plus the job's relative storage (workers on different
    /// machines define the same name with different pools/mounts).
    pub fn resolve_storage_path(&self, job: &JobSpec) -> std::path::PathBuf {
        match self.storage_for(job) {
            Some((_, c)) if job.storage_name.is_some() => {
                let base = c
                    .mountpoint
                    .clone()
                    .unwrap_or_else(|| std::path::PathBuf::from("/srv/mirror"));
                if job.storage.as_os_str().is_empty() {
                    base.join(&job.name)
                } else if job.storage.is_absolute() {
                    let rel: std::path::PathBuf = job
                        .storage
                        .components()
                        .filter(|c| {
                            !matches!(
                                c,
                                std::path::Component::RootDir | std::path::Component::Prefix(_)
                            )
                        })
                        .collect();
                    base.join(rel)
                } else {
                    base.join(&job.storage)
                }
            }
            _ => job.storage.clone(),
        }
    }
}

/// Worker id used for runs executed locally by the standalone engine.
pub const LOCAL_WORKER: &str = "local";

/// Worker picker for distributed dispatch.
pub type WorkerPlanner = Arc<dyn Fn(&JobSpec) -> Option<String> + Send + Sync>;

#[derive(PartialEq)]
struct RoutingSnapshot {
    proxies: std::collections::HashMap<String, config::ProxyConfig>,
    proxy_groups: std::collections::HashMap<String, config::ProxyGroupConfig>,
    egresses: Vec<config::EgressConfig>,
    egress_groups: std::collections::HashMap<String, config::EgressGroupConfig>,
    default_proxy: Option<String>,
}
impl RoutingSnapshot {
    fn from_config(cfg: &ResolvedConfig) -> Self {
        Self {
            proxies: cfg.proxies.clone(),
            proxy_groups: cfg.proxy_groups.clone(),
            egresses: cfg.egresses.clone(),
            egress_groups: cfg.egress_groups.clone(),
            default_proxy: cfg.daemon.default_proxy.clone(),
        }
    }
}

struct ReloadState {
    routing: RoutingSnapshot,
    listeners: Option<netroute::ProxyListeners>,
}

pub struct Engine {
    pub config_gate: tokio::sync::RwLock<()>,
    /// Serializes run lifecycle and heartbeat metric projections.
    pub metrics_gate: tokio::sync::RwLock<()>,
    worker_metrics_locks: std::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    reload_gate: tokio::sync::Mutex<ReloadState>,
    /// Static daemon config: NOT hot-reloadable. Reloadable job
    /// definitions live in `live_jobs`.
    pub cfg: ResolvedConfig,
    pub store: Store,
    pub metrics: Arc<Metrics>,
    /// Live job definitions — swapped by `reload()`.
    live_jobs: std::sync::RwLock<HashMap<String, JobSpec>>,
    /// Per-job mutex: serializes dispatch decisions.
    job_locks: std::sync::RwLock<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Global concurrency gate.
    global_sem: Arc<tokio::sync::Semaphore>,
    /// Active runs per job (per-job concurrency gate).
    pub(crate) active: std::sync::Mutex<HashMap<String, usize>>,
    /// Cancel tokens for running runs, keyed by job name.
    active_runs: std::sync::Mutex<HashMap<String, tokio_util::sync::CancellationToken>>,
    /// Source path + overrides for `reload()`.
    config_source: std::sync::RwLock<Option<(PathBuf, CliOverrides)>>,
    /// Storage/snapshot runtime (None when no storage sections configured).
    pub run_storage: Option<RunStorageCtx>,
    /// Consecutive-failure counters per job (alert dedup).
    pub failure_streak: std::sync::Mutex<std::collections::HashMap<String, u32>>,
    /// Network routing (proxies/egress). Built when any proxy/egress config
    /// exists; None = pure direct mode.
    pub netroute: std::sync::RwLock<Option<std::sync::Arc<netroute::NetRoute>>>,
    /// Worker picker for distributed dispatch (None = standalone/local).
    planner: std::sync::RwLock<Option<WorkerPlanner>>,
    shutdown: Arc<AtomicBool>,
}

impl Engine {
    pub async fn new(
        cfg: ResolvedConfig,
        migrations_dir: &std::path::Path,
        register_local: bool,
    ) -> Result<Arc<Self>, String> {
        let db = match cfg.daemon.db.kind {
            DbKind::Sqlite => db::Db::Sqlite(std::sync::Arc::new(
                SqliteDb::open(&PathBuf::from(&cfg.daemon.db.path))
                    .map_err(|e| format!("open {}: {e}", cfg.daemon.db.path))?,
            )),
            DbKind::Postgres => {
                let url = cfg
                    .daemon
                    .db
                    .url
                    .as_deref()
                    .ok_or("db.kind = \"postgres\" requires db.url")?;
                db::Db::Pg(std::sync::Arc::new(
                    db::PgDb::connect(url).await.map_err(|e| e.to_string())?,
                ))
            }
        };
        let applied = Migrator::new(migrations_dir)
            .run(&db)
            .await
            .map_err(|e| e.to_string())?;
        for m in applied {
            tracing::info!("migration applied: {m}");
        }
        let store = Store::new(db);
        // The standalone engine is its own worker (job_runs.worker_id → workers).
        // The manager does not register itself — it only orchestrates.
        if register_local {
            let hostname = std::env::var("HOSTNAME").unwrap_or_else(|_| "localhost".to_string());
            store
                .upsert_worker(
                    LOCAL_WORKER,
                    &hostname,
                    "local",
                    env!("CARGO_PKG_VERSION"),
                    &[],
                    "local",
                )
                .await
                .map_err(|e| e.to_string())?;
        }

        let run_storage = RunStorageCtx::from_config(&cfg);
        let max_concurrency = cfg.daemon.max_concurrency.max(1) as usize;
        let netroute = std::sync::RwLock::new(netroute::NetRoute::build_optional(
            &cfg.proxies,
            &cfg.proxy_groups,
            &cfg.egresses,
            &cfg.egress_groups,
            cfg.daemon.default_proxy.as_deref(),
        ));
        let mut job_locks = HashMap::new();
        let mut live_jobs = HashMap::new();
        for j in &cfg.jobs {
            job_locks.insert(j.name.clone(), Arc::new(tokio::sync::Mutex::new(())));
            live_jobs.insert(j.name.clone(), j.clone());
        }
        let routing = RoutingSnapshot::from_config(&cfg);
        let engine = Arc::new(Engine {
            cfg,
            store,
            metrics: Arc::new(Metrics::new()),
            config_gate: tokio::sync::RwLock::new(()),
            metrics_gate: tokio::sync::RwLock::new(()),
            worker_metrics_locks: std::sync::Mutex::new(HashMap::new()),
            reload_gate: tokio::sync::Mutex::new(ReloadState {
                routing,
                listeners: None,
            }),
            live_jobs: std::sync::RwLock::new(live_jobs),
            job_locks: std::sync::RwLock::new(job_locks),
            global_sem: Arc::new(tokio::sync::Semaphore::new(max_concurrency)),
            active: std::sync::Mutex::new(HashMap::new()),
            active_runs: std::sync::Mutex::new(HashMap::new()),
            config_source: std::sync::RwLock::new(None),
            planner: std::sync::RwLock::new(None),
            run_storage,
            netroute,
            failure_streak: std::sync::Mutex::new(std::collections::HashMap::new()),
            shutdown: Arc::new(AtomicBool::new(false)),
        });
        Ok(engine)
    }

    /// Shared with dispatch: no completion may overwrite a newer claim's projection.
    pub fn job_projection_lock(&self, job: &str) -> Option<Arc<tokio::sync::Mutex<()>>> {
        self.job_locks
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(job)
            .cloned()
    }

    pub fn worker_metrics_lock(&self, worker: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.worker_metrics_locks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(worker.to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    pub async fn refresh_worker_metrics(&self, worker: Option<&str>) -> Result<(), String> {
        for (worker, status, running) in self
            .store
            .reconcile_worker_run_counts(worker)
            .await
            .map_err(|e| e.to_string())?
        {
            self.metrics.set_gauge(
                "synora_worker_jobs_running",
                &[("worker", &worker)],
                running as f64,
            );
            self.metrics.set_gauge(
                "synora_worker_status",
                &[("worker", &worker)],
                match status.as_str() {
                    "ONLINE" => 1.0,
                    "DRAINING" | "STOPPING" => 2.0,
                    "MAINTENANCE" => 3.0,
                    _ => 0.0,
                },
            );
            if running == 0 || status == "OFFLINE" {
                self.metrics.remove_worker_metrics(
                    &[
                        "synora_job_memory_bytes",
                        "synora_job_cpu_seconds",
                        "synora_job_cpu_percent",
                        "synora_job_bandwidth_bytes",
                    ],
                    &worker,
                );
            }
        }
        Ok(())
    }

    /// Sync config-defined jobs + schedules into the DB (idempotent, keeps
    /// interval anchors). Jobs removed from config are purged from every table.
    pub async fn sync_config(&self) -> Result<(), String> {
        let now = unix_now();
        let jobs: Vec<JobSpec> = self
            .live_jobs
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        for job in &jobs {
            self.store.sync_job(job).await.map_err(|e| e.to_string())?;
            self.sync_schedule_for(job, now, true).await?;
        }
        for (name, _) in self
            .store
            .job_status_list()
            .await
            .map_err(|e| e.to_string())?
        {
            if !jobs.iter().any(|j| j.name == name) {
                self.forget_job(&name).await?;
            }
        }
        Ok(())
    }

    /// Serialize a manager deletion with reload so a stale parse cannot
    /// re-add the job. Never purge an active job if its source is ambiguous.
    pub async fn delete_configured_job(&self, name: &str) -> Result<(), String> {
        let _reload = self.reload_gate.lock().await;
        if let Some(path) = self.config_path() {
            let job = name.to_owned();
            let removed =
                tokio::task::spawn_blocking(move || config::remove_job_block(&path, &job))
                    .await
                    .map_err(|_| "configuration edit failed".to_owned())??;
            if removed.is_none() && self.job(name).is_some() {
                return Err("job definition changed on disk; reload first".into());
            }
        }
        self.forget_job(name).await
    }

    /// Drop a job from memory, metrics, logs, and every DB table.
    pub async fn forget_job(&self, name: &str) -> Result<(), String> {
        let _guard = self.config_gate.write().await;
        let _metrics = self.metrics_gate.write().await;
        self.forget_job_current(name).await
    }
    async fn forget_job_current(&self, name: &str) -> Result<(), String> {
        // This entry point also accepts names from persisted rows and the API.
        // Reject paths before stopping runs or mutating any runtime/DB state.
        if name.is_empty()
            || name == "."
            || name.contains("..")
            || name.contains('/')
            || name.contains('\\')
            || name.contains('\0')
        {
            return Err("invalid job name".into());
        }
        let _ = self.stop_job(name).await;
        let _ = self.store.set_cancelling_by_job(name).await;
        {
            self.live_jobs
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .remove(name);
            self.job_locks
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .remove(name);
            self.failure_streak
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(name);
            self.active
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(name);
            self.active_runs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(name);
        }
        self.store
            .purge_job(name)
            .await
            .map_err(|e| e.to_string())?;
        self.metrics.remove_job(name);
        // Resolve the configured root and require the job directory to remain
        // its direct, non-symlink child before recursive deletion.
        if let Ok(root) = self.cfg.daemon.log_dir.canonicalize() {
            let expected = root.join(name);
            if let Ok(log_dir) = expected.canonicalize() {
                if log_dir.starts_with(&root) && log_dir == expected {
                    let _ = std::fs::remove_dir_all(log_dir);
                }
            }
        }
        tracing::info!("job `{name}` purged from database and runtime");
        Ok(())
    }

    pub fn config_path(&self) -> Option<std::path::PathBuf> {
        self.config_source
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|(path, _)| path.clone())
    }

    async fn sync_schedule_for(
        &self,
        job: &JobSpec,
        now: i64,
        immediate: bool,
    ) -> Result<(), String> {
        self.store
            .db()
            .execute(
                "UPDATE jobs SET config_generation = ? WHERE name = ?",
                &[
                    synora_core::RunId::new().to_string().into(),
                    job.name.clone().into(),
                ],
            )
            .await
            .map_err(|e| e.to_string())?;
        let tz = time_tz::timezones::get_by_name(&job.timezone)
            .ok_or_else(|| format!("unknown timezone `{}`", job.timezone))?;
        let schedule_json = serde_json::to_string(&job.schedule).map_err(|e| e.to_string())?;
        let misfire = match job.misfire_policy {
            synora_core::MisfirePolicy::Skip => "skip",
            synora_core::MisfirePolicy::RunImmediately => "run-immediately",
            synora_core::MisfirePolicy::RunNext => "run-next",
        };
        let now_dt = time::OffsetDateTime::from_unix_timestamp(now)
            .unwrap_or_else(|_| time::OffsetDateTime::now_utc());
        let existing = self
            .store
            .get_schedule(&job.name)
            .await
            .map_err(|e| e.to_string())?;
        let unchanged = existing
            .as_ref()
            .is_some_and(|row| row.schedule_json == schedule_json && row.timezone == job.timezone);
        // Preserve the persisted due time for an unchanged schedule.  Startup
        // calls sync_config before boot_pass; recomputing from `now` here used
        // to hide every overdue row, making run-immediately misfires
        // impossible after a restart.
        let (next_run, anchor) = if unchanged {
            let row = existing
                .as_ref()
                .expect("unchanged requires an existing row");
            (row.next_run, row.anchor_at)
        } else {
            match &job.schedule.kind {
                synora_core::ScheduleKind::Manual | synora_core::ScheduleKind::Startup => {
                    (None, None)
                }
                synora_core::ScheduleKind::Interval { every } => {
                    // Startup can run immediately; reload starts on the next grid point.
                    let next = if immediate {
                        now
                    } else {
                        now.saturating_add(every.whole_seconds().max(1))
                    };
                    (Some(next), Some(now))
                }
                _ => {
                    let next = job
                        .schedule
                        .next_after(now_dt, tz, None)
                        .map(|t| t.unix_timestamp());
                    (next, None)
                }
            }
        };
        self.store
            .sync_schedule(
                &job.name,
                &schedule_json,
                &job.timezone,
                misfire,
                next_run,
                anchor,
            )
            .await
            .map_err(|e| e.to_string())?;
        // Expose the next run time as a metric.
        self.metrics.set_gauge(
            "synora_job_next_run_timestamp",
            &[("job", job.name.as_str())],
            next_run.unwrap_or(0) as f64,
        );
        Ok(())
    }

    pub fn job(&self, name: &str) -> Option<JobSpec> {
        self.live_jobs
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(name)
            .cloned()
    }

    pub fn jobs(&self) -> Vec<JobSpec> {
        self.live_jobs
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect()
    }

    /// Dispatch one job: create a QUEUED run row. Serialized per job.
    /// Dependencies: a dep whose latest run is not Success marks
    /// this run SKIPPED (a terminal status — it never executes).
    /// Queue a run. `forced` (operator-triggered) runs get priority 1 and
    /// jump ahead of the scheduled backlog.
    pub async fn dispatch(&self, job_name: &str, forced: bool) -> Result<String, String> {
        let _guard = self.config_gate.read().await;
        self.dispatch_current(job_name, forced).await
    }

    pub(crate) async fn dispatch_current(
        &self,
        job_name: &str,
        forced: bool,
    ) -> Result<String, String> {
        let job = self
            .job(job_name)
            .ok_or_else(|| format!("unknown job `{job_name}`"))?;
        if !job.enabled {
            return Err(format!("job `{job_name}` is disabled"));
        }
        if !forced
            && matches!(job.on_worker_lost, synora_core::OnWorkerLost::Fail)
            && self
                .store
                .dispatch_status(job_name)
                .await
                .map_err(|e| e.to_string())?
                == Some(JobStatus::Lost)
        {
            return Err(format!("job `{job_name}` is held after worker loss; isolate the old writer before manually triggering recovery"));
        }
        for dep in &job.depends_on {
            let dep_ok = self
                .store
                .dispatch_status(dep)
                .await
                .map_err(|e| e.to_string())?
                .is_some_and(JobStatus::is_success);
            if !dep_ok {
                let run_id = synora_core::RunId::new().to_string();
                let _ = self
                    .store
                    .create_run(&run_id, job_name, None, JobStatus::Skipped, 0)
                    .await;
                let _ = self
                    .store
                    .finish_run(
                        &run_id,
                        JobStatus::Skipped,
                        None,
                        None,
                        None,
                        None,
                        Some(&format!("dependency `{dep}` has not succeeded")),
                        0,
                    )
                    .await;
                let _ = self
                    .store
                    .insert_event(
                        Some(job_name),
                        Some(&run_id),
                        "WARN",
                        &format!("skipped: dependency `{dep}` has not succeeded"),
                    )
                    .await;
                return Ok(run_id);
            }
        }
        let lock = self
            .job_locks
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(job_name)
            .cloned()
            .unwrap_or_else(|| Arc::new(tokio::sync::Mutex::new(())));
        let _guard = lock.lock().await;
        if let Ok(inflight) = self.store.inflight_runs_of_job(job_name).await {
            if let Some(existing) = inflight.into_iter().next() {
                return Ok(existing.id);
            }
        }
        // Manager mode: planner picks (None = stay QUEUED, visible).
        // Standalone: everything runs on the local worker.
        let worker: Option<String> = {
            let planner = self.planner.read().unwrap_or_else(|e| e.into_inner());
            match planner.as_ref() {
                None => Some(LOCAL_WORKER.to_string()),
                Some(p) => p(&job),
            }
        };
        let run_id = synora_core::RunId::new().to_string();
        self.store
            .create_run(
                &run_id,
                job_name,
                worker.as_deref(),
                JobStatus::Queued,
                if forced { 1 } else { 0 },
            )
            .await
            .map_err(|e| e.to_string())?;
        let _ = self
            .store
            .insert_event(Some(job_name), Some(&run_id), "INFO", "run queued")
            .await;
        Ok(run_id)
    }

    /// Main loop: startup dispatch, misfire boot pass, retry tick, due
    /// dispatch, and QUEUED-run execution. Runs until shutdown.
    pub async fn run(self: Arc<Self>) -> Result<(), String> {
        let boot = unix_now();
        // Startup jobs: dispatch once per daemon boot (alignment decision).
        for job in self.jobs() {
            if matches!(job.schedule.kind, synora_core::ScheduleKind::Startup) && job.enabled {
                if let Err(e) = self.dispatch(&job.name, false).await {
                    tracing::warn!("startup dispatch of `{}` failed: {e}", job.name);
                }
            }
        }
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(2));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let retention_days = self.cfg.daemon.run_retention_days;
        let mut next_prune = tokio::time::Instant::now();
        tracing::info!(retention_days, "run history retention (0 disables expiry)");
        let mut boot_pass_done = false;
        loop {
            tick.tick().await;
            if self.shutdown.load(Ordering::SeqCst) {
                break;
            }
            if !boot_pass_done {
                boot_pass_done = true;
                crate::scheduler::boot_pass(&self, boot).await;
            }
            self.tick().await;
            if retention_days > 0 && tokio::time::Instant::now() >= next_prune {
                // Dispatch first and remove at most one batch per tick so a
                // backlog cannot monopolize the DB connection at startup.
                const BATCH: u32 = 64;
                let cutoff = unix_now().saturating_sub(i64::from(retention_days) * 86_400);
                let delay_secs = match self.store.prune_run_history(cutoff, BATCH).await {
                    Ok(removed) => {
                        if removed > 0 {
                            tracing::info!(removed, cutoff, "expired run history");
                        }
                        if removed == BATCH as usize {
                            0
                        } else {
                            3600
                        }
                    }
                    Err(e) => {
                        tracing::warn!("run history cleanup failed: {e}");
                        300
                    }
                };
                next_prune =
                    tokio::time::Instant::now() + std::time::Duration::from_secs(delay_secs);
            }
        }
        Ok(())
    }

    /// Send a webhook notification with alert dedup:
    /// consecutive failures alert once after the threshold, then RECOVERED.
    pub async fn notify(&self, event: &str, job: Option<&str>, message: &str) {
        let Some(url) = self.cfg.notifications.webhook_url.clone() else {
            return;
        };
        let dedup_key = job.unwrap_or("");
        let (send, effective_event) = {
            let mut streaks = self
                .failure_streak
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            match event {
                "sync_failed" => {
                    let n = streaks.entry(dedup_key.to_string()).or_insert(0);
                    *n += 1;
                    // dedup: only alert once, at the threshold
                    (
                        *n == self.cfg.notifications.alert_after_failures.max(1),
                        event,
                    )
                }
                "sync_success" => {
                    let was_alerted = streaks.remove(dedup_key).unwrap_or(0)
                        >= self.cfg.notifications.alert_after_failures.max(1);
                    (
                        was_alerted,
                        if was_alerted { "sync_recovered" } else { event },
                    )
                }
                _ => (true, event),
            }
        };
        if !send {
            return;
        }
        let payload = serde_json::json!({
            "event": effective_event,
            "job": job,
            "message": message,
            "ts": unix_now(),
        });
        let client = match reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(5))
            .build()
        {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!("webhook client failed: {e}");
                return;
            }
        };
        match client.post(&url).json(&payload).send().await {
            Ok(_) => {}
            Err(e) => tracing::warn!(
                "webhook to {} failed: {e}",
                url.split_once("://")
                    .map(|(scheme, rest)| format!(
                        "{scheme}://{}",
                        rest.rsplit_once('@').map(|(_, h)| h).unwrap_or(rest)
                    ))
                    .unwrap_or_else(|| url.clone())
            ),
        }
    }

    /// One scheduler tick: retry requeue, due dispatch, QUEUED execution,
    /// control-file processing. Public so tests can drive the loop.
    pub async fn tick(self: &Arc<Self>) {
        let now = unix_now();
        crate::scheduler::retry_tick(self, now).await;
        crate::scheduler::dispatch_due(self, now).await;
        crate::scheduler::execute_queued(self).await;
        self.process_control_dir().await;
    }

    /// True when a planner is installed (manager mode): unassigned runs stay
    /// QUEUED for remote workers instead of being executed locally.
    pub fn has_planner(&self) -> bool {
        self.planner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    /// Install the worker picker (manager mode). Without it, runs stay local.
    pub fn set_planner<F>(&self, f: F)
    where
        F: Fn(&JobSpec) -> Option<String> + Send + Sync + 'static,
    {
        *self.planner.write().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(f));
    }

    /// Remember where the config came from so `reload()` can re-read it.
    pub fn set_config_source(&self, path: PathBuf, overrides: CliOverrides) {
        *self
            .config_source
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some((path, overrides));
    }

    /// Only the distributed manager owns these HTTP proxy sockets.
    pub async fn serve_manager_proxies(&self) -> Result<(), String> {
        let mut state = self.reload_gate.lock().await;
        let mut listeners = netroute::ProxyListeners::default();
        listeners
            .prepare(&state.routing.proxies)
            .await
            .map_err(|e| e.to_string())?
            .commit();
        state.listeners = Some(listeners);
        Ok(())
    }

    /// Hot reload (Yuki's `yukictl reload` convention): re-read the
    /// config, apply job/schedule changes, reject non-reloadable changes
    /// (db backend, listen address, tls, log dir) as a whole.
    pub async fn reload(&self) -> Result<usize, String> {
        let mut reload = self.reload_gate.lock().await;
        let (path, overrides) = self
            .config_source
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| "no config source set (started without -c?)".to_string())?;
        let new_cfg = tokio::task::spawn_blocking(move || ConfigLoader::load(&path, &overrides))
            .await
            .map_err(|e| format!("config loader failed: {e}"))?
            .map_err(|e| e.to_string())?;

        // Non-reloadable fields.
        let old = &self.cfg;
        // These errors reach the system journal. API tokens, database URLs
        // and webhook credentials must stay out of rejection messages.
        for (changed, field) in [
            (old.daemon.db != new_cfg.daemon.db, "daemon.db"),
            (
                old.daemon.run_retention_days != new_cfg.daemon.run_retention_days,
                "daemon.run_retention_days",
            ),
            (
                old.daemon.max_concurrency != new_cfg.daemon.max_concurrency,
                "daemon.max_concurrency",
            ),
            (
                old.daemon.log_dir != new_cfg.daemon.log_dir,
                "daemon.log_dir",
            ),
            (old.api != new_cfg.api, "api"),
            (old.storages != new_cfg.storages, "storage"),
            (old.cgroup != new_cfg.cgroup, "cgroup"),
            (
                old.snapshot_retention != new_cfg.snapshot_retention,
                "snapshot.retention",
            ),
            (
                old.min_free_bytes != new_cfg.min_free_bytes,
                "storage.min_free_bytes",
            ),
            (old.notifications != new_cfg.notifications, "notification"),
        ] {
            if changed {
                return Err(format!("reload rejected: `{field}` is not hot-reloadable"));
            }
        }

        let routing = RoutingSnapshot::from_config(&new_cfg);
        let pending = if reload.routing.proxies != routing.proxies {
            match reload.listeners.as_mut() {
                Some(listeners) => Some(
                    listeners
                        .prepare(&routing.proxies)
                        .await
                        .map_err(|e| e.to_string())?,
                ),
                None => None,
            }
        } else {
            None
        };
        let _guard = self.config_gate.write().await;
        let _metrics = self.metrics_gate.write().await;
        let changed_jobs: Vec<_> = new_cfg
            .jobs
            .iter()
            .filter(|job| self.job(&job.name).as_ref() != Some(*job))
            .cloned()
            .collect();
        let added = changed_jobs
            .iter()
            .filter(|job| self.job(&job.name).is_none())
            .count();
        let modified = changed_jobs.len() - added;
        // Apply job changes: upsert changed jobs + schedules, disable removed.
        // (Keep the live-jobs lock across awaits is forbidden — guards are not
        // Send — so: short lock for the diff, awaits, short lock to apply.)
        let now = unix_now();
        let removed: Vec<String> = {
            let jobs = self.live_jobs.read().unwrap_or_else(|e| e.into_inner());
            jobs.keys()
                .filter(|n| !new_cfg.jobs.iter().any(|j| &j.name == *n))
                .cloned()
                .collect()
        };
        for job in &changed_jobs {
            if self.job(&job.name).as_ref() == Some(job) {
                continue;
            }
            self.store.db().execute("UPDATE job_runs SET status = 'CANCELLED', finished_at = ?, message = 'configuration changed before execution' WHERE job_id = ? AND status IN ('QUEUED','RETRYING')", &[now.into(), job.name.clone().into()]).await.map_err(|e| e.to_string())?;
            self.store.sync_job(job).await.map_err(|e| e.to_string())?;
            self.sync_schedule_for(job, now, false).await?;
        }
        for name in &removed {
            self.forget_job_current(name).await?;
        }
        let audit = {
            let mut jobs = self.live_jobs.write().unwrap_or_else(|e| e.into_inner());
            let mut locks = self.job_locks.write().unwrap_or_else(|e| e.into_inner());
            let mut audit = Vec::new();
            for job in &changed_jobs {
                let before = jobs
                    .get(&job.name)
                    .and_then(|old| serde_json::to_string(old).ok());
                let after = serde_json::to_string(job).ok();
                jobs.insert(job.name.clone(), job.clone());
                locks
                    .entry(job.name.clone())
                    .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())));
                audit.push((job.name.clone(), before, after));
            }
            audit
        };
        // Reload changes definitions and schedules only; it never triggers catch-up runs.
        for (name, before, after) in audit {
            let _ = self
                .store
                .db()
                .execute(
                    "INSERT INTO config_history (ts, job_name, before_json, after_json) VALUES (?,?,?,?)",
                    &[now.into(), name.into(), before.into(), after.into()],
                )
                .await;
        }
        if let Some(plan) = pending {
            plan.commit();
        }
        if reload.routing != routing {
            *self.netroute.write().unwrap_or_else(|e| e.into_inner()) =
                netroute::NetRoute::build_optional(
                    &new_cfg.proxies,
                    &new_cfg.proxy_groups,
                    &new_cfg.egresses,
                    &new_cfg.egress_groups,
                    new_cfg.daemon.default_proxy.as_deref(),
                );
            reload.routing = routing;
        }
        let changed = changed_jobs.len() + removed.len();
        let _ = self
            .store
            .insert_event(
                None,
                None,
                "INFO",
                &format!("config reloaded: {added} added, {modified} modified, {} removed ({changed} job(s) applied)", removed.len()),
            )
            .await;
        Ok(changed)
    }

    /// Cancel a running run of `job`. The provider's
    /// cancel token kills the child; the executor records CANCELLED.
    pub async fn stop_job(&self, job_name: &str) -> Result<(), String> {
        let token = self
            .active_runs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(job_name)
            .cloned()
            .ok_or_else(|| format!("job `{job_name}` is not running"))?;
        token.cancel();
        tracing::info!("job `{job_name}`: cancel requested");
        Ok(())
    }

    pub(crate) fn register_run(&self, job: &str, token: tokio_util::sync::CancellationToken) {
        self.active_runs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(job.to_string(), token);
    }

    pub(crate) fn remove_run(&self, job: &str) {
        self.active_runs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(job);
    }

    /// `synora stop <job>` drops a file into <log_dir>/control/stop-<job>;
    /// the tick picks it up and cancels the run.
    async fn process_control_dir(&self) {
        let dir = self.cfg.daemon.log_dir.join("control");
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Some(job) = name.strip_prefix("stop-") else {
                continue;
            };
            if self.stop_job(job).await.is_ok() {
                let _ = std::fs::remove_file(&path);
            }
        }
    }

    pub fn shutdown(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
    }

    pub fn is_shutdown(&self) -> bool {
        self.shutdown.load(Ordering::SeqCst)
    }

    pub fn metrics(&self) -> Arc<Metrics> {
        self.metrics.clone()
    }

    pub fn global_sem(&self) -> Arc<tokio::sync::Semaphore> {
        self.global_sem.clone()
    }

    /// Active-run accounting (per-job concurrency gate).
    pub fn active_inc(&self, job: &str) -> usize {
        let mut m = self.active.lock().unwrap_or_else(|e| e.into_inner());
        let n = m.entry(job.to_string()).or_insert(0);
        *n += 1;
        *n
    }

    pub fn active_dec(&self, job: &str) -> usize {
        let mut m = self.active.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(n) = m.get_mut(job) {
            *n -= 1;
            if *n == 0 {
                m.remove(job);
                return 0;
            }
            return *n;
        }
        0
    }

    /// One-shot run (for `synora run <job>`): dispatch and wait for the run
    /// to reach a terminal state.
    pub async fn run_once(self: Arc<Self>, job_name: &str) -> Result<JobStatus, String> {
        self.sync_config().await?;
        let run_id = self.dispatch(job_name, true).await?;
        // Wait for the configured provider lifetime. An unconditional five
        // minute cap here used to kill otherwise-unlimited one-shot runs when
        // the CLI runtime exited, contradicting the optional job timeout.
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            crate::scheduler::execute_queued(&self).await;
            let run = self
                .store
                .get_run(&run_id)
                .await
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("run `{run_id}` disappeared while waiting"))?;
            match run.status {
                JobStatus::Success
                | JobStatus::SuccessWithWarnings
                | JobStatus::Failed
                | JobStatus::Cancelled
                | JobStatus::Lost
                | JobStatus::Skipped => return Ok(run.status),
                _ => continue,
            }
        }
    }
}

pub fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}
