use std::path::Path;

use super::preview::read_only;

#[derive(sqlx::FromRow)]
struct RuleSummary {
    id: i64,
    rule_name: String,
    source: String,
    watch_event: Option<String>,
    state: String,
    started: String,
    completed_files: i64,
    ignored_files: i64,
    skipped_files: i64,
    blocked_files: i64,
    reason: Option<String>,
}

#[derive(sqlx::FromRow)]
struct FileSummary {
    id: i64,
    rule_name: String,
    path_display: String,
    state: String,
    next_step: i64,
    task_count: i64,
    task_step: Option<i64>,
    reason: Option<String>,
}

pub async fn status(path: &Path) -> Result<String, String> {
    let (pool, version) = read_only(path).await?;

    let rules = sqlx::query_as::<_, RuleSummary>(
        "SELECT id, rule_name, source, watch_event, state,
        strftime('%Y-%m-%dT%H:%M:%SZ', started_at, 'unixepoch') AS started,
        completed_files, ignored_files, skipped_files, blocked_files, reason
        FROM rule_runs ORDER BY id DESC LIMIT 20",
    )
    .fetch_all(&pool)
    .await
    .map_err(db_error)?;
    let files = sqlx::query_as::<_, FileSummary>("SELECT f.id, f.rule_name, f.path_display, f.state,
        f.next_step, f.task_count, f.reason, (SELECT t.step FROM task_runs t WHERE t.file_run_id = f.id
            AND t.state = f.state AND t.state IN ('running', 'interrupted') ORDER BY t.id DESC LIMIT 1) AS task_step
        FROM file_runs f WHERE f.state IN ('pending', 'running', 'retryable', 'interrupted', 'stale')
        OR f.id IN (SELECT id FROM file_runs ORDER BY id DESC LIMIT 20)
        ORDER BY f.id DESC").fetch_all(&pool).await.map_err(db_error)?;

    let mut lines = vec![
        format!("Database {} (schema {version})", path.display()),
        String::from("Recent rule runs"),
    ];
    for rule in rules {
        let mut source = rule.source;
        if let Some(event) = rule.watch_event {
            source.push('/');
            source.push_str(&event);
        }
        lines.push(format!(
            "  #{} {} {} {} {} | completed {} | ignored {} | skipped {} | blocked {}{}",
            rule.id,
            rule.started,
            rule.rule_name,
            source,
            rule.state,
            rule.completed_files,
            rule.ignored_files,
            rule.skipped_files,
            rule.blocked_files,
            reason_suffix(rule.reason)
        ));
    }
    lines.push(String::from("Recent and unfinished file runs"));
    for file in files {
        let step = file.task_step.map_or_else(
            || format!("{}/{} steps accounted for", file.next_step, file.task_count),
            |step| format!("task {step} of {}", file.task_count),
        );
        lines.push(format!(
            "  #{} {} {:?} {} ({}){}",
            file.id,
            file.rule_name,
            file.path_display,
            file.state,
            step,
            reason_suffix(file.reason)
        ));
    }
    Ok(lines.join("\n"))
}

fn reason_suffix(reason: Option<String>) -> String {
    reason.map_or_else(String::new, |reason| format!(" | {reason:?}"))
}

fn db_error(err: sqlx::Error) -> String {
    err.to_string()
}
