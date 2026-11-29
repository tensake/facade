use std::path::PathBuf;

use clap::{Parser, Subcommand, value_parser};

#[derive(Parser)]
#[command(
    name = "facade",
    version,
    about,
    long_about = concat!(
        env!("CARGO_PKG_DESCRIPTION"),
        "\n\nWith no command, Facade starts the daemon. Use facade help [COMMAND] to see command-line help."
    )
)]
pub struct Args {
    /// With start, run in the background and write logs beside the config file.
    #[arg(short = 'd', long = "daemon", global = true)]
    pub background: bool,

    /// Use a TOML file instead of ~/.config/facade/config.toml.
    #[arg(short, long, value_name = "FILE", global = true)]
    pub config: Option<PathBuf>,

    /// Show daemon and task progress.
    #[arg(short, long, global = true)]
    pub verbose: bool,

    /// Local daemon port. Use the same port for commands that contact it.
    #[arg(long, value_name = "PORT", global = true, default_value_t = facade::DEFAULT_PORT, value_parser = value_parser!(u16).range(1..))]
    pub port: u16,

    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Subcommand)]
pub enum Command {
    /// Start the daemon in the foreground (default command).
    Start,
    /// Validate the config, check tools, and preview the first run.
    Check,
    /// Show daemon health, queued jobs, and recent file runs.
    Status,
    /// Print the active configuration file path.
    Config,
    /// Validate and apply the config after queued jobs finish.
    Reload,
    /// Update an archive install or show the package upgrade command.
    Update,
    /// Resume an interrupted or retryable file run on the daemon.
    Retry {
        /// Numeric file run ID shown by facade status.
        #[arg(value_name = "FILE_RUN_ID", value_parser = value_parser!(i64).range(1..))]
        id: i64,
    },
    /// Queue a configured rule on the running daemon.
    Trigger {
        /// Rule name from [rule.NAME] in the TOML config.
        #[arg(value_name = "RULE")]
        rule: String,

        /// Preview matching files and tasks locally without queuing work.
        #[arg(long)]
        dry_run: bool,
    },
    /// Run one task locally without a running daemon.
    Run {
        /// File or directory to process.
        #[arg(value_name = "PATH")]
        path: PathBuf,

        /// Task type: copy, move, transcode, rclone, exec, webhook, or remove.
        #[arg(value_name = "TASK")]
        task: String,

        /// Repeatable task settings. Quote the whole KEY=VALUE argument if it contains spaces.
        #[arg(value_name = "KEY=VALUE")]
        options: Vec<String>,
    },
}
