use db::{migrator::Migrator, Db, Store};
use std::{path::Path, sync::Arc};
use synora_core::JobStatus;

async fn exercise(db: Db, connections: Vec<Db>) {
    Migrator::new(Path::new("/nonexistent-embedded-migrations"))
        .run(&db)
        .await
        .unwrap();
    let store = Arc::new(Store::new(db.clone()));
    for i in 0..100 {
        let job = format!("job-{i}");
        db.execute("INSERT INTO jobs (name,provider,provider_config,storage_path,updated_at) VALUES (?,'rsync','{}','/test',0)", &[job.clone().into()]).await.unwrap();
        store
            .upsert_worker(&format!("worker-{i}"), "test", "", "test", &[], "test")
            .await
            .unwrap();
        for r in 0..10 {
            store
                .create_run(&format!("run-{i}-{r}"), &job, None, JobStatus::Queued, 0)
                .await
                .unwrap();
        }
    }
    let barrier = Arc::new(tokio::sync::Barrier::new(100));
    let mut tasks = Vec::new();
    for worker in 0..100 {
        let store = Store::new(connections[worker % connections.len()].clone());
        let barrier = barrier.clone();
        tasks.push(tokio::spawn(async move {
            barrier.wait().await;
            let mut won = 0;
            for i in 0..10 {
                let job = (worker / 10) * 10 + i;
                won += usize::from(
                    store
                        .claim_run(
                            &format!("run-{job}-{}", worker % 10),
                            &format!("worker-{worker}"),
                        )
                        .await
                        .unwrap(),
                );
            }
            won
        }));
    }
    let mut won = 0;
    for task in tasks {
        won += task.await.unwrap();
    }
    assert_eq!(
        won, 100,
        "one active assignment for each of 100 jobs across 1000 competing runs"
    );
    for i in 0..100 {
        assert_eq!(
            store
                .active_runs_of_job(&format!("job-{i}"))
                .await
                .unwrap()
                .len(),
            1
        );
    }
    let run = store.active_runs_of_job("job-0").await.unwrap().remove(0);
    let worker = run.worker_id.as_deref().unwrap();
    let token = run.lease_token.as_deref().expect("claim issues token");
    assert!(!token.is_empty());
    assert!(!store
        .renew_run_lease(&run.id, worker, "stale")
        .await
        .unwrap());
    assert!(!store
        .renew_run_lease(&run.id, "wrong-worker", token)
        .await
        .unwrap());
    assert!(store.renew_run_lease(&run.id, worker, token).await.unwrap());
    store
        .insert_log_fenced(&run.id, worker, token, "job-1", "wrong job")
        .await
        .unwrap();
    assert_eq!(store.latest_log_content("job-0").await.unwrap(), None);
    store
        .insert_log_fenced(&run.id, worker, token, "job-0", "running")
        .await
        .unwrap();
    assert_eq!(
        store.latest_log_content("job-0").await.unwrap().as_deref(),
        Some("running")
    );
    assert!(
        !store.expire_run(&run.id, 0).await.unwrap(),
        "renewed lease must survive stale reaper selection"
    );
    assert!(!store
        .finish_active_run_fenced(
            &run.id,
            0,
            JobStatus::Failed,
            Some(1),
            None,
            None,
            None,
            None,
            1,
            Some((worker, "stale"))
        )
        .await
        .unwrap());
    assert!(store
        .set_retry_from_active_fenced(&run.id, 0, 0, 1, Some((worker, token)))
        .await
        .unwrap());
    store
        .set_run_status(&run.id, JobStatus::Queued)
        .await
        .unwrap();
    assert!(store.claim_run(&run.id, worker).await.unwrap());
    let next = store.get_run(&run.id).await.unwrap().unwrap();
    assert_ne!(next.lease_token, run.lease_token);
    store
        .insert_log_fenced(&run.id, worker, token, "job-0", "old assignment")
        .await
        .unwrap();
    assert_eq!(
        store.latest_log_content("job-0").await.unwrap().as_deref(),
        Some("running")
    );
    assert!(!store
        .finish_active_run_fenced(
            &run.id,
            1,
            JobStatus::Failed,
            Some(1),
            None,
            None,
            None,
            None,
            1,
            Some((worker, token))
        )
        .await
        .unwrap());
    assert!(store
        .finish_active_run_fenced(
            &run.id,
            1,
            JobStatus::SuccessWithWarnings,
            Some(0),
            None,
            Some(9_000_000_000),
            None,
            None,
            1,
            Some((worker, next.lease_token.as_deref().unwrap()))
        )
        .await
        .unwrap());
    assert!(!store
        .finish_active_run_fenced(
            &run.id,
            1,
            JobStatus::Failed,
            Some(1),
            None,
            None,
            None,
            None,
            1,
            Some((worker, next.lease_token.as_deref().unwrap()))
        )
        .await
        .unwrap());
    assert_eq!(
        store.get_run(&run.id).await.unwrap().unwrap().status,
        JobStatus::SuccessWithWarnings
    );
    let stats = store.latest_run_stats().await.unwrap();
    let stats = stats.iter().find(|s| s.job_id == run.job_id).unwrap();
    assert_eq!(
        stats.last_finished_status,
        Some(JobStatus::SuccessWithWarnings)
    );
    assert!(stats.last_success.is_some());
    store
        .set_repository_size("/large", 9_000_000_000)
        .await
        .unwrap();
    let rows = db
        .query(
            "SELECT size_bytes FROM repositories WHERE path = '/large'",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(rows[0][0].1.as_i64(), Some(9_000_000_000));
    assert_eq!(store.latest_runs().await.unwrap().len(), 100);
    let scoped = store
        .reconcile_worker_run_counts(Some(worker))
        .await
        .unwrap();
    assert_eq!(scoped.len(), 1);
    assert_eq!(scoped[0].0, worker);
    assert_eq!(
        store.reconcile_worker_run_counts(None).await.unwrap().len(),
        100
    );
    // The most recent completion, start, successful sync and size can all
    // belong to different assignments. A queued run must not obscure them.
    db.execute("INSERT INTO jobs (name,provider,provider_config,storage_path,updated_at) VALUES ('history','rsync','{}','/history',0),('empty','rsync','{}','/empty',0)", &[]).await.unwrap();
    db.execute("INSERT INTO job_runs (id,job_id,status,worker_id,created_at,started_at,finished_at,size_after,memory_bytes,cpu_seconds) VALUES
        ('a','history','SUCCESS','worker-1',1,2,3,100,NULL,NULL),
        ('b','history','SUCCESS_WITH_WARNINGS','worker-2',4,5,7,NULL,NULL,NULL),
        ('c','history','FAILED','worker-3',6,8,10,NULL,512,2.25),
        ('d','history','SYNCING','worker-4',11,12,NULL,NULL,NULL,NULL),
        ('e','history','QUEUED',NULL,13,NULL,NULL,NULL,NULL,NULL)", &[]).await.unwrap();
    let all = store.latest_run_stats().await.unwrap();
    assert!(!all.iter().any(|s| s.job_id == "empty"));
    let record = all.iter().find(|s| s.job_id == "history").unwrap();
    assert_eq!(record.last_start, Some(12));
    assert_eq!(record.last_success, Some(7));
    assert_eq!(record.last_end, Some(10));
    assert_eq!(record.last_worker.as_deref(), Some("worker-4"));
    assert_eq!(record.last_finished_status, Some(JobStatus::Failed));
    assert_eq!(record.memory_bytes, Some(512));
    assert_eq!(record.cpu_seconds, Some(2.25));
    assert!(store
        .latest_run_sizes()
        .await
        .unwrap()
        .contains(&("history".into(), 100)));
    store.reconcile_stale_job_status().await.unwrap();
    assert!(store
        .job_status_list()
        .await
        .unwrap()
        .contains(&("history".into(), JobStatus::Syncing)));
    assert_eq!(store.reconcile_stale_job_status().await.unwrap(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_concurrent_assignments() {
    let dir = std::env::temp_dir().join(format!(
        "synora-sqlite-concurrency-{}",
        synora_core::RunId::new()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("db.sqlite");
    let database = Db::Sqlite(Arc::new(db::SqliteDb::open(&path).unwrap()));
    let connections = (0..20)
        .map(|_| Db::Sqlite(Arc::new(db::SqliteDb::open(&path).unwrap())))
        .collect();
    exercise(database, connections).await;
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a disposable empty SYNORA_TEST_PG_URL database"]
async fn postgres_concurrent_assignments() {
    let url = std::env::var("SYNORA_TEST_PG_URL").expect("set an isolated test database URL");
    let database = Db::Pg(Arc::new(db::PgDb::connect(&url).await.unwrap()));
    let mut connections = Vec::new();
    for _ in 0..20 {
        connections.push(Db::Pg(Arc::new(db::PgDb::connect(&url).await.unwrap())));
    }
    exercise(database, connections).await;
}
