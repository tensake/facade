#![forbid(unsafe_code)]

pub mod config;
pub mod db;
pub mod pipeline;

mod daemon;
mod helper;
mod preview;
mod queue;
mod tasks;

use std::{path::PathBuf, sync::Arc};

use config::Config;
pub use daemon::{BACKGROUND_READY, LiveStatus};
pub use helper::update::update;
pub use helper::web::{DEFAULT_PORT, RemoteError, live_status, reload, retry, trigger};

pub struct App {
    config: Config,
    config_path: PathBuf,
}

impl App {
    pub fn load(config_path: PathBuf) -> Result<Self, String> {
        let (config, warnings) = Config::load(&config_path)?;
        for warning in warnings {
            tracing::warn!("{warning}");
        }
        Ok(Self {
            config,
            config_path,
        })
    }

    pub async fn check_tools(&self) -> Result<(), String> {
        tasks::check_tools(self.config.rules.values().flat_map(|rule| &rule.tasks)).await
    }

    pub async fn preview(&self, rule: Option<&str>) -> Result<String, String> {
        preview::report(&self.config, &self.config_path, rule).await
    }

    pub async fn start(self, port: u16) -> Result<(), String> {
        let listener = helper::web::bind(port).await?;
        let writer = db::Writer::open(&db::path_for_config(&self.config_path), false).await?;
        let path = std::path::absolute(&self.config_path).map_err(|err| err.to_string())?;
        let check_updates = self.config.checkupdate;
        let daemon = daemon::Daemon::new(writer.db.clone(), path, self.config).await?;
        let update_check = check_updates.then(|| tokio::spawn(helper::update::check()));
        let result = helper::web::serve(listener, Arc::new(daemon)).await;
        if let Some(check) = update_check {
            check.abort();
        }
        result
    }
}
