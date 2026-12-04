mod environment;
mod types;

use std::{collections::HashSet, fs, path::Path};

use toml::Value;

pub use types::{Config, Event, Exclude, Rule, Task, TaskKind};

impl Config {
    pub fn load(path: &Path) -> Result<(Self, Vec<String>), String> {
        let source = fs::read_to_string(path)
            .map_err(|err| format!("could not read {}: {err}", path.display()))?;
        let mut values = toml::from_str(&source)
            .map_err(|err| format!("could not parse {}:\n{err}", path.display()))?;
        environment::resolve(&mut values, path)
            .map_err(|err| format!("invalid configuration in {}: {err}", path.display()))?;
        let config: Self = values
            .try_into()
            .map_err(|err| format!("could not parse {}:\n{err}", path.display()))?;

        let mut errors = Vec::new();
        let mut warnings = Vec::new();
        for (name, rule) in &config.rules {
            rule.validate(name, &mut errors, &mut warnings);
        }

        if errors.is_empty() {
            Ok((config, warnings))
        } else {
            Err(format!(
                "invalid configuration in {}:\n  {}",
                path.display(),
                errors.join("\n  ")
            ))
        }
    }
}

impl Rule {
    fn validate(&self, name: &str, errors: &mut Vec<String>, warnings: &mut Vec<String>) {
        let label = format!("rule {name:?}");
        if name.trim().is_empty() {
            errors.push(format!("{label}: name must not be blank"));
        }
        if self.path.is_empty() || self.path.iter().any(|path| path.trim().is_empty()) {
            errors.push(format!(
                "{label}: path must list at least one folder and contain no blank paths"
            ));
        }
        if self.tasks.iter().all(|task| task.when_failed) {
            errors.push(format!("{label}: at least one regular task is required"));
        }
        if self.watch && self.on.is_empty() {
            errors.push(format!(
                "{label}: on must list at least one event when watch is enabled"
            ));
        }
        if let Some(cron) = &self.cron {
            if let Err(err) = cron.parse::<croner::Cron>() {
                errors.push(format!("{label}: invalid cron {cron:?}: {err}"));
            }
            if self.watch {
                warnings.push(format!("{label}: watch takes priority over cron {cron:?}"));
            }
        }
        match &self.exclude {
            Some(Exclude::Toggle(true)) => {
                errors.push(format!(
                    "{label}: exclude must be false or a list of patterns"
                ));
            }
            Some(Exclude::Patterns(patterns)) if patterns.iter().any(|p| p.trim().is_empty()) => {
                errors.push(format!("{label}: exclude patterns must not be blank"));
            }
            _ => {}
        }
        if let Err(err) = crate::helper::filter::Filter::new(self.exclude.as_ref()) {
            errors.push(format!("{label}: {err}"));
        }

        if self.directory_rclone().is_some() {
            if self.watch || !self.recursive || self.path.len() != 1 {
                errors.push(format!(
                    "{label}: directory rclone requires one source directory, recursive = true, and watch = false"
                ));
            }
            if self
                .tasks
                .first()
                .is_none_or(|task| task.rclone_directory_mode().is_none())
                || self.tasks.iter().skip(1).any(|task| {
                    task.kind != TaskKind::Webhook || task.group.is_some() || task.pattern.is_some()
                })
            {
                errors.push(format!(
                    "{label}: directory rclone must be the first task and may only be followed by unconditional or when_failed webhooks"
                ));
            }
        }
        if self.path.len() != 1
            && self.tasks.iter().any(|task| {
                task.kind == TaskKind::Rclone
                    && task.options.get("preserve_path").and_then(Value::as_bool) == Some(true)
            })
        {
            errors.push(format!(
                "{label}: rclone preserve_path requires exactly one source path"
            ));
        }

        self.validate_tasks(&label, errors, warnings);
    }

