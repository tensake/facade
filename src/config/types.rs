use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use toml::Table;

#[derive(Debug)]
pub struct Config {
    pub checkupdate: bool,
    pub noauth: bool,
    pub rules: IndexMap<String, Rule>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RootConfig {
    #[serde(default)]
    pub checkupdate: bool,
    #[serde(default)]
    pub noauth: bool,
    #[serde(default, deserialize_with = "deserialize_paths")]
    pub include: Vec<String>,
    #[serde(default, rename = "rule")]
    pub rules: IndexMap<String, Rule>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct IncludeFile {
    #[serde(default, deserialize_with = "deserialize_paths")]
    pub include: Vec<String>,
    #[serde(default, rename = "rule")]
    pub rules: IndexMap<String, Rule>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    #[serde(default, deserialize_with = "deserialize_paths")]
    pub path: Vec<String>,
    pub cron: Option<String>,
    #[serde(default)]
    pub watch: bool,
    #[serde(default = "enabled")]
    pub recursive: bool,
    #[serde(default = "default_events")]
    pub on: Vec<Event>,
    pub exclude: Option<Exclude>,
    #[serde(default, rename = "task")]
    pub tasks: Vec<Task>,
}

impl Rule {
    pub(crate) fn directory_rclone(&self) -> Option<&Task> {
        self.tasks
            .iter()
            .find(|task| task.rclone_directory_mode().is_some())
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Event {
    New,
    Edit,
    Delete,
}

impl Event {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::New => "new",
            Self::Edit => "edit",
            Self::Delete => "delete",
        }
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(untagged)]
pub enum Exclude {
    Toggle(bool),
    Patterns(Vec<String>),
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Task {
    #[serde(rename = "type")]
    pub kind: TaskKind,
    pub group: Option<String>,
    #[serde(rename = "match")]
    pub pattern: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub when_failed: bool,
    #[serde(flatten)]
    pub options: Table,
}

impl Task {
    pub(crate) fn rclone_directory_mode(&self) -> Option<&str> {
        (self.kind == TaskKind::Rclone)
            .then(|| self.options.get("mode").and_then(toml::Value::as_str))
            .flatten()
    }

    pub(crate) fn shares_group(&self, other: &Self) -> bool {
        self.group.is_some() && self.group == other.group && self.when_failed == other.when_failed
    }

    pub(crate) fn is_skipped_exec(&self) -> bool {
        self.kind == TaskKind::Exec
            && self
                .options
                .get("path")
                .and_then(toml::Value::as_str)
                .is_none_or(|path| path.trim().is_empty())
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum TaskKind {
    Transcode,
    Rclone,
    Copy,
    Move,
    Webhook,
    Exec,
    Remove,
}

fn enabled() -> bool {
    true
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn default_events() -> Vec<Event> {
    vec![Event::New]
}

pub(super) fn deserialize_paths<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Paths {
        One(String),
        Many(Vec<String>),
    }

    Ok(match Paths::deserialize(deserializer)? {
        Paths::One(path) => vec![path],
        Paths::Many(paths) => paths,
    })
}

impl TaskKind {
    pub(crate) fn needs_file(self) -> bool {
        !matches!(self, Self::Exec | Self::Webhook)
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Transcode => "transcode",
            Self::Rclone => "rclone",
            Self::Copy => "copy",
            Self::Move => "move",
            Self::Webhook => "webhook",
            Self::Exec => "exec",
            Self::Remove => "remove",
        }
    }
}
