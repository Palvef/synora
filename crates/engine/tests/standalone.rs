//! Standalone engine end-to-end: script jobs through the full loop
//! (dispatch → execute → size → retry → metrics) against a temp dir.

use config::{CliOverrides, ConfigLoader};
use engine::Engine;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

static DIR_SEQ: AtomicU64 = AtomicU64::new(0);

fn temp_dir(tag: &str) -> PathBuf {
    let n = DIR_SEQ.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!(
        "synora-engine-test-{}-{tag}-{n}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn write(dir: &Path, rel: &str, content: &str) {
    let p = dir.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, content).unwrap();
}

async fn engine_for(dir: &Path) -> Arc<Engine> {
    let cfg = ConfigLoader::load(&dir.join("synora.toml"), &CliOverrides::default()).unwrap();
    Engine::new(
        cfg,
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../migrations"),
        true,
    )
    .await
    .unwrap()
}

fn config_text(dir: &Path) -> String {
    format!(
        r#"
include = ["jobs/*.toml"]

[daemon]
log_dir = "{dir}/logs"

[daemon.db]
kind = "sqlite"
path = "{dir}/data/synora.db"

[api]
listen = "127.0.0.1:0"
"#,
        dir = dir.display()
    )
}

/// Drive ticks until the run reaches a terminal state (bounded).
async fn wait_terminal(
    engine: &Arc<Engine>,
    run_id: &str,
    timeout_secs: u64,
) -> synora_core::job::JobStatus {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(timeout_secs);
    loop {
        engine.tick().await;
        if let Some(run) = engine.store.get_run(run_id).await.unwrap() {
            if matches!(
                run.status,
                synora_core::JobStatus::Success
                    | synora_core::JobStatus::SuccessWithWarnings
                    | synora_core::JobStatus::Failed
                    | synora_core::JobStatus::Cancelled
                    | synora_core::JobStatus::Lost
            ) {
                return run.status;
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "run {run_id} never reached a terminal state"
        );
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
}

#[tokio::test]
async fn finished_runs_release_resource_samplers_without_cancelling_the_caller() {
    let dir = temp_dir("sampler");
    write(&dir, "synora.toml", &config_text(&dir));
    write(
        &dir,
        "jobs/sample.toml",
        &format!(
            r#"[[jobs]]
name = "script"
schedule = "manual"
provider = "script"
command = "true"
storage = "{}/repo/script"

[[jobs]]
name = "http"
schedule = "manual"
provider = "http"
parser = "nginx"
upstream = "invalid-url"
storage = "{}/repo/http"
"#,
            dir.display(),
            dir.display()
        ),
    );
    let engine = engine_for(&dir).await;
    for name in ["script", "http"] {
        let usage = provider::UsageSink::default();
        let cancel = tokio_util::sync::CancellationToken::new();
        let outcome = engine::executor::run_once(
            &engine.job(name).unwrap(),
            name,
            "test",
            cancel.clone(),
            &dir.join("logs"),
            None,
            None,
            None,
            Some(usage.clone()),
            None,
            None,
        )
        .await;
        assert_eq!(outcome.result.is_ok(), name == "script");
        assert!(!cancel.is_cancelled());
        tokio::task::yield_now().await;
        assert_eq!(
            Arc::strong_count(&usage),
            1,
            "{name} sampler is still alive"
        );
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn startup_script_job_runs_success_and_records_size() {
    let dir = temp_dir("smoke");
    let repo = dir.join("repo/smoke");
    write(
        &dir,
        "jobs/smoke.toml",
        &format!(
            r#"[[jobs]]
name = "smoke"
schedule = "startup"
provider = "script"
command = "mkdir -p sub && echo data > sub/f.txt && echo SYNORA_SIZE=999 && echo stderr-marker >&2"
storage = "{}"
"#,
            repo.display()
        ),
    );
    write(&dir, "synora.toml", &config_text(&dir));
    let engine = engine_for(&dir).await;
    engine.sync_config().await.unwrap();
    let run_id = engine.dispatch("smoke", true).await.unwrap();
    let status = wait_terminal(&engine, &run_id, 15).await;
    assert_eq!(status, synora_core::JobStatus::Success);
    // SYNORA_SIZE= recorded into repositories + metrics.
    let size = engine
        .store
        .repository_size(&repo.display().to_string())
        .await
        .unwrap();
    assert_eq!(size, Some(999));
    assert!(repo.join("sub/f.txt").exists());
    let metrics = engine.metrics().render();
    assert!(
        metrics.contains("synora_job_status{job=\"smoke\",worker=\"local\"} 5"),
        "{metrics}"
    );
    assert!(
        metrics.contains("synora_repository_size_bytes{job=\"smoke\"} 999"),
        "{metrics}"
    );
    // Log file exists with the run header.
    let log = dir.join("logs/smoke/current.log");
    assert!(log.exists());
    let content = std::fs::read_to_string(&log).unwrap();
    assert!(content.contains("started (script provider)"), "{content}");
    assert!(content.contains("succeeded"), "{content}");
    assert_eq!(content.matches("SYNORA_SIZE=999").count(), 1, "{content}");
    assert_eq!(content.matches("stderr-marker").count(), 1, "{content}");
}

#[tokio::test]
async fn named_storage_mountpoint_is_applied_once() {
    let dir = temp_dir("named-storage-once");
    let mountpoint = dir.join("mirror-root");
    write(
        &dir,
        "jobs/named.toml",
        r#"[[jobs]]
name = "named"
schedule = "startup"
provider = "script"
command = "printf correct > payload"
storage = "repo"
storage_name = "mirror"
"#,
    );
    write(
        &dir,
        "synora.toml",
        &format!(
            r#"
include = ["jobs/*.toml"]

[daemon]
log_dir = "{dir}/logs"

[daemon.db]
kind = "sqlite"
path = "{dir}/data/synora.db"

[api]
listen = "127.0.0.1:0"

[storage.mirror]
kind = "dir"
mountpoint = "{mountpoint}"
"#,
            dir = dir.display(),
            mountpoint = mountpoint.display(),
        ),
    );
    let engine = engine_for(&dir).await;
    engine.sync_config().await.unwrap();
    let run_id = engine.dispatch("named", true).await.unwrap();
    let status = wait_terminal(&engine, &run_id, 15).await;
    assert_eq!(status, synora_core::JobStatus::Success);
    assert_eq!(
        std::fs::read_to_string(mountpoint.join("repo/payload")).unwrap(),
        "correct"
    );
    assert!(
        !mountpoint
            .join(mountpoint.strip_prefix("/").unwrap())
            .exists(),
        "the storage mountpoint was prepended twice"
    );
}

#[tokio::test]
async fn unregister_worker_retains_row_and_reregister_resumes_online() {
    let dir = temp_dir("worker-unregister");
    write(
        &dir,
        "jobs/dummy.toml",
        &format!(
            r#"[[jobs]]
name = "dummy"
enabled = false
schedule = "manual"
provider = "script"
command = "true"
storage = "{}"
"#,
            dir.join("dummy").display()
        ),
    );
    write(&dir, "synora.toml", &config_text(&dir));
    let engine = engine_for(&dir).await;
    engine
        .store
        .upsert_worker(
            "remote",
            "remote-host",
            "",
            "0.1.8",
            &["zfs".to_string()],
            "remote",
        )
        .await
        .unwrap();
    engine.store.begin_worker_shutdown("remote").await.unwrap();
    engine.store.unregister_worker("remote").await.unwrap();

    let row = engine.store.get_worker("remote").await.unwrap().unwrap();
    let status = row
        .iter()
        .find(|(name, _)| name == "status")
        .and_then(|(_, value)| value.as_str());
    assert_eq!(status, Some("OFFLINE"));

    engine
        .store
        .upsert_worker(
            "remote",
            "remote-host",
            "",
            "0.1.9",
            &["zfs".to_string()],
            "remote",
        )
        .await
        .unwrap();
    let row = engine.store.get_worker("remote").await.unwrap().unwrap();
    let status = row
        .iter()
        .find(|(name, _)| name == "status")
        .and_then(|(_, value)| value.as_str());
    assert_eq!(status, Some("ONLINE"));
}

#[tokio::test]
async fn failing_script_retries_then_fails() {
    let dir = temp_dir("retry");
    write(
        &dir,
        "jobs/flaky.toml",
        r#"[[jobs]]
name = "flaky"
schedule = "startup"
provider = "script"
command = "exit 1"
storage = "/tmp/synora-engine-flaky-repo"
retry = 2
retry_delay = "1s"
"#,
    );
    write(&dir, "synora.toml", &config_text(&dir));
    let engine = engine_for(&dir).await;
    engine.sync_config().await.unwrap();
    let run_id = engine.dispatch("flaky", true).await.unwrap();
    let status = wait_terminal(&engine, &run_id, 30).await;
    assert_eq!(status, synora_core::JobStatus::Failed);
    // retry = 2 → two scheduled retries, then terminal failure.
    let metrics = engine.metrics().render();
    assert!(
        metrics.contains("synora_job_retries_total{job=\"flaky\"} 2"),
        "{metrics}"
    );
    assert!(
        metrics.contains("synora_job_failures_total{job=\"flaky\"} 1"),
        "{metrics}"
    );
}

#[tokio::test]
async fn reported_success_cannot_hide_nonzero_exit() {
    let dir = temp_dir("status-cannot-hide-exit");
    write(
        &dir,
        "jobs/status.toml",
        &format!(
            r#"[[jobs]]
name = "status"
schedule = "startup"
provider = "script"
command = "echo SYNORA_STATUS=success; exit 7"
storage = "{}"
retry = 0
"#,
            dir.join("repo/status").display()
        ),
    );
    write(&dir, "synora.toml", &config_text(&dir));
    let engine = engine_for(&dir).await;
    engine.sync_config().await.unwrap();
    let run_id = engine.dispatch("status", true).await.unwrap();
    let status = wait_terminal(&engine, &run_id, 15).await;
    assert_eq!(
        status,
        synora_core::JobStatus::Failed,
        "SYNORA_STATUS=success must not override exit 7"
    );
}

#[tokio::test]
async fn fail_on_match_forces_failure_despite_exit_zero() {
    let dir = temp_dir("failonmatch");
    write(
        &dir,
        "jobs/m.toml",
        r#"[[jobs]]
name = "m"
schedule = "startup"
provider = "script"
command = "echo 'FATAL: disk exploded' && exit 0"
storage = "/tmp/synora-engine-fom-repo"
retry = 0
fail_on_match = "FATAL"
"#,
    );
    write(&dir, "synora.toml", &config_text(&dir));
    let engine = engine_for(&dir).await;
    engine.sync_config().await.unwrap();
    let run_id = engine.dispatch("m", true).await.unwrap();
    let status = wait_terminal(&engine, &run_id, 15).await;
    assert_eq!(
        status,
        synora_core::JobStatus::Failed,
        "fail_on_match must force failure"
    );
}

#[tokio::test]
async fn hooks_run_on_success() {
    let dir = temp_dir("hooks");
    let marker = dir.join("marker");
    write(
        &dir,
        "jobs/h.toml",
        &format!(
            r#"[[jobs]]
name = "h"
schedule = "startup"
provider = "script"
command = "echo ok"
storage = "{}"

[jobs.hooks]
on_success = ["printf '%s|%s' \"$TUNASYNC_MIRROR_NAME\" \"$TUNASYNC_JOB_EXIT_STATUS\" > {}/marker"]
"#,
            dir.join("repo").display(),
            dir.display()
        ),
    );
    write(&dir, "synora.toml", &config_text(&dir));
    let engine = engine_for(&dir).await;
    engine.sync_config().await.unwrap();
    let job = engine.job("h").unwrap();
    assert_eq!(job.hooks.on_success.len(), 1, "hook parsed from config");
    let run_id = engine.dispatch("h", true).await.unwrap();
    let status = wait_terminal(&engine, &run_id, 15).await;
    assert_eq!(status, synora_core::job::JobStatus::Success);
    assert!(marker.exists(), "on_success hook must have run");
    assert_eq!(
        std::fs::read_to_string(&marker).unwrap().trim(),
        "h|success"
    );
}

#[tokio::test]
async fn configured_global_concurrency_is_used() {
    let dir = temp_dir("global-concurrency");
    write(
        &dir,
        "jobs/manual.toml",
        &format!(
            r#"[[jobs]]
name = "manual"
schedule = "manual"
provider = "script"
command = "true"
storage = "{}"
"#,
            dir.join("repo/manual").display()
        ),
    );
    let config = config_text(&dir).replacen("[daemon]\n", "[daemon]\nmax_concurrency = 3\n", 1);
    write(&dir, "synora.toml", &config);
    let engine = engine_for(&dir).await;
    assert_eq!(engine.global_sem().available_permits(), 3);
}

#[tokio::test]
async fn restart_preserves_overdue_schedule_for_misfire_pass() {
    let dir = temp_dir("misfire-restart");
    write(
        &dir,
        "jobs/cron.toml",
        &format!(
            r#"[[jobs]]
name = "cron"
schedule = "cron"
cron = "* * * * *"
misfire_policy = "run-immediately"
provider = "script"
command = "true"
storage = "{}"
"#,
            dir.join("repo/cron").display()
        ),
    );
    write(&dir, "synora.toml", &config_text(&dir));
    let first = engine_for(&dir).await;
    first.sync_config().await.unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let overdue = now - 300;
    first
        .store
        .set_next_run("cron", Some(overdue), None)
        .await
        .unwrap();
    drop(first);

    let restarted = engine_for(&dir).await;
    restarted.sync_config().await.unwrap();
    assert_eq!(
        restarted
            .store
            .get_schedule("cron")
            .await
            .unwrap()
            .unwrap()
            .next_run,
        Some(overdue),
        "startup config sync must not erase an overdue schedule"
    );
    engine::scheduler::boot_pass(&restarted, now).await;
    assert_eq!(
        restarted
            .store
            .inflight_runs_of_job("cron")
            .await
            .unwrap()
            .len(),
        1,
        "run-immediately misfire should queue a catch-up run"
    );
    assert!(restarted
        .store
        .get_schedule("cron")
        .await
        .unwrap()
        .unwrap()
        .next_run
        .is_some_and(|next| next > now));
}

#[tokio::test]
async fn one_shot_dependency_skip_is_terminal() {
    let dir = temp_dir("one-shot-skipped");
    write(
        &dir,
        "jobs/dependencies.toml",
        &format!(
            r#"[[jobs]]
name = "dependency"
schedule = "manual"
provider = "script"
command = "true"
storage = "{}"

[[jobs]]
name = "dependent"
schedule = "manual"
provider = "script"
command = "true"
storage = "{}"
depends_on = ["dependency"]
"#,
            dir.join("repo/dependency").display(),
            dir.join("repo/dependent").display()
        ),
    );
    write(&dir, "synora.toml", &config_text(&dir));
    let engine = engine_for(&dir).await;
    let status = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        engine.run_once("dependent"),
    )
    .await
    .expect("one-shot skipped run must return promptly")
    .unwrap();
    assert_eq!(status, synora_core::JobStatus::Skipped);
}

#[tokio::test]
async fn worker_completion_is_atomic_and_idempotent() {
    let dir = temp_dir("completion-idempotent");
    write(
        &dir,
        "jobs/manual.toml",
        &format!(
            r#"[[jobs]]
name = "manual"
schedule = "manual"
provider = "script"
command = "true"
storage = "{}"
"#,
            dir.join("repo/manual").display()
        ),
    );
    write(&dir, "synora.toml", &config_text(&dir));
    let engine = engine_for(&dir).await;
    engine.sync_config().await.unwrap();
    let run_id = engine.dispatch("manual", true).await.unwrap();
    assert!(engine
        .store
        .claim_run(&run_id, engine::engine::LOCAL_WORKER)
        .await
        .unwrap());
    assert!(engine
        .store
        .finish_active_run(
            &run_id,
            0,
            synora_core::JobStatus::Success,
            Some(0),
            None,
            Some(10),
            Some(10),
            Some("done"),
            1,
        )
        .await
        .unwrap());
    assert!(
        !engine
            .store
            .finish_active_run(
                &run_id,
                0,
                synora_core::JobStatus::Failed,
                Some(1),
                None,
                None,
                None,
                Some("late duplicate"),
                2,
            )
            .await
            .unwrap(),
        "a late completion must not overwrite the terminal result"
    );
    let run = engine.store.get_run(&run_id).await.unwrap().unwrap();
    assert_eq!(run.status, synora_core::JobStatus::Success);
    assert_eq!(run.exit_code, Some(0));
    assert_eq!(run.message.as_deref(), Some("done"));

    // The same run id is reused for retries. Once generation 1 is active,
    // completion from generation 0 must remain stale even though the status
    // has become active again.
    engine
        .store
        .set_run_status(&run_id, synora_core::JobStatus::Syncing)
        .await
        .unwrap();
    engine.store.set_retry(&run_id, 0, 1).await.unwrap();
    engine
        .store
        .set_run_status(&run_id, synora_core::JobStatus::Syncing)
        .await
        .unwrap();
    assert!(
        !engine
            .store
            .finish_active_run(
                &run_id,
                0,
                synora_core::JobStatus::Failed,
                Some(1),
                None,
                None,
                None,
                Some("stale attempt"),
                2,
            )
            .await
            .unwrap(),
        "an older retry generation must not finish the active attempt"
    );
    assert!(engine
        .store
        .finish_active_run(
            &run_id,
            1,
            synora_core::JobStatus::Success,
            Some(0),
            None,
            Some(20),
            Some(10),
            Some("new attempt"),
            1,
        )
        .await
        .unwrap());
}

#[tokio::test]
async fn rsync_local_upstream_syncs_and_sizes() {
    let dir = temp_dir("rsync");
    let upstream = dir.join("upstream");
    let repo = dir.join("repo/rsync");
    std::fs::create_dir_all(&upstream).unwrap();
    std::fs::write(upstream.join("data.txt"), b"upstream-data").unwrap();
    write(
        &dir,
        "jobs/r.toml",
        &format!(
            r#"[[jobs]]
name = "r"
schedule = "startup"
provider = "rsync"
upstream = "{}"
storage = "{}"
statistics = "filesystem"
"#,
            upstream.display(),
            repo.display()
        ),
    );
    write(&dir, "synora.toml", &config_text(&dir));
    let engine = engine_for(&dir).await;
    engine.sync_config().await.unwrap();
    let run_id = engine.dispatch("r", true).await.unwrap();
    let status = wait_terminal(&engine, &run_id, 30).await;
    assert_eq!(status, synora_core::job::JobStatus::Success);
    assert_eq!(
        std::fs::read_to_string(repo.join("data.txt")).unwrap(),
        "upstream-data"
    );
    // statistics = "filesystem" → size comes from the walk.
    let size = engine
        .store
        .repository_size(&repo.display().to_string())
        .await
        .unwrap();
    assert_eq!(size, Some(13));
}

#[tokio::test]
async fn two_stage_rsync_never_transfers_excluded_packages() {
    let dir = temp_dir("rsync-two");
    let repo = dir.join("repo/rsync");
    write(&dir, "upstream/pool/new-dbg_1_amd64.deb", "excluded");
    write(&dir, "upstream/pool/php-dbg-1.rpm", "normal");
    write(&dir, "upstream/debug/drop.rpm", "excluded");
    write(&dir, "upstream/pool/skip.txt", "excluded");
    write(&dir, "upstream/dists/stable/Release", "release");
    write(&repo, "pool/stale-dbg_1_amd64.deb", "stale");
    let rules = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../synora-scripts/helpers/package-filters.rules");
    write(
        &dir,
        "jobs/r.toml",
        &format!(
            r#"[[jobs]]
name = "r"
schedule = "startup"
provider = "two-stage-rsync"
upstream = "{}"
storage = "{}"
stage1_profile = "debian"
options = ["--filter", "merge {}", "--exclude=skip.txt"]
"#,
            dir.join("upstream").display(),
            repo.display(),
            rules.display()
        ),
    );
    write(&dir, "synora.toml", &config_text(&dir));
    let engine = engine_for(&dir).await;
    engine.sync_config().await.unwrap();
    let run_id = engine.dispatch("r", true).await.unwrap();
    let status = wait_terminal(&engine, &run_id, 30).await;
    let log = std::fs::read_to_string(dir.join("logs/r/current.log")).unwrap();
    assert_eq!(status, synora_core::job::JobStatus::Success, "{log}");
    assert!(repo.join("pool/php-dbg-1.rpm").is_file());
    assert!(repo.join("dists/stable/Release").is_file());
    assert!(!repo.join("pool/stale-dbg_1_amd64.deb").exists());
    assert!(log.contains("pool/php-dbg-1.rpm"));
    for name in [
        "pool/new-dbg_1_amd64.deb",
        "debug/drop.rpm",
        "pool/skip.txt",
    ] {
        assert!(!log.contains(name), "unexpected transfer of {name}: {log}");
        assert!(!repo.join(name).exists());
    }
}

#[tokio::test]
async fn stop_job_cancels_running_script() {
    let dir = temp_dir("cancel");
    write(
        &dir,
        "jobs/slow.toml",
        &format!(
            r#"[[jobs]]
name = "slow"
schedule = "startup"
provider = "script"
command = "sleep 30"
storage = "{}"
timeout = "5m"
"#,
            dir.join("repo/slow").display()
        ),
    );
    write(&dir, "synora.toml", &config_text(&dir));
    let engine = engine_for(&dir).await;
    engine.sync_config().await.unwrap();
    let run_id = engine.dispatch("slow", true).await.unwrap();
    // One tick starts the run; then stop cancels it.
    engine.tick().await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    engine.stop_job("slow").await.unwrap();
    let status = wait_terminal(&engine, &run_id, 15).await;
    assert_eq!(status, synora_core::job::JobStatus::Cancelled);
    let log = std::fs::read_to_string(dir.join("logs/slow/current.log")).unwrap();
    assert!(log.contains("cancelled"), "{log}");
}

#[tokio::test]
async fn forget_job_purges_db_and_metrics() {
    let dir = temp_dir("purge");
    write(
        &dir,
        "jobs/gone.toml",
        &format!(
            r#"[[jobs]]
name = "gone"
schedule = "manual"
provider = "script"
command = "true"
storage = "{}"
"#,
            dir.join("repo/gone").display()
        ),
    );
    write(&dir, "synora.toml", &config_text(&dir));
    let engine = engine_for(&dir).await;
    engine.sync_config().await.unwrap();
    let run_id = engine.dispatch("gone", true).await.unwrap();
    let _ = wait_terminal(&engine, &run_id, 20).await;
    engine
        .store
        .insert_event(Some("gone"), Some(&run_id), "INFO", "bye")
        .await
        .unwrap();
    engine.metrics.set_gauge(
        "synora_job_status",
        &[("job", "gone"), ("worker", "local")],
        5.0,
    );
    engine.forget_job("gone").await.unwrap();
    assert!(engine.job("gone").is_none());
    let names: Vec<String> = engine
        .store
        .job_status_list()
        .await
        .unwrap()
        .into_iter()
        .map(|(n, _)| n)
        .collect();
    assert!(!names.iter().any(|n| n == "gone"), "{names:?}");
    assert!(engine
        .store
        .run_history("gone", 20)
        .await
        .unwrap()
        .is_empty());
    let events = engine
        .store
        .db()
        .query("SELECT id FROM events WHERE job_id = ?", &["gone".into()])
        .await
        .unwrap();
    assert!(events.is_empty(), "{events:?}");
    let logs = engine
        .store
        .db()
        .query(
            "SELECT run_id FROM job_logs WHERE job_id = ?",
            &["gone".into()],
        )
        .await
        .unwrap();
    assert!(logs.is_empty(), "{logs:?}");
    let metrics = engine.metrics.render();
    assert!(!metrics.contains("job=\"gone\""), "{metrics}");
}

#[tokio::test]
async fn snapshot_failure_defaults_to_fail_before_provider_writes() {
    for (policy, expected) in [
        ("fail", synora_core::JobStatus::Failed),
        ("warn", synora_core::JobStatus::Success),
        ("ignore", synora_core::JobStatus::Success),
    ] {
        let dir = temp_dir(policy);
        write(
            &dir,
            "jobs/protected.toml",
            &format!(
                r#"[[jobs]]
name = "protected"
schedule = "manual"
provider = "script"
command = "touch marker"
storage = "{}"
retry = 0
[jobs.snapshot]
policy = "before-sync"
failure = "{policy}"
"#,
                dir.join("repo").display()
            ),
        );
        write(&dir, "synora.toml", &config_text(&dir));
        let engine = engine_for(&dir).await;
        engine.sync_config().await.unwrap();
        let id = engine.dispatch("protected", true).await.unwrap();
        assert_eq!(wait_terminal(&engine, &id, 10).await, expected);
        assert_eq!(dir.join("repo/marker").exists(), policy != "fail");
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[tokio::test]
async fn lost_worker_defaults_to_hold_until_manual_recovery() {
    let dir = temp_dir("lost-hold");
    write(&dir, "jobs/hold.toml", &format!("[[jobs]]\nname = \"hold\"\nschedule = \"manual\"\nprovider = \"script\"\ncommand = \"true\"\nstorage = \"{}\"\n", dir.join("repo").display()));
    write(&dir, "synora.toml", &config_text(&dir));
    let engine = engine_for(&dir).await;
    engine.sync_config().await.unwrap();
    let id = engine.dispatch("hold", true).await.unwrap();
    assert!(engine
        .store
        .claim_run(&id, engine::engine::LOCAL_WORKER)
        .await
        .unwrap());
    engine.store.set_run_lost(&id).await.unwrap();
    assert!(engine
        .dispatch("hold", false)
        .await
        .unwrap_err()
        .contains("is held"));
    assert_ne!(engine.dispatch("hold", true).await.unwrap(), id);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn http_warning_completion_preserves_paths_and_allows_dependencies() {
    use axum::{routing::get, Router};
    let app = Router::new().route(
        "/",
        get(|| async { "<pre><a href=\"missing.rpm\">missing.rpm</a> 16-Aug-2026 10:00 4</pre>" }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let dir = temp_dir("http-warnings");
    write(&dir, "synora.toml", &config_text(&dir));
    write(
        &dir,
        "jobs/http.toml",
        &format!(
            r#"[[jobs]]
name = "http"
schedule = "manual"
provider = "http"
parser = "nginx"
upstream = "http://{addr}/"
storage = "{}/repo/http"
retry = 3

[[jobs]]
name = "dependent"
schedule = "manual"
provider = "script"
command = "true"
storage = "{}/repo/dependent"
depends_on = ["http"]
"#,
            dir.display(),
            dir.display()
        ),
    );
    let engine = engine_for(&dir).await;
    let status = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        engine.clone().run_once("http"),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(status, synora_core::JobStatus::SuccessWithWarnings);
    let runs = engine.store.latest_run_stats().await.unwrap();
    let stats = runs.iter().find(|r| r.job_id == "http").unwrap();
    assert!(stats.last_success.is_some());
    assert_eq!(stats.last_finished_status, Some(status));
    assert_eq!(
        engine.clone().run_once("dependent").await.unwrap(),
        synora_core::JobStatus::Success
    );
    let log = std::fs::read_to_string(dir.join("logs/http/current.log")).unwrap();
    assert!(log.contains("missing.rpm"));
    assert!(log.contains("1 missing-file warnings"));
    server.abort();
}

#[tokio::test]
async fn daemon_prunes_only_completed_runs_older_than_180_days() {
    let dir = temp_dir("run-history");
    let config = config_text(&dir);
    write(&dir, "synora.toml", &config);
    write(&dir, "jobs/history.toml", "[[jobs]]\nname = \"history\"\nenabled = false\nschedule = \"interval\"\nevery = \"1h\"\nprovider = \"script\"\ncommand = \"true\"\nstorage = \"/tmp/history\"\n");
    let engine = engine_for(&dir).await;
    engine.set_config_source(dir.join("synora.toml"), CliOverrides::default());
    engine.sync_config().await.unwrap();
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    for (id, age) in [("expired", 181), ("recent", 179)] {
        engine
            .store
            .db()
            .execute(
                "INSERT INTO job_runs(id,job_id,status,created_at,finished_at)
             VALUES (?,'history','SUCCESS',1,?)",
                &[id.into(), (now - age * 86400_i64).into()],
            )
            .await
            .unwrap();
    }
    let task = tokio::spawn(engine.clone().run());
    tokio::time::timeout(std::time::Duration::from_secs(4), async {
        while engine.store.get_run("expired").await.unwrap().is_some() {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("retention must run at startup even on an idle manager");
    engine.shutdown();
    task.await.unwrap().unwrap();
    assert!(engine.store.get_run("recent").await.unwrap().is_some());
    write(
        &dir,
        "synora.toml",
        &config.replace("[daemon]", "[daemon]\nrun_retention_days=45"),
    );
    assert!(engine
        .reload()
        .await
        .unwrap_err()
        .contains("run_retention_days"));
}

#[tokio::test]
async fn expired_history_preserves_worker_loss_holds_and_dependency_results() {
    use synora_core::JobStatus;
    let dir = temp_dir("history-dispatch");
    write(&dir, "synora.toml", &config_text(&dir));
    for (name, extra) in [
        ("held", r#"on_worker_lost = "fail""#),
        ("dependency", ""),
        ("dependent", r#"depends_on = ["dependency"]"#),
    ] {
        write(&dir, &format!("jobs/{name}.toml"), &format!(
            "[[jobs]]\nname = \"{name}\"\nschedule = \"manual\"\nprovider = \"script\"\ncommand = \"true\"\nstorage = \"/tmp/{name}\"\n{extra}\n"
        ));
    }
    let engine = engine_for(&dir).await;
    engine.sync_config().await.unwrap();
    for (name, status) in [
        ("held", JobStatus::Lost),
        ("dependency", JobStatus::SuccessWithWarnings),
    ] {
        engine
            .store
            .create_run(name, name, None, JobStatus::Syncing, 0)
            .await
            .unwrap();
        engine
            .store
            .finish_run(name, status, None, None, None, None, None, 1)
            .await
            .unwrap();
    }
    assert_eq!(
        engine.store.prune_run_history(i64::MAX, 64).await.unwrap(),
        2
    );
    assert!(engine
        .dispatch("held", false)
        .await
        .unwrap_err()
        .contains("held after worker loss"));
    let run = engine.dispatch("dependent", false).await.unwrap();
    assert_eq!(
        engine.store.get_run(&run).await.unwrap().unwrap().status,
        JobStatus::Queued
    );
    assert!(engine.dispatch("held", true).await.is_ok());
}

#[tokio::test]
async fn reload_is_incremental_and_never_dispatches_catchup_runs() {
    let dir = temp_dir("incremental-reload");
    write(&dir, "synora.toml", &config_text(&dir));
    let job = |name: &str, cmd: &str| {
        format!("[[jobs]]\nname = \"{name}\"\nschedule = \"interval\"\nevery = \"1h\"\nprovider = \"script\"\ncommand = \"{cmd}\"\nstorage = \"/tmp/{name}\"\n")
    };
    write(&dir, "jobs/a.toml", &job("a", "true"));
    let engine = engine_for(&dir).await;
    engine.set_config_source(dir.join("synora.toml"), CliOverrides::default());
    engine.sync_config().await.unwrap();
    engine
        .store
        .db()
        .execute(
            "UPDATE schedules SET next_run = ? WHERE job_name = 'a'",
            &[(time::OffsetDateTime::now_utc().unix_timestamp() + 3600).into()],
        )
        .await
        .unwrap();
    assert_eq!(engine.reload().await.unwrap(), 0);
    write(&dir, "jobs/b.toml", &job("b", "true"));
    assert_eq!(engine.reload().await.unwrap(), 1);
    assert!(
        engine
            .store
            .get_schedule("b")
            .await
            .unwrap()
            .unwrap()
            .next_run
            .unwrap()
            > time::OffsetDateTime::now_utc().unix_timestamp()
    );
    engine.tick().await;
    assert!(engine.store.run_history("b", 10).await.unwrap().is_empty());
    write(&dir, "jobs/a.toml", &job("a", "echo changed"));
    assert_eq!(engine.reload().await.unwrap(), 1);
    assert!(engine.store.run_history("a", 10).await.unwrap().is_empty());
    std::fs::remove_file(dir.join("jobs/b.toml")).unwrap();
    assert_eq!(engine.reload().await.unwrap(), 1);
    assert!(engine.job("b").is_none());
    assert_eq!(engine.reload().await.unwrap(), 0);
    let before = engine.job("a").unwrap();
    let secret = synora_core::RunId::new().to_string();
    write(
        &dir,
        "synora.toml",
        &format!(
            "{}\n[[api.tokens]]\nname='admin'\nrole='admin'\ntoken='{secret}'\n",
            config_text(&dir)
        ),
    );
    let rejected = engine.reload().await.unwrap_err();
    assert!(rejected.contains("api"));
    assert!(!rejected.contains(&secret));
    write(&dir, "synora.toml", &config_text(&dir));
    write(
        &dir,
        "jobs/a.toml",
        "[[jobs]]\nname = \"a\"\nprovider = \"unknown\"\n",
    );
    assert!(engine.reload().await.is_err());
    assert_eq!(engine.job("a").unwrap(), before);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn bulk_latest_runs_and_slots_ignore_stale_worker_counts() {
    let dir = temp_dir("bulk-and-slots");
    write(&dir, "synora.toml", &config_text(&dir));
    write(&dir, "jobs/slots.toml", "[[jobs]]\nname = \"slots\"\nschedule = \"manual\"\nprovider = \"script\"\ncommand = \"true\"\nstorage = \"/tmp/slots\"\n");
    let engine = engine_for(&dir).await;
    engine.sync_config().await.unwrap();
    for id in ["a", "b", "z"] {
        engine
            .store
            .create_run(
                id,
                "slots",
                Some("local"),
                synora_core::JobStatus::Queued,
                0,
            )
            .await
            .unwrap();
    }
    let latest = engine.store.latest_runs().await.unwrap();
    assert_eq!(latest.len(), 1);
    assert_eq!(
        latest[0].id,
        engine.store.run_history("slots", 1).await.unwrap()[0].id
    );
    assert!(engine.store.claim_run("z", "local").await.unwrap());
    engine
        .store
        .touch_heartbeat("local", 999, "running", &[])
        .await
        .unwrap();
    let counts = engine
        .store
        .reconcile_worker_run_counts(None)
        .await
        .unwrap();
    assert_eq!(counts.iter().find(|(id, _, _)| id == "local").unwrap().2, 1);
    engine.store.set_run_lost("z").await.unwrap();
    assert_eq!(
        engine
            .store
            .reconcile_worker_run_counts(None)
            .await
            .unwrap()[0]
            .2,
        0
    );
    std::fs::remove_dir_all(dir).unwrap();
}
