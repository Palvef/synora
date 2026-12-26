//! Store: all engine↔database interaction. M1 is SQLite-only; the Pg backend
//! (M3) implements the same methods.

use crate::sqlite::{DbError, DbResult, DbValue, Param};
use crate::Db;
use synora_core::job::{JobSpec, JobStatus, RUN_LEASE_SECS};

#[derive(Debug, Clone)]
pub struct ScheduleRow {
    pub schedule_json: String,
    pub timezone: String,
    pub misfire_policy: String,
    pub next_run: Option<i64>,
    pub anchor_at: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct JobRunStats {
    pub job_id: String,
    pub last_start: Option<i64>,
    pub last_end: Option<i64>,
    pub last_success: Option<i64>,
    pub last_finished_status: Option<JobStatus>,
    pub last_worker: Option<String>,
    pub duration_secs: Option<i64>,
    pub memory_bytes: Option<i64>,
    pub cpu_seconds: Option<f64>,
}

#[derive(Debug, Clone)]
pub struct RunRow {
    pub id: String,
    pub job_id: String,
    pub worker_id: Option<String>,
    pub status: JobStatus,
    pub retry_count: u32,
    pub lease_token: Option<String>,
    pub next_retry_at: Option<i64>,
    pub created_at: i64,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
    pub duration_secs: Option<i64>,
    pub exit_code: Option<i32>,
    pub message: Option<String>,
}

pub struct Store {
    db: Db,
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn cell<'a>(row: &'a [(String, DbValue)], name: &str) -> Option<&'a DbValue> {
    row.iter().find(|(n, _)| n == name).map(|(_, v)| v)
}

impl Store {
    pub fn new(db: Db) -> Self {
        Store { db }
    }

    pub fn db(&self) -> &Db {
        &self.db
    }

    // --- jobs / schedules -------------------------------------------------

