use std::path::{Path, PathBuf};

use crate::config::{Exclude, Task};

use super::{Failure, add_config, add_flags, expand_home, is_remote, process, required};

pub(crate) async fn source_directory(path: &Path) -> Result<PathBuf, Failure> {
    let source = tokio::fs::canonicalize(path)
        .await
        .map_err(|err| Failure::io("could not resolve rclone source directory", err))?;
    let metadata = tokio::fs::metadata(&source)
        .await
        .map_err(|err| Failure::io("could not inspect rclone source directory", err))?;
    if !metadata.is_dir() {
        return Err(Failure::final_error(
            "rclone directory mode requires a directory source",
        ));
    }
    Ok(source)
}

pub(crate) async fn run_directory(
    task: &Task,
    source: &Path,
    exclude: Option<&Exclude>,
    dry_run: bool,
) -> Result<String, Failure> {
    let mode = task
        .rclone_directory_mode()
        .expect("validated directory rclone task");
    let source = source_directory(source).await?;
    let dest = required(task, "dest")?;
    let dest = if is_remote(dest) {
        dest.into()
    } else {
        expand_home(dest)?.into_os_string()
    };

    let mut transfer = process::command("rclone");
    transfer.arg(mode);
    add_config(&mut transfer, task)?;
    add_filter_rules(&mut transfer, exclude);
    add_flags(&mut transfer, task, |_| true);
    if dry_run {
        transfer.args(["--dry-run", "--combined", "-"]);
    }
    transfer.arg("--").arg(&source).arg(&dest);

    const PREVIEW_LIMIT: usize = 64 * 1024;
    let label = format!("rclone {mode}");
    let (status, output, details) = process::run(
        &mut transfer,
        &label,
        if dry_run { PREVIEW_LIMIT } else { 0 },
    )
    .await?;
    if !status.success() {
        return Err(process::failed(&label, status, &details, false));
    }
    if dry_run {
        let mut report = String::from_utf8_lossy(&output).into_owned();
        if output.len() == PREVIEW_LIMIT {
            report.push_str("\n[preview truncated]\n");
        }
        return Ok(report);
    }

    if task.options.get("verify").and_then(toml::Value::as_bool) == Some(true) {
        let mut check = process::command("rclone");
        check.args(["check", "--download"]);
        if mode == "copy" {
            check.arg("--one-way");
        }
        add_config(&mut check, task)?;
        add_filter_rules(&mut check, exclude);
        add_flags(&mut check, task, check_flag);
        check.arg("--").arg(&source).arg(&dest);
        let (status, _, details) = process::run(&mut check, "rclone check", 0).await?;
        if !status.success() {
            return Err(process::failed("rclone check", status, &details, false));
        }
    }
    Ok(String::new())
}

fn add_filter_rules(command: &mut tokio::process::Command, exclude: Option<&Exclude>) {
    if let Some(Exclude::Patterns(patterns)) = exclude {
        for pattern in patterns {
            let pattern = pattern.trim();
            if pattern.starts_with(['#', ';']) {
                continue;
            }
            if pattern == "!" || pattern.starts_with("+ ") || pattern.starts_with("- ") {
                command.arg(format!("--filter={pattern}"));
            } else {
                command.arg(format!("--filter=- {pattern}"));
            }
        }
    }
}

fn check_flag(flag: &str) -> bool {
    flag.starts_with("files-from")
        || flag.starts_with("metadata-")
        || matches!(
            flag,
            "filter"
                | "filter-from"
                | "include"
                | "include-from"
                | "exclude"
                | "exclude-from"
                | "exclude-if-present"
                | "hash-filter"
                | "ignore-case"
                | "min-age"
                | "max-age"
                | "min-size"
                | "max-size"
                | "max-depth"
                | "links"
                | "copy-links"
                | "skip-links"
                | "bwlimit"
                | "tpslimit"
                | "tpslimit-burst"
                | "checkers"
        )
}
