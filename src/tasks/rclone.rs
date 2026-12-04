use std::{
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
};

use sha2::{Digest, Sha256};
use tokio::{fs::File, io::AsyncReadExt, process::Command};

use super::{Failure, Output, TaskContext, expand_home, filesystem, process, required, string};
use crate::{config::Task, db::Version};

mod directory;
pub(crate) use directory::{run_directory, source_directory};

pub(super) async fn run(task: &Task, ctx: &TaskContext<'_>) -> Result<Output, Failure> {
    let current = ctx.current;
    let verify_upload = task.options.get("verify").and_then(toml::Value::as_bool) == Some(true);
    let dest = required(task, "dest")?;
    let name = current
        .path
        .file_name()
        .ok_or_else(|| Failure::final_error("source has no file name"))?;
    let preserve_path = task
        .options
        .get("preserve_path")
        .and_then(toml::Value::as_bool)
        == Some(true);
    let relative;
    let components: Vec<&OsStr> = if let Some(route) = ctx.move_to {
        filesystem::move_components(route)?
            .into_iter()
            .map(OsStr::new)
            .collect()
    } else if preserve_path {
        relative = relative_path(ctx, name).await?;
        relative.iter().collect()
    } else {
        vec![name]
    };
    let local = !is_remote(dest);
    let target = if local {
        let path = expand_home(dest)?;
        let path = if path.is_absolute() {
            path
        } else {
            std::env::current_dir()
                .map_err(|err| Failure::io("could not resolve rclone destination", err))?
                .join(path)
        };
        if ctx.move_to.is_some() || preserve_path {
            tokio::fs::create_dir_all(&path)
                .await
                .map_err(|err| Failure::io("could not prepare rclone destination", err))?;
            filesystem::destination_for_components(&path, &components)
                .await?
                .into_os_string()
        } else {
            path.join(name).into_os_string()
        }
    } else {
        let mut target = OsString::from(dest);
        if !dest.ends_with([':', '/']) {
            target.push("/");
        }
        target.push(components[0]);
        for component in &components[1..] {
            target.push("/");
            target.push(component);
        }
        target
    };
    let mut cmd = process::command("rclone");
    cmd.arg("copyto");
    add_config(&mut cmd, task)?;
    add_flags(&mut cmd, task, |_| true);
    let before = if local && Path::new(&target) != current.path {
        Version::read((&target).into()).await.ok()
    } else {
        None
    };
    cmd.arg("--").arg(&current.path).arg(&target);
    let (status, _, stderr) = process::run(&mut cmd, "rclone", 0).await?;
    if !(status.success() || verify_upload && status.code() == Some(9)) {
        return Err(process::failed(
            "rclone",
            status,
            &stderr,
            status.code() == Some(5),
        ));
    }
    if verify_upload {
        verify(task, current, &target).await?;
    }
    let file = if local && Path::new(&target) != current.path {
        match Version::read(target.into()).await {
            Ok(version) if before.as_ref() != Some(&version) => Some(version),
            Ok(_) => None,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => {
                return Err(Failure::interrupted(format!(
                    "rclone completed but its local output could not be recorded: {err}"
                )));
            }
        }
    } else {
        None
    };
    Ok(Output {
        file,
        ..Output::default()
    })
}

async fn relative_path(ctx: &TaskContext<'_>, name: &OsStr) -> Result<PathBuf, Failure> {
    let [root] = ctx.roots else {
        return Err(Failure::final_error(
            "rclone preserve_path requires exactly one source path",
        ));
    };
    let root = tokio::fs::canonicalize(root)
        .await
        .map_err(|err| Failure::io("could not resolve rclone source root", err))?;
    let relative = ctx
        .current
        .path
        .strip_prefix(root)
        .map_err(|_| Failure::final_error("rclone source is outside the rule path"))?;
    Ok(if relative.as_os_str().is_empty() {
        PathBuf::from(name)
    } else {
        relative.to_owned()
    })
}

fn add_flags(cmd: &mut Command, task: &Task, include: impl Fn(&str) -> bool) {
    for (key, value) in &task.options {
        let Some(flag) = key
            .strip_prefix("rclone")
            .filter(|flag| *flag != "config" && include(flag))
        else {
            continue;
        };
        let value = value
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| value.to_string());
        cmd.arg(format!("--{flag}={value}"));
    }
}

fn add_config(cmd: &mut Command, task: &Task) -> Result<(), Failure> {
    if let Some(config) = string(task, "rcloneconfig").filter(|path| !path.trim().is_empty()) {
        cmd.arg("--config").arg(expand_home(config)?);
    }
    Ok(())
}

async fn verify(task: &Task, current: &Version, target: &OsStr) -> Result<(), Failure> {
    let mut source = File::open(&current.path)
        .await
        .map_err(|err| Failure::io("could not open rclone source for verification", err))?;
    let mut hash = Sha256::new();
    let mut buffer = vec![0; 64 * 1024];
    loop {
        let read = source
            .read(&mut buffer)
            .await
            .map_err(|err| Failure::io("could not hash rclone source", err))?;
        if read == 0 {
            break;
        }
        hash.update(&buffer[..read]);
    }
    let expected = format!("{:x}", hash.finalize());
    let mut cmd = process::command("rclone");
    cmd.args(["hashsum", "SHA256", "--download"]);
    add_config(&mut cmd, task)?;
    cmd.arg("--").arg(target);
    const OUTPUT_LIMIT: usize = 4096;
    let (status, output, stderr) =
        process::run(&mut cmd, "rclone verification", OUTPUT_LIMIT).await?;
    if !status.success() {
        return Err(process::failed(
            "rclone verification",
            status,
            &stderr,
            true,
        ));
    }
    let response = String::from_utf8_lossy(&output);
    let mut lines = response.lines();
    if output.len() == OUTPUT_LIMIT
        || lines
            .next()
            .and_then(|line| line.split_once("  "))
            .map(|(hash, _)| hash)
            != Some(&expected)
        || lines.next().is_some()
    {
        return Err(Failure::retryable(
            "rclone destination checksum differs from the local file",
        ));
    }
    filesystem::ensure_current(current).await
}

fn is_remote(dest: &str) -> bool {
    dest.split_once(':').is_some_and(|(remote, _)| {
        !remote.contains(['/', '\\'])
            && !(cfg!(windows) && remote.len() == 1 && remote.as_bytes()[0].is_ascii_alphabetic())
    })
}
