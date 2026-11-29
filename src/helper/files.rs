use std::{
    io,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use super::filter::{self, Filter, IgnoreCache};

use walkdir::WalkDir;

#[derive(Default)]
pub(crate) struct Scan {
    pub(crate) files: Vec<PathBuf>,
    pub(crate) ignored: Vec<PathBuf>,
    pub(crate) errors: Vec<String>,
}

#[derive(Clone)]
pub(crate) struct ScanPlan {
    pub(crate) roots: Vec<PathBuf>,
    pub(crate) recursive: bool,
    pub(crate) filter: Filter,
}

impl ScanPlan {
    pub(crate) fn for_rule(rule: &crate::config::Rule) -> Result<Self, String> {
        Ok(Self {
            roots: rule.path.iter().map(PathBuf::from).collect(),
            recursive: rule.recursive,
            filter: Filter::new(rule.exclude.as_ref())?,
        })
    }
}

pub(crate) async fn scan(plan: ScanPlan, explicit: bool) -> Result<Scan, String> {
    tokio::task::spawn_blocking(move || {
        let ScanPlan {
            roots,
            recursive,
            filter,
        } = plan;
        let mut scan = Scan::default();
        let mut ignore = IgnoreCache::default();
        for root in roots {
            match root.metadata() {
                Ok(metadata) if metadata.is_file() => {
                    let parent = root.parent().unwrap_or_else(|| Path::new(""));
                    let excluded = if explicit {
                        Ok(filter::is_facade_temp(&root))
                    } else {
                        ignore.excludes(&filter, parent, &root)
                    };
                    scan.record(root, excluded);
                    continue;
                }
                Ok(metadata) if metadata.is_dir() => {}
                Ok(_) => {
                    scan.errors
                        .push(format!("not a file or directory: {}", root.display()));
                    continue;
                }
                Err(err) => {
                    scan.errors
                        .push(format!("could not read {}: {err}", root.display()));
                    continue;
                }
            }

            let mut entries = WalkDir::new(&root);
            if !recursive {
                entries = entries.max_depth(1);
            }
            for entry in directory_files(entries) {
                match entry {
                    Ok(path) => {
                        let excluded = ignore.excludes(&filter, &root, &path);
                        scan.record(path, excluded);
                    }
                    Err(err) => scan.errors.push(err.to_string()),
                }
            }
        }
        scan.errors.sort_unstable();
        scan.errors.dedup();
        scan.files.sort_unstable();
        scan.files.dedup();
        scan.ignored.sort_unstable();
        scan.ignored.dedup();
        scan
    })
    .await
    .map_err(|err| format!("file scan failed: {err}"))
}

pub(crate) fn directory_files(
    entries: WalkDir,
) -> impl Iterator<Item = Result<PathBuf, walkdir::Error>> {
    entries
        .into_iter()
        .filter_entry(|entry| entry.depth() == 0 || !filter::is_facade_temp(entry.path()))
        .filter_map(|entry| match entry {
            Ok(entry) if entry.file_type().is_file() => Some(Ok(entry.into_path())),
            Ok(_) => None,
            Err(err) => Some(Err(err)),
        })
}

impl Scan {
    fn record(&mut self, path: PathBuf, excluded: Result<bool, String>) {
        match excluded {
            Ok(false) => self.files.push(path),
            Ok(true) => self.ignored.push(path),
            Err(err) => self.errors.push(err),
        }
    }
}

pub(crate) const QUIET: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) struct Stamp {
    pub(crate) size: i64,
    pub(crate) modified_ns: i128,
}

impl Stamp {
    pub(crate) async fn read(path: &Path) -> io::Result<Self> {
        let metadata = tokio::fs::symlink_metadata(path).await?;
        if !metadata.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected a regular file",
            ));
        }
        Ok(Self {
            size: i64::try_from(metadata.len()).map_err(io::Error::other)?,
            modified_ns: nanos(metadata.modified()?),
        })
    }
}

fn nanos(time: SystemTime) -> i128 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_nanos() as i128,
        Err(err) => -(err.duration().as_nanos() as i128),
    }
}

pub(crate) async fn scan_ready(path: &Path, modified_ns: &str) -> bool {
    let elapsed = modified_ns
        .parse::<i128>()
        .ok()
        .and_then(|modified| nanos(SystemTime::now()).checked_sub(modified));
    !elapsed.is_some_and(|age| (0..QUIET.as_nanos() as i128).contains(&age))
        && ready_to_open(path).await
}

#[cfg(windows)]
pub(crate) async fn ready_to_open(path: &Path) -> bool {
    tokio::fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(path)
        .await
        .is_ok()
}

#[cfg(not(windows))]
pub(crate) async fn ready_to_open(_: &Path) -> bool {
    true
}
