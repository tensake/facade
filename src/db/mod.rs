mod connection;
mod history;
mod preview;
mod recovery;
mod retry;
mod schema;
mod status;
mod types;

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use sqlx::{Sqlite, SqlitePool, Transaction};

use crate::config::Event;
use crate::tasks::Failure;

pub use connection::path_for_config;
pub(crate) use connection::{Writer, preview_paths, revision};
use history::{find_version, is_produced};
pub(crate) use preview::{PreviewCandidate, PreviewHistory};
pub use status::status;
use types::SavedRun;
pub(crate) use types::{Claim, Outcome, Progress, RuleRun, SkippedStep, Source, Totals, Version};

#[derive(Clone)]
pub(crate) struct Database {
    pool: SqlitePool,
    history_files: Arc<[PathBuf]>,
    recent_removals: Arc<Mutex<HashMap<PathBuf, Instant>>>,
}

impl Database {
    pub(crate) fn owns_path(&self, path: &Path) -> bool {
        self.history_files.iter().any(|history| history == path)
    }

    pub(crate) fn note_removal(&self, path: PathBuf) {
        let mut removals = self
            .recent_removals
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let now = Instant::now();
        removals.retain(|_, expires| *expires > now);
        removals.insert(path, now + Duration::from_secs(15));
    }

    pub(crate) fn clear_removal(&self, path: &Path) {
        self.recent_removals
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .remove(path);
    }

    pub(crate) fn owns_removal(&self, path: &Path) -> bool {
        self.recent_removals
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .get(path)
            .is_some_and(|expires| *expires > Instant::now())
    }

