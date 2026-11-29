mod args;

use std::{
    env,
    path::{Path, PathBuf},
};

use clap::Parser;
use facade::config::Task;
use toml::{Table, Value};

use args::Args;
pub use args::Command;

pub fn parse() -> Result<Args, String> {
    let args = Args::parse();
    if args.background && !matches!(args.command, None | Some(Command::Start)) {
        return Err("-d is only valid with start".into());
    }
    Ok(args)
}

pub fn run_task(config: &Path, kind: String, options: Vec<String>) -> Result<Task, String> {
    let mut table = Table::new();
    table.insert("type".into(), Value::String(kind));
    for option in options {
        let (key, value) = option
            .split_once('=')
            .filter(|(key, _)| !key.trim().is_empty())
            .ok_or_else(|| format!("expected KEY=VALUE, got {option:?}"))?;
        if table.insert(key.into(), option_value(value)).is_some() {
            return Err(format!("duplicate task option {key:?}"));
        }
    }
    Task::from_options(config, table)
}

pub fn default_config_path() -> Result<PathBuf, String> {
    env::home_dir()
        .map(|home| home.join(".config").join("facade").join("config.toml"))
        .ok_or_else(|| "could not find your home directory; specify --config FILE".into())
}

fn option_value(value: &str) -> Value {
    if let Ok(mut table) = toml::from_str::<Table>(&format!("value = {value}"))
        && table.len() == 1
        && let Some(value) = table.remove("value")
    {
        return value;
    }
    Value::String(value.into())
}