    fn validate_tasks(&self, label: &str, errors: &mut Vec<String>, warnings: &mut Vec<String>) {
        let mut seen_groups = HashSet::new();
        let mut removed = false;
        let mut step = 1;

        for tasks in self.tasks.chunk_by(Task::shares_group) {
            if let Some(group) = &tasks[0].group
                && !seen_groups.insert((group, tasks[0].when_failed))
            {
                errors.push(format!("{label}: group {group:?} must be contiguous"));
            }

            for (offset, task) in tasks.iter().enumerate() {
                let label = format!("{label}, step {}", step + offset);
                task.validate(&label, errors, warnings);

                if self.on.contains(&Event::Delete) && task.kind.needs_file() {
                    errors.push(format!(
                        "{label}: {} requires a file and cannot run on delete",
                        task.kind.name()
                    ));
                }
                if task.group.is_some() && task.pattern.is_none() && offset + 1 < tasks.len() {
                    errors.push(format!("{label}: a group default must be last and unique"));
                }
                if removed && !task.when_failed && task.kind != TaskKind::Webhook {
                    warnings.push(format!("{label}: unreachable after a terminating remove"));
                }
            }

            // A group can fall through unless it has a default. Every possible
            // selected task must remove the file to make the next step unreachable.
            removed |= !tasks[0].when_failed
                && tasks.last().is_some_and(|task| task.pattern.is_none())
                && tasks.iter().all(|task| task.kind == TaskKind::Remove);
            step += tasks.len();
        }
    }
}

impl Task {
    pub fn from_options(config: &Path, table: toml::Table) -> Result<Self, String> {
        let mut values = Value::Table(table);
        environment::resolve(&mut values, config)?;
        values
            .try_into()
            .map_err(|err| format!("invalid task: {err}"))
    }