    pub(crate) async fn active_path(&self, version: &Version) -> Result<bool, sqlx::Error> {
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM file_runs f JOIN task_runs t ON t.file_run_id = f.id
                WHERE t.state = 'running' AND f.current_path = ?)",
        )
        .bind(version.path_key())
        .fetch_one(&self.pool)
        .await
    }

    pub(crate) async fn start_rule<'a>(
        &self,
        name: &'a str,
        revision: &'a str,
        source: Source,
        event: Option<Event>,
    ) -> Result<RuleRun<'a>, sqlx::Error> {
        let id = sqlx::query(
            "INSERT INTO rule_runs (rule_name, revision, source, watch_event, state)
            VALUES (?, ?, ?, ?, 'running')",
        )
        .bind(name)
        .bind(revision)
        .bind(source.name())
        .bind(event.map(Event::name))
        .execute(&self.pool)
        .await?
        .last_insert_rowid();
        Ok(RuleRun {
            id,
            name,
            revision,
            source,
            event,
        })
    }

    pub(crate) async fn end_rule(
        &self,
        run: &RuleRun<'_>,
        totals: Totals,
        reason: Option<&str>,
    ) -> Result<(), sqlx::Error> {
        let state = if reason.is_some() {
            "failed"
        } else {
            "completed"
        };
        sqlx::query(
            "UPDATE rule_runs SET state = ?, finished_at = unixepoch(), completed_files = ?,
            ignored_files = ?, skipped_files = ?, blocked_files = ?, reason = ? WHERE id = ?",
        )
        .bind(state)
        .bind(totals.completed)
        .bind(totals.ignored)
        .bind(totals.skipped)
        .bind(totals.blocked)
        .bind(reason)
        .bind(run.id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub(crate) async fn last_cron_run(
        &self,
        name: &str,
        revision: &str,
    ) -> Result<Option<i64>, sqlx::Error> {
        sqlx::query_scalar(
            "SELECT started_at FROM rule_runs
            WHERE rule_name = ? AND revision = ? AND source = 'cron' AND state = 'completed'
            ORDER BY started_at DESC LIMIT 1",
        )
        .bind(name)
        .bind(revision)
        .fetch_optional(&self.pool)
        .await
    }

    pub(crate) async fn claim(
        &self,
        run: &RuleRun<'_>,
        version: Version,
        match_path: &str,
        mut ignore: Option<&str>,
        task_count: usize,
    ) -> Result<Claim, sqlx::Error> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let path = version.path_key();
        if run.source != Source::Cli && version.size.is_some() {
            sqlx::query(
                "UPDATE file_runs SET state = 'stale', updated_at = unixepoch(),
                reason = 'input file version changed' WHERE rule_name = ? AND path = ?
                AND source <> 'cli' AND state IN ('pending', 'retryable')
                AND current_path = path AND current_size IS size AND current_mtime_ns IS mtime_ns
                AND (size IS NOT ? OR mtime_ns IS NOT ?)",
            )
            .bind(run.name)
            .bind(&path)
            .bind(version.size)
            .bind(&version.mtime_ns)
            .execute(&mut *tx)
            .await?;
            let saved =
                find_version(&mut *tx, run.name, run.revision, &version, ignore.is_some()).await?;
            if let Some(row) = saved {
                let result = match row.state.as_str() {
                    "pending" | "retryable" if row.revision != run.revision => {
                        sqlx::query(
                            "UPDATE file_runs SET state = 'stale', updated_at = unixepoch(),
                            reason = 'rule revision changed' WHERE id = ?",
                        )
                        .bind(row.id)
                        .execute(&mut *tx)
                        .await?;
                        Claim::Done(Outcome::Blocked)
                    }
                    "pending" | "retryable" if ignore.is_none() => {
                        sqlx::query(
                            "UPDATE file_runs SET last_rule_run_id = ?, updated_at = unixepoch()
                            WHERE id = ?",
                        )
                        .bind(run.id)
                        .bind(row.id)
                        .execute(&mut *tx)
                        .await?;
                        Claim::Work(row.into_progress()?)
                    }
                    "pending" | "retryable" | "running" | "interrupted" | "stale" => {
                        Claim::Done(Outcome::Blocked)
                    }
                    _ => Claim::Done(Outcome::Skipped),
                };
                tx.commit().await?;
                return Ok(result);
            }
            if ignore.is_none() {
                let produced = is_produced(
                    &mut *tx,
                    run.name,
                    &version,
                    matches!(run.source, Source::Watch | Source::Startup),
                )
                .await?;
                if produced {
                    ignore = Some("file version was produced by Facade");
                }
            }
        }
        let display = version.path.to_string_lossy();
        let state = if ignore.is_some() {
            "ignored"
        } else {
            "pending"
        };
        let id = sqlx::query("INSERT INTO file_runs (first_rule_run_id, last_rule_run_id, rule_name, revision,
            source, path, path_display, size, mtime_ns, current_path, current_path_display, current_size,
            current_mtime_ns, match_path, state, reason, task_count) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)")
            .bind(run.id).bind(run.id).bind(run.name).bind(run.revision).bind(run.source.name())
            .bind(&path).bind(display.as_ref()).bind(version.size).bind(&version.mtime_ns)
            .bind(&path).bind(display.as_ref()).bind(version.size).bind(&version.mtime_ns)
            .bind(match_path).bind(state).bind(ignore).bind(task_count as i64).execute(&mut *tx).await?.last_insert_rowid();
        tx.commit().await?;
        if ignore.is_some() {
            Ok(Claim::Done(Outcome::Ignored))
        } else {
            Ok(Claim::Work(Progress {
                id,
                next_step: 0,
                ran_task: false,
                current: version,
                match_path: Some(match_path.into()),
                move_to: None,
            }))
        }
    }

    pub(crate) async fn mark_file(
        &self,
        id: i64,
        state: &str,
        reason: &str,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(recovery::MARK_FILE)
            .bind(state)
            .bind(reason)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub(crate) async fn start_task(
        &self,
        run: &RuleRun<'_>,
        progress: &Progress,
        step: usize,
        kind: &str,
    ) -> Result<Option<i64>, sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        let claimed = sqlx::query(
            "UPDATE file_runs SET state = 'running', reason = NULL, updated_at = unixepoch()
            WHERE id = ? AND state IN ('pending', 'retryable')
            AND NOT EXISTS (SELECT 1 FROM file_runs f JOIN task_runs t ON t.file_run_id = f.id
                WHERE t.state = 'running' AND f.current_path = ?)",
        )
        .bind(progress.id)
        .bind(progress.current.path_key())
        .execute(&mut *tx)
        .await?;
        if claimed.rows_affected() == 0 {
            return Ok(None);
        }
        let id = sqlx::query(
            "INSERT INTO task_runs (file_run_id, rule_run_id, step, kind, state)
            VALUES (?, ?, ?, ?, 'running')",
        )
        .bind(progress.id)
        .bind(run.id)
        .bind(step as i64)
        .bind(kind)
        .execute(&mut *tx)
        .await?
        .last_insert_rowid();
        tx.commit().await?;
        Ok(Some(id))
    }

    pub(crate) async fn changed_checkpoints(
        &self,
        run: &RuleRun<'_>,
    ) -> Result<Vec<Progress>, sqlx::Error> {
        history::changed_checkpoints(&self.pool, run.name, run.revision).await
    }

    pub(crate) async fn unfinished_step(
        &self,
        file_run: i64,
    ) -> Result<Option<usize>, sqlx::Error> {
        let step = sqlx::query_scalar::<_, i64>(
            "SELECT step FROM task_runs WHERE file_run_id = ? AND state IN ('interrupted', 'retryable')
             ORDER BY id DESC LIMIT 1",
        )
        .bind(file_run)
        .fetch_optional(&self.pool)
        .await?;
        step.map(usize::try_from)
            .transpose()
            .map_err(|err| sqlx::Error::Protocol(err.to_string()))
    }

    pub(crate) async fn attach_checkpoint(
        &self,
        run: &RuleRun<'_>,
        id: i64,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "UPDATE file_runs SET last_rule_run_id = ?, updated_at = unixepoch() WHERE id = ?",
        )
        .bind(run.id)
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub(crate) async fn task_failed(
        &self,
        file_run: i64,
        attempt: i64,
        failure: &Failure,
    ) -> Result<(), sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        let state = failure.kind.state();
        finish_attempt(&mut tx, attempt, state, Some(&failure.message)).await?;
        sqlx::query(
            "UPDATE file_runs SET state = ?, reason = ?, updated_at = unixepoch() WHERE id = ?",
        )
        .bind(state)
        .bind(&failure.message)
        .bind(file_run)
        .execute(&mut *tx)
        .await?;
        if let Some(output) = &failure.produced {
            record_product(&mut tx, file_run, output).await?;
        }
        tx.commit().await
    }

    pub(crate) async fn start_failure_task(
        &self,
        run: &RuleRun<'_>,
        progress: &Progress,
        step: usize,
        kind: &str,
    ) -> Result<Option<i64>, sqlx::Error> {
        sqlx::query_scalar(
            "INSERT INTO task_runs (file_run_id, rule_run_id, step, kind, state)
             SELECT ?, ?, ?, ?, 'running' WHERE NOT EXISTS
               (SELECT 1 FROM file_runs f JOIN task_runs t ON t.file_run_id = f.id
                WHERE t.state = 'running' AND f.current_path = ?)
             RETURNING id",
        )
        .bind(progress.id)
        .bind(run.id)
        .bind(step as i64)
        .bind(kind)
        .bind(progress.current.path_key())
        .fetch_optional(&self.pool)
        .await
    }

    pub(crate) async fn finish_failure_task(
        &self,
        progress: &Progress,
        attempt: i64,
        state: &str,
        reason: Option<&str>,
        produced: Option<&Version>,
    ) -> Result<(), sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        finish_attempt(&mut tx, attempt, state, reason).await?;
        if let Some(output) = produced {
            record_product(&mut tx, progress.id, output).await?;
        }
        let current = &progress.current;
        sqlx::query(
            "UPDATE file_runs SET current_path = ?, current_path_display = ?, current_size = ?,
             current_mtime_ns = ?, match_path = ?, move_to = ?, updated_at = unixepoch() WHERE id = ?",
        )
        .bind(current.path_key())
        .bind(current.path.to_string_lossy().as_ref())
        .bind(current.size)
        .bind(&current.mtime_ns)
        .bind(&progress.match_path)
        .bind(&progress.move_to)
        .bind(progress.id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await
    }

    pub(crate) async fn checkpoint(
        &self,
        run: &RuleRun<'_>,
        progress: &Progress,
        skipped: &[SkippedStep],
        task: Option<(i64, bool)>,
        final_step: bool,
        produced: Option<&Version>,
    ) -> Result<(), sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        let (state, reason) = if !final_step {
            ("pending", None)
        } else if progress.was_removed(run) {
            ("terminated", None)
        } else if progress.ran_task {
            ("completed", None)
        } else {
            ("ignored", Some("no task selected for this file"))
        };
        if let Some((id, terminate)) = task {
            let state = if terminate { "terminated" } else { "passed" };
            finish_attempt(&mut tx, id, state, None).await?;
        }
        for step in skipped {
            sqlx::query("INSERT INTO task_runs (file_run_id, rule_run_id, step, kind, state, finished_at, reason)
                VALUES (?, ?, ?, ?, 'skipped', unixepoch(), ?)")
                .bind(progress.id).bind(run.id).bind(step.step as i64).bind(step.kind).bind(step.reason)
                .execute(&mut *tx).await?;
        }
        let current = &progress.current;
        if let Some(output) = produced {
            record_product(&mut tx, progress.id, output).await?;
        }
        sqlx::query("UPDATE file_runs SET state = ?, reason = ?, current_path = ?, current_path_display = ?,
            current_size = ?, current_mtime_ns = ?, match_path = ?, next_step = ?, ran_task = ?, move_to = ?, updated_at = unixepoch()
            WHERE id = ?")
            .bind(state).bind(reason).bind(current.path_key()).bind(current.path.to_string_lossy().as_ref())
            .bind(current.size).bind(&current.mtime_ns).bind(&progress.match_path).bind(progress.next_step as i64)
            .bind(progress.ran_task).bind(&progress.move_to).bind(progress.id).execute(&mut *tx).await?;
        tx.commit().await
    }
}

async fn finish_attempt(
    tx: &mut Transaction<'_, Sqlite>,
    attempt: i64,
    state: &str,
    reason: Option<&str>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE task_runs SET state = ?, reason = ?, finished_at = unixepoch() WHERE id = ?",
    )
    .bind(state)
    .bind(reason)
    .bind(attempt)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn record_product(
    tx: &mut Transaction<'_, Sqlite>,
    id: i64,
    version: &Version,
) -> Result<(), sqlx::Error> {
    if let (Some(size), Some(mtime)) = (version.size, &version.mtime_ns) {
        sqlx::query(
            "INSERT INTO produced_files (path, size, mtime_ns, file_run_id)
            VALUES (?, ?, ?, ?) ON CONFLICT (path, size, mtime_ns) DO NOTHING",
        )
        .bind(version.path_key())
        .bind(size)
        .bind(mtime)
        .bind(id)
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}
