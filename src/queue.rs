use std::path::{Path, PathBuf};

use tokio::sync::{mpsc, oneshot};

use crate::{
    config::{Event, Exclude, Rule, Task},
    db::{Database, Outcome, RuleRun, Source, Totals, Version},
    helper::{
        files::{self, ScanPlan},
        filter::IgnoreCache,
        watcher::Change,
    },
    pipeline::Pipeline,
    tasks::{self, TaskContext},
};

const CAPACITY: usize = 64;

pub(crate) enum Job {
    Scan(Source, Option<oneshot::Sender<bool>>),
    File {
        path: PathBuf,
        root: PathBuf,
        input_path: PathBuf,
        change: Change,
    },
    Retry(i64, Option<Event>),
}

pub(crate) fn channel() -> (mpsc::Sender<Job>, mpsc::Receiver<Job>) {
    mpsc::channel(CAPACITY)
}

pub(crate) async fn run(
    db: &Database,
    name: &str,
    rule: &Rule,
    revision: &str,
    scan_plan: &ScanPlan,
    mut queue: mpsc::Receiver<Job>,
) -> Result<(), String> {
    let pipeline = Pipeline::new(&rule.tasks, &scan_plan.roots).map_err(|err| err.to_string())?;

    while let Some(job) = queue.recv().await {
        let (source, event) = match &job {
            Job::Scan(source, _) => (*source, None),
            Job::File { change, .. } => (Source::Watch, Some(change.event)),
            Job::Retry(_, Some(event)) => (Source::Watch, Some(*event)),
            Job::Retry(_, None) => (Source::Trigger, None),
        };
        let mut completed = None;
        let run = db
            .start_rule(name, revision, source, event)
            .await
            .map_err(db_error)?;
        let (totals, errors) = match job {
            Job::Scan(_, finished) => {
                completed = finished;
                tracing::info!(rule = name, source = source.name(), "running rule scan");
                if rule.directory_rclone().is_some() {
                    rclone_directory(
                        &run,
                        &scan_plan.roots[0],
                        rule.exclude.as_ref(),
                        &rule.tasks,
                    )
                    .await
                } else {
                    scan(db, &pipeline, &run, scan_plan).await
                }
            }
            Job::File {
                path,
                root,
                input_path,
                change,
            } => match IgnoreCache::default().excludes(&scan_plan.filter, &root, &path) {
                Ok(true) => (
                    Totals {
                        skipped: 1,
                        ..Totals::default()
                    },
                    Vec::new(),
                ),
                Ok(false) => watched_file(db, &pipeline, &run, path, input_path, change).await,
                Err(err) => (Totals::default(), vec![err]),
            },
            Job::Retry(id, _) => match retry(db, &pipeline, &run, id).await {
                Ok(outcome) => {
                    let mut totals = Totals::default();
                    let mut errors = Vec::new();
                    record_outcome(&mut totals, &mut errors, outcome);
                    (totals, errors)
                }
                Err(err) => (Totals::default(), vec![err]),
            },
        };
        for error in &errors {
            tracing::warn!(rule = name, "{error}");
        }
        let reason = (!errors.is_empty()).then(|| errors.join("\n"));
        let unsettled = totals.unsettled;
        db.end_rule(&run, totals, reason.as_deref())
            .await
            .map_err(db_error)?;
        if let Some(finished) = completed {
            let _ = finished.send(unsettled);
        }
    }
    Ok(())
}

pub(crate) async fn rclone_directory(
    run: &RuleRun<'_>,
    root: &Path,
    exclude: Option<&Exclude>,
    tasks: &[Task],
) -> (Totals, Vec<String>) {
    let (transfer, webhooks) = tasks
        .split_first()
        .expect("validated directory rclone rule");
    let transfer_error = tasks::run_rclone_directory(transfer, root, exclude, false)
        .await
        .err();
    let failed = transfer_error.is_some();
    let mut errors: Vec<_> = transfer_error
        .into_iter()
        .map(|failure| failure.message)
        .collect();
    let source = Version::removed(root.to_owned());
    let context = TaskContext {
        current: &source,
        trigger: run.source.name(),
        rule: run.name,
        move_to: None,
        roots: &[],
    };
    for task in webhooks.iter().filter(|task| task.when_failed == failed) {
        if let Err(failure) = tasks::run(task, &context).await {
            errors.push(failure.message);
        }
    }
    (Totals::default(), errors)
}

