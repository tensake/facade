mod renames;
mod roots;

use std::{
    collections::HashMap,
    io,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use notify::{
    EventKind, RecursiveMode,
    event::{CreateKind, ModifyKind, RemoveKind, RenameMode},
};
use tokio::{
    fs,
    sync::{mpsc, oneshot},
    time::{self, Instant},
};
use walkdir::WalkDir;

use crate::{
    config::{Event, Rule},
    db::{Database, Source},
    helper::{
        files::{self, QUIET, Stamp},
        filter::{Filter, IgnoreCache},
    },
    queue::Job,
};

use self::{renames::Renames, roots::Roots};
pub use roots::RootStatus;
pub(crate) use roots::{Health, health};

const RESCHEDULE: Duration = Duration::from_secs(60);
const MAX_RESCHEDULES: u8 = 5;
const ROOT_POLL: Duration = Duration::from_secs(1);

#[derive(Clone, Copy)]
pub(crate) struct Change {
    pub(crate) event: Event,
    stamp: Option<Stamp>,
}

impl Change {
    pub(crate) async fn is_current(self, path: &Path) -> bool {
        match self.stamp {
            Some(stamp) => Stamp::read(path)
                .await
                .is_ok_and(|current| current == stamp),
            None => {
                matches!(fs::symlink_metadata(path).await, Err(err) if err.kind() == io::ErrorKind::NotFound)
            }
        }
    }
}

struct Pending {
    change: Change,
    root: PathBuf,
    input_path: PathBuf,
    due: Instant,
    retries: u8,
}

#[derive(Default)]
struct Events {
    pending: HashMap<PathBuf, Pending>,
    ignores: IgnoreCache,
    renames: Renames,
}

pub(crate) async fn run(
    db: &Database,
    name: &str,
    rule: &Rule,
    filter: &Filter,
    health: &Health,
    queue: mpsc::Sender<Job>,
) -> Result<(), String> {
    let (send, mut events) = mpsc::channel::<notify::Result<notify::Event>>(1024);
    let overflow = Arc::new(AtomicBool::default());
    let mode = if rule.recursive {
        RecursiveMode::Recursive
    } else {
        RecursiveMode::NonRecursive
    };
    let mut roots = Roots::new(rule.path.clone());
    let mut observed = Events::default();
    let mut rescan = None;
    let mut rescan_feedback = None;
    let mut rescan_attempts = 0;
    let mut refresh = Instant::now();
    let mut force = false;
    let mut tick = time::interval(Duration::from_millis(250));
    tick.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            event = events.recv() => match event {
                Some(Ok(event)) => {
                    if event.need_rescan() {
                        rescan_attempts = 0;
                        rescan = Some(Instant::now() + QUIET);
                        tracing::warn!(rule = name, "watcher reported missed events");
                    }
                    if matches!(event.kind, EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_)))
                        && event.paths.iter().any(|path| roots.paths().contains(path) && !path.is_dir())
                    {
                        force = true;
                        refresh = Instant::now();
                    }
                    if filter_changed(&event) {
                        rescan_attempts = 0;
                        rescan = Some(Instant::now() + QUIET);
                    }
                    if let Err(err) = observed.record(db, rule, filter, &roots, event).await {
                        tracing::warn!(rule = name, "{err}");
                    }
                }
                Some(Err(err)) => {
                    tracing::warn!(rule = name, "watch event failed: {err}");
                    rescan = Some(Instant::now() + QUIET);
                    force = true;
                }
                None => return Err("watch event channel closed".into()),
            },
            _ = tick.tick() => {
                let now = Instant::now();
                if refresh <= now {
                    let sender = send.clone();
                    let dropped = Arc::clone(&overflow);
                    if roots.refresh(name, mode, health, move |event| {
                        if matches!(sender.try_send(event), Err(mpsc::error::TrySendError::Full(_))) {
                            dropped.store(true, Ordering::Relaxed);
                        }
                    }, force).await {
                        observed.ignores = IgnoreCache::default();
                        rescan_attempts = 0;
                        rescan = Some(Instant::now() + QUIET);
                    }
                    refresh = Instant::now() + ROOT_POLL;
                    force = false;
                }
                if overflow.swap(false, Ordering::Relaxed) {
                    tracing::warn!(rule = name, "watch buffer overflowed; scheduling a rescan");
                    rescan.get_or_insert(now + QUIET);
                    rescan_attempts = 0;
                }
                if let Some(result) = rescan_feedback.as_mut().and_then(scan_result) {
                    rescan_feedback = None;
                    if result? {
                        if rescan_attempts < MAX_RESCHEDULES {
                            rescan_attempts += 1;
                            rescan.get_or_insert(now + QUIET);
                        } else {
                            tracing::warn!(rule = name, "some files did not settle during catch-up scans");
                        }
                    }
                }
                flush(db, name, &queue, &mut observed.pending).await?;
                if rescan_feedback.is_none() && rescan.is_some_and(|due| due <= now)
                    && !roots.paths().is_empty() && let Some(feedback) = try_scan(&queue)?
                {
                    rescan = None;
                    rescan_feedback = Some(feedback);
                }
            }
        }
    }
}

