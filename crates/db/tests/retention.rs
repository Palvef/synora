use db::{migrator::Migrator, Db, Store};
use std::{path::Path, sync::Arc};

async fn count(db: &Db, table: &str) -> i64 {
    db.query(&format!("SELECT COUNT(*) FROM {table}"), &[])
        .await
        .unwrap()[0][0]
        .1
        .as_i64()
        .unwrap()
}

async fn exercise(db: Db) {
    Migrator::new(Path::new("/nonexistent-embedded-migrations"))
        .run(&db)
        .await
        .unwrap();
    let store = Store::new(db.clone());
    let expired = [
        "SUCCESS",
        "SUCCESS_WITH_WARNINGS",
        "FAILED",
        "CANCELLED",
        "LOST",
        "SKIPPED",
    ];
    let keep = [
        "PENDING",
        "SCHEDULED",
        "QUEUED",
        "STARTING",
        "SYNCING",
        "RUNNING",
        "CANCELLING",
        "RETRYING",
        "UNKNOWN",
        "boundary",
        "long-running",
        "recent-loss",
    ];
    // Every run was created before the cutoff. Retrying runs may have
    // timestamps from a previous attempt and must keep their logs.
    for id in expired.into_iter().chain(keep) {
        db.execute(
            "INSERT INTO jobs (name,provider,provider_config,storage_path,updated_at)
                    VALUES (?,'rsync','{}','/test',0)",
            &[id.into()],
        )
        .await
        .unwrap();
        let (status, start, end) = match id {
            "boundary" => ("SUCCESS", 2_i64, Some(100_i64)),
            "long-running" => ("SUCCESS", 2, Some(101)),
            "recent-loss" => ("LOST", 101, None),
            "LOST" => ("LOST", 2, None),
            other => (other, 2, Some(99)),
        };
        db.execute(
            "INSERT INTO job_runs (id,job_id,status,created_at,started_at,finished_at)
                    VALUES (?,?,?,1,?,?)",
            &[
                id.into(),
                id.into(),
                status.into(),
                start.into(),
                end.into(),
            ],
        )
        .await
        .unwrap();
        store.insert_log(id, id, "/not-a-file").await.unwrap();
        store
            .insert_event(Some(id), Some(id), "INFO", "queued")
            .await
            .unwrap();
    }
    store
        .insert_event(None, None, "INFO", "manager event")
        .await
        .unwrap();

    // Force a child delete to fail. No part of the batch may disappear.
    db.execute("CREATE TABLE hold (id TEXT REFERENCES events(id))", &[])
        .await
        .unwrap();
    db.execute(
        "INSERT INTO hold SELECT id FROM events WHERE run_id='SUCCESS'",
        &[],
    )
    .await
    .unwrap();
    assert!(store.prune_run_history(100, 64).await.is_err());
    let total = (expired.len() + keep.len()) as i64;
    assert_eq!(count(&db, "job_runs").await, total);
    assert_eq!(count(&db, "job_logs").await, total);
    assert_eq!(count(&db, "events").await, total + 1);
    db.execute("DROP TABLE hold", &[]).await.unwrap();

    assert_eq!(store.prune_run_history(100, 2).await.unwrap(), 2);
    assert_eq!(count(&db, "job_logs").await, total - 2);
    assert_eq!(count(&db, "events").await, total - 1);
    assert_eq!(
        store.prune_run_history(100, 64).await.unwrap(),
        expired.len() - 2
    );
    assert_eq!(store.prune_run_history(100, 64).await.unwrap(), 0);
    assert_eq!(count(&db, "jobs").await, total);
    assert_eq!(count(&db, "job_runs").await, keep.len() as i64);
    assert_eq!(count(&db, "job_logs").await, keep.len() as i64);
    assert_eq!(count(&db, "events").await, keep.len() as i64 + 1);
    for id in keep {
        assert_eq!(
            db.query(
                "SELECT r.id FROM job_runs r JOIN job_logs l ON l.run_id=r.id
                            JOIN events e ON e.run_id=r.id WHERE r.id=?",
                &[id.into()]
            )
            .await
            .unwrap()
            .len(),
            1,
            "{id}"
        );
    }
    // Several attempts can start in the same second. A concurrent insert
    // or an expired cursor row mustn't skip or repeat older history.
    db.execute(
        "INSERT INTO job_runs (id,job_id,status,created_at,finished_at) VALUES
         ('page-a','SUCCESS','FAILED',200,201),('page-b','SUCCESS','SUCCESS',200,201),
         ('page-c','SUCCESS','FAILED',200,201),('page-d','SUCCESS','SUCCESS',202,203)",
        &[],
    )
    .await
    .unwrap();
    let first = store.run_history("SUCCESS", 2).await.unwrap();
    assert_eq!(
        (first[0].id.as_str(), first[1].id.as_str()),
        ("page-d", "page-c")
    );
    db.execute("DELETE FROM job_runs WHERE id='page-c'", &[])
        .await
        .unwrap();
    let older = store
        .run_history_before("SUCCESS", 2, Some((200, "page-c")))
        .await
        .unwrap();
    assert_eq!(
        older.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
        ["page-b", "page-a"]
    );
    assert!(store
        .run_history_before("SUCCESS", 3, Some((200, "")))
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn sqlite_retention() {
    exercise(Db::Sqlite(Arc::new(
        db::SqliteDb::open(Path::new(":memory:")).unwrap(),
    )))
    .await;
}

#[tokio::test]
#[ignore = "requires a disposable SYNORA_TEST_PG_URL database"]
async fn postgres_retention() {
    let url = std::env::var("SYNORA_TEST_PG_URL").unwrap();
    let pg = Arc::new(db::PgDb::connect(&url).await.unwrap());
    let schema = format!("retention_{}", uuid::Uuid::new_v4().simple());
    pg.simple(&format!(
        "CREATE SCHEMA {schema}; SET search_path TO {schema}"
    ))
    .await
    .unwrap();
    exercise(Db::Pg(pg.clone())).await;
    pg.simple(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}
