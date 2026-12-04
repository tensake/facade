use std::{
    fmt::Write as _,
    path::{Path, PathBuf},
};

use crate::{
    config::{Config, Rule, Task, TaskKind},
    db::{self, Version},
    helper::files::{self, ScanPlan},
    pipeline::Pipeline,
    tasks,
};

pub(crate) async fn report(
    config: &Config,
    config_path: &Path,
    name: Option<&str>,
) -> Result<String, String> {
    let mut out = String::new();
    let db_path = db::path_for_config(config_path);
    let history = if name.is_some() {
        db::PreviewHistory::open(&db_path).await?
    } else {
        None
    };
    let internal_paths = db::preview_paths(&db_path).await?;
    if let Some(name) = name {
        let rule = config
            .rules
            .get(name)
            .ok_or_else(|| format!("unknown rule {name:?}"))?;
        preview_rule(
            &mut out,
            &internal_paths,
            history.as_ref(),
            name,
            rule,
            true,
        )
        .await?;
    } else {
        for (name, rule) in &config.rules {
            preview_rule(
                &mut out,
                &internal_paths,
                history.as_ref(),
                name,
                rule,
                false,
            )
            .await?;
        }
    }
    Ok(out.trim_end().to_owned())
}

async fn preview_rule(
    out: &mut String,
    internal_paths: &[PathBuf],
    history: Option<&db::PreviewHistory>,
    name: &str,
    rule: &Rule,
    details: bool,
) -> Result<(), String> {
    if let Some(task) = rule.directory_rclone() {
        let mode = task.rclone_directory_mode().expect("directory rclone mode");
        let root = Path::new(&rule.path[0]);
        let dest = task
            .options
            .get("dest")
            .and_then(toml::Value::as_str)
            .expect("validated destination");
        let _ = writeln!(
            out,
            "Rule {name:?}: rclone {mode} {} -> {dest}",
            root.display()
        );
        if details {
            let result = tasks::run_rclone_directory(task, root, rule.exclude.as_ref(), true)
                .await
                .map_err(|failure| failure.message)?;
            if mode == "sync" {
                out.push_str("  - destination-only file may be deleted\n");
            }
            out.push_str(&result);
        } else {
            tasks::rclone_source_directory(root)
                .await
                .map_err(|failure| failure.message)?;
        }
        return Ok(());
    }

    let mut scan = files::scan(ScanPlan::for_rule(rule)?, false).await?;
    let mut eligible = Vec::new();
    for path in scan.files {
        let version = match Version::read(path.clone()).await {
            Ok(version) => version,
            Err(err) => {
                scan.errors
                    .push(format!("could not inspect {}: {err}", path.display()));
                continue;
            }
        };
        if !internal_paths.contains(&version.path) {
            eligible.push((path, version));
        }
    }
    let hazards: Vec<_> = rule.tasks.iter().filter_map(risk).collect();
    let _ = write!(
        out,
        "Rule {name:?}: {} first-run candidate file(s), {} excluded",
        eligible.len(),
        scan.ignored.len()
    );
    if !hazards.is_empty() {
        let _ = write!(out, " | {}", hazards.join(", "));
    }
    out.push('\n');
    for error in scan.errors {
        let _ = writeln!(out, "  warning: {error}");
    }
    if !details {
        return Ok(());
    }
    let revision = db::revision(rule)?;
    let pipeline = Pipeline::new(&rule.tasks, &[]).map_err(|err| err.to_string())?;
    if let Some(history) = history {
        for progress in history.checkpoints(name, &revision).await? {
            let path = &progress.current.path;
            if progress.current.is_current().await {
                let _ = writeln!(out, "  {} (saved checkpoint)", path.display());
                steps(
                    out,
                    &pipeline,
                    &progress.match_path(),
                    progress.next_step,
                    progress.current.size.is_none(),
                );
            } else {
                let _ = writeln!(out, "  {} (blocked: saved output changed)", path.display());
            }
        }
    }
    for (path, version) in eligible {
        let (next_step, match_path) = if let Some(history) = history {
            match history.candidate(name, &revision, &version).await? {
                db::PreviewCandidate::Work { step, match_path } => (step, match_path),
                db::PreviewCandidate::Skip(reason) => {
                    let _ = writeln!(out, "  {} (skip: {reason})", path.display());
                    continue;
                }
            }
        } else {
            (0, None)
        };
        let _ = writeln!(out, "  {}", path.display());
        steps(
            out,
            &pipeline,
            match_path.as_deref().unwrap_or(&path.to_string_lossy()),
            next_step,
            false,
        );
    }
    Ok(())
}

fn steps(out: &mut String, pipeline: &Pipeline<'_>, path: &str, next_step: usize, removed: bool) {
    let plan = pipeline.preview(path, next_step, removed);
    if plan.is_empty() {
        out.push_str("    no task selected\n");
    }
    for (step, task, conditional) in plan {
        let _ = write!(out, "    {step}. {}", task.kind.name());
        if let Some(destination) = task.options.get("dest").and_then(toml::Value::as_str) {
            let _ = write!(out, " -> {destination}");
        }
        if let Some(risk) = risk(task) {
            let _ = write!(out, " ({risk})");
        }
        if task.when_failed {
            out.push_str(" [on final failure]");
        } else if conditional {
            out.push_str(" [evaluated after earlier tasks]");
        }
        out.push('\n');
    }
}

fn risk(task: &Task) -> Option<&'static str> {
    match task.kind {
        TaskKind::Remove => Some("remove source"),
        TaskKind::Move => Some("move source"),
        TaskKind::Transcode => Some("replace source"),
        TaskKind::Exec if !task.is_skipped_exec() => Some("script can modify files"),
        TaskKind::Rclone
            if task
                .options
                .get("rcloneimmutable")
                .and_then(toml::Value::as_bool)
                != Some(true) =>
        {
            Some("may overwrite rclone destination")
        }
        _ => None,
    }
}
