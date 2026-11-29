use std::{
    collections::HashMap,
    fs, io,
    path::{Path, PathBuf},
};

use globset::GlobBuilder;
use regex::bytes::Regex;

use crate::config::Exclude;

#[derive(Clone, Default)]
pub(crate) struct Filter {
    disabled: bool,
    configured: Vec<Pattern>,
}

impl Filter {
    pub(crate) fn new(exclude: Option<&Exclude>) -> Result<Self, String> {
        match exclude {
            Some(Exclude::Toggle(false)) => Ok(Self {
                disabled: true,
                configured: Vec::new(),
            }),
            Some(Exclude::Patterns(patterns)) => Ok(Self {
                disabled: false,
                configured: parse(patterns.iter().map(String::as_str))?,
            }),
            _ => Ok(Self::default()),
        }
    }
}

#[derive(Default)]
pub(crate) struct IgnoreCache(HashMap<PathBuf, Result<Vec<Pattern>, String>>);

impl IgnoreCache {
    pub(crate) fn invalidate_subtree(&mut self, directory: &Path) {
        self.0.retain(|path, _| !path.starts_with(directory));
    }

    pub(crate) fn invalidate(&mut self, file: &Path) {
        if file
            .file_name()
            .is_some_and(|name| name == ".facade-ignore")
            && let Some(parent) = file.parent()
        {
            self.0.remove(parent);
        }
    }

    pub(crate) fn excludes(
        &mut self,
        filter: &Filter,
        root: &Path,
        path: &Path,
    ) -> Result<bool, String> {
        let relative = path.strip_prefix(root).map_err(|err| err.to_string())?;
        if relative.ancestors().any(is_facade_temp) {
            return Ok(true);
        }
        if filter.disabled {
            return Ok(false);
        }
        if let Some(include) = decision(&filter.configured, relative) {
            return Ok(!include);
        }
        let mut directory = path.parent();
        while let Some(parent) = directory.filter(|parent| parent.starts_with(root)) {
            let patterns =
                self.0
                    .entry(parent.to_owned())
                    .or_insert_with(|| {
                        let file = parent.join(".facade-ignore");
                        match fs::read_to_string(&file) {
                            Ok(text) => parse(text.lines())
                                .map_err(|err| format!("{}: {err}", file.display())),
                            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
                            Err(err) => Err(format!("could not read {}: {err}", file.display())),
                        }
                    })
                    .as_ref()
                    .map_err(Clone::clone)?;
            if let Some(include) =
                decision(patterns, path.strip_prefix(parent).expect("parent of path"))
            {
                return Ok(!include);
            }
            if parent == root {
                break;
            }
            directory = parent.parent();
        }
        Ok(relative.ancestors().any(is_ignored_name)
            || path
                .ancestors()
                .take_while(|path| *path != root)
                .any(os_hidden))
    }
}

#[derive(Clone)]
struct Pattern {
    regex: Regex,
    include: bool,
    anchored: bool,
    directory: bool,
}

fn parse<'a>(lines: impl IntoIterator<Item = &'a str>) -> Result<Vec<Pattern>, String> {
    let mut patterns = Vec::new();
    for line in lines {
        let line = line.trim();
        if line.is_empty() || line.starts_with(['#', ';']) {
            continue;
        }
        if line == "!" {
            patterns.clear();
            continue;
        }
        let (include, pattern) = match (line.strip_prefix("+ "), line.strip_prefix("- ")) {
            (Some(pattern), _) => (true, pattern.trim_start()),
            (_, Some(pattern)) => (false, pattern.trim_start()),
            _ => (false, line),
        };
        let anchored = pattern.starts_with('/');
        let directory = pattern.ends_with('/');
        let pattern = pattern.strip_prefix('/').unwrap_or(pattern);
        let pattern = pattern.strip_suffix('/').unwrap_or(pattern);
        if pattern.is_empty() {
            return Err(format!("empty filter pattern {line:?}"));
        }
        let regex =
            pattern_regex(pattern).map_err(|err| format!("invalid filter {line:?}: {err}"))?;
        patterns.push(Pattern {
            regex,
            include,
            anchored,
            directory,
        });
    }
    Ok(patterns)
}

