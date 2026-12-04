use std::path::{Path, PathBuf};

use regex::Regex;

use crate::{
    config::{Task, TaskKind},
    db::{self, Claim, Database, Outcome, Progress, RuleRun, SkippedStep, Source, Version, Writer},
    queue,
    tasks::{self, FailureKind, Output, TaskContext},
};

#[cfg(all(test, unix))]
mod tests;

pub(crate) struct Pipeline<'a> {
    steps: &'a [Task],
    patterns: Vec<Option<Regex>>,
    roots: &'a [PathBuf],
}

impl<'a> Pipeline<'a> {
    pub(crate) fn new(steps: &'a [Task], roots: &'a [PathBuf]) -> Result<Self, regex::Error> {
        let patterns = steps
            .iter()
            .map(|task| task.pattern.as_deref().map(Regex::new).transpose())
            .collect::<Result<_, _>>()?;
        Ok(Self {
            steps,
            patterns,
            roots,
        })
    }

    fn selected(&self, start: usize, length: usize, path: &str, removed: bool) -> Option<usize> {
        self.patterns[start..start + length]
            .iter()
            .zip(&self.steps[start..start + length])
            .position(|(pattern, task)| {
                (!removed || task.kind == TaskKind::Webhook)
                    && pattern.as_ref().is_none_or(|regex| regex.is_match(path))
            })
    }

    pub(crate) fn preview(
        &self,
        path: &str,
        start: usize,
        mut removed: bool,
    ) -> Vec<(usize, &'a Task, bool)> {
        let mut index = start;
        let mut result = Vec::new();
        let mut path_changes = false;
        let mut earlier_may_terminate = false;
        for group in self
            .steps
            .get(start..)
            .unwrap_or_default()
            .chunk_by(Task::shares_group)
        {
            let selected = self.selected(index, group.len(), path, removed);
            let selection_uncertain =
                path_changes && group.iter().any(|task| task.pattern.is_some());
            for (offset, task) in group.iter().enumerate() {
                if task.when_failed
                    || removed && task.kind != TaskKind::Webhook
                    || !(selection_uncertain || selected == Some(offset))
                    || task.is_skipped_exec()
                {
                    continue;
                }
                let conditional =
                    selection_uncertain || earlier_may_terminate && task.kind != TaskKind::Webhook;
                result.push((index + offset + 1, task, conditional));
                if task.kind == TaskKind::Remove {
                    removed = !conditional;
                    earlier_may_terminate = conditional;
                }
                path_changes |= matches!(task.kind, TaskKind::Move | TaskKind::Transcode);
            }
            index += group.len();
        }
        result.extend(
            self.steps
                .iter()
                .enumerate()
                .filter(|(_, task)| task.when_failed && !task.is_skipped_exec())
                .map(|(index, task)| (index + 1, task, false)),
        );
        result
    }

    pub(crate) async fn run(
        &self,
        db: &Database,
        rule: &RuleRun<'_>,
        version: Version,
        input_path: &Path,
        ignore: Option<&str>,
    ) -> Result<Outcome, String> {
        let progress = match db
            .claim(
                rule,
                version,
                &input_path.to_string_lossy(),
                ignore,
                self.steps.len(),
            )
            .await
            .map_err(db_error)?
        {
            Claim::Work(progress) => progress,
            Claim::Done(outcome) => return Ok(outcome),
        };
        self.execute(db, rule, progress).await
    }

    pub(crate) async fn resume(
        &self,
        db: &Database,
        rule: &RuleRun<'_>,
        progress: Progress,
    ) -> Result<Outcome, String> {
        db.attach_checkpoint(rule, progress.id)
            .await
            .map_err(db_error)?;
        if !progress.current.is_current().await {
            db.mark_file(
                progress.id,
                "stale",
                "saved output version changed or disappeared",
            )
            .await
            .map_err(db_error)?;
            return Ok(Outcome::Blocked);
        }
        self.execute(db, rule, progress).await
    }

