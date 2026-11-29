use std::{
    path::Path,
    process::{ExitStatus, Stdio},
};

use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Command,
};

use super::{Failure, Output, TaskContext, expand_home, filesystem, required, string};
use crate::config::Task;

pub(super) fn command(program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut cmd = Command::new(program);
    cmd.kill_on_drop(true)
        .env_remove("FACADE_SECRET")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    cmd
}

pub(super) async fn run(
    cmd: &mut Command,
    label: &str,
    stdout_limit: usize,
) -> Result<(ExitStatus, Vec<u8>, String), Failure> {
    if stdout_limit > 0 {
        cmd.stdout(Stdio::piped());
    }
    let mut child = cmd
        .spawn()
        .map_err(|err| Failure::io(&format!("could not start {label}"), err))?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take().expect("stderr is piped");
    let (status, stdout, stderr) = tokio::try_join!(
        child.wait(),
        collect(stdout, stdout_limit),
        collect(Some(stderr), 8192)
    )
    .map_err(|err| Failure::interrupted(format!("could not collect {label} result: {err}")))?;
    Ok((
        status,
        stdout,
        String::from_utf8_lossy(&stderr).trim().to_owned(),
    ))
}

async fn collect(reader: Option<impl AsyncRead + Unpin>, limit: usize) -> std::io::Result<Vec<u8>> {
    let Some(mut reader) = reader else {
        return Ok(Vec::new());
    };
    let mut output = Vec::new();
    let mut buffer = [0; 4096];
    loop {
        let read = reader.read(&mut buffer).await?;
        if read == 0 {
            break;
        }
        let retained = read.min(limit - output.len());
        output.extend_from_slice(&buffer[..retained]);
    }
    Ok(output)
}

pub(super) fn failed(label: &str, status: ExitStatus, details: &str, retryable: bool) -> Failure {
    let message = if details.is_empty() {
        format!("{label} exited with {status}")
    } else {
        format!("{label} exited with {status}: {details}")
    };
    if retryable {
        Failure::retryable(message)
    } else {
        Failure::final_error(message)
    }
}

pub(super) async fn exec(task: &Task, ctx: &TaskContext<'_>) -> Result<Output, Failure> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct ScriptOutput {
        move_to: String,
    }

    let path = expand_home(required(task, "path")?)?;
    let path = if path.is_absolute() {
        path
    } else {
        std::env::current_dir()
            .map_err(|err| Failure::io("could not resolve script path", err))?
            .join(path)
    };
    let mut cmd = command(path);
    cmd.env("FACADE_TRIGGER", ctx.trigger)
        .env("FACADE_PATH", Path::new(&ctx.current.path))
        .env("FACADE_RULE", ctx.rule);
    let capture = string(task, "output") == Some("json");
    const OUTPUT_LIMIT: usize = 16 * 1024;
    let (status, stdout, stderr) =
        run(&mut cmd, "script", if capture { OUTPUT_LIMIT } else { 0 }).await?;
    if !status.success() {
        return Err(failed("script", status, &stderr, status.code() == Some(75)));
    }
    if !stderr.is_empty() {
        tracing::info!(rule = ctx.rule, "{stderr}");
    }
    if !capture {
        return Ok(Output::default());
    }
    if stdout.len() == OUTPUT_LIMIT {
        return Err(Failure::final_error(
            "script JSON output exceeds its size limit",
        ));
    }
    let output: ScriptOutput = serde_json::from_slice(&stdout)
        .map_err(|err| Failure::final_error(format!("invalid exec output: {err}")))?;
    filesystem::move_components(&output.move_to)?;
    Ok(Output {
        move_to: Some(output.move_to),
        ..Output::default()
    })
}
