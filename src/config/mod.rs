mod environment;
mod types;

use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
};

use indexmap::IndexMap;
use toml::Value;

pub use types::{Config, Event, Exclude, Rule, Task, TaskKind};
use types::{IncludeFile, RootConfig};

impl Config {
    pub fn load(path: &Path) -> Result<(Self, Vec<String>), String> {
        let values = read_toml(path, path)?;
        let root: RootConfig = values
            .try_into()
            .map_err(|err| format!("could not parse {}:\n{err}", path.display()))?;

        let canonical = fs::canonicalize(path)
            .map_err(|err| format!("could not read {}: {err}", path.display()))?;
        let mut loader = Loader {
            env_root: path,
            stack: vec![canonical.clone()],
            loaded: HashSet::from([canonical]),
            rules: IndexMap::new(),
            sources: HashMap::new(),
            errors: Vec::new(),
            warnings: Vec::new(),
        };

        loader.load_includes(path, &root.include)?;
        loader.merge_rules(path, false, root.rules);

        if loader.errors.is_empty() {
            Ok((
                Self {
                    checkupdate: root.checkupdate,
                    noauth: root.noauth,
                    rules: loader.rules,
                },
                loader.warnings,
            ))
        } else {
            Err(format!(
                "invalid configuration in {}:\n  {}",
                path.display(),
                loader.errors.join("\n  ")
            ))
        }
    }
}

struct Loader<'a> {
    env_root: &'a Path,
    stack: Vec<PathBuf>,
    loaded: HashSet<PathBuf>,
    rules: IndexMap<String, Rule>,
    sources: HashMap<String, PathBuf>,
    errors: Vec<String>,
    warnings: Vec<String>,
}

impl Loader<'_> {
    fn load_includes(&mut self, base_file: &Path, entries: &[String]) -> Result<(), String> {
        for entry in entries {
            let include_path = resolve_include_path(base_file, entry).map_err(|err| {
                format!("invalid configuration in {}: {err}", base_file.display())
            })?;
            let canonical = fs::canonicalize(&include_path).map_err(|err| {
                format!(
                    "could not read {} (included from {}): {err}",
                    include_path.display(),
                    base_file.display()
                )
            })?;
            if let Some(pos) = self.stack.iter().position(|item| item == &canonical) {
                let mut cycle: Vec<String> = self.stack[pos..]
                    .iter()
                    .map(|item| item.display().to_string())
                    .collect();
                cycle.push(canonical.display().to_string());
                return Err(format!("include cycle detected: {}", cycle.join(" -> ")));
            }
            if !self.loaded.insert(canonical.clone()) {
                return Err(format!(
                    "invalid configuration in {}: duplicate include {}",
                    base_file.display(),
                    include_path.display()
                ));
            }

            let values = read_toml(&include_path, self.env_root)?;
            let file: IncludeFile = values
                .try_into()
                .map_err(|err| format!("could not parse {}:\n{err}", include_path.display()))?;

            self.stack.push(canonical);
            self.load_includes(&include_path, &file.include)?;
            self.stack.pop();

            self.merge_rules(&include_path, true, file.rules);
        }
        Ok(())
    }

    fn merge_rules(&mut self, source: &Path, is_include: bool, incoming: IndexMap<String, Rule>) {
        for (name, rule) in incoming {
            if let Some(existing) = self.sources.get(&name) {
                self.errors.push(format!(
                    "duplicate rule {name:?} (defined in {} and {})",
                    existing.display(),
                    source.display()
                ));
                continue;
            }
            let mut rule_errors = Vec::new();
            let mut rule_warnings = Vec::new();
            rule.validate(&name, &mut rule_errors, &mut rule_warnings);
            if is_include {
                let prefix = source.display();
                self.errors
                    .extend(rule_errors.into_iter().map(|err| format!("{prefix}: {err}")));
                self.warnings.extend(
                    rule_warnings
                        .into_iter()
                        .map(|warn| format!("{prefix}: {warn}")),
                );
            } else {
                self.errors.extend(rule_errors);
                self.warnings.extend(rule_warnings);
            }
            self.sources.insert(name.clone(), source.to_path_buf());
            self.rules.insert(name, rule);
        }
    }
}

