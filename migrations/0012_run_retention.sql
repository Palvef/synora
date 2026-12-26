-- Serve the oldest terminal rows without sorting the entire run history.
CREATE INDEX idx_runs_retention
    ON job_runs(COALESCE(finished_at, lease_expires_at, started_at, created_at), id)
    WHERE status IN ('SUCCESS','SUCCESS_WITH_WARNINGS','FAILED','CANCELLED','LOST','SKIPPED');
CREATE INDEX idx_events_run ON events(run_id);
