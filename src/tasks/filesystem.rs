use std::{
    ffi::OsStr,
    fs::FileTimes,
    path::{Path, PathBuf},
};

use chrono::{
    Local,
    format::{Item, StrftimeItems},
};
use tempfile::NamedTempFile;
use tokio::{
    fs::{self, File},
    io::AsyncWriteExt,
};

use super::{Failure, Output, expand_home, required};
use crate::{config::Task, db::Version};

pub(super) async fn transfer(
    task: &Task,
    current: &Version,
    moving: bool,
    move_to: Option<&str>,
) -> Result<Output, Failure> {
    let template = required(task, "dest")?;
    if StrftimeItems::new(template).any(|item| item == Item::Error) {
        return Err(Failure::final_error(
            "invalid date format in dest; use %% for a literal percent",
        ));
    }
    let directory = expand_home(&Local::now().format(template).to_string())?;
    fs::create_dir_all(&directory)
        .await
        .map_err(|err| Failure::io("could not prepare destination directory", err))?;
    let directory = fs::canonicalize(directory)
        .await
        .map_err(|err| Failure::io("could not prepare destination directory", err))?;
    let name = current
        .path
        .file_name()
        .ok_or_else(|| Failure::final_error("source has no file name"))?;
    let destination = match move_to {
        Some(relative) => routed_destination(&directory, relative).await?,
        None => directory.join(name),
    };
    if destination == current.path {
        return Ok(Output::default());
    }
    let temporary = staging_file(
        destination.parent().expect("destination has a parent"),
        ".part",
    )?;
    let mut source = match File::open(&current.path).await {
        Ok(source) => source,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(Failure::retryable("source disappeared before copying"));
        }
        Err(err) => return Err(Failure::io("could not open source", err)),
    };
    let metadata = source
        .metadata()
        .await
        .map_err(|err| Failure::io("could not inspect source", err))?;
    let staged_handle = temporary
        .as_file()
        .try_clone()
        .map_err(|err| Failure::io("could not open staging file", err))?;
    let mut staged = File::from_std(staged_handle);
    tokio::io::copy(&mut source, &mut staged)
        .await
        .map_err(|err| Failure::io("could not copy file", err))?;
    // Tokio file writes may still be in flight after the copy finishes.
    staged
        .flush()
        .await
        .map_err(|err| Failure::io("could not flush staging file", err))?;
    staged
        .set_permissions(metadata.permissions())
        .await
        .map_err(|err| Failure::io("could not copy permissions", err))?;
    if let Ok(modified) = metadata.modified() {
        temporary
            .as_file()
            .set_times(FileTimes::new().set_modified(modified))
            .map_err(|err| Failure::io("could not copy modification time", err))?;
    }
    staged
        .sync_all()
        .await
        .map_err(|err| Failure::io("could not sync staging file", err))?;
    drop(staged);
    drop(source);
    publish(temporary, &destination, current, moving).await
}

pub(super) fn move_components(path: &str) -> Result<Vec<&str>, Failure> {
    let components: Vec<_> = path.split('/').collect();
    if components.iter().any(|part| {
        matches!(*part, "" | "." | "..")
            || part.contains('\\')
            || part.chars().any(char::is_control)
            || (cfg!(windows) && part.contains(':'))
    }) {
        return Err(Failure::final_error(
            "move_to must be a relative file path using / with no . or .. components",
        ));
    }
    Ok(components)
}

pub(super) async fn routed_destination(root: &Path, route: &str) -> Result<PathBuf, Failure> {
    let parts = move_components(route)?;
    let parts: Vec<_> = parts.into_iter().map(OsStr::new).collect();
    destination_for_components(root, &parts).await
}

pub(super) async fn destination_for_components(
    root: &Path,
    parts: &[&OsStr],
) -> Result<PathBuf, Failure> {
    let (name, parents) = parts.split_last().expect("validated route is nonempty");
    let mut directory = root.to_owned();
    for parent in parents {
        directory.push(parent);
        match fs::create_dir(&directory).await {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(Failure::io("could not prepare routed destination", err)),
        }
        let metadata = fs::symlink_metadata(&directory)
            .await
            .map_err(|err| Failure::io("could not inspect routed destination", err))?;
        if !metadata.is_dir() {
            return Err(Failure::final_error(
                "move_to parent must be a directory and may not be a symlink",
            ));
        }
    }
    Ok(directory.join(name))
}

pub(super) fn staging_file(directory: &Path, suffix: &str) -> Result<NamedTempFile, Failure> {
    tempfile::Builder::new()
        .prefix(".facade-tmp-")
        .suffix(suffix)
        .tempfile_in(directory)
        .map_err(|err| Failure::io("could not create staging file", err))
}

pub(super) async fn publish(
    temporary: NamedTempFile,
    destination: &Path,
    current: &Version,
    replace_current: bool,
) -> Result<Output, Failure> {
    ensure_current(current).await?;
    let in_place = destination == current.path;
    let result = if in_place {
        temporary.persist(destination)
    } else {
        temporary.persist_noclobber(destination)
    };
    drop(result.map_err(|err| {
        Failure::io(
            &format!("could not publish {}", destination.display()),
            err.error,
        )
    })?);
    let file = Version::read(destination.to_path_buf())
        .await
        .map_err(|err| {
            Failure::interrupted(format!(
                "published {} but could not record its version: {err}",
                destination.display()
            ))
        })?;
    if replace_current
        && !in_place
        && let Err(err) = unlink_source(current).await
    {
        let mut failure = Failure::interrupted(format!(
            "{}; the published copy at {} was kept",
            err.message,
            destination.display()
        ));
        failure.produced = Some(Box::new(file));
        return Err(failure);
    }
    Ok(Output {
        file: Some(file),
        replace_current,
        removed_source: replace_current && !in_place,
        ..Output::default()
    })
}