    /// Insert or update a job definition from config (spec: config is the
    /// source of job definitions; DB mirrors it with runtime state).
    pub async fn sync_job(&self, job: &JobSpec) -> DbResult<()> {
        let provider = match &job.provider {
            synora_core::ProviderConfig::Rsync { .. } => "rsync",
            synora_core::ProviderConfig::TwoStageRsync { .. } => "two-stage-rsync",
            synora_core::ProviderConfig::Script { .. } => "script",
            synora_core::ProviderConfig::Docker { .. } => "docker",
            synora_core::ProviderConfig::Git { .. } => "git",
            synora_core::ProviderConfig::Http { .. } => "http",
        };
        let provider_config =
            serde_json::to_string(&job.provider).map_err(|e| DbError::Sql(e.to_string()))?;
        let success_codes = serde_json::to_string(&job.success_exit_codes)
            .map_err(|e| DbError::Sql(e.to_string()))?;
        let resources =
            serde_json::to_string(&job.resources).map_err(|e| DbError::Sql(e.to_string()))?;
        // The config is authoritative. Zero in this denormalized column means
        // the job did not configure a forced-stop timeout.
        let timeout_secs = job
            .timeout
            .map(|timeout| timeout.whole_seconds().max(1))
            .unwrap_or(0);
        let retry_delay_secs = job.retry_delay.whole_seconds().max(1);
        self.db
            .execute(
                "INSERT INTO jobs (name, enabled, worker, provider, provider_config, upstream,
                                   storage_path, timeout_secs, retry, retry_delay_secs,
                                   retry_backoff, success_exit_codes, fail_on_match,
                                   max_concurrency, on_worker_lost, statistics, resources,
                                   priority, status, updated_at)
                 VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)
                 ON CONFLICT(name) DO UPDATE SET
                   enabled=excluded.enabled, worker=excluded.worker, provider=excluded.provider,
                   provider_config=excluded.provider_config, upstream=excluded.upstream,
                   storage_path=excluded.storage_path, timeout_secs=excluded.timeout_secs,
                   retry=excluded.retry, retry_delay_secs=excluded.retry_delay_secs,
                   retry_backoff=excluded.retry_backoff, success_exit_codes=excluded.success_exit_codes,
                   fail_on_match=excluded.fail_on_match, max_concurrency=excluded.max_concurrency,
                   on_worker_lost=excluded.on_worker_lost, statistics=excluded.statistics,
                   resources=excluded.resources, priority=excluded.priority,
                   updated_at=excluded.updated_at",
                &[
                    job.name.clone().into(),
                    (job.enabled as i64).into(),
                    job.worker.clone().into(),
                    provider.into(),
                    provider_config.into(),
                    job.upstream.clone().into(),
                    job.storage.display().to_string().into(),
                    timeout_secs.into(),
                    (job.retry as i64).into(),
                    retry_delay_secs.into(),
                    job.retry_backoff.into(),
                    success_codes.into(),
                    job.fail_on_match.clone().into(),
                    (job.max_concurrency as i64).into(),
                    match job.on_worker_lost {
                        synora_core::OnWorkerLost::Retry => "retry",
                        synora_core::OnWorkerLost::Fail => "fail",
                    }
                    .into(),
                    match job.statistics {
                        synora_core::StatisticsMode::Provider => "provider",
                        synora_core::StatisticsMode::Filesystem => "filesystem",
                    }
                    .into(),
                    resources.into(),
                    (job.priority as i64).into(),
                    JobStatus::Pending.to_db().into(),
                    unix_now().into(),
                ],
            )
            .await?;
        Ok(())
    }

    /// Upsert the schedule row, keeping the persisted anchor (interval
    /// alignment must survive restarts).
    pub async fn sync_schedule(
        &self,
        job_name: &str,
        schedule_json: &str,
        timezone: &str,
        misfire_policy: &str,
        next_run: Option<i64>,
        anchor: Option<i64>,
    ) -> DbResult<()> {
        self.db
            .execute(
                "INSERT INTO schedules (job_name, schedule_json, timezone, misfire_policy,
                                        next_run, anchor_at, created_at)
                 VALUES (?,?,?,?,?,?,?)
                 ON CONFLICT(job_name) DO UPDATE SET
                   schedule_json=excluded.schedule_json, timezone=excluded.timezone,
                   misfire_policy=excluded.misfire_policy, next_run=excluded.next_run,
                   anchor_at=COALESCE(excluded.anchor_at, schedules.anchor_at)",
                &[
                    job_name.into(),
                    schedule_json.into(),
                    timezone.into(),
                    misfire_policy.into(),
                    next_run.into(),
                    anchor.into(),
                    unix_now().into(),
                ],
            )
            .await?;
        Ok(())
    }

    pub async fn get_schedule(&self, job_name: &str) -> DbResult<Option<ScheduleRow>> {
        let rows = self
            .db
            .query(
                "SELECT schedule_json, timezone, misfire_policy, next_run, anchor_at
                 FROM schedules WHERE job_name = ?",
                &[job_name.into()],
            )
            .await?;
        Ok(rows.first().map(|r| ScheduleRow {
            schedule_json: cell(r, "schedule_json")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            timezone: cell(r, "timezone")
                .and_then(|v| v.as_str())
                .unwrap_or("UTC")
                .to_string(),
            misfire_policy: cell(r, "misfire_policy")
                .and_then(|v| v.as_str())
                .unwrap_or("skip")
                .to_string(),
            next_run: cell(r, "next_run").and_then(|v| v.as_i64()),
            anchor_at: cell(r, "anchor_at").and_then(|v| v.as_i64()),
        }))
    }

    pub async fn all_schedules(&self) -> DbResult<Vec<(String, ScheduleRow)>> {
        let rows = self
            .db
            .query(
                "SELECT job_name, schedule_json, timezone, misfire_policy, next_run, anchor_at
                 FROM schedules",
                &[],
            )
            .await?;
        Ok(rows
            .iter()
            .map(|r| {
                (
                    cell(r, "job_name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                    ScheduleRow {
                        schedule_json: cell(r, "schedule_json")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                        timezone: cell(r, "timezone")
                            .and_then(|v| v.as_str())
                            .unwrap_or("UTC")
                            .to_string(),
                        misfire_policy: cell(r, "misfire_policy")
                            .and_then(|v| v.as_str())
                            .unwrap_or("skip")
                            .to_string(),
                        next_run: cell(r, "next_run").and_then(|v| v.as_i64()),
                        anchor_at: cell(r, "anchor_at").and_then(|v| v.as_i64()),
                    },
                )
            })
            .collect())
    }

    pub async fn set_next_run(
        &self,
        job_name: &str,
        next_run: Option<i64>,
        anchor: Option<i64>,
    ) -> DbResult<()> {
        self.db
            .execute(
                "UPDATE schedules SET next_run = ?, anchor_at = COALESCE(?, anchor_at)
                 WHERE job_name = ?",
                &[next_run.into(), anchor.into(), job_name.into()],
            )
            .await?;
        Ok(())
    }

    pub async fn set_job_status(&self, job_name: &str, status: JobStatus) -> DbResult<()> {
        self.db
            .execute(
                "UPDATE jobs SET status = ? WHERE name = ?",
                &[status.to_db().into(), job_name.into()],
            )
            .await?;
        Ok(())
    }

    // --- workers -------------------------------------------------------------

    /// Register/upsert a worker. The standalone engine registers
    /// itself as worker "local" — job_runs.worker_id has a FK to workers.
    pub async fn upsert_worker(
        &self,
        id: &str,
        hostname: &str,
        address: &str,
        version: &str,
        labels: &[String],
        token_name: &str,
    ) -> DbResult<()> {
        let labels_json = serde_json::to_string(labels).map_err(|e| DbError::Sql(e.to_string()))?;
        self.db
            .execute(
                "INSERT INTO workers (id, hostname, address, version, labels, status,
                                      last_heartbeat, registered_at, token_name)
                 VALUES (?,?,?,?,?, 'ONLINE', ?, ?, ?)
                 ON CONFLICT(id) DO UPDATE SET
                   hostname=excluded.hostname, address=excluded.address,
                   version=excluded.version, labels=excluded.labels,
                   last_heartbeat=excluded.last_heartbeat,
                   token_name = CASE WHEN workers.token_name = '' OR workers.token_name IS NULL
                                      THEN excluded.token_name ELSE workers.token_name END,
                   status = CASE WHEN workers.status IN ('DRAINING','MAINTENANCE')
                                 THEN workers.status ELSE 'ONLINE' END",
                &[
                    id.into(),
                    hostname.into(),
                    address.into(),
                    version.into(),
                    labels_json.into(),
                    unix_now().into(),
                    unix_now().into(),
                    token_name.into(),
                ],
            )
            .await?;
        Ok(())
    }

    // --- workers (M3: manager-side) -----------------------------------------

    pub async fn list_workers(&self) -> DbResult<Vec<Vec<(String, DbValue)>>> {
        self.db
            .query(
                "SELECT id, hostname, address, version, labels, capabilities, status,
                        jobs_running, last_heartbeat, registered_at
                 FROM workers ORDER BY id",
                &[],
            )
            .await
    }

    pub async fn get_worker(&self, id: &str) -> DbResult<Option<Vec<(String, DbValue)>>> {
        let mut rows = self
            .db
            .query(
                "SELECT id, hostname, address, version, labels, capabilities, status,
                        jobs_running, last_heartbeat, registered_at
                 FROM workers WHERE id = ?",
                &[id.into()],
            )
            .await?;
        Ok(rows.pop())
    }

    pub async fn touch_heartbeat(
        &self,
        id: &str,
        jobs_running: u32,
        status: &str,
        active_jobs: &[String],
    ) -> DbResult<()> {
        let _ = status; // heartbeat "idle/running" is informational; worker
                        // lifecycle status (ONLINE/OFFLINE/DRAINING/MAINTENANCE) is managed
                        // by register/reaper/drain only.
        self.db
            .execute(
                "UPDATE workers SET last_heartbeat = ?, jobs_running = ?,
                        status = CASE WHEN status = 'OFFLINE' THEN 'ONLINE'
                                      ELSE status END
                 WHERE id = ?",
                &[unix_now().into(), (jobs_running as i64).into(), id.into()],
            )
            .await?;
        let _ = active_jobs; // Renewal requires a run lease token via renew_run_lease.
        Ok(())
    }

    pub async fn renew_run_lease(&self, id: &str, worker: &str, token: &str) -> DbResult<bool> {
        Ok(self.renew_run_lease_job(id, worker, token).await?.is_some())
    }

    /// The assignment and job name come from the same fenced update.
    pub async fn renew_run_lease_job(
        &self,
        id: &str,
        worker: &str,
        token: &str,
    ) -> DbResult<Option<String>> {
        if token.is_empty() {
            return Ok(None);
        }
        let now = unix_now();
        let rows = self
            .db
            .query(
                "UPDATE job_runs SET lease_expires_at = ?
             WHERE id = ? AND worker_id = ? AND lease_token = ? AND lease_expires_at > ?
               AND status IN ('STARTING','SYNCING','RUNNING','CANCELLING')
             RETURNING job_id",
                &[
                    (now + RUN_LEASE_SECS).into(),
                    id.into(),
                    worker.into(),
                    token.into(),
                    now.into(),
                ],
            )
            .await?;
        Ok(rows
            .first()
            .and_then(|r| cell(r, "job_id")?.as_str())
            .map(str::to_owned))
    }

    pub async fn expire_run(&self, id: &str, now: i64) -> DbResult<bool> {
        let changed = self.db.execute("UPDATE job_runs SET status = 'LOST', finished_at = ?, message = 'lease expired (worker lost)' WHERE id = ? AND lease_expires_at <= ? AND status IN ('STARTING','SYNCING','RUNNING','CANCELLING')", &[now.into(), id.into(), now.into()]).await?;
        if changed > 0 {
            self.set_job_status_for_run(id, JobStatus::Lost).await?;
        }
        Ok(changed > 0)
    }

    pub async fn set_worker_status(&self, id: &str, status: &str) -> DbResult<()> {
        self.db
            .execute(
                "UPDATE workers SET status = ? WHERE id = ?",
                &[status.into(), id.into()],
            )
            .await?;
        Ok(())
    }

    /// An automatic shutdown must be recoverable at the next registration,
    /// while an operator's retirement or maintenance decision remains durable.
    pub async fn begin_worker_shutdown(&self, id: &str) -> DbResult<()> {
        self.db
            .execute(
                "UPDATE workers SET status = CASE WHEN status IN ('DRAINING','MAINTENANCE')
             THEN status ELSE 'STOPPING' END WHERE id = ?",
                &[id.into()],
            )
            .await?;
        Ok(())
    }

    /// Retire a worker without deleting its row. `job_runs.worker_id` keeps
    /// historical foreign-key references to workers, so DELETE fails as soon
    /// as a worker has completed its first run. OFFLINE is also the correct
    /// state for a clean shutdown: a later upsert promotes it to ONLINE.
    pub async fn unregister_worker(&self, id: &str) -> DbResult<()> {
        self.db
            .execute(
                "UPDATE workers SET status = CASE WHEN status IN ('DRAINING','MAINTENANCE')
                 THEN status ELSE 'OFFLINE' END, jobs_running = 0 WHERE id = ?",
                &[id.into()],
            )
            .await?;
        Ok(())
    }

    /// Workers eligible for dispatch: ONLINE, under their concurrency cap.
    pub async fn eligible_workers(&self, max_jobs: u32) -> DbResult<Vec<(String, Vec<String>)>> {
        let rows = self
            .db
            .query(
                "SELECT id, labels FROM workers
                 WHERE status = 'ONLINE' AND jobs_running < ? ORDER BY jobs_running, id",
                &[(max_jobs as i64).into()],
            )
            .await?;
        Ok(rows
            .iter()
            .map(|r| {
                let labels: Vec<String> = cell(r, "labels")
                    .and_then(|v| v.as_str())
                    .and_then(|s| serde_json::from_str(s).ok())
                    .unwrap_or_default();
                (
                    cell(r, "id")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                    labels,
                )
            })
            .collect())
    }

    /// QUEUED runs a specific worker should be offered (assigned to it).
    pub async fn assigned_runs(&self, worker: &str) -> DbResult<Vec<RunRow>> {
        // Offer runs one job at a time: skip jobs that already have an
        // active run, or a queued run behind an active one would be offered
        // forever and block everything after it.
        let sql = "SELECT id, job_id, worker_id, status, lease_token, retry_count, next_retry_at, created_at,
                          started_at, finished_at, duration_secs, exit_code, message
                   FROM job_runs
                   WHERE status = 'QUEUED' AND worker_id = ?
                     AND job_id NOT IN (
                         SELECT job_id FROM job_runs
                         WHERE status IN ('STARTING','SYNCING','RUNNING')
                     )
                   ORDER BY priority DESC, created_at";
        let rows = self.db.query(sql, &[worker.into()]).await?;
        Ok(rows.iter().map(|r| run_row(r)).collect())
    }

    /// The token name that registered this worker (identity binding).
    pub async fn worker_token(&self, id: &str) -> DbResult<Option<String>> {
        let rows = self
            .db
            .query("SELECT token_name FROM workers WHERE id = ?", &[id.into()])
            .await?;
        Ok(rows
            .first()
            .and_then(|r| cell(r, "token_name").and_then(|v| v.as_str()))
            .map(String::from))
    }

    /// QUEUED runs with no worker assigned (queued while no worker was
    /// online, or unassigned by the reaper) — candidates for re-dispatch.
    pub async fn unassigned_runs(&self) -> DbResult<Vec<RunRow>> {
        self.runs_where("status = 'QUEUED' AND worker_id IS NULL", &[])
            .await
    }

    /// Any in-flight run of a job (queued or executing). Used as the
    /// per-job concurrency gate at dispatch time.
    pub async fn inflight_runs_of_job(&self, job: &str) -> DbResult<Vec<RunRow>> {
        self.runs_where(
            "job_id = ? AND status IN ('QUEUED','STARTING','SYNCING','RUNNING','RETRYING','CANCELLING')",
            &[job.into()],
        )
        .await
    }

    pub async fn count_runs_with_status(&self, status: &str) -> DbResult<i64> {
        let rows = self
            .db
            .query(
                "SELECT COUNT(*) AS n FROM job_runs WHERE status = ?",
                &[status.into()],
            )
            .await?;
        Ok(rows
            .first()
            .and_then(|r| cell(r, "n"))
            .and_then(|v| v.as_i64())
            .unwrap_or(0))
    }

    /// QUEUED runs that are actually waiting for a worker. Extra queued rows
    /// left behind a STARTING/SYNCING/RUNNING sibling are not waiting work.
    pub async fn count_waiting_runs(&self) -> DbResult<i64> {
        let rows = self
            .db
            .query(
                "SELECT COUNT(*) AS n FROM job_runs
                 WHERE status = 'QUEUED'
                   AND job_id NOT IN (
                       SELECT job_id FROM (
                           SELECT job_id FROM job_runs
                           WHERE status IN ('STARTING','SYNCING','RUNNING','CANCELLING')
                       )
                   )",
                &[],
            )
            .await?;
        Ok(rows
            .first()
            .and_then(|r| cell(r, "n"))
            .and_then(|v| v.as_i64())
            .unwrap_or(0))
    }

    /// Drop leftover QUEUED/RETRYING/CANCELLING rows once another run of the
    /// same job is already executing. Those leftovers flip `jobs.status` back
    /// to queued and inflate Grafana's queue count.
    pub async fn drop_superseded_runs(&self) -> DbResult<usize> {
        self.db
            .execute(
                "UPDATE job_runs
                 SET status = 'CANCELLED', finished_at = ?, message = 'superseded by an active run'
                 WHERE id IN (
                     SELECT id FROM (
                         SELECT q.id FROM job_runs q
                         WHERE q.status IN ('QUEUED','RETRYING','CANCELLING')
                           AND EXISTS (
                               SELECT 1 FROM job_runs a
                               WHERE a.job_id = q.job_id
                                 AND a.id != q.id
                                 AND a.status IN ('STARTING','SYNCING','RUNNING')
                           )
                     )
                 )",
                &[unix_now().into()],
            )
            .await
    }

    /// Atomically assign an unassigned QUEUED run to a worker. Returns true
    /// when this call did the assignment (a concurrent assign loses the race).
    pub async fn assign_queued_run(&self, id: &str, worker: &str) -> DbResult<bool> {
        let n = self
            .db
            .execute(
                "UPDATE job_runs SET worker_id = ?
                 WHERE id = ? AND status = 'QUEUED' AND worker_id IS NULL",
                &[worker.into(), id.into()],
            )
            .await?;
        Ok(n > 0)
    }

    /// Active runs of a job (SYNCING/RUNNING) — the per-job concurrency
    /// gate for claim.
    pub async fn active_runs_of_job(&self, job: &str) -> DbResult<Vec<RunRow>> {
        self.runs_where(
            "job_id = ? AND status IN ('STARTING','SYNCING','RUNNING')",
            &[job.into()],
        )
        .await
    }

    /// Active (claimed) runs of a worker.
    pub async fn active_runs_of(&self, worker: &str) -> DbResult<Vec<RunRow>> {
        self.runs_where(
            "worker_id = ? AND status IN ('STARTING','SYNCING','RUNNING')",
            &[worker.into()],
        )
        .await
    }

    /// Runs this worker holds that are marked CANCELLING (stop requests).
    pub async fn cancelling_runs_of(&self, worker: &str) -> DbResult<Vec<RunRow>> {
        self.runs_where("worker_id = ? AND status = 'CANCELLING'", &[worker.into()])
            .await
    }

    /// Runs whose lease expired (worker vanished) — the reaper marks LOST.
    pub async fn expired_runs(&self, now: i64) -> DbResult<Vec<RunRow>> {
        self.runs_where("worker_id != 'local' AND status IN ('STARTING','SYNCING','RUNNING','CANCELLING') AND lease_expires_at IS NOT NULL AND lease_expires_at <= ?", &[now.into()]).await
    }

    pub async fn set_run_lost(&self, id: &str) -> DbResult<()> {
        self.db
            .execute(
                "UPDATE job_runs SET status = 'LOST', finished_at = ?, message = 'lease expired (worker lost)'
                 WHERE id = ? AND status IN ('STARTING','SYNCING','RUNNING','CANCELLING')",
                &[unix_now().into(), id.into()],
            )
            .await?;
        self.set_job_status_for_run(id, JobStatus::Lost).await
    }

    /// Worker process restarted: every run it had claimed is gone.
    pub async fn mark_worker_runs_lost(&self, worker_id: &str) -> DbResult<Vec<RunRow>> {
        let runs = self.active_runs_of(worker_id).await?;
        for run in &runs {
            self.set_run_lost(&run.id).await?;
        }
        Ok(runs)
    }

    /// New run row on worker loss (LOST does not burn the retry budget, §29).
    pub async fn create_lost_requeue(
        &self,
        id: &str,
        job_name: &str,
        worker: Option<&str>,
    ) -> DbResult<Option<String>> {
        let new_id = synora_core::RunId::new().to_string();
        let n = self
            .db
            .execute(
                "INSERT INTO job_runs (id, job_id, worker_id, status, lost_count, created_at, config_generation)
                 SELECT ?, job_id, ?, 'QUEUED',
                        COALESCE((SELECT lost_count FROM job_runs WHERE id = ?), 0) + 1,
                        ?, config_generation
                 FROM job_runs WHERE id = ? AND status = 'LOST'
                   AND NOT EXISTS (
                       SELECT 1 FROM (
                           SELECT 1 FROM job_runs jr
                           WHERE jr.job_id = job_runs.job_id
                             AND jr.status IN ('QUEUED','STARTING','SYNCING','RUNNING','RETRYING','CANCELLING')
                       )
                   )",
                &[
                    new_id.clone().into(),
                    worker.map(|w| w.to_string()).into(),
                    id.into(),
                    unix_now().into(),
                    id.into(),
                ],
            )
            .await?;
        let _ = job_name;
        if n == 0 {
            return Ok(None);
        }
        self.set_job_status(job_name, JobStatus::Queued).await?;
        Ok(Some(new_id))
    }

    // --- runs ---------------------------------------------------------------

    pub async fn create_run(
        &self,
        id: &str,
        job_name: &str,
        worker: Option<&str>,
        status: JobStatus,
        priority: i64,
    ) -> DbResult<()> {
        self.db
            .execute(
                "INSERT INTO job_runs (id, job_id, worker_id, status, created_at, priority, config_generation)
                 VALUES (?,?,?,?,?,?,(SELECT config_generation FROM jobs WHERE name = ?))",
                &[
                    id.into(),
                    job_name.into(),
                    worker.map(|w| w.to_string()).into(),
                    status.to_db().into(),
                    unix_now().into(),
                    priority.into(),
                    job_name.into(),
                ],
            )
            .await?;
        if matches!(status, JobStatus::Queued) {
            let active = self.active_runs_of_job(job_name).await?;
            if active.is_empty() {
                self.set_job_status(job_name, status).await?;
            }
        } else {
            self.set_job_status(job_name, status).await?;
        }
        Ok(())
    }

    /// Atomic claim: only a QUEUED run assigned to this worker (or unassigned)
    /// can be claimed. Returns true on success.
    pub async fn claim_run(&self, id: &str, worker: &str) -> DbResult<bool> {
        let n = self
            .db
            .execute(
                "UPDATE job_runs SET status = 'SYNCING', worker_id = ?, started_at = ?,
                        lease_expires_at = ?, lease_token = ?
                 WHERE id = ? AND status = 'QUEUED' AND (worker_id IS NULL OR worker_id = ?)
                   AND job_id NOT IN (
                       SELECT job_id FROM (
                           SELECT job_id FROM job_runs
                           WHERE status IN ('STARTING','SYNCING','RUNNING')
                       )
                   )",
                &[
                    worker.into(),
                    unix_now().into(),
                    (unix_now() + RUN_LEASE_SECS).into(),
                    synora_core::RunId::new().to_string().into(),
                    id.into(),
                    worker.into(),
                ],
            )
            .await;
        let n = match n {
            Ok(n) => n,
            Err(DbError::Conflict) => return Ok(false),
            Err(e) => return Err(e),
        };
        if n > 0 {
            let job = self
                .db
                .query("SELECT job_id FROM job_runs WHERE id = ?", &[id.into()])
                .await?;
            if let Some(name) = job
                .first()
                .and_then(|r| cell(r, "job_id").and_then(|v| v.as_str()))
            {
                self.set_job_status(name, JobStatus::Syncing).await?;
            }
        }
        Ok(n > 0)
    }

    /// Heartbeat promotion: a job the worker is actually executing is
    /// `RUNNING` (Grafana and the TUI both render this as syncing).
    pub async fn mark_jobs_running(&self, worker: &str, jobs: &[String]) -> DbResult<()> {
        for job in jobs {
            let n = self
                .db
                .execute(
                    "UPDATE job_runs SET status = 'RUNNING'
                     WHERE worker_id = ? AND job_id = ?
                       AND status IN ('STARTING','SYNCING')",
                    &[worker.into(), job.as_str().into()],
                )
                .await?;
            // Never overwrite RETRYING/FAILED with RUNNING. A heartbeat can
            // still list a job for one tick after complete_run scheduled a retry.
            if n > 0 {
                self.set_job_status(job, JobStatus::Running).await?;
                continue;
            }
            // Run already RUNNING: still refresh jobs.status. A later
            // create_run/retry can otherwise leave the job row on QUEUED
            // while the worker is still executing.
            let rows = self
                .db
                .query(
                    "SELECT 1 AS n FROM job_runs
                     WHERE worker_id = ? AND job_id = ?
                       AND status IN ('STARTING','SYNCING','RUNNING')
                     LIMIT 1",
                    &[worker.into(), job.as_str().into()],
                )
                .await?;
            if !rows.is_empty() {
                self.set_job_status(job, JobStatus::Running).await?;
            }
        }
        Ok(())
    }

    pub async fn set_run_status(&self, id: &str, status: JobStatus) -> DbResult<()> {
        self.db
            .execute(
                "UPDATE job_runs SET status = ? WHERE id = ?",
                &[status.to_db().into(), id.into()],
            )
            .await?;
        let job = self
            .db
            .query("SELECT job_id FROM job_runs WHERE id = ?", &[id.into()])
            .await?;
        if let Some(name) = job
            .first()
            .and_then(|r| cell(r, "job_id").and_then(|v| v.as_str()))
        {
            self.set_job_status(name, status).await?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn finish_run(
        &self,
        id: &str,
        status: JobStatus,
        exit_code: Option<i32>,
        size_before: Option<i64>,
        size_after: Option<i64>,
        bytes_transferred: Option<i64>,
        message: Option<&str>,
        duration_secs: i64,
    ) -> DbResult<()> {
        self.db
            .execute(
                "UPDATE job_runs SET status = ?, finished_at = ?, duration_secs = ?,
                        exit_code = ?, size_before = ?, size_after = ?,
                        bytes_transferred = ?, message = ?, lease_expires_at = NULL
                 WHERE id = ?",
                &[
                    status.to_db().into(),
                    unix_now().into(),
                    duration_secs.into(),
                    exit_code.map(|v| v as i64).into(),
                    size_before.into(),
                    size_after.into(),
                    bytes_transferred.into(),
                    message.map(|m| m.to_string()).into(),
                    id.into(),
                ],
            )
            .await?;
        self.set_job_status_for_run(id, status).await
    }

    /// Finish a worker-owned run only while it is still active. Completion
    /// requests are retried over HTTP; the status predicate makes those
    /// retries idempotent and prevents a stale worker from overwriting a run
    /// that the manager has already marked LOST or re-queued.
    #[allow(clippy::too_many_arguments)]
    pub async fn finish_active_run(
        &self,
        id: &str,
        expected_retry_count: u32,
        status: JobStatus,
        exit_code: Option<i32>,
        size_before: Option<i64>,
        size_after: Option<i64>,
        bytes_transferred: Option<i64>,
        message: Option<&str>,
        duration_secs: i64,
    ) -> DbResult<bool> {
        self.finish_active_run_fenced(
            id,
            expected_retry_count,
            status,
            exit_code,
            size_before,
            size_after,
            bytes_transferred,
            message,
            duration_secs,
            None,
        )
        .await
    }

    // Keep the completion fields aligned with finish_active_run and its SQL update.
    #[allow(clippy::too_many_arguments)]
    pub async fn finish_active_run_fenced(
        &self,
        id: &str,
        expected_retry_count: u32,
        status: JobStatus,
        exit_code: Option<i32>,
        size_before: Option<i64>,
        size_after: Option<i64>,
        bytes_transferred: Option<i64>,
        message: Option<&str>,
        duration_secs: i64,
        fence: Option<(&str, &str)>,
    ) -> DbResult<bool> {
        let changed = self
            .db
            .execute(
                "UPDATE job_runs SET status = ?, finished_at = ?, duration_secs = ?,
                        exit_code = ?, size_before = ?, size_after = ?,
                        bytes_transferred = ?, message = ?, lease_expires_at = NULL
                 WHERE id = ?
                   AND retry_count = ?
                   AND (? = '' OR (worker_id = ? AND lease_token = ? AND lease_expires_at > ?))
                   AND status IN ('STARTING','SYNCING','RUNNING','CANCELLING')",
                &[
                    status.to_db().into(),
                    unix_now().into(),
                    duration_secs.into(),
                    exit_code.map(|v| v as i64).into(),
                    size_before.into(),
                    size_after.into(),
                    bytes_transferred.into(),
                    message.map(|m| m.to_string()).into(),
                    id.into(),
                    (expected_retry_count as i64).into(),
                    fence.map(|f| f.0).unwrap_or("").into(),
                    fence.map(|f| f.0).unwrap_or("").into(),
                    fence.map(|f| f.1).unwrap_or("").into(),
                    unix_now().into(),
                ],
            )
            .await?;
        if changed == 0 {
            return Ok(false);
        }
        self.set_job_status_for_run(id, status).await?;
        Ok(true)
    }

    async fn set_job_status_for_run(&self, id: &str, _status: JobStatus) -> DbResult<()> {
        // Read the current run status inside the update: a delayed previous
        // attempt cannot overwrite a newer retry/claim's denormalized status.
        self.db.execute("UPDATE jobs SET status = (SELECT status FROM job_runs WHERE id = ?) WHERE name = (SELECT job_id FROM job_runs WHERE id = ?) AND NOT EXISTS (SELECT 1 FROM job_runs r WHERE r.job_id = jobs.name AND r.id != ? AND r.status IN ('STARTING','SYNCING','RUNNING','CANCELLING'))", &[id.into(), id.into(), id.into()]).await?;
        Ok(())
    }

    /// Mark a failed run as RETRYING with the next attempt time.
    pub async fn set_retry(&self, id: &str, next_retry_at: i64, retry_count: u32) -> DbResult<()> {
        self.db
            .execute(
                "UPDATE job_runs SET status = 'RETRYING', next_retry_at = ?, retry_count = ?
                 WHERE id = ?",
                &[next_retry_at.into(), (retry_count as i64).into(), id.into()],
            )
            .await?;
        self.set_job_status_for_run(id, JobStatus::Retrying).await
    }

    /// Retry transition paired with [`finish_active_run`]: only the first
    /// completion of an active attempt may schedule its retry.
    pub async fn set_retry_from_active(
        &self,
        id: &str,
        expected_retry_count: u32,
        next_retry_at: i64,
        retry_count: u32,
    ) -> DbResult<bool> {
        self.set_retry_from_active_fenced(
            id,
            expected_retry_count,
            next_retry_at,
            retry_count,
            None,
        )
        .await
    }

    pub async fn set_retry_from_active_fenced(
        &self,
        id: &str,
        expected_retry_count: u32,
        next_retry_at: i64,
        retry_count: u32,
        fence: Option<(&str, &str)>,
    ) -> DbResult<bool> {
        let changed = self
            .db
            .execute(
                "UPDATE job_runs SET status = 'RETRYING', next_retry_at = ?, retry_count = ?,
                        lease_expires_at = NULL
                 WHERE id = ?
                   AND retry_count = ?
                   AND (? = '' OR (worker_id = ? AND lease_token = ? AND lease_expires_at > ?))
                   AND status IN ('STARTING','SYNCING','RUNNING','CANCELLING')",
                &[
                    next_retry_at.into(),
                    (retry_count as i64).into(),
                    id.into(),
                    (expected_retry_count as i64).into(),
                    fence.map(|f| f.0).unwrap_or("").into(),
                    fence.map(|f| f.0).unwrap_or("").into(),
                    fence.map(|f| f.1).unwrap_or("").into(),
                    unix_now().into(),
                ],
            )
            .await?;
        if changed == 0 {
            return Ok(false);
        }
        self.set_job_status_for_run(id, JobStatus::Retrying).await?;
        Ok(true)
    }

    /// Retries whose wait elapsed: back to the queue.
    pub async fn due_retries(&self, now: i64) -> DbResult<Vec<RunRow>> {
        self.runs_where(
            "status = 'RETRYING' AND next_retry_at IS NOT NULL AND next_retry_at <= ?",
            &[now.into()],
        )
        .await
    }

    /// QUEUED runs for a worker to pick up (standalone: worker = "local").
    pub async fn queued_runs(&self, worker: &str) -> DbResult<Vec<RunRow>> {
        self.runs_where(
            "status = 'QUEUED' AND (worker_id IS NULL OR worker_id = ?)",
            &[worker.into()],
        )
        .await
    }

    async fn runs_where(&self, cond: &str, params: &[Param]) -> DbResult<Vec<RunRow>> {
        let sql = format!(
            "SELECT id, job_id, worker_id, status, lease_token, retry_count, next_retry_at, created_at,
                    started_at, finished_at, duration_secs, exit_code, message
             FROM job_runs WHERE {cond} ORDER BY priority DESC, created_at"
        );
        let rows = self.db.query(&sql, params).await?;
        Ok(rows.iter().map(|r| run_row(r)).collect())
    }

    /// Dispatch policy must survive expiration of a job's last run. Prefer
    /// the same ordering as history, then fall back to the stored job state.
    pub async fn dispatch_status(&self, job_name: &str) -> DbResult<Option<JobStatus>> {
        let rows = self
            .db
            .query(
                "SELECT COALESCE(
                (SELECT status FROM job_runs WHERE job_id = jobs.name
                 ORDER BY created_at DESC, id DESC LIMIT 1),
                jobs.status) AS status FROM jobs WHERE name = ?",
                &[job_name.into()],
            )
            .await?;
        Ok(rows
            .first()
            .and_then(|row| cell(row, "status"))
            .and_then(DbValue::as_str)
            .map(JobStatus::from_db))
    }

    /// Run history for one job, newest first (by creation time only —
    /// priority must not reorder history).
    pub async fn run_history(&self, job_name: &str, limit: u32) -> DbResult<Vec<RunRow>> {
        self.run_history_before(job_name, limit, None).await
    }

    /// Seek on idx_runs_job so inserts and expiry do not shift later pages.
    pub async fn run_history_before(
        &self,
        job_name: &str,
        limit: u32,
        before: Option<(i64, &str)>,
    ) -> DbResult<Vec<RunRow>> {
        let mut sql = String::from(
            "SELECT id, job_id, worker_id, status, lease_token, retry_count,
            next_retry_at, created_at, started_at, finished_at, duration_secs, exit_code, message
            FROM job_runs WHERE job_id = ?",
        );
        let mut params = vec![job_name.into()];
        if let Some((ts, id)) = before {
            sql.push_str(" AND (created_at, id) < (?, ?)");
            params.extend([Param::Int(ts), id.into()]);
        }
        sql.push_str(" ORDER BY created_at DESC, id DESC LIMIT ?");
        params.push(i64::from(limit).into());
        let rows = self.db.query(&sql, &params).await?;
        Ok(rows.iter().map(|r| run_row(r)).collect())
    }

    /// Latest runs for all jobs in one query (also used by the operator API).
    pub async fn latest_runs(&self) -> DbResult<Vec<RunRow>> {
        let rows = self.db.query("SELECT runs.* FROM jobs JOIN job_runs runs ON runs.id = (SELECT id FROM job_runs WHERE job_id = jobs.name ORDER BY created_at DESC, id DESC LIMIT 1)", &[]).await?;
        Ok(rows.iter().map(|r| run_row(r)).collect())
    }

    /// Worker slot usage follows owned active assignments, never a stale client count.
    pub async fn reconcile_worker_run_counts(
        &self,
        worker: Option<&str>,
    ) -> DbResult<Vec<(String, String, i64)>> {
        let scope = if worker.is_some() {
            " WHERE id = ?"
        } else {
            ""
        };
        let mut params: Vec<Param> = vec![unix_now().into()];
        if let Some(worker) = worker {
            params.push(worker.into());
        }
        self.db.execute(&format!("UPDATE workers SET jobs_running = (SELECT COUNT(*) FROM job_runs WHERE worker_id = workers.id AND status IN ('STARTING','SYNCING','RUNNING','CANCELLING') AND (lease_expires_at > ? OR worker_id = 'local')){scope}"), &params).await?;
        let params: Vec<Param> = worker.into_iter().map(Into::into).collect();
        let rows = self
            .db
            .query(
                &format!("SELECT id, status, jobs_running FROM workers{scope}"),
                &params,
            )
            .await?;
        Ok(rows
            .iter()
            .filter_map(|row| {
                Some((
                    cell(row, "id")?.as_str()?.to_owned(),
                    cell(row, "status")?.as_str()?.to_owned(),
                    cell(row, "jobs_running")?.as_i64()?,
                ))
            })
            .collect())
    }

    pub async fn get_run(&self, id: &str) -> DbResult<Option<RunRow>> {
        let mut rows = self.runs_where("id = ?", &[id.into()]).await?;
        Ok(rows.pop())
    }

    /// Mark a job's active runs CANCELLING (operator stop) — the worker picks
    /// the id up in its next heartbeat and cancels locally.
    pub async fn set_cancelling_by_job(&self, job_name: &str) -> DbResult<usize> {
        self.db
            .execute(
                "UPDATE job_runs SET status = 'CANCELLING'
                 WHERE job_id = ? AND status IN ('STARTING','SYNCING','RUNNING')",
                &[job_name.into()],
            )
            .await
    }

    // --- repositories / events / logs ---------------------------------------

    pub async fn set_repository_size(&self, path: &str, size: i64) -> DbResult<()> {
        self.db
            .execute(
                "INSERT INTO repositories (path, size_bytes, last_measured_at) VALUES (?,?,?)
                 ON CONFLICT(path) DO UPDATE SET size_bytes=excluded.size_bytes,
                   last_measured_at=excluded.last_measured_at",
                &[path.into(), size.into(), unix_now().into()],
            )
            .await?;
        Ok(())
    }

    pub async fn list_repository_sizes(&self) -> DbResult<Vec<(String, i64)>> {
        let rows = self
            .db
            .query("SELECT path, size_bytes FROM repositories", &[])
            .await?;
        Ok(rows
            .iter()
            .filter_map(|r| {
                let path = cell(r, "path").and_then(|v| v.as_str()).map(String::from)?;
                let size = cell(r, "size_bytes").and_then(|v| v.as_i64())?;
                Some((path, size))
            })
            .collect())
    }

    /// Latest non-null `size_after` per job (any successful/failed run that
    /// reported a size). Used to backfill Grafana when repositories.path
    /// does not match the live job storage field.
    pub async fn latest_run_sizes(&self) -> DbResult<Vec<(String, i64)>> {
        let rows = self
            .db
            .query(
                "SELECT j.name AS job_id,
                    (SELECT size_after FROM job_runs
                     WHERE job_id = j.name AND size_after IS NOT NULL
                     ORDER BY COALESCE(finished_at, created_at) DESC, created_at DESC, id DESC
                     LIMIT 1) AS size_after
                 FROM jobs j",
                &[],
            )
            .await?;
        Ok(rows
            .iter()
            .filter_map(|r| {
                let job = cell(r, "job_id")
                    .and_then(|v| v.as_str())
                    .map(String::from)?;
                let size = cell(r, "size_after").and_then(|v| v.as_i64())?;
                Some((job, size))
            })
            .collect())
    }

    pub async fn repository_size(&self, path: &str) -> DbResult<Option<i64>> {
        let rows = self
            .db
            .query(
                "SELECT size_bytes FROM repositories WHERE path = ?",
                &[path.into()],
            )
            .await?;
        Ok(rows
            .first()
            .and_then(|r| cell(r, "size_bytes").and_then(|v| v.as_i64())))
    }

    pub async fn insert_event(
        &self,
        job_id: Option<&str>,
        run_id: Option<&str>,
        level: &str,
        message: &str,
    ) -> DbResult<()> {
        self.db
            .execute(
                "INSERT INTO events (id, ts, job_id, run_id, level, message) VALUES (?,?,?,?,?,?)",
                &[
                    synora_core::RunId::new().to_string().into(),
                    unix_now().into(),
                    job_id.map(|s| s.to_string()).into(),
                    run_id.map(|s| s.to_string()).into(),
                    level.into(),
                    message.into(),
                ],
            )
            .await?;
        Ok(())
    }

    pub async fn insert_log(&self, run_id: &str, job_name: &str, log_path: &str) -> DbResult<()> {
        self.insert_log_with(run_id, job_name, log_path, "").await
    }

    /// Insert a log row with content (remote workers report their log text).
    pub async fn insert_log_with(
        &self,
        run_id: &str,
        job_name: &str,
        log_path: &str,
        content: &str,
    ) -> DbResult<()> {
        self.db
            .execute(
                "INSERT INTO job_logs (run_id, job_id, log_path, created_at, content)
                 VALUES (?,?,?,?,?)
                 ON CONFLICT(run_id) DO UPDATE SET content = excluded.content",
                &[
                    run_id.into(),
                    job_name.into(),
                    log_path.into(),
                    unix_now().into(),
                    content.into(),
                ],
            )
            .await?;
        Ok(())
    }

    pub async fn insert_log_fenced(
        &self,
        run_id: &str,
        worker: &str,
        token: &str,
        job: &str,
        content: &str,
    ) -> DbResult<()> {
        let now = unix_now();
        self.db
            .execute(
                "INSERT INTO job_logs (run_id,job_id,log_path,created_at,content)
             SELECT id,job_id,'',?,? FROM job_runs
             WHERE id = ? AND worker_id = ? AND lease_token = ? AND lease_expires_at > ?
               AND job_id = ? AND status IN ('STARTING','SYNCING','RUNNING','CANCELLING')
             ON CONFLICT(run_id) DO UPDATE SET content = excluded.content
             WHERE job_logs.content IS DISTINCT FROM excluded.content AND EXISTS (
                 SELECT 1 FROM job_runs WHERE id = ? AND worker_id = ? AND lease_token = ?
                 AND lease_expires_at > ? AND job_id = ?
                 AND status IN ('STARTING','SYNCING','RUNNING','CANCELLING'))",
                &[
                    now.into(),
                    content.into(),
                    run_id.into(),
                    worker.into(),
                    token.into(),
                    now.into(),
                    job.into(),
                    run_id.into(),
                    worker.into(),
                    token.into(),
                    now.into(),
                    job.into(),
                ],
            )
            .await?;
        Ok(())
    }

    /// Latest stored log content for a job (remote-worker runs).
    pub async fn latest_log_content(&self, job_name: &str) -> DbResult<Option<String>> {
        let rows = self
            .db
            .query(
                "SELECT content FROM job_logs WHERE job_id = ?
                 ORDER BY created_at DESC, run_id DESC LIMIT 1",
                &[job_name.into()],
            )
            .await?;
        Ok(rows
            .first()
            .and_then(|r| cell(r, "content").and_then(|v| v.as_str()))
            .map(String::from))
    }

    /// Latest finished run per job: timestamps + last resource sample.
    pub async fn latest_run_stats(&self) -> DbResult<Vec<JobRunStats>> {
        // Each subquery seeks to a single index entry. The latest start may
        // already belong to the next run while the resource values do not.
        let rows = self.db.query(
            "SELECT j.name AS job_id, f.finished_at, f.duration_secs, f.status,
                    f.memory_bytes, f.cpu_seconds,
                    (SELECT finished_at FROM job_runs WHERE job_id = j.name
                     AND status IN ('SUCCESS','SUCCESS_WITH_WARNINGS') AND finished_at IS NOT NULL
                     ORDER BY finished_at DESC LIMIT 1) AS last_success,
                    (SELECT started_at FROM job_runs WHERE job_id = j.name AND started_at IS NOT NULL
                     ORDER BY started_at DESC LIMIT 1) AS last_start,
                    (SELECT worker_id FROM job_runs WHERE job_id = j.name AND worker_id IS NOT NULL
                     ORDER BY created_at DESC, id DESC LIMIT 1) AS last_worker
             FROM jobs j LEFT JOIN job_runs f ON f.id = (
                 SELECT id FROM job_runs WHERE job_id = j.name AND finished_at IS NOT NULL
                 ORDER BY finished_at DESC, created_at DESC, id DESC LIMIT 1
             )",
            &[],
        ).await?;
        Ok(rows
            .iter()
            .filter_map(|r| {
                let last_start = cell(r, "last_start")?.as_i64();
                let last_end = cell(r, "finished_at")?.as_i64();
                let last_worker = cell(r, "last_worker")?.as_str().map(str::to_owned);
                if last_start.is_none() && last_end.is_none() && last_worker.is_none() {
                    return None;
                }
                Some(JobRunStats {
                    job_id: cell(r, "job_id")?.as_str()?.to_owned(),
                    last_start,
                    last_end,
                    last_worker,
                    last_success: cell(r, "last_success")?.as_i64(),
                    last_finished_status: cell(r, "status")?.as_str().map(JobStatus::from_db),
                    duration_secs: cell(r, "duration_secs")?.as_i64(),
                    memory_bytes: cell(r, "memory_bytes")?.as_i64(),
                    cpu_seconds: match cell(r, "cpu_seconds")? {
                        DbValue::Int(i) => Some(*i as f64),
                        DbValue::Text(s) => s.parse().ok(),
                        DbValue::Null => None,
                    },
                })
            })
            .collect())
    }

    pub async fn set_run_resources(
        &self,
        id: &str,
        memory_bytes: Option<u64>,
        cpu_seconds: Option<f64>,
    ) -> DbResult<()> {
        self.db
            .execute(
                "UPDATE job_runs SET memory_bytes = COALESCE(?, memory_bytes),
                        cpu_seconds = COALESCE(?, cpu_seconds) WHERE id = ?",
                &[
                    memory_bytes.map(|v| v as i64).into(),
                    cpu_seconds.into(),
                    id.into(),
                ],
            )
            .await?;
        Ok(())
    }

    pub async fn last_run_worker(&self, job: &str) -> DbResult<Option<String>> {
        let rows = self
            .db
            .query(
                "SELECT worker_id FROM job_runs
                 WHERE job_id = ? AND worker_id IS NOT NULL
                 ORDER BY created_at DESC LIMIT 1",
                &[job.into()],
            )
            .await?;
        Ok(rows
            .first()
            .and_then(|r| cell(r, "worker_id").and_then(|v| v.as_str()))
            .map(String::from))
    }

    /// Delete a job and every row that references it. Config is the source
    /// of truth; a removed job must not leave runs/logs/events/schedules.
    pub async fn purge_job(&self, name: &str) -> DbResult<()> {
        let storage_rows = self
            .db
            .query(
                "SELECT storage_path FROM jobs WHERE name = ?",
                &[name.into()],
            )
            .await?;
        let storage_path = storage_rows
            .first()
            .and_then(|r| cell(r, "storage_path").and_then(|v| v.as_str()))
            .map(str::to_string);
        self.db
            .execute("DELETE FROM job_logs WHERE job_id = ?", &[name.into()])
            .await?;
        self.db
            .execute("DELETE FROM events WHERE job_id = ?", &[name.into()])
            .await?;
        self.db
            .execute(
                "DELETE FROM config_history WHERE job_name = ?",
                &[name.into()],
            )
            .await?;
        self.db
            .execute("DELETE FROM job_runs WHERE job_id = ?", &[name.into()])
            .await?;
        self.db
            .execute("DELETE FROM schedules WHERE job_name = ?", &[name.into()])
            .await?;
        self.db
            .execute("DELETE FROM jobs WHERE name = ?", &[name.into()])
            .await?;
        if let Some(path) = storage_path {
            let others = self
                .db
                .query(
                    "SELECT name FROM jobs WHERE storage_path = ? LIMIT 1",
                    &[path.clone().into()],
                )
                .await?;
            if others.is_empty() {
                let _ = self
                    .db
                    .execute("DELETE FROM repositories WHERE path = ?", &[path.into()])
                    .await;
            }
        }
        Ok(())
    }

    /// Keep `jobs.status` aligned with executing runs. Leftover QUEUED rows
    /// used to win because they were newer than the live RUNNING row.
    pub async fn reconcile_stale_job_status(&self) -> DbResult<usize> {
        self.db
            .execute(
                "UPDATE jobs SET status = projected.new_status
                 FROM (SELECT jobs.name, jobs.status AS old_status, COALESCE(
                     (SELECT 'RUNNING' FROM job_runs jr
                       WHERE jr.job_id = jobs.name AND jr.status = 'RUNNING' LIMIT 1),
                     (SELECT 'SYNCING' FROM job_runs jr
                       WHERE jr.job_id = jobs.name AND jr.status IN ('STARTING','SYNCING') LIMIT 1),
                     (SELECT 'CANCELLING' FROM job_runs jr
                       WHERE jr.job_id = jobs.name AND jr.status = 'CANCELLING' LIMIT 1),
                     (SELECT 'QUEUED' FROM job_runs jr
                       WHERE jr.job_id = jobs.name AND jr.status = 'QUEUED' LIMIT 1),
                     (SELECT 'RETRYING' FROM job_runs jr
                       WHERE jr.job_id = jobs.name AND jr.status = 'RETRYING' LIMIT 1),
                     (SELECT jr.status FROM job_runs jr
                       WHERE jr.job_id = jobs.name
                       ORDER BY COALESCE(jr.finished_at, jr.created_at) DESC, jr.created_at DESC, jr.id DESC
                       LIMIT 1),
                     status
                 ) AS new_status FROM jobs) AS projected
                 WHERE jobs.name = projected.name AND jobs.status = projected.old_status
                   AND jobs.status <> projected.new_status",
                &[],
            )
            .await
    }

    /// Jobs with their denormalized status, for CLI/TUI listing.
    pub async fn job_status_list(&self) -> DbResult<Vec<(String, JobStatus)>> {
        let rows = self
            .db
            .query("SELECT name, status FROM jobs ORDER BY name", &[])
            .await?;
        Ok(rows
            .iter()
            .map(|r| {
                (
                    cell(r, "name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                    JobStatus::from_db(
                        cell(r, "status")
                            .and_then(|v| v.as_str())
                            .unwrap_or("PENDING"),
                    ),
                )
            })
            .collect())
    }
}

