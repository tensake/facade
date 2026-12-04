mod filesystem;
mod process;
mod rclone;
mod transcoder;
mod webhook;
pub(crate) use rclone::{
    run_directory as run_rclone_directory, source_directory as rclone_source_directory,
};
pub(crate) use transcoder::dimensions;
pub(crate) use webhook::headers as webhook_headers;

use std::{
    io,
    path::{Path, PathBuf},
};

use crate::{
    config::{Task, TaskKind},
    db::Version,
};

pub(crate) struct TaskContext<'a> {
    pub(crate) current: &'a Version,
    pub(crate) trigger: &'a str,
    pub(crate) rule: &'a str,
    pub(crate) move_to: Option<&'a str>,
    pub(crate) roots: &'a [PathBuf],
}

#[derive(Default)]
pub(crate) struct Output {
    pub(crate) file: Option<Version>,
    pub(crate) replace_current: bool,
    pub(crate) removed_source: bool,
    pub(crate) terminate: bool,
    pub(crate) move_to: Option<String>,
}

#[derive(Debug)]
pub(crate) enum FailureKind {
    Retryable,
    Final,
    Interrupted,
}

impl FailureKind {
    pub(crate) fn state(&self) -> &'static str {
        match self {
            Self::Retryable => "retryable",
            Self::Final => "failed",
            Self::Interrupted => "interrupted",
        }
    }
}

#[derive(Debug)]
pub(crate) struct Failure {
    pub(crate) kind: FailureKind,
    pub(crate) message: String,
    pub(crate) produced: Option<Box<Version>>,
}

impl Failure {
    fn new(kind: FailureKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            produced: None,
        }
    }

    fn final_error(message: impl Into<String>) -> Self {
        Self::new(FailureKind::Final, message)
    }

    fn retryable(message: impl Into<String>) -> Self {
        Self::new(FailureKind::Retryable, message)
    }

    fn interrupted(message: impl Into<String>) -> Self {
        Self::new(FailureKind::Interrupted, message)
    }

    fn io(action: &str, err: io::Error) -> Self {
        let message = format!("{action}: {err}");
        match err.kind() {
            io::ErrorKind::Interrupted
            | io::ErrorKind::WouldBlock
            | io::ErrorKind::TimedOut
            | io::ErrorKind::StorageFull
            | io::ErrorKind::QuotaExceeded
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionRefused
            | io::ErrorKind::NetworkDown
            | io::ErrorKind::NetworkUnreachable => Self::retryable(message),
            _ => Self::final_error(message),
        }
    }
}

pub(crate) async fn run(task: &Task, ctx: &TaskContext<'_>) -> Result<Output, Failure> {
    match task.kind {
        TaskKind::Copy => filesystem::transfer(task, ctx.current, false, None).await,
        TaskKind::Move => filesystem::transfer(task, ctx.current, true, ctx.move_to).await,
        TaskKind::Remove => filesystem::remove(task, ctx.current, ctx.roots).await,
        TaskKind::Transcode => transcoder::run(task, ctx.current).await,
        TaskKind::Rclone => rclone::run(task, ctx).await,
        TaskKind::Exec => process::exec(task, ctx).await,
        TaskKind::Webhook => webhook::run(task, ctx).await,
    }
}

pub(crate) async fn check_tools(tasks: impl Iterator<Item = &Task>) -> Result<(), String> {
    let kinds: Vec<_> = tasks.map(|task| task.kind).collect();
    let mut errors = Vec::new();
    for (kind, tool, flag) in [
        (TaskKind::Transcode, "ffmpeg", "-version"),
        (TaskKind::Transcode, "ffprobe", "-version"),
        (TaskKind::Rclone, "rclone", "version"),
    ] {
        if !kinds.contains(&kind) {
            continue;
        }
        match process::run(process::command(tool).arg(flag), tool, 0).await {
            Ok((status, _, details)) if !status.success() => {
                errors.push(process::failed(tool, status, &details, false).message);
            }
            Err(failure) => errors.push(failure.message),
            _ => {}
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("\n"))
    }
}

fn string<'a>(task: &'a Task, key: &str) -> Option<&'a str> {
    task.options.get(key).and_then(toml::Value::as_str)
}

fn required<'a>(task: &'a Task, key: &str) -> Result<&'a str, Failure> {
    string(task, key)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| Failure::final_error(format!("{key} must not be blank")))
}

fn expand_home(value: &str) -> Result<std::path::PathBuf, Failure> {
    if value == "~" || value.starts_with("~/") || cfg!(windows) && value.starts_with("~\\") {
        let home = std::env::home_dir()
            .ok_or_else(|| Failure::final_error("could not resolve home directory"))?;
        return Ok(if value == "~" {
            home
        } else {
            home.join(&value[2..])
        });
    }
    Ok(Path::new(value).to_owned())
}
