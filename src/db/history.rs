use sqlx::{Executor, Sqlite, SqlitePool};

use super::{Progress, SavedRun, Version};

pub(super) async fn find_version<'a>(
    executor: impl Executor<'a, Database = Sqlite>,
    name: &str,
    revision: &str,
    version: &Version,
    excluded: bool,
) -> Result<Option<SavedRun>, sqlx::Error> {
    sqlx::query_as(
        "SELECT * FROM file_runs
         WHERE rule_name = ? AND path = ? AND size = ? AND mtime_ns = ?
         AND source <> 'cli' AND (state <> 'ignored' OR revision = ?)
         AND (state <> 'ignored' OR reason IS NOT 'excluded by filename filter' OR ?)
         ORDER BY id DESC LIMIT 1",
    )
    .bind(name)
    .bind(version.path_key())
    .bind(version.size)
    .bind(&version.mtime_ns)
    .bind(revision)
    .bind(excluded)
    .fetch_optional(executor)
    .await
}

pub(super) async fn is_produced<'a>(
    executor: impl Executor<'a, Database = Sqlite>,
    name: &str,
    version: &Version,
    any_rule: bool,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM produced_files p
         JOIN file_runs f ON f.id = p.file_run_id
         WHERE p.path = ? AND p.size = ? AND p.mtime_ns = ?
         AND (f.rule_name = ? OR ?))",
    )
    .bind(version.path_key())
    .bind(version.size)
    .bind(&version.mtime_ns)
    .bind(name)
    .bind(any_rule)
    .fetch_one(executor)
    .await
}

pub(super) async fn changed_checkpoints(
    pool: &SqlitePool,
    name: &str,
    revision: &str,
) -> Result<Vec<Progress>, sqlx::Error> {
    let rows = sqlx::query_as::<_, SavedRun>(
        "SELECT * FROM file_runs WHERE rule_name = ? AND revision = ? AND source <> 'cli'
         AND state IN ('pending', 'retryable')
         AND (current_path <> path OR current_size IS NOT size OR current_mtime_ns IS NOT mtime_ns)
         ORDER BY id",
    )
    .bind(name)
    .bind(revision)
    .fetch_all(pool)
    .await?;
    rows.into_iter().map(SavedRun::into_progress).collect()
}