    async fn execute(
        &self,
        db: &Database,
        rule: &RuleRun<'_>,
        mut progress: Progress,
    ) -> Result<Outcome, String> {
        // Older checkpoints lack the original match path, but a failed attempt recorded its step.
        let saved_step = if progress.match_path.is_none() {
            db.unfinished_step(progress.id).await.map_err(db_error)?
        } else {
            None
        };
        let mut next_step = progress.next_step;
        for group in self.steps[next_step..].chunk_by(Task::shares_group) {
            let first_step = next_step;
            next_step += group.len();

            let removed = progress.was_removed(rule);
            let selected = saved_step
                .filter(|step| (first_step + 1..=next_step).contains(step))
                .map_or_else(
                    || self.selected(first_step, group.len(), &progress.match_path(), removed),
                    |step| Some(step - first_step - 1),
                );
            let mut skipped = Vec::new();
            let mut result = None;
            let mut produced = None;
            for (index, task) in group.iter().enumerate() {
                let step = first_step + index + 1;
                if task.when_failed
                    || removed && task.kind != TaskKind::Webhook
                    || selected != Some(index)
                    || task.is_skipped_exec()
                {
                    let reason = match selected {
                        _ if task.when_failed => "runs only on final failure",
                        _ if removed && task.kind != TaskKind::Webhook => {
                            "pipeline terminated by remove"
                        }
                        Some(selected) if selected == index => "exec has no path",
                        Some(selected) if selected < index => "another group member was selected",
                        _ => "match did not pass",
                    };
                    skipped.push(SkippedStep {
                        step,
                        kind: task.kind.name(),
                        reason,
                    });
                    continue;
                }
                if !progress.current.is_current().await {
                    db.mark_file(
                        progress.id,
                        "retryable",
                        "saved file version changed or disappeared before task",
                    )
                    .await
                    .map_err(db_error)?;
                    return Ok(Outcome::Blocked);
                }
                let Some(attempt) = db
                    .start_task(rule, &progress, step, task.kind.name())
                    .await
                    .map_err(db_error)?
                else {
                    db.mark_file(progress.id, "retryable", "another task is using this file")
                        .await
                        .map_err(db_error)?;
                    return Ok(Outcome::Blocked);
                };
                tracing::info!(
                    rule = rule.name, step, task = task.kind.name(),
                    file = %progress.current.path.display(), "running task"
                );
                let output =
                    match tasks::run(task, &task_context(rule, &progress, self.roots)).await {
                        Ok(output) => output,
                        Err(failure) => {
                            db.task_failed(progress.id, attempt, &failure)
                                .await
                                .map_err(db_error)?;
                            let reason = format!(
                                "task {step} ({}) for {}: {}",
                                task.kind.name(),
                                progress.current.path.display(),
                                failure.message
                            );
                            if matches!(failure.kind, FailureKind::Final) {
                                self.on_failure(db, rule, &mut progress).await?;
                            }
                            return Ok(Outcome::Failed(reason));
                        }
                    };
                result = Some((attempt, output.terminate));
                produced = apply_output(db, &mut progress, task.kind, output);
                progress.ran_task = true;
            }

            progress.next_step = next_step;
            let final_step = next_step == self.steps.len();
            db.checkpoint(
                rule,
                &progress,
                &skipped,
                result,
                final_step,
                produced.as_ref(),
            )
            .await
            .map_err(db_error)?;
        }

        Ok(if progress.was_removed(rule) {
            Outcome::Terminated
        } else if progress.ran_task {
            Outcome::Completed
        } else {
            Outcome::Ignored
        })
    }

