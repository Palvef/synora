-- Status and log reads seek to the newest matching row for each job.
-- Match the tie-break used by the job list and run history, including when
-- several retries are created in a single second.
DROP INDEX IF EXISTS idx_runs_job;
CREATE INDEX idx_runs_job ON job_runs(job_id, created_at DESC, id DESC);
CREATE INDEX idx_runs_job_state ON job_runs(job_id, status);
CREATE INDEX idx_runs_job_latest ON job_runs(job_id, COALESCE(finished_at, created_at) DESC, created_at DESC, id DESC);
CREATE INDEX idx_runs_job_finished ON job_runs(job_id, finished_at DESC, created_at DESC, id DESC)
WHERE finished_at IS NOT NULL;
CREATE INDEX idx_runs_job_success ON job_runs(job_id, finished_at DESC)
WHERE status IN ('SUCCESS', 'SUCCESS_WITH_WARNINGS') AND finished_at IS NOT NULL;
CREATE INDEX idx_runs_job_start ON job_runs(job_id, started_at DESC)
WHERE started_at IS NOT NULL;
CREATE INDEX idx_runs_job_size ON job_runs(job_id, COALESCE(finished_at, created_at) DESC, created_at DESC, id DESC)
WHERE size_after IS NOT NULL;
CREATE INDEX idx_logs_job_latest ON job_logs(job_id, created_at DESC, run_id DESC);
