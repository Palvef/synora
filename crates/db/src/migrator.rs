//! Hand-rolled migration runner: numbered `NNNN_*.sql` files run
//! in order against either backend, tracked in `schema_migrations`.

use crate::sqlite::{DbError, DbResult, Param};
use crate::Db;
use std::path::Path;

/// Migrations shipped inside the binary. The on-disk
/// `migrations/` dir is an override for development; when it is missing —
/// e.g. systemd services with CWD=/ — the embedded set runs instead.
const EMBEDDED: &[(u64, &str)] = &[
    (
        12,
        include_str!("../../../migrations/0012_run_retention.sql"),
    ),
    (11, include_str!("../../../migrations/0011_job_history.sql")),
    (
        10,
        include_str!("../../../migrations/0010_worker_active_runs.sql"),
    ),
    (
        9,
        include_str!("../../../migrations/0009_config_generation.sql"),
    ),
    (
        8,
        include_str!("../../../migrations/0008_assignment_fencing.sql"),
    ),
    (1, include_str!("../../../migrations/0001_init.sql")),
    (
        2,
        include_str!("../../../migrations/0002_config_history.sql"),
    ),
    (3, include_str!("../../../migrations/0003_worker_token.sql")),
    (4, include_str!("../../../migrations/0004_log_content.sql")),
    (5, include_str!("../../../migrations/0005_run_priority.sql")),
    (
        6,
        include_str!("../../../migrations/0006_run_resources.sql"),
    ),
    (
        7,
        include_str!("../../../migrations/0007_syncing_status.sql"),
    ),
];

pub struct Migrator {
    dir: std::path::PathBuf,
}

impl Migrator {
    pub fn new(dir: &Path) -> Self {
        Migrator {
            dir: dir.to_path_buf(),
        }
    }

    pub async fn run(&self, db: &Db) -> DbResult<Vec<String>> {
        db.execute(
            "CREATE TABLE IF NOT EXISTS schema_migrations (
                version INTEGER PRIMARY KEY, applied_at INTEGER NOT NULL)",
            &[],
        )
        .await?;

        // (version, sql): embedded by default, overridden by on-disk files
        // when the migrations dir exists.
        let mut pending: Vec<(u64, String)> = EMBEDDED
            .iter()
            .map(|(n, sql)| (*n, sql.to_string()))
            .collect();
        if let Ok(entries) = std::fs::read_dir(&self.dir) {
            pending.clear();
            for entry in entries {
                let path = entry.map_err(|e| DbError::Sql(e.to_string()))?.path();
                let name = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("")
                    .to_string();
                if let Some(num) = name.split('_').next().and_then(|s| s.parse::<u64>().ok()) {
                    if name.ends_with(".sql") {
                        let sql = std::fs::read_to_string(&path)
                            .map_err(|e| DbError::Sql(e.to_string()))?;
                        pending.push((num, sql));
                    }
                }
            }
        }
        pending.sort_by_key(|(num, _)| *num);

        let now = unix_now();
        let mut applied = Vec::new();
        for (version, sql) in &pending {
            let rows = db
                .query(
                    "SELECT version FROM schema_migrations WHERE version = ?",
                    &[Param::Int(*version as i64)],
                )
                .await?;
            if !rows.is_empty() {
                continue;
            }
            let path_display = format!("migration v{version}");
            let statements = split_statements(sql);
            match db {
                Db::Sqlite(d) => {
                    let version = *version;
                    d.with_conn(move |conn| {
                        let tx = conn
                            .unchecked_transaction()
                            .map_err(|e| DbError::Sql(e.to_string()))?;
                        for stmt in statements {
                            tx.execute_batch(&stmt)
                                .map_err(|e| DbError::Sql(format!("in {path_display}: {e}")))?;
                        }
                        tx.execute(
                            "INSERT INTO schema_migrations (version, applied_at) VALUES (?,?)",
                            rusqlite::params![version as i64, now],
                        )
                        .map_err(|e| DbError::Sql(e.to_string()))?;
                        tx.commit().map_err(|e| DbError::Sql(e.to_string()))
                    })
                    .await?;
                }
                Db::Pg(d) => {
                    let body = statements
                        .join(";\n")
                        .replace("INTEGER PRIMARY KEY AUTOINCREMENT", "BIGSERIAL PRIMARY KEY")
                        .replace("INTEGER", "BIGINT");
                    let batch = format!("BEGIN; {body}; INSERT INTO schema_migrations (version, applied_at) VALUES ({version},{now}); COMMIT;");
                    if let Err(e) = d.simple(&batch).await {
                        let _ = d.simple("ROLLBACK").await;
                        return Err(DbError::Sql(format!("in {path_display}: {e}")));
                    }
                }
            }
            applied.push(format!("migration v{version}"));
        }
        Ok(applied)
    }
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Split on `;` — `--` comments are stripped first so a `;` inside a comment
/// cannot break a statement (our own DDL files only use `--` comments).
fn split_statements(sql: &str) -> Vec<String> {
    let mut cleaned = String::with_capacity(sql.len());
    for line in sql.lines() {
        match line.find("--") {
            Some(i) => cleaned.push_str(&line[..i]),
            None => cleaned.push_str(line),
        }
        cleaned.push('\n');
    }
    cleaned
        .split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect()
}
