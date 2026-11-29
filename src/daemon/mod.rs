mod types;

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, RwLock},
};

use tokio::{
    sync::{RwLock as AsyncRwLock, mpsc},
    task::JoinSet,
};

use crate::{
    config::{Config, Rule},
    db::{self, Database, Source},
    helper::{cron, files::ScanPlan, watcher, web::Auth},
    queue::{self, Job},
};

pub(crate) use types::Reject;
pub use types::{BACKGROUND_READY, LiveStatus, RuleStatus};

pub(crate) struct Daemon {
    database: Database,
    path: PathBuf,
    pub(crate) auth: RwLock<Auth>,
    running: AsyncRwLock<Running>,
}

#[derive(Clone)]
struct PreparedRule {
    name: String,
    revision: String,
    rule: Arc<Rule>,
    scan: Arc<ScanPlan>,
}

struct Plan {
    rules: Vec<PreparedRule>,
}

impl Plan {
    fn prepare(config: Config) -> Result<(Self, Auth), String> {
        let auth = Auth::load(config.noauth)?;
        let mut rules = Vec::new();
        for (name, rule) in config.rules {
            let revision = db::revision(&rule)?;
            let scan = Arc::new(ScanPlan::for_rule(&rule)?);
            rules.push(PreparedRule {
                name,
                revision,
                rule: Arc::new(rule),
                scan,
            });
        }
        Ok((Self { rules }, auth))
    }

    async fn audit(&self, database: &Database) -> Result<(), String> {
        let revisions: HashMap<_, _> = self
            .rules
            .iter()
            .map(|rule| (rule.name.clone(), rule.revision.clone()))
            .collect();
        database
            .audit(&revisions)
            .await
            .map_err(|err| format!("could not check saved file runs: {err}"))
    }
}

struct Running {
    plan: Plan,
    queues: HashMap<String, RuleWorker>,
    sources: JoinSet<()>,
    workers: JoinSet<()>,
}

struct RuleWorker {
    queue: mpsc::Sender<Job>,
    watch: Option<watcher::Health>,
    mode: &'static str,
    revision: String,
}

impl Running {
    fn start(database: &Database, plan: Plan) -> Self {
        let mut running = Self {
            plan,
            queues: HashMap::new(),
            sources: JoinSet::new(),
            workers: JoinSet::new(),
        };
        for prepared in &running.plan.rules {
            let (send, receive) = queue::channel();
            let watch = prepared
                .rule
                .watch
                .then(|| watcher::health(&prepared.rule.path));
            let mode = if prepared.rule.watch {
                "watch"
            } else if prepared.rule.cron.is_some() {
                "cron"
            } else {
                "manual"
            };
            running.queues.insert(
                prepared.name.clone(),
                RuleWorker {
                    queue: send.clone(),
                    watch: watch.clone(),
                    mode,
                    revision: prepared.revision.clone(),
                },
            );

            let worker = prepared.clone();
            let db = database.clone();
            running.workers.spawn(async move {
                if let Err(err) = queue::run(
                    &db,
                    &worker.name,
                    &worker.rule,
                    &worker.revision,
                    &worker.scan,
                    receive,
                )
                .await
                {
                    tracing::warn!(rule = worker.name, "{err}");
                }
            });

            let source = prepared.clone();
            let db = database.clone();
            if let Some(health) = watch {
                running.sources.spawn(async move {
                    if let Err(err) = watcher::run(
                        &db,
                        &source.name,
                        &source.rule,
                        &source.scan.filter,
                        &health,
                        send,
                    )
                    .await
                    {
                        tracing::warn!(rule = source.name, "{err}");
                    }
                });
            } else if let Some(expression) = source.rule.cron.clone() {
                running.sources.spawn(async move {
                    if let Err(err) =
                        cron::run(&expression, &db, &source.name, &source.revision, send).await
                    {
                        tracing::warn!(rule = source.name, "{err}");
                    }
                });
            }
        }
        running
    }

    async fn drain(&mut self) {
        self.sources.shutdown().await;
        self.queues.clear();
        while let Some(result) = self.workers.join_next().await {
            if let Err(err) = result {
                tracing::warn!("rule worker exited during reload: {err}");
            }
        }
    }
}

impl Daemon {
    pub(crate) async fn new(
        database: Database,
        path: PathBuf,
        config: Config,
    ) -> Result<Self, String> {
        let (plan, auth) = Plan::prepare(config)?;
        plan.audit(&database).await?;
        Ok(Self {
            path,
            auth: RwLock::new(auth),
            running: AsyncRwLock::new(Running::start(&database, plan)),
            database,
        })
    }

    pub(crate) fn status(&self) -> LiveStatus {
        let config = self.path.to_string_lossy().into_owned();
        let Ok(running) = self.running.try_read() else {
            return LiveStatus {
                config,
                reloading: true,
                rules: Vec::new(),
            };
        };
        let mut rules = Vec::new();
        for prepared in &running.plan.rules {
            if let Some(rule) = running.queues.get(&prepared.name) {
                rules.push(RuleStatus {
                    name: prepared.name.clone(),
                    mode: rule.mode.into(),
                    queued: rule.queue.max_capacity() - rule.queue.capacity(),
                    available: !rule.queue.is_closed(),
                    roots: rule
                        .watch
                        .as_ref()
                        .map(|health| health.read().unwrap_or_else(|err| err.into_inner()).clone())
                        .unwrap_or_default(),
                });
            }
        }
        LiveStatus {
            config,
            reloading: false,
            rules,
        }
    }

    pub(crate) fn trigger(&self, rule: &str) -> Result<(), Reject> {
        let running = self.running.try_read().map_err(|_| Reject::Busy)?;
        let worker = running.queues.get(rule).ok_or(Reject::UnknownRule)?;
        enqueue(worker, Job::Scan(Source::Trigger, None))
    }

    pub(crate) async fn retry(&self, id: i64) -> Result<(), Reject> {
        let target = self
            .database
            .retry_target(id)
            .await
            .map_err(Reject::Invalid)?;
        let running = self.running.try_read().map_err(|_| Reject::Busy)?;
        let worker = running
            .queues
            .get(&target.rule)
            .ok_or(Reject::UnknownRule)?;
        if worker.revision != target.revision {
            return Err(Reject::Invalid(format!(
                "file run #{id} cannot resume: rule revision changed"
            )));
        }
        enqueue(worker, Job::Retry(id, target.event))
    }

    pub(crate) async fn reload(&self) -> Result<(), Reject> {
        let mut running = self.running.try_write().map_err(|_| Reject::Busy)?;
        let (config, warnings) = Config::load(&self.path).map_err(Reject::Invalid)?;
        let (plan, auth) = Plan::prepare(config).map_err(Reject::Invalid)?;
        for warning in warnings {
            tracing::warn!("{warning}");
        }
        running.drain().await;
        if let Err(err) = plan.audit(&self.database).await {
            // Keep the previous configuration operational if the database is unavailable.
            let old = std::mem::replace(&mut running.plan, plan);
            *running = Running::start(&self.database, old);
            return Err(Reject::Invalid(err));
        }
        *self.auth.write().unwrap_or_else(|err| err.into_inner()) = auth;
        *running = Running::start(&self.database, plan);
        Ok(())
    }
}

fn enqueue(worker: &RuleWorker, job: Job) -> Result<(), Reject> {
    worker.queue.try_send(job).map_err(|err| match err {
        mpsc::error::TrySendError::Full(_) => Reject::QueueFull,
        mpsc::error::TrySendError::Closed(_) => Reject::QueueClosed,
    })
}