pub(super) async fn ensure_current(current: &Version) -> Result<(), Failure> {
    if current.is_current().await {
        Ok(())
    } else {
        Err(Failure::retryable(
            "file changed or disappeared before applying the task",
        ))
    }
}

async fn unlink_source(current: &Version) -> Result<(), Failure> {
    ensure_current(current).await?;
    fs::remove_file(&current.path)
        .await
        .map_err(|err| Failure::io("could not remove source", err))
}

pub(super) async fn remove(
    task: &Task,
    current: &Version,
    roots: &[PathBuf],
) -> Result<Output, Failure> {
    let use_trash = task
        .options
        .get("trash")
        .and_then(toml::Value::as_bool)
        .unwrap_or(true);
    if use_trash {
        ensure_current(current).await?;
        let path: PathBuf = current.path.clone();
        tokio::task::spawn_blocking(move || trash::delete(path))
            .await
            .map_err(|err| Failure::interrupted(format!("trash operation interrupted: {err}")))?
            .map_err(|err| Failure::final_error(format!("could not move file to trash: {err}")))?;
    } else {
        unlink_source(current).await?;
    }
    if task
        .options
        .get("delete_empty_dirs")
        .and_then(toml::Value::as_bool)
        == Some(true)
        && let Some(parent) = current.path.parent()
    {
        prune_empty_dirs(parent, roots).await;
    }
    Ok(Output {
        removed_source: true,
        terminate: true,
        ..Output::default()
    })
}

async fn prune_empty_dirs(parent: &Path, roots: &[PathBuf]) {
    let mut boundary: Option<PathBuf> = None;
    for root in roots {
        if let Ok(root) = fs::canonicalize(root).await
            && parent.starts_with(&root)
            && boundary
                .as_ref()
                .is_none_or(|closest| root.starts_with(closest))
        {
            boundary = Some(root);
        }
    }
    let Some(boundary) = boundary else {
        return;
    };
    for directory in parent.ancestors().take_while(|dir| *dir != boundary) {
        // A directory replaced by a symlink must not redirect cleanup elsewhere.
        if !fs::canonicalize(directory)
            .await
            .is_ok_and(|resolved| resolved == directory)
        {
            break;
        }
        match fs::remove_dir(directory).await {
            Ok(()) => {}
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::DirectoryNotEmpty | std::io::ErrorKind::NotFound
                ) =>
            {
                break;
            }
            Err(err) => {
                tracing::warn!(path = %directory.display(), "could not remove empty directory: {err}");
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tasks::FailureKind;

    #[tokio::test]
    async fn remove_prunes_only_empty_directories_below_the_closest_root() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let nested_root = root.join("watched");
        let parent = nested_root.join("app").join("subfolder");
        fs::create_dir_all(&parent).await.unwrap();
        let first = parent.join("first");
        let last = parent.join("last");
        fs::write(&first, b"first").await.unwrap();
        fs::write(&last, b"last").await.unwrap();
        let task =
            toml::from_str("type = 'remove'\ntrash = false\ndelete_empty_dirs = true").unwrap();
        let roots = [root, nested_root.clone()];
        remove(&task, &Version::read(first.clone()).await.unwrap(), &roots)
            .await
            .unwrap();
        assert!(!first.exists());
        assert!(last.is_file());
        remove(&task, &Version::read(last).await.unwrap(), &roots)
            .await
            .unwrap();
        assert!(!nested_root.join("app").exists());
        assert!(nested_root.is_dir());
    }

    #[tokio::test]
    async fn publishing_a_replacement_preserves_a_changed_source() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source");
        fs::write(&source, b"old").await.unwrap();
        let version = Version::read(source.clone()).await.unwrap();
        let temp = staging_file(directory.path(), ".part").unwrap();
        fs::write(temp.path(), b"new conversion").await.unwrap();
        fs::write(&source, b"changed externally").await.unwrap();

        let result = publish(temp, &source, &version, true).await;

        assert!(matches!(result, Err(error) if matches!(error.kind, FailureKind::Retryable)));
        assert_eq!(fs::read(&source).await.unwrap(), b"changed externally");
    }

    #[tokio::test]
    async fn moving_to_an_existing_destination_preserves_both_files() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source");
        let dest = directory.path().join("existing");
        fs::write(&source, b"input").await.unwrap();
        fs::write(&dest, b"existing output").await.unwrap();
        let version = Version::read(source.clone()).await.unwrap();
        let temp = staging_file(directory.path(), ".part").unwrap();
        fs::write(temp.path(), b"input").await.unwrap();

        assert!(publish(temp, &dest, &version, true).await.is_err());
        assert_eq!(fs::read(&source).await.unwrap(), b"input");
        assert_eq!(fs::read(&dest).await.unwrap(), b"existing output");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn file_versions_do_not_follow_symlinks_to_a_target() {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("target");
        let link = directory.path().join("link");
        fs::write(&target, b"keep").await.unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();

        assert!(Version::read(link).await.is_err());
        assert_eq!(fs::read(&target).await.unwrap(), b"keep");
    }
}
