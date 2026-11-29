use std::{
    fs::{File, OpenOptions, TryLockError},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use sha2::{Digest, Sha256};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};

use super::{Database, schema};

pub(crate) struct Writer {
    pub(crate) db: Database,
    _lock: File,
}

pub fn path_for_config(config: &Path) -> PathBuf {
    if config
        .extension()
        .is_some_and(|extension| extension == "sqlite3")
    {
        config.with_added_extension("sqlite3")
    } else {
        config.with_extension("sqlite3")
    }
}

pub(crate) fn revision(settings: &impl serde::Serialize) -> Result<String, String> {
    let canonical = toml::to_string(settings)
        .map_err(|err| format!("could not encode rule revision: {err}"))?;
    Ok(format!("{:x}", Sha256::digest(canonical.as_bytes())))
}

impl Writer {
    pub(crate) async fn open(path: &Path, standalone: bool) -> Result<Self, String> {
        let parent = parent_directory(path);
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|err| format!("could not create {}: {err}", parent.display()))?;
        let path = resolve(path).await?;
        let lane = if standalone {
            "cli.lock"
        } else {
            "daemon.lock"
        };
        let lock_path = path.with_added_extension(lane);
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|err| format!("could not open {}: {err}", lock_path.display()))?;
        let exclusive = match lock.try_lock() {
            Ok(()) => true,
            Err(TryLockError::WouldBlock) if standalone => false,
            Err(TryLockError::WouldBlock) => {
                return Err(format!("another daemon is using {}", path.display()));
            }
            Err(err) => return Err(format!("could not lock {}: {err}", lock_path.display())),
        };

        let options = SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .foreign_keys(true)
            .busy_timeout(Duration::from_secs(5));
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .map_err(|err| format!("could not open database {}: {err}", path.display()))?;
        schema::initialize(&pool)
            .await
            .map_err(|err| format!("could not initialize {}: {err}", path.display()))?;
        let db = Database {
            pool,
            history_files: history_files(&path),
            recent_removals: Arc::default(),
        };
        if exclusive {
            db.recover(standalone)
                .await
                .map_err(|err| format!("could not recover history: {err}"))?;
        }
        if standalone {
            // Other standalone runs can share this lock. An exclusive holder is
            // required before recovering old CLI runs, so live runs stay intact.
            if exclusive {
                lock.unlock().map_err(|err| err.to_string())?;
            }
            tokio::task::spawn_blocking(move || lock.lock_shared().map(|()| lock))
                .await
                .map_err(|err| err.to_string())?
                .map(|lock| Self { db, _lock: lock })
                .map_err(|err| err.to_string())
        } else {
            Ok(Self { db, _lock: lock })
        }
    }
}

pub(crate) async fn preview_paths(path: &Path) -> Result<Arc<[PathBuf]>, String> {
    resolve(path).await.map(|path| history_files(&path))
}

fn parent_directory(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

async fn resolve(path: &Path) -> Result<PathBuf, String> {
    match tokio::fs::canonicalize(path).await {
        Ok(path) => Ok(path),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let parent = tokio::fs::canonicalize(parent_directory(path))
                .await
                .map_err(|err| err.to_string())?;
            Ok(parent.join(path.file_name().ok_or("database path must name a file")?))
        }
        Err(err) => Err(format!("could not resolve {}: {err}", path.display())),
    }
}

fn history_files(path: &Path) -> Arc<[PathBuf]> {
    let mut files = vec![
        path.to_owned(),
        path.with_extension("log"),
        path.with_added_extension("daemon.lock"),
        path.with_added_extension("cli.lock"),
    ];
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut sidecar = path.as_os_str().to_owned();
        sidecar.push(suffix);
        files.push(sidecar.into());
    }
    files.into()
}
