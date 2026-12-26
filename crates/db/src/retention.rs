use crate::{Db, DbError, DbResult, Store};

// Older LOST and SKIPPED rows may have no completion timestamp. Retried
// runs can still have the previous attempt's timestamps, so restrict the
// scan to known terminal states. Keep this predicate in sync with v12.
const EXPIRED: &str =
    "WHERE status IN ('SUCCESS','SUCCESS_WITH_WARNINGS','FAILED','CANCELLED','LOST','SKIPPED')
      AND COALESCE(finished_at, lease_expires_at, started_at, created_at) < ?
    ORDER BY COALESCE(finished_at, lease_expires_at, started_at, created_at), id
    LIMIT ?";

fn sqlite_candidates() -> String {
    // Without statistics SQLite prefers the priority index on status and
    // sorts every terminal row, even when no history has expired.
    format!("SELECT id FROM job_runs INDEXED BY idx_runs_retention {EXPIRED}")
}

fn prune_sqlite(conn: &mut rusqlite::Connection, params: [i64; 2]) -> rusqlite::Result<usize> {
    // An immediate transaction keeps the ordered candidate set stable for
    // all three deletes, including across connections.
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let candidates = sqlite_candidates();
    tx.execute(
        &format!("DELETE FROM job_logs WHERE run_id IN ({candidates})"),
        params,
    )?;
    tx.execute(
        &format!("DELETE FROM events WHERE run_id IN ({candidates})"),
        params,
    )?;
    let removed = tx.execute(
        &format!("DELETE FROM job_runs WHERE id IN ({candidates})"),
        params,
    )?;
    tx.commit()?;
    Ok(removed)
}

impl Store {
    /// Remove one bounded batch and its database logs and events atomically.
    /// The cutoff is exclusive. Disk logs have a separate rotation policy.
    pub async fn prune_run_history(&self, cutoff: i64, limit: u32) -> DbResult<usize> {
        let limit = i64::from(limit);
        match self.db() {
            Db::Sqlite(db) => {
                db.with_conn(move |conn| {
                    prune_sqlite(conn, [cutoff, limit]).map_err(|e| DbError::Sql(e.to_string()))
                })
                .await
            }
            Db::Pg(db) => {
                // One statement on the shared client. Claim only rows that
                // aren't being modified by another session.
                db.execute(
                    &format!(
                        "WITH expired AS (SELECT id FROM job_runs {EXPIRED} FOR UPDATE SKIP LOCKED),
                         logs AS (DELETE FROM job_logs WHERE run_id IN (SELECT id FROM expired)),
                         related AS (DELETE FROM events WHERE run_id IN (SELECT id FROM expired))
                         DELETE FROM job_runs WHERE id IN (SELECT id FROM expired)"
                    ),
                    &[cutoff.into(), limit.into()],
                )
                .await
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{migrator::Migrator, SqliteDb};
    use std::{path::Path, sync::Arc};

    #[tokio::test]
    async fn sqlite_expiry_uses_the_cutoff_index_without_analyze() {
        let db = Db::Sqlite(Arc::new(SqliteDb::open(Path::new(":memory:")).unwrap()));
        Migrator::new(Path::new("/nonexistent-embedded-migrations"))
            .run(&db)
            .await
            .unwrap();
        let plan = db
            .query(
                &format!("EXPLAIN QUERY PLAN {}", sqlite_candidates()),
                &[100_i64.into(), 64_i64.into()],
            )
            .await
            .unwrap();
        let details = plan
            .iter()
            .filter_map(|row| row[3].1.as_str())
            .collect::<Vec<_>>();
        assert!(
            details.iter().any(|s| s.contains("idx_runs_retention")),
            "{details:?}"
        );
        assert!(
            !details.iter().any(|s| s.contains("TEMP B-TREE")),
            "{details:?}"
        );
    }
}