fn read_toml(path: &Path, env_root: &Path) -> Result<Value, String> {
    let source = fs::read_to_string(path)
        .map_err(|err| format!("could not read {}: {err}", path.display()))?;
    let mut values = toml::from_str(&source)
        .map_err(|err| format!("could not parse {}:\n{err}", path.display()))?;
    environment::resolve(&mut values, env_root)
        .map_err(|err| format!("invalid configuration in {}: {err}", path.display()))?;
    Ok(values)
}

fn resolve_include_path(base_file: &Path, entry: &str) -> Result<PathBuf, String> {
    if entry.trim().is_empty() {
        return Err("include entries must not be blank".into());
    }
    let expanded =
        if entry == "~" || entry.starts_with("~/") || cfg!(windows) && entry.starts_with("~\\") {
            let home = std::env::home_dir()
                .ok_or_else(|| "could not resolve home directory".to_string())?;
            if entry == "~" {
                home
            } else {
                home.join(&entry[2..])
            }
        } else {
            PathBuf::from(entry)
        };
    if expanded.is_absolute() {
        return Ok(expanded);
    }
    let parent = base_file
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    Ok(parent.join(expanded))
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

#[cfg(test)]
mod tests {
    use super::*;

    fn write_file(path: &Path, content: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }

    #[test]
    fn loads_included_rule_files_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("config.toml");
        write_file(
            &main,
            r#"
checkupdate = true
noauth = true
include = ["rules/first.toml", "rules/second.toml"]

[rule.main]
path = "/tmp/main"
[[rule.main.task]]
type = "remove"
"#,
        );
        write_file(
            &dir.path().join("rules/first.toml"),
            r#"
[rule.first]
path = "/tmp/first"
[[rule.first.task]]
type = "remove"
"#,
        );
        write_file(
            &dir.path().join("rules/second.toml"),
            r#"
[rule.second]
path = "/tmp/second"
[[rule.second.task]]
type = "remove"
"#,
        );

        let (config, warnings) = Config::load(&main).unwrap();
        assert!(warnings.is_empty());
        assert!(config.checkupdate);
        assert!(config.noauth);
        let names: Vec<_> = config.rules.keys().map(String::as_str).collect();
        assert_eq!(names, vec!["first", "second", "main"]);
    }

    #[test]
    fn supports_single_include_string_and_nested_relative_includes() {
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("config.toml");
        write_file(&main, r#"include = "rules/media.toml""#);
        write_file(
            &dir.path().join("rules/media.toml"),
            r#"
include = ["nested/videos.toml"]

[rule.photos]
path = "/tmp/photos"
[[rule.photos.task]]
type = "remove"
"#,
        );
        write_file(
            &dir.path().join("rules/nested/videos.toml"),
            r#"
[rule.videos]
path = "/tmp/videos"
[[rule.videos.task]]
type = "remove"
"#,
        );

        let (config, _) = Config::load(&main).unwrap();
        let names: Vec<_> = config.rules.keys().map(String::as_str).collect();
        assert_eq!(names, vec!["videos", "photos"]);
    }

    #[test]
    fn resolves_env_from_main_config_dir_in_included_files_and_include_paths() {
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("config.toml");
        write_file(
            &dir.path().join(".env"),
            "FACADE_INC_DIR=rules\nFACADE_INC_TOKEN=secret123\n",
        );
        write_file(&main, r#"include = ["${FACADE_INC_DIR}/notify.toml"]"#);
        write_file(
            &dir.path().join("rules/notify.toml"),
            r#"
[rule.notify]
path = "/tmp/notify"
[[rule.notify.task]]
type = "webhook"
url = "https://example.test/hook?token=${FACADE_INC_TOKEN}"
"#,
        );

        let (config, _) = Config::load(&main).unwrap();
        assert_eq!(
            config.rules["notify"].tasks[0]
                .options
                .get("url")
                .and_then(Value::as_str),
            Some("https://example.test/hook?token=secret123")
        );
    }

    #[test]
    fn rejects_duplicate_rules_across_files() {
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("config.toml");
        write_file(
            &main,
            r#"
include = ["rules/a.toml", "rules/b.toml"]

[rule.videos]
path = "/tmp/main"
[[rule.videos.task]]
type = "remove"
"#,
        );
        write_file(
            &dir.path().join("rules/a.toml"),
            r#"
[rule.videos]
path = "/tmp/a"
[[rule.videos.task]]
type = "remove"
"#,
        );
        write_file(
            &dir.path().join("rules/b.toml"),
            r#"
[rule.videos]
path = "/tmp/b"
[[rule.videos.task]]
type = "remove"
"#,
        );

        let err = Config::load(&main).unwrap_err();
        assert!(err.contains("duplicate rule \"videos\""), "{err}");
    }

    #[test]
    fn detects_self_and_mutual_include_cycles() {
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("config.toml");
        write_file(&main, r#"include = ["config.toml"]"#);
        let err = Config::load(&main).unwrap_err();
        assert!(err.contains("include cycle detected"), "{err}");

        let a = dir.path().join("a.toml");
        let b = dir.path().join("b.toml");
        write_file(&main, r#"include = ["a.toml"]"#);
        write_file(&a, r#"include = ["b.toml"]"#);
        write_file(&b, r#"include = ["a.toml"]"#);
        let err = Config::load(&main).unwrap_err();
        assert!(err.contains("include cycle detected"), "{err}");
    }

    #[test]
    fn rejects_duplicate_includes_including_diamond_and_dotdot() {
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("config.toml");
        write_file(&main, r#"include = ["rules/a.toml", "rules/../rules/a.toml"]"#);
        write_file(&dir.path().join("rules/a.toml"), "");
        let err = Config::load(&main).unwrap_err();
        assert!(err.contains("duplicate include"), "{err}");

        write_file(&main, r#"include = ["rules/a.toml", "rules/b.toml"]"#);
        write_file(&dir.path().join("rules/a.toml"), r#"include = ["shared.toml"]"#);
        write_file(&dir.path().join("rules/b.toml"), r#"include = ["shared.toml"]"#);
        write_file(&dir.path().join("rules/shared.toml"), "");
        let err = Config::load(&main).unwrap_err();
        assert!(err.contains("duplicate include"), "{err}");
    }

    #[test]
    fn rejects_global_fields_and_missing_or_blank_includes() {
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("config.toml");

        write_file(&main, r#"include = ["rules/bad.toml"]"#);
        write_file(&dir.path().join("rules/bad.toml"), "checkupdate = true\n");
        let err = Config::load(&main).unwrap_err();
        assert!(err.contains("unknown field `checkupdate`"), "{err}");

        write_file(&main, r#"include = ["rules/missing.toml"]"#);
        let err = Config::load(&main).unwrap_err();
        assert!(err.contains("missing.toml"), "{err}");

        write_file(&main, r#"include = ["   "]"#);
        let err = Config::load(&main).unwrap_err();
        assert!(err.contains("must not be blank"), "{err}");
    }

    #[test]
    fn attributes_validation_errors_to_included_file() {
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("config.toml");
        let included = dir.path().join("rules/broken.toml");
        write_file(&main, r#"include = ["rules/broken.toml"]"#);
        write_file(
            &included,
            r#"
[rule.broken]
path = "/tmp/broken"
[[rule.broken.task]]
type = "copy"
"#,
        );

        let err = Config::load(&main).unwrap_err();
        assert!(err.contains("broken.toml"), "{err}");
        assert!(err.contains("dest must be a nonblank string"), "{err}");
    }

    #[test]
    fn allows_empty_included_file() {
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("config.toml");
        write_file(&main, r#"include = ["rules/empty.toml"]"#);
        write_file(&dir.path().join("rules/empty.toml"), "# placeholder\n");

        let (config, warnings) = Config::load(&main).unwrap();
        assert!(warnings.is_empty());
        assert!(config.rules.is_empty());
    }
}