/// JobStatus ↔ DB string helpers.
pub trait JobStatusDb {
    fn to_db(&self) -> &'static str;
    fn from_db(s: &str) -> JobStatus;
}

impl JobStatusDb for JobStatus {
    fn to_db(&self) -> &'static str {
        match self {
            JobStatus::Pending => "PENDING",
            JobStatus::Scheduled => "SCHEDULED",
            JobStatus::Queued => "QUEUED",
            JobStatus::Syncing => "SYNCING",
            JobStatus::Running => "RUNNING",
            JobStatus::Success => "SUCCESS",
            JobStatus::SuccessWithWarnings => "SUCCESS_WITH_WARNINGS",
            JobStatus::Failed => "FAILED",
            JobStatus::Retrying => "RETRYING",
            JobStatus::Cancelling => "CANCELLING",
            JobStatus::Cancelled => "CANCELLED",
            JobStatus::Lost => "LOST",
            JobStatus::Skipped => "SKIPPED",
        }
    }

    fn from_db(s: &str) -> JobStatus {
        match s {
            "PENDING" => JobStatus::Pending,
            "SCHEDULED" => JobStatus::Scheduled,
            "QUEUED" => JobStatus::Queued,
            "STARTING" | "SYNCING" => JobStatus::Syncing,
            "RUNNING" => JobStatus::Running,
            "SUCCESS" => JobStatus::Success,
            "SUCCESS_WITH_WARNINGS" => JobStatus::SuccessWithWarnings,
            "FAILED" => JobStatus::Failed,
            "RETRYING" => JobStatus::Retrying,
            "CANCELLING" => JobStatus::Cancelling,
            "CANCELLED" => JobStatus::Cancelled,
            "LOST" => JobStatus::Lost,
            "SKIPPED" => JobStatus::Skipped,
            _ => JobStatus::Pending,
        }
    }
}

