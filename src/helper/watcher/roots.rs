use std::{
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
};

use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RootStatus {
    pub path: String,
    pub watching: bool,
    pub issue: Option<String>,
}

pub(crate) type Health = Arc<RwLock<Vec<RootStatus>>>;

pub(crate) fn health(paths: &[String]) -> Health {
    Arc::new(RwLock::new(
        paths
            .iter()
            .map(|path| RootStatus {
                path: path.clone(),
                watching: false,
                issue: Some("waiting for watcher".into()),
            })
            .collect(),
    ))
}

#[derive(Clone, PartialEq, Eq)]
struct Root {
    path: PathBuf,
    identity: Identity,
}

#[cfg(unix)]
type Identity = (u64, u64);
#[cfg(not(unix))]
type Identity = Option<std::time::SystemTime>;

pub(super) struct Roots {
    configured: Vec<String>,
    observations: Vec<Result<Root, String>>,
    active: Vec<PathBuf>,
    watcher: Option<RecommendedWatcher>,
    retry: bool,
}

impl Roots {
    pub(super) fn new(configured: Vec<String>) -> Self {
        Self {
            configured,
            observations: Vec::new(),
            active: Vec::new(),
            watcher: None,
            retry: false,
        }
    }

    pub(super) fn paths(&self) -> &[PathBuf] {
        &self.active
    }

    pub(super) fn input_path(&self, root: &Path, path: &Path) -> PathBuf {
        self.configured
            .iter()
            .zip(&self.observations)
            .find_map(|(configured, observation)| {
                (observation.as_ref().is_ok_and(|active| active.path == root)).then_some(configured)
            })
            .zip(path.strip_prefix(root).ok())
            .map_or_else(
                || path.to_owned(),
                |(base, relative)| Path::new(base).join(relative),
            )
    }

    pub(super) async fn refresh(
        &mut self,
        name: &str,
        mode: RecursiveMode,
        health: &Health,
        callback: impl Fn(notify::Result<notify::Event>) + Send + 'static,
        force: bool,
    ) -> bool {
        let mut observed = Vec::new();
        for root in &self.configured {
            observed.push(observe(root).await);
        }
        if !force && !self.retry && observed == self.observations {
            return false;
        }
        let mut watcher = notify::recommended_watcher(callback);
        let mut roots = Vec::new();
        let mut status = Vec::new();
        self.retry = false;
        let topology_changed = observed != self.observations;
        for (configured, observed) in self.configured.iter().zip(&observed) {
            let issue = match observed {
                Ok(root) if roots.contains(&root.path) => None,
                Ok(root) => match watcher.as_mut() {
                    Ok(watcher) => match watcher.watch(&root.path, mode) {
                        Ok(()) => {
                            roots.push(root.path.clone());
                            None
                        }
                        Err(err) => Some(err.to_string()),
                    },
                    Err(err) => Some(err.to_string()),
                },
                Err(err) => Some(err.clone()),
            };
            self.retry |= observed.is_ok() && issue.is_some();
            status.push(RootStatus {
                path: configured.clone(),
                watching: issue.is_none(),
                issue,
            });
        }
        let mut current = health.write().unwrap_or_else(|err| err.into_inner());
        for (before, next) in current.iter().zip(&status) {
            if before != next {
                if let Some(issue) = &next.issue {
                    tracing::warn!(rule = name, path = next.path, "{issue}");
                } else {
                    tracing::info!(rule = name, path = next.path, "watch root attached");
                }
            }
        }
        let attached = !roots.is_empty() && (topology_changed || force || roots != self.active);
        *current = status;
        self.active = roots;
        self.observations = observed;
        self.watcher = watcher.ok();
        attached
    }
}

async fn observe(root: &str) -> Result<Root, String> {
    let path = tokio::fs::canonicalize(root)
        .await
        .map_err(|err| format!("watch root unavailable: {err}"))?;
    let metadata = tokio::fs::metadata(&path)
        .await
        .map_err(|err| format!("watch root unavailable: {err}"))?;
    if !metadata.is_dir() {
        return Err("watch root must be a directory".into());
    }
    #[cfg(unix)]
    let identity = {
        use std::os::unix::fs::MetadataExt;
        (metadata.dev(), metadata.ino())
    };
    #[cfg(not(unix))]
    let identity = metadata.created().ok();
    Ok(Root { path, identity })
}
