use crate::{Db, DbError, DbResult, Store};

// Older LOST and SKIPPED rows may have no completion timestamp. Retried
// runs can still have the previous attempt's timestamps, so restrict the
// scan to known terminal states. Keep this predicate in sync with v12.
const EXPIRED: &str = "SELECT id FROM job_runs
    WHERE status IN ('SUCCESS','SUCCESS_WITH_WARNINGS','FAILED','CANCELLED','LOST','SKIPPED')
      AND COALESCE(finished_at, lease_expires_at, started_at, created_at) < ?
    ORDER BY COALESCE(finished_at, lease_expires_at, started_at, created_at), id
    LIMIT ?";

fn prune_sqlite(conn: &mut rusqlite::Connection, params: [i64; 2]) -> rusqlite::Result<usize> {
    // An immediate transaction keeps the ordered candidate set stable for
    // all three deletes, including across connections.
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    tx.execute(
        &format!("DELETE FROM job_logs WHERE run_id IN ({EXPIRED})"),
        params,
    )?;
    tx.execute(
        &format!("DELETE FROM events WHERE run_id IN ({EXPIRED})"),
        params,
    )?;
    let removed = tx.execute(
        &format!("DELETE FROM job_runs WHERE id IN ({EXPIRED})"),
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
                        "WITH expired AS ({EXPIRED} FOR UPDATE SKIP LOCKED),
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