/// Row → RunRow mapping shared by the run queries.
fn run_row(r: &[(String, DbValue)]) -> RunRow {
    RunRow {
        id: cell(r, "id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        job_id: cell(r, "job_id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        worker_id: cell(r, "worker_id")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string()),
        status: JobStatus::from_db(
            cell(r, "status")
                .and_then(|v| v.as_str())
                .unwrap_or("PENDING"),
        ),
        lease_token: cell(r, "lease_token")
            .and_then(|v| v.as_str())
            .map(str::to_owned),
        retry_count: cell(r, "retry_count").and_then(|v| v.as_i64()).unwrap_or(0) as u32,
        next_retry_at: cell(r, "next_retry_at").and_then(|v| v.as_i64()),
        created_at: cell(r, "created_at").and_then(|v| v.as_i64()).unwrap_or(0),
        started_at: cell(r, "started_at").and_then(|v| v.as_i64()),
        finished_at: cell(r, "finished_at").and_then(|v| v.as_i64()),
        duration_secs: cell(r, "duration_secs").and_then(|v| v.as_i64()),
        exit_code: cell(r, "exit_code")
            .and_then(|v| v.as_i64())
            .map(|v| v as i32),
        message: cell(r, "message")
            .and_then(|v| v.as_str())
            .map(String::from),
    }
}
