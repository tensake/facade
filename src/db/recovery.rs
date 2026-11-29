use std::collections::HashMap;

use super::{Database, SavedRun, Version};

pub(super) const MARK_FILE: &str =
    "UPDATE file_runs SET state = ?, updated_at = unixepoch(), reason = ?
    WHERE id = ? AND state IN ('pending', 'retryable')";

impl Database {
    pub(super) async fn recover(&self, standalone: bool) -> Result<(), sqlx::Error> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        sqlx::query(
            "UPDATE task_runs SET state = 'interrupted', finished_at = unixepoch(),
            reason = 'process stopped during this task; outcome unknown'
            WHERE state = 'running' AND file_run_id IN
                (SELECT id FROM file_runs WHERE (source = 'cli') = ?)",
        )
        .bind(standalone)
        .execute(&mut *tx)
        .await?;
        sqlx::query("UPDATE file_runs SET state = 'interrupted', updated_at = unixepoch(),
            reason = CASE WHEN state = 'running' THEN 'task outcome unknown; explicit retry required'
                ELSE 'standalone run stopped before completion' END
            WHERE (source = 'cli') = ? AND (state = 'running' OR (? AND state IN ('pending', 'retryable')))")
            .bind(standalone).bind(standalone).execute(&mut *tx).await?;
        sqlx::query(
            "UPDATE rule_runs SET state = 'interrupted', finished_at = unixepoch(),
            reason = 'process stopped before the rule run finished'
            WHERE state = 'running' AND (source = 'cli') = ?",
        )
        .bind(standalone)
        .execute(&mut *tx)
        .await?;
        tx.commit().await
    }

    pub(crate) async fn audit(
        &self,
        revisions: &HashMap<String, String>,
    ) -> Result<(), sqlx::Error> {
        let saved = sqlx::query_as::<_, SavedRun>(
            "SELECT id, state, rule_name, revision, current_path, size,
            current_size, current_mtime_ns, match_path, next_step, ran_task, move_to FROM file_runs
            WHERE source <> 'cli' AND state IN ('pending', 'retryable')",
        )
        .fetch_all(&self.pool)
        .await?;
        let mut stale = Vec::new();
        for row in saved {
            let current =
                Version::from_row(row.current_path, row.current_size, row.current_mtime_ns);
            let reason = match revisions.get(&row.rule_name) {
                None => "rule is no longer configured",
                Some(revision) if revision != &row.revision => "rule revision changed",
                Some(_) if row.size.is_none() && current.size.is_none() => {
                    "delete event cannot be replayed after restart"
                }
                Some(_) if !current.is_current().await => {
                    "saved file version changed or disappeared"
                }
                _ => continue,
            };
            stale.push((row.id, reason));
        }
        if stale.is_empty() {
            return Ok(());
        }
        let mut tx = self.pool.begin().await?;
        for (id, reason) in stale {
            sqlx::query(MARK_FILE)
                .bind("stale")
                .bind(reason)
                .bind(id)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await
    }
}
