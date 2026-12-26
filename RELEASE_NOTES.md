# Synora 0.2.8

## Run history

Completed runs now expire after 180 days by default. For indefinite history, set `run_retention_days = 0` in `[daemon]` **before upgrading**. Back up the database before shortening retention. Restart the manager or standalone daemon to apply a change.

- Check for expired records on startup and hourly. Each transaction removes at most 64 completed runs, their database log copies and their run events. Disk logs and snapshots keep their existing policies.
- Preserve in-flight work, queued jobs and pending retries. Keep worker-loss holds and dependency outcomes after the last run expires.
- In `synora tui`, press Enter on a job. Use ← and → for newer and older runs, `/` to jump to a UTC date (`YYYY-MM-DD`) and Home to return to the newest runs.
- The job history API still returns 20 records by default. Use `limit` (1–100), `before` and `before_id` to request older pages.

## Build and deployment

- Upgrade the manager before the console to enable history paging. The worker protocol is unchanged.
- Build images and release artifacts using versioned GitHub Actions with Node.js 24.