fn pattern_regex(pattern: &str) -> Result<Regex, String> {
    // Compile glob syntax with globset and embed {{regex}} segments afterward.
    let mut prefix = String::from("FacadeRegexPart");
    while pattern.contains(&prefix) {
        prefix.push('_');
    }
    let mut parts = Vec::new();
    let mut glob = String::new();
    let mut remaining = pattern;
    while let Some(character) = remaining.chars().next() {
        let tail = &remaining[character.len_utf8()..];
        let (expression, rest) = match character {
            '\\' => {
                let escaped = tail.chars().next().ok_or("dangling glob escape")?;
                glob.push(character);
                glob.push(escaped);
                remaining = &tail[escaped.len_utf8()..];
                continue;
            }
            '{' if tail.starts_with('{') => {
                let raw = &tail[1..];
                let end = raw.find("}}").ok_or("unclosed {{regex}}")?;
                let end = end
                    + raw[end + 2..]
                        .bytes()
                        .take_while(|&byte| byte == b'}')
                        .count();
                (format!("(?u:{})", &raw[..end]), &raw[end + 2..])
            }
            '*' if tail.starts_with('*') => {
                if tail.starts_with("**") {
                    return Err("a wildcard can use at most two consecutive stars".into());
                }
                (String::from("(?-u:.*)"), &tail[1..])
            }
            '?' => (String::from("(?u:[^/])"), tail),
            '[' => {
                let (class, rest) = character_class(tail)?;
                let class = class
                    .strip_prefix('!')
                    .map_or_else(|| class.to_owned(), |class| format!("^{class}"));
                (format!("(?u:[{class}])"), rest)
            }
            _ => {
                glob.push(character);
                remaining = tail;
                continue;
            }
        };
        let token = format!("{prefix}{}End", parts.len());
        glob.push_str(&token);
        parts.push((token, expression));
        remaining = rest;
    }
    let compiled = GlobBuilder::new(&glob)
        .literal_separator(true)
        .backslash_escape(true)
        .build()
        .map_err(|err| err.to_string())?;
    let mut source = compiled.regex().to_owned();
    for (token, expression) in parts {
        source = source.replace(&token, &expression);
    }
    Regex::new(&source).map_err(|err| err.to_string())
}

fn character_class(input: &str) -> Result<(&str, &str), String> {
    let mut nested = 0;
    let mut escaped = false;
    for (index, character) in input.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match character {
            '\\' => escaped = true,
            '[' => nested += 1,
            ']' if nested == 0 => return Ok((&input[..index], &input[index + 1..])),
            ']' => nested -= 1,
            _ => {}
        }
    }
    Err("unclosed character class".into())
}

fn decision(patterns: &[Pattern], relative: &Path) -> Option<bool> {
    patterns.iter().find_map(|pattern| {
        if pattern.directory {
            relative
                .ancestors()
                .skip(1)
                .any(|path| pattern.matches(path))
                .then_some(pattern.include)
        } else {
            pattern.matches(relative).then_some(pattern.include)
        }
    })
}

impl Pattern {
    fn matches(&self, path: &Path) -> bool {
        let path = path.as_os_str().as_encoded_bytes();
        #[cfg(windows)]
        let normalized: Vec<_> = path
            .iter()
            .map(|&byte| if byte == b'\\' { b'/' } else { byte })
            .collect();
        #[cfg(windows)]
        let path = normalized.as_slice();
        if self.regex.is_match(path) {
            return true;
        }
        !self.anchored
            && path
                .iter()
                .enumerate()
                .any(|(index, byte)| *byte == b'/' && self.regex.is_match(&path[index + 1..]))
    }
}

pub(crate) fn is_facade_temp(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| name.to_string_lossy().starts_with(".facade-tmp-"))
}

fn is_ignored_name(path: &Path) -> bool {
    let Some(name) = path.file_name() else {
        return false;
    };
    let name = name.to_string_lossy();
    name.starts_with('.')
        || name.starts_with("~$")
        || [".tmp", ".part", ".crdownload", ".swp"]
            .iter()
            .any(|suffix| name.ends_with(suffix))
}

#[cfg(windows)]
fn os_hidden(path: &Path) -> bool {
    use std::os::windows::fs::MetadataExt;
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_attributes() & 0x2 != 0)
}

#[cfg(not(windows))]
fn os_hidden(_: &Path) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns_and_ignore_files_override_defaults() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::write(root.join(".facade-ignore"), "+ /visible.tmp\n- /cache/\n").unwrap();
        let patterns = Exclude::Patterns(vec!["+ /cache/keep.{{txt|md}}".into(), "- *.bak".into()]);
        let filter = Filter::new(Some(&patterns)).unwrap();
        let mut cache = IgnoreCache::default();
        let mut excludes = |name: &str| cache.excludes(&filter, root, &root.join(name)).unwrap();
        assert!(!excludes("visible.tmp"));
        assert!(excludes("sub/visible.tmp"));
        assert!(excludes("cache/drop.txt"));
        assert!(!excludes("cache/keep.txt"));
        assert!(excludes("folder/file.bak"));
        assert!(excludes(".facade-tmp-one"));
    }

    #[test]
    fn rclone_wildcards_are_path_aware() {
        assert!(
            pattern_regex("folder/**.png")
                .unwrap()
                .is_match(b"folder/deep/icon.png")
        );
        assert!(
            !pattern_regex("folder/*.png")
                .unwrap()
                .is_match(b"folder/deep/icon.png")
        );
        assert!(
            pattern_regex("file[[:digit:]].{{a{3}}}")
                .unwrap()
                .is_match(b"file5.aaa")
        );
        assert!(pattern_regex("?").unwrap().is_match("é".as_bytes()));
        assert!(pattern_regex("name***").is_err());
    }
}
