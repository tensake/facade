use std::{
    borrow::Cow,
    io,
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Source {
    Watch,
    Startup,
    Cron,
    Trigger,
    Cli,
}

impl Source {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Watch => "watch",
            Self::Startup => "startup",
            Self::Cron => "cron",
            Self::Trigger => "trigger",
            Self::Cli => "cli",
        }
    }
}

pub(crate) struct RuleRun<'a> {
    pub(crate) id: i64,
    pub(crate) name: &'a str,
    pub(crate) revision: &'a str,
    pub(crate) source: Source,
    pub(crate) event: Option<crate::config::Event>,
}

#[derive(Default)]
pub(crate) struct Totals {
    pub(crate) completed: i64,
    pub(crate) ignored: i64,
    pub(crate) skipped: i64,
    pub(crate) blocked: i64,
    pub(crate) unsettled: bool,
}

pub(crate) enum Outcome {
    Completed,
    Terminated,
    Ignored,
    Skipped,
    Blocked,
    Failed(String),
}

impl Totals {
    pub(crate) fn record(&mut self, outcome: Outcome) {
        match outcome {
            Outcome::Completed | Outcome::Terminated => self.completed += 1,
            Outcome::Ignored => self.ignored += 1,
            Outcome::Skipped => self.skipped += 1,
            Outcome::Blocked | Outcome::Failed(_) => self.blocked += 1,
        }
    }
}

pub(crate) enum Claim {
    Work(Progress),
    Done(Outcome),
}

pub(crate) struct Progress {
    pub(crate) id: i64,
    pub(crate) next_step: usize,
    pub(crate) ran_task: bool,
    pub(crate) current: Version,
    pub(crate) match_path: Option<String>,
    pub(crate) move_to: Option<String>,
}

impl Progress {
    pub(crate) fn was_removed(&self, run: &RuleRun<'_>) -> bool {
        self.current.size.is_none() && run.event != Some(crate::config::Event::Delete)
    }

    pub(crate) fn match_path(&self) -> Cow<'_, str> {
        self.match_path
            .as_deref()
            .map_or_else(|| self.current.path.to_string_lossy(), Cow::Borrowed)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Version {
    pub(crate) path: PathBuf,
    pub(crate) size: Option<i64>,
    pub(crate) mtime_ns: Option<String>,
}

impl Version {
    pub(crate) async fn read(path: PathBuf) -> io::Result<Self> {
        let name = path.file_name().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "expected a regular file")
        })?;
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let path = tokio::fs::canonicalize(parent).await?.join(name);
        let stamp = crate::helper::files::Stamp::read(&path).await?;
        Ok(Self {
            path,
            size: Some(stamp.size),
            mtime_ns: Some(stamp.modified_ns.to_string()),
        })
    }

    pub(crate) fn removed(path: PathBuf) -> Self {
        Self {
            path,
            size: None,
            mtime_ns: None,
        }
    }

    pub(crate) async fn is_current(&self) -> bool {
        if self.size.is_some() {
            Self::read(self.path.clone())
                .await
                .is_ok_and(|version| version == *self)
        } else {
            matches!(tokio::fs::symlink_metadata(&self.path).await, Err(err) if err.kind() == io::ErrorKind::NotFound)
        }
    }

    pub(crate) fn from_row(path: Vec<u8>, size: Option<i64>, mtime_ns: Option<String>) -> Self {
        Self {
            path: decode_path(path),
            size,
            mtime_ns,
        }
    }

    pub(crate) fn path_key(&self) -> Vec<u8> {
        encode_path(&self.path)
    }
}

#[cfg(unix)]
fn encode_path(path: &Path) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    path.as_os_str().as_bytes().to_vec()
}

#[cfg(unix)]
fn decode_path(bytes: Vec<u8>) -> PathBuf {
    use std::os::unix::ffi::OsStringExt;
    std::ffi::OsString::from_vec(bytes).into()
}

#[cfg(windows)]
fn encode_path(path: &Path) -> Vec<u8> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str()
        .encode_wide()
        .flat_map(u16::to_le_bytes)
        .collect()
}

#[cfg(windows)]
fn decode_path(bytes: Vec<u8>) -> PathBuf {
    use std::os::windows::ffi::OsStringExt;
    let (pairs, _) = bytes.as_chunks();
    let wide: Vec<_> = pairs.iter().copied().map(u16::from_le_bytes).collect();
    std::ffi::OsString::from_wide(&wide).into()
}
#[derive(sqlx::FromRow)]
pub(super) struct SavedRun {
    pub(super) id: i64,
    pub(super) state: String,
    pub(super) rule_name: String,
    pub(super) revision: String,
    pub(super) current_path: Vec<u8>,
    #[sqlx(default)]
    pub(super) size: Option<i64>,
    pub(super) current_size: Option<i64>,
    pub(super) current_mtime_ns: Option<String>,
    #[sqlx(default)]
    pub(super) match_path: Option<String>,
    pub(super) next_step: i64,
    pub(super) ran_task: bool,
    #[sqlx(default)]
    pub(super) move_to: Option<String>,
}

impl SavedRun {
    pub(super) fn into_progress(self) -> Result<Progress, sqlx::Error> {
        let current =
            Version::from_row(self.current_path, self.current_size, self.current_mtime_ns);
        Ok(Progress {
            id: self.id,
            next_step: usize::try_from(self.next_step)
                .map_err(|err| sqlx::Error::Protocol(err.to_string()))?,
            ran_task: self.ran_task,
            match_path: self.match_path,
            current,
            move_to: self.move_to,
        })
    }
}

pub(crate) struct SkippedStep {
    pub(crate) step: usize,
    pub(crate) kind: &'static str,
    pub(crate) reason: &'static str,
}
