use std::{collections::HashMap, path::PathBuf};

use notify::{
    Event, EventKind,
    event::{ModifyKind, RenameMode},
};
use tokio::time::Instant;

use crate::helper::files::QUIET;

#[derive(Default)]
pub(super) struct Renames {
    tracked: HashMap<usize, (Instant, PathBuf)>,
    previous: Option<PathBuf>,
}

impl Renames {
    pub(super) fn pair(&mut self, event: &Event) -> Option<PathBuf> {
        self.tracked.retain(|_, (time, _)| time.elapsed() <= QUIET);
        let previous = self.previous.take();
        match (event.kind, event.paths.as_slice()) {
            (EventKind::Modify(ModifyKind::Name(RenameMode::Both)), [from, _]) => {
                if let Some(tracker) = event.tracker() {
                    self.tracked.remove(&tracker);
                }
                Some(from.clone())
            }
            (EventKind::Modify(ModifyKind::Name(RenameMode::From)), [from]) => {
                if let Some(tracker) = event.tracker() {
                    self.tracked.insert(tracker, (Instant::now(), from.clone()));
                } else if cfg!(windows) {
                    self.previous = Some(from.clone());
                }
                None
            }
            (EventKind::Modify(ModifyKind::Name(RenameMode::To)), [_]) => match event.tracker() {
                Some(tracker) => self.tracked.remove(&tracker).map(|(_, from)| from),
                None => previous,
            },
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn correlates_separate_rename_events() {
        let from = PathBuf::from("old");
        let to = PathBuf::from("new");
        let mut renames = Renames::default();
        let old = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::From)))
            .set_tracker(42)
            .add_path(from.clone());
        let new = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::To)))
            .set_tracker(42)
            .add_path(to);
        assert_eq!(renames.pair(&old), None);
        assert_eq!(renames.pair(&new), Some(from));
    }
}
