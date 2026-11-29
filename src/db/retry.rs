use crate::config::Event;

use super::{Database, Progress, RuleRun, SavedRun};

pub(crate) struct RetryTarget {
    pub(crate) rule: String,
    pub(crate) revision: String,
    pub(crate) event: Option<Event>,
    pub(crate) progress: Progress,
}

impl Database {
    pub(crate) async fn retry_target(&self, id: i64) -> Result<RetryTarget, String> {
        let row = sqlx::query_as::<_, SavedRun>(
            "SELECT id, state, rule_name, revision, current_path, current_size, current_mtime_ns,
             match_path, next_step, ran_task, move_to FROM file_runs WHERE id = ? AND source <> 'cli'",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|err| err.to_string())?
        .ok_or_else(|| format!("no retryable daemon file run #{id}"))?;
        if !matches!(row.state.as_str(), "interrupted" | "retryable") {
            return Err(format!("file run #{id} is {}", row.state));
        }
        let event = sqlx::query_scalar::<_, Option<String>>(
            "SELECT r.watch_event FROM file_runs f JOIN rule_runs r ON r.id = f.first_rule_run_id WHERE f.id = ?",
        )
        .bind(id).fetch_one(&self.pool).await.map_err(|err| err.to_string())?;
        let event = match event.as_deref() {
            Some("new") => Some(Event::New),
            Some("edit") => Some(Event::Edit),
            Some("delete") => Some(Event::Delete),
            _ => None,
        };
        let rule = row.rule_name.clone();
        let revision = row.revision.clone();
        let progress = row.into_progress().map_err(|err| err.to_string())?;
        if !progress.current.is_current().await {
            return Err(format!(
                "file run #{id} cannot resume: saved file changed or disappeared"
            ));
        }
        Ok(RetryTarget {
            rule,
            revision,
            event,
            progress,
        })
    }

    pub(crate) async fn allow_retry(&self, run: &RuleRun<'_>, id: i64) -> Result<(), String> {
        let result = sqlx::query(
            "UPDATE file_runs SET state = 'pending', last_rule_run_id = ?, updated_at = unixepoch()
             WHERE id = ? AND rule_name = ? AND revision = ? AND state IN ('interrupted', 'retryable')",
        )
        .bind(run.id).bind(id).bind(run.name).bind(run.revision)
        .execute(&self.pool).await.map_err(|err| err.to_string())?;
        if result.rows_affected() != 1 {
            return Err(format!("file run #{id} is no longer eligible for retry"));
        }
        Ok(())
    }
}