    async fn on_failure(
        &self,
        db: &Database,
        rule: &RuleRun<'_>,
        progress: &mut Progress,
    ) -> Result<(), String> {
        let mut start = 0;
        for group in self.steps.chunk_by(Task::shares_group) {
            let first = start;
            start += group.len();
            if !group[0].when_failed {
                continue;
            }
            let Some(index) = self.selected(first, group.len(), &progress.match_path(), false)
            else {
                continue;
            };
            let task = &group[index];
            if task.is_skipped_exec()
                || task.kind.needs_file()
                    && (progress.current.size.is_none() || !progress.current.is_current().await)
            {
                continue;
            }
            let step = first + index + 1;
            let Some(attempt) = db
                .start_failure_task(rule, progress, step, task.kind.name())
                .await
                .map_err(db_error)?
            else {
                tracing::warn!(rule = rule.name, step, file = %progress.current.path.display(), "failure task skipped because another task is using the path");
                continue;
            };
            match tasks::run(task, &task_context(rule, progress, self.roots)).await {
                Ok(output) => {
                    let state = if output.terminate {
                        "terminated"
                    } else {
                        "passed"
                    };
                    let produces = apply_output(db, progress, task.kind, output);
                    db.finish_failure_task(progress, attempt, state, None, produces.as_ref())
                        .await
                        .map_err(db_error)?;
                }
                Err(error) => {
                    tracing::warn!(rule = rule.name, step, error = %error.message, "failure task did not complete");
                    db.finish_failure_task(
                        progress,
                        attempt,
                        "failed",
                        Some(&error.message),
                        error.produced.as_deref(),
                    )
                    .await
                    .map_err(db_error)?;
                }
            }
        }
        Ok(())
    }
}

fn task_context<'a>(
    rule: &'a RuleRun<'_>,
    progress: &'a Progress,
    roots: &'a [PathBuf],
) -> TaskContext<'a> {
    TaskContext {
        current: &progress.current,
        trigger: rule
            .event
            .map_or_else(|| rule.source.name(), crate::config::Event::name),
        rule: rule.name,
        move_to: progress.move_to.as_deref(),
        roots,
    }
}

fn apply_output(
    db: &Database,
    progress: &mut Progress,
    kind: TaskKind,
    output: Output,
) -> Option<Version> {
    if output.removed_source {
        db.note_removal(progress.current.path.clone());
    }
    if matches!(kind, TaskKind::Move | TaskKind::Rclone) {
        progress.move_to = None;
    } else if let Some(move_to) = output.move_to {
        progress.move_to = Some(move_to);
    }
    if output.terminate {
        progress.current = Version::removed(progress.current.path.clone());
    } else if output.replace_current
        && let Some(file) = &output.file
    {
        if file.path != progress.current.path {
            progress.match_path = Some(file.path.to_string_lossy().into_owned());
        }
        progress.current = file.clone();
    }
    output.file
}

pub async fn run_anonymous(database: &Path, path: PathBuf, task: Task) -> Result<(), String> {
    if task.when_failed {
        return Err("when_failed requires a rule with a regular task".into());
    }
    let mut errors = Vec::new();
    let mut warnings = Vec::new();
    task.validate("run", &mut errors, &mut warnings);
    if !errors.is_empty() {
        return Err(errors.join("\n"));
    }
    for warning in warnings {
        tracing::warn!("{warning}");
    }

    let plan = crate::helper::files::ScanPlan {
        roots: vec![path],
        recursive: true,
        filter: Default::default(),
    };
    let pipeline =
        Pipeline::new(std::slice::from_ref(&task), &plan.roots).map_err(|err| err.to_string())?;
    let revision = db::revision(&task)?;
    let writer = Writer::open(database, true).await?;
    let run = writer
        .db
        .start_rule("run", &revision, Source::Cli, None)
        .await
        .map_err(db_error)?;
    let (totals, errors) = if task.rclone_directory_mode().is_some() {
        queue::rclone_directory(&run, &plan.roots[0], None, std::slice::from_ref(&task)).await
    } else {
        queue::scan(&writer.db, &pipeline, &run, &plan).await
    };
    let reason = (!errors.is_empty()).then(|| errors.join("\n"));
    writer
        .db
        .end_rule(&run, totals, reason.as_deref())
        .await
        .map_err(db_error)?;
    reason.map_or(Ok(()), Err)
}

fn db_error(err: sqlx::Error) -> String {
    format!("could not write processing history: {err}")
}