fn filter_changed(event: &notify::Event) -> bool {
    matches!(
        event.kind,
        EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
    ) && event.paths.iter().any(|path| {
        path.file_name()
            .is_some_and(|name| name == ".facade-ignore")
    })
}

fn scan_result(feedback: &mut oneshot::Receiver<bool>) -> Option<Result<bool, String>> {
    match feedback.try_recv() {
        Ok(unsettled) => Some(Ok(unsettled)),
        Err(oneshot::error::TryRecvError::Empty) => None,
        Err(oneshot::error::TryRecvError::Closed) => Some(Err("rule queue closed".into())),
    }
}

fn try_scan(queue: &mpsc::Sender<Job>) -> Result<Option<oneshot::Receiver<bool>>, String> {
    let (response, feedback) = oneshot::channel();
    match queue.try_send(Job::Scan(Source::Startup, Some(response))) {
        Ok(()) => Ok(Some(feedback)),
        Err(mpsc::error::TrySendError::Full(_)) => Ok(None),
        Err(mpsc::error::TrySendError::Closed(_)) => Err("rule queue closed".into()),
    }
}

fn in_root(path: &Path, root: &Path, recursive: bool) -> bool {
    path.strip_prefix(root).is_ok_and(|relative| {
        let depth = relative.components().count();
        depth > 0 && (recursive || depth == 1)
    })
}

impl Events {
    async fn record(
        &mut self,
        db: &Database,
        rule: &Rule,
        filter: &Filter,
        roots: &Roots,
        event: notify::Event,
    ) -> Result<(), String> {
        if filter_changed(&event) {
            for path in &event.paths {
                self.ignores.invalidate(path);
            }
        }
        let mut errors = Vec::new();
        let in_scope = |path: &Path| {
            roots
                .paths()
                .iter()
                .any(|root| in_root(path, root, rule.recursive))
        };
        let previous = self
            .renames
            .pair(&event)
            .filter(|from| in_scope(from) && event.paths.last().is_some_and(|to| in_scope(to)));
        if let Some(from) = &previous {
            self.pending.remove(from);
        }
        for (index, path) in event.paths.iter().enumerate() {
            if previous.as_ref() == Some(path) || !in_scope(path) {
                continue;
            }
            let change = match event.kind {
                EventKind::Create(_) | EventKind::Modify(ModifyKind::Name(RenameMode::To)) => {
                    Event::New
                }
                EventKind::Remove(RemoveKind::File | RemoveKind::Any)
                | EventKind::Modify(ModifyKind::Name(RenameMode::From)) => Event::Delete,
                EventKind::Modify(ModifyKind::Name(RenameMode::Both)) if index == 0 => {
                    Event::Delete
                }
                EventKind::Modify(ModifyKind::Name(RenameMode::Both)) => Event::New,
                EventKind::Modify(ModifyKind::Name(RenameMode::Any)) => {
                    if fs::symlink_metadata(path).await.is_ok() {
                        Event::New
                    } else {
                        Event::Delete
                    }
                }
                EventKind::Modify(
                    ModifyKind::Data(_) | ModifyKind::Metadata(_) | ModifyKind::Any,
                ) => Event::Edit,
                _ => continue,
            };
            if change == Event::New
                && rule.recursive
                && rule.on.contains(&Event::New)
                && !matches!(event.kind, EventKind::Create(CreateKind::File))
                && fs::symlink_metadata(path)
                    .await
                    .is_ok_and(|meta| meta.is_dir())
            {
                self.ignores.invalidate_subtree(path);
                let walk = WalkDir::new(path).follow_root_links(false);
                let entries = tokio::task::spawn_blocking(move || {
                    files::directory_files(walk).collect::<Vec<_>>()
                })
                .await
                .map_err(|err| format!("could not scan new directory {}: {err}", path.display()))?;
                for entry in entries {
                    match entry {
                        Ok(file) => errors.extend(
                            self.record_file(db, rule, filter, roots, &file, change)
                                .await,
                        ),
                        Err(err) => errors.push(err.to_string()),
                    }
                }
            } else {
                errors.extend(
                    self.record_file(db, rule, filter, roots, path, change)
                        .await,
                );
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("\n"))
        }
    }

    async fn record_file(
        &mut self,
        db: &Database,
        rule: &Rule,
        filter: &Filter,
        roots: &Roots,
        path: &Path,
        change: Event,
    ) -> Vec<String> {
        let mut errors = Vec::new();
        if db.owns_path(path) {
            return errors;
        }
        for root in roots
            .paths()
            .iter()
            .filter(|root| in_root(path, root, rule.recursive))
        {
            match self.ignores.excludes(filter, root, path) {
                Ok(false) => {
                    if change == Event::New {
                        db.clear_removal(path);
                    }
                    track(
                        rule,
                        &mut self.pending,
                        path,
                        root,
                        roots.input_path(root, path),
                        change,
                    )
                    .await;
                    break;
                }
                Ok(true) => {}
                Err(err) => errors.push(err),
            }
        }
        errors
    }
}

