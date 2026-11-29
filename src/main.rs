#![forbid(unsafe_code)]

mod background;
mod cli;

use std::{
    path::{Path, PathBuf},
    process::ExitCode,
};

use cli::Command;
use facade::{App, RemoteError, db, pipeline::run_anonymous};

#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("facade: {err}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<(), String> {
    let args = cli::parse()?;
    let level = if args.verbose {
        tracing::Level::INFO
    } else {
        tracing::Level::WARN
    };
    tracing_subscriber::fmt()
        .with_max_level(level)
        .with_writer(std::io::stderr)
        .init();

    let config = || {
        args.config
            .clone()
            .map_or_else(cli::default_config_path, Ok)
    };
    match args.command.unwrap_or(Command::Start) {
        Command::Trigger {
            rule,
            dry_run: true,
        } => {
            println!("{}", App::load(config()?)?.preview(Some(&rule)).await?);
            Ok(())
        }
        Command::Trigger {
            rule,
            dry_run: false,
        } => {
            facade::trigger(args.port, &rule)
                .await
                .map_err(|err| err.to_string())?;
            println!("Queued rule {rule:?}");
            Ok(())
        }
        Command::Retry { id } => {
            facade::retry(args.port, id)
                .await
                .map_err(|err| err.to_string())?;
            println!("Queued retry of file run #{id}");
            Ok(())
        }
        Command::Reload => {
            facade::reload(args.port)
                .await
                .map_err(|err| err.to_string())?;
            println!("Configuration reloaded");
            Ok(())
        }
        Command::Update => {
            println!("{}", facade::update().await?);
            Ok(())
        }
        Command::Config => {
            let location = match facade::live_status(args.port).await {
                Ok(status) => PathBuf::from(status.config),
                Err(RemoteError::Offline(_)) => {
                    std::path::absolute(config()?).map_err(|err| err.to_string())?
                }
                Err(err) => return Err(err.to_string()),
            };
            println!("{}", location.display());
            Ok(())
        }
        Command::Run {
            path,
            task,
            options,
        } => {
            let config = config()?;
            let task = cli::run_task(&config, task, options)?;
            run_anonymous(&db::path_for_config(&config), path, task).await
        }
        Command::Status => status(args.port, args.config.as_deref(), config).await,
        Command::Check => {
            let app = App::load(config()?)?;
            app.check_tools().await?;
            let report = app.preview(None).await?;
            if !report.is_empty() {
                println!("{report}");
            }
            Ok(())
        }
        Command::Start if args.background => {
            let path = config()?;
            background::start(&path, args.port, args.verbose).await
        }
        Command::Start => App::load(config()?)?.start(args.port).await,
    }
}

async fn status(
    port: u16,
    requested: Option<&Path>,
    local_config: impl FnOnce() -> Result<PathBuf, String>,
) -> Result<(), String> {
    let config = match facade::live_status(port).await {
        Ok(status) => {
            let state = if status.reloading {
                "reloading"
            } else {
                "running"
            };
            println!("Daemon {state} at 127.0.0.1:{port} ({})", status.config);
            for rule in status.rules {
                let available = if rule.available {
                    "available"
                } else {
                    "worker stopped"
                };
                println!(
                    "  {} ({}, {available}, {} queued)",
                    rule.name, rule.mode, rule.queued
                );
                for root in rule.roots {
                    if let Some(issue) = root.issue {
                        println!("    {:?}: unhealthy ({issue})", root.path);
                    } else {
                        println!("    {:?}: watching", root.path);
                    }
                }
            }
            requested.map_or_else(|| PathBuf::from(status.config), Path::to_owned)
        }
        Err(err) => {
            println!("Live daemon status unavailable ({err})");
            local_config()?
        }
    };
    let path = db::path_for_config(&config);
    match tokio::fs::metadata(&path).await {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            println!("No saved history at {}", path.display())
        }
        _ => println!("{}", db::status(&path).await?),
    }
    Ok(())
}
