use serde::{Deserialize, Serialize};

use crate::helper::watcher::RootStatus;

#[derive(Debug, Serialize, Deserialize)]
pub struct LiveStatus {
    pub config: String,
    pub reloading: bool,
    pub rules: Vec<RuleStatus>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RuleStatus {
    pub name: String,
    pub mode: String,
    pub queued: usize,
    pub available: bool,
    pub roots: Vec<RootStatus>,
}

pub(crate) enum Reject {
    Busy,
    UnknownRule,
    QueueFull,
    QueueClosed,
    Invalid(String),
}

pub const BACKGROUND_READY: &str = "FACADE_BACKGROUND_READY";