    pub(crate) fn validate(
        &self,
        label: &str,
        errors: &mut Vec<String>,
        warnings: &mut Vec<String>,
    ) {
        if self
            .group
            .as_ref()
            .is_some_and(|group| group.trim().is_empty())
        {
            errors.push(format!("{label}: group must not be blank"));
        }
        if let Some(pattern) = &self.pattern
            && let Err(err) = regex::Regex::new(pattern)
        {
            errors.push(format!("{label}: invalid match regex: {err}"));
        }
        if self.rclone_directory_mode().is_some()
            && (self.when_failed
                || self.pattern.is_some()
                || self.group.is_some()
                || self.options.get("preserve_path").and_then(Value::as_bool) == Some(true))
        {
            errors.push(format!(
                "{label}: directory rclone preserves paths and cannot use preserve_path, match, group, or when_failed"
            ));
        }

        match self.kind {
            TaskKind::Rclone | TaskKind::Copy | TaskKind::Move => {
                if !self.options.get("dest").is_some_and(nonblank_string) {
                    errors.push(format!("{label}: dest must be a nonblank string"));
                }
            }
            TaskKind::Webhook => {
                let url = self.options.get("url").and_then(Value::as_str);
                if !url
                    .and_then(|url| url::Url::parse(url).ok())
                    .is_some_and(|url| matches!(url.scheme(), "http" | "https") && url.has_host())
                {
                    errors.push(format!(
                        "{label}: url must be an absolute HTTP or HTTPS URL"
                    ));
                }
            }
            TaskKind::Exec => match self.options.get("path") {
                Some(value) if !value.is_str() => {
                    errors.push(format!("{label}: exec path must be a string"));
                }
                _ if self.is_skipped_exec() => {
                    warnings.push(format!("{label}: exec has no path and would be skipped"));
                }
                _ => {}
            },
            _ => {}
        }

        for (key, value) in &self.options {
            let valid = match (self.kind, key.as_str()) {
                (TaskKind::Rclone | TaskKind::Copy | TaskKind::Move, "dest")
                | (TaskKind::Webhook, "url")
                | (TaskKind::Exec, "path") => continue,
                (TaskKind::Exec, "output") => value.as_str() == Some("json"),
                (TaskKind::Rclone, "verify" | "preserve_path") => value.is_bool(),
                (TaskKind::Rclone, "mode") => matches!(value.as_str(), Some("copy" | "sync")),
                (TaskKind::Rclone, "rcloneconfig") => value.is_str(),
                (TaskKind::Rclone, "rclonedry-run") if value.as_bool() != Some(false) => {
                    errors.push(format!(
                        "{label}: use facade trigger --dry-run to preview a rule"
                    ));
                    continue;
                }
                (TaskKind::Rclone, key) if key.starts_with("rclone") && key != "rclone" => {
                    let flag = &key["rclone".len()..];
                    flag.starts_with(|ch: char| ch.is_ascii_lowercase())
                        && flag.bytes().all(|byte| {
                            byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-'
                        })
                        && (value.is_str()
                            || value.is_bool()
                            || value.is_integer()
                            || value.is_float())
                }
                (TaskKind::Webhook, "method") => value
                    .as_str()
                    .is_some_and(|method| method.parse::<reqwest::Method>().is_ok()),
                (TaskKind::Webhook, "json") => {
                    if let Some(template) = value.as_str()
                        && let Err(err) = serde_json::from_str::<serde_json::Value>(template)
                    {
                        errors.push(format!("{label}: invalid webhook JSON: {err}"));
                        continue;
                    }
                    value.is_str()
                }
                (TaskKind::Webhook, "header") => {
                    if let Err(err) = crate::tasks::webhook_headers(value) {
                        errors.push(format!("{label}: {err}"));
                    }
                    continue;
                }
                (TaskKind::Remove, "trash" | "delete_empty_dirs") => value.is_bool(),
                (
                    TaskKind::Transcode,
                    "videocodec" | "videopreset" | "audiocodec" | "imagecodec",
                ) => nonblank_string(value),
                (TaskKind::Transcode, "videoscale") => {
                    matches!(value.as_str(), Some("down" | "fit" | "pad"))
                }
                (TaskKind::Transcode, "videoresolution") => {
                    value.as_str().and_then(crate::tasks::dimensions).is_some()
                }
                (
                    TaskKind::Transcode,
                    "videobitrate" | "videomaxrate" | "videobufsize" | "audiobitrate",
                ) => value.as_integer().is_some_and(|number| number > 0),
                (TaskKind::Transcode, "videopixfmt") => value.as_str().is_some_and(|format| {
                    !format.is_empty()
                        && format.bytes().all(|byte| {
                            byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_'
                        })
                }),
                (TaskKind::Transcode, "videoframerate") => {
                    value.as_integer().is_some_and(|number| number > 0)
                        || value
                            .as_float()
                            .is_some_and(|number| number.is_finite() && number > 0.0)
                }
                (TaskKind::Transcode, "videocrf") => {
                    value.as_integer().is_some_and(|number| number >= 0)
                }
                _ => {
                    errors.push(format!(
                        "{label}: unknown {} option {key:?}",
                        self.kind.name()
                    ));
                    continue;
                }
            };

            if !valid {
                errors.push(format!("{label}: invalid value for {key}"));
            }
        }
        if self.kind == TaskKind::Transcode {
            if self.options.contains_key("videobufsize")
                && !self.options.contains_key("videomaxrate")
            {
                errors.push(format!("{label}: videobufsize requires videomaxrate"));
            }
            if self.options.get("videoscale").and_then(Value::as_str) == Some("pad")
                && !self
                    .options
                    .get("videoresolution")
                    .and_then(Value::as_str)
                    .and_then(crate::tasks::dimensions)
                    .is_some_and(|(width, height)| width % 2 == 0 && height % 2 == 0)
            {
                errors.push(format!(
                    "{label}: videoscale = \"pad\" requires even videoresolution dimensions"
                ));
            }
        }
    }
}

fn nonblank_string(value: &Value) -> bool {
    value.as_str().is_some_and(|value| !value.trim().is_empty())
}