async fn track(
    rule: &Rule,
    pending: &mut HashMap<PathBuf, Pending>,
    path: &Path,
    root: &Path,
    input_path: PathBuf,
    mut event: Event,
) {
    if event == Event::Edit
        && pending
            .get(path)
            .is_some_and(|item| item.change.event == Event::New)
    {
        event = Event::New;
    }
    if !rule.on.contains(&event) {
        if event != Event::Edit {
            pending.remove(path);
        }
        return;
    }
    let stamp = if event == Event::Delete {
        None
    } else {
        let Ok(stamp) = Stamp::read(path).await else {
            return;
        };
        Some(stamp)
    };
    pending.insert(
        path.to_owned(),
        Pending {
            change: Change { event, stamp },
            root: root.to_owned(),
            input_path,
            due: Instant::now() + QUIET,
            retries: 0,
        },
    );
}

async fn flush(
    db: &Database,
    name: &str,
    queue: &mpsc::Sender<Job>,
    pending: &mut HashMap<PathBuf, Pending>,
) -> Result<(), String> {
    let now = Instant::now();
    let ready: Vec<_> = pending
        .iter()
        .filter(|(_, item)| item.due <= now)
        .map(|(path, _)| path.clone())
        .collect();
    for path in ready {
        let mut item = pending.remove(&path).expect("due path is pending");
        let deleted = item.change.event == Event::Delete;
        if deleted && db.owns_removal(&path) {
            continue;
        }
        if !item.change.is_current(&path).await || (!deleted && !files::ready_to_open(&path).await)
        {
            if deleted {
                continue;
            }
            let Ok(stamp) = Stamp::read(&path).await else {
                continue;
            };
            if item.retries >= MAX_RESCHEDULES {
                tracing::warn!(rule = name, path = %path.display(), "file did not settle");
                continue;
            }
            item.change.stamp = Some(stamp);
            item.retries += 1;
            item.due = now + RESCHEDULE;
            pending.insert(path, item);
            continue;
        }
        match queue.try_send(Job::File {
            path: path.clone(),
            root: item.root.clone(),
            input_path: item.input_path.clone(),
            change: item.change,
        }) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                item.due = now + QUIET;
                pending.insert(path, item);
            }
            Err(mpsc::error::TrySendError::Closed(_)) => return Err("rule queue closed".into()),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reading_an_ignore_file_does_not_request_another_scan() {
        let read = notify::Event::new(EventKind::Access(notify::event::AccessKind::Read))
            .add_path(PathBuf::from(".facade-ignore"));
        assert!(!filter_changed(&read));
        let changed = read.set_kind(EventKind::Modify(ModifyKind::Any));
        assert!(filter_changed(&changed));
    }

    #[tokio::test]
    async fn moved_directory_tracks_eligible_children_as_new() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("watch");
        let staging = directory.path().join("staging");
        fs::create_dir(&root).await.unwrap();
        fs::create_dir_all(staging.join("nested")).await.unwrap();
        fs::write(staging.join("nested/clip.mp4"), b"clip")
            .await
            .unwrap();
        fs::write(staging.join("nested/ignore.mp4"), b"ignored")
            .await
            .unwrap();
        fs::write(staging.join(".facade-ignore"), b"- ignore.mp4")
            .await
            .unwrap();
        fs::write(root.join("unrelated.mp4"), b"unrelated")
            .await
            .unwrap();

        let mut rule: Rule = toml::from_str("watch = true").unwrap();
        rule.path.push(root.to_string_lossy().into_owned());
        let mut roots = Roots::new(rule.path.clone());
        assert!(
            roots
                .refresh(
                    "test",
                    RecursiveMode::Recursive,
                    &health(&rule.path),
                    |_| {},
                    false
                )
                .await
        );
        let writer = crate::db::Writer::open(&directory.path().join("state.sqlite3"), false)
            .await
            .unwrap();
        let moved = roots.paths()[0].join("incoming");
        fs::rename(&staging, &moved).await.unwrap();
        let event = notify::Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::To)))
            .add_path(moved.clone());
        let mut observed = Events::default();
        observed
            .record(&writer.db, &rule, &Filter::default(), &roots, event.clone())
            .await
            .unwrap();
        assert_eq!(observed.pending.len(), 1);
        let pending = &observed.pending[&moved.join("nested/clip.mp4")];
        assert_eq!(pending.change.event, Event::New);
        assert_eq!(pending.input_path, root.join("incoming/nested/clip.mp4"));

        rule.recursive = false;
        observed.pending.clear();
        observed
            .record(&writer.db, &rule, &Filter::default(), &roots, event)
            .await
            .unwrap();
        assert!(observed.pending.is_empty());
    }
}