pub(crate) async fn scan(
    db: &Database,
    pipeline: &Pipeline<'_>,
    run: &RuleRun<'_>,
    plan: &ScanPlan,
) -> (Totals, Vec<String>) {
    let mut totals = Totals::default();
    let scan = match files::scan(plan.clone(), run.source == Source::Cli).await {
        Ok(scan) => scan,
        Err(err) => return (totals, vec![err]),
    };
    let mut errors = scan.errors;
    if run.source != Source::Cli {
        let checkpoints = match db.changed_checkpoints(run).await {
            Ok(checkpoints) => checkpoints,
            Err(err) => {
                errors.push(db_error(err));
                return (totals, errors);
            }
        };
        for checkpoint in checkpoints {
            match pipeline.resume(db, run, checkpoint).await {
                Ok(outcome) => record_outcome(&mut totals, &mut errors, outcome),
                Err(err) => {
                    errors.push(err);
                    return (totals, errors);
                }
            }
        }
    }
    let candidates = scan.files.into_iter().map(|path| (path, None)).chain(
        scan.ignored
            .into_iter()
            .map(|path| (path, Some("excluded by filename filter"))),
    );
    for (path, ignore) in candidates {
        let version = match Version::read(path.clone()).await {
            Ok(version) => version,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                totals.record(Outcome::Skipped);
                continue;
            }
            Err(err) => {
                errors.push(format!("could not inspect {}: {err}", path.display()));
                continue;
            }
        };
        if db.owns_path(&version.path) {
            continue;
        }
        if ignore.is_none()
            && matches!(run.source, Source::Cron | Source::Startup)
            && let Some(modified) = &version.mtime_ns
            && !files::scan_ready(&version.path, modified).await
        {
            totals.unsettled = true;
            totals.record(Outcome::Skipped);
            continue;
        }
        match pipeline.run(db, run, version, &path, ignore).await {
            Ok(outcome) => record_outcome(&mut totals, &mut errors, outcome),
            Err(err) => {
                errors.push(err);
                break;
            }
        }
    }
    (totals, errors)
}

async fn retry(
    db: &Database,
    pipeline: &Pipeline<'_>,
    run: &RuleRun<'_>,
    id: i64,
) -> Result<Outcome, String> {
    let target = db.retry_target(id).await?;
    if target.rule != run.name || target.revision != run.revision {
        return Err(format!(
            "file run #{id} cannot resume: rule revision changed"
        ));
    }
    db.allow_retry(run, id).await?;
    pipeline.resume(db, run, target.progress).await
}

async fn watched_file(
    db: &Database,
    pipeline: &Pipeline<'_>,
    run: &RuleRun<'_>,
    path: PathBuf,
    input_path: PathBuf,
    change: Change,
) -> (Totals, Vec<String>) {
    let mut totals = Totals::default();
    let mut errors = Vec::new();
    if !change.is_current(&path).await {
        totals.record(Outcome::Skipped);
        return (totals, Vec::new());
    }
    tracing::info!(rule = run.name, event = ?change.event, file = %path.display(), "running watch event");
    let version = if change.event == Event::Delete {
        Version::removed(path.clone())
    } else {
        match Version::read(path.clone()).await {
            Ok(version) => version,
            Err(err) => {
                return (
                    totals,
                    vec![format!("could not inspect {}: {err}", path.display())],
                );
            }
        }
    };
    match db.active_path(&version).await {
        Ok(true) => {
            totals.record(Outcome::Skipped);
            return (totals, errors);
        }
        Ok(false) => {}
        Err(err) => return (totals, vec![db_error(err)]),
    }
    match pipeline.run(db, run, version, &input_path, None).await {
        Ok(outcome) => {
            record_outcome(&mut totals, &mut errors, outcome);
            (totals, errors)
        }
        Err(err) => (totals, vec![err]),
    }
}

fn record_outcome(totals: &mut Totals, errors: &mut Vec<String>, outcome: Outcome) {
    if let Outcome::Failed(message) = outcome {
        totals.blocked += 1;
        errors.push(message);
    } else {
        totals.record(outcome);
    }
}

fn db_error(err: sqlx::Error) -> String {
    format!("could not write rule history: {err}")
}
