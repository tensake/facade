use chrono::{Local, TimeZone};
use croner::Cron;
use tokio::{
    sync::{mpsc, oneshot},
    time,
};

use crate::{
    db::{Database, Source},
    helper::files::QUIET,
    queue::Job,
};

const MAX_RESCANS: u8 = 5;

pub(crate) async fn run(
    expression: &str,
    db: &Database,
    name: &str,
    revision: &str,
    queue: mpsc::Sender<Job>,
) -> Result<(), String> {
    let cron: Cron = expression
        .parse()
        .map_err(|err| format!("invalid cron: {err}"))?;
    let mut unsettled = false;
    if expression.trim().eq_ignore_ascii_case("@daily") {
        let last = db
            .last_cron_run(name, revision)
            .await
            .map_err(|err| err.to_string())?;
        if last
            .and_then(|timestamp| Local.timestamp_opt(timestamp, 0).single())
            .is_none_or(|last| last.date_naive() < Local::now().date_naive())
        {
            unsettled = scan(&queue).await?;
        }
    }
    let mut rescans = 0;
    loop {
        let now = Local::now();
        let next = cron
            .find_next_occurrence(&now, false)
            .map_err(|err| format!("could not find the next run: {err}"))?;
        let scheduled_wait = (next - now).to_std().unwrap_or_default();
        if unsettled && rescans < MAX_RESCANS && QUIET < scheduled_wait {
            rescans += 1;
            time::sleep(QUIET).await;
        } else {
            if unsettled && rescans == MAX_RESCANS {
                tracing::warn!(rule = name, "some files did not settle during cron rescans");
            }
            rescans = 0;
            time::sleep(scheduled_wait).await;
        }

        unsettled = scan(&queue).await?;
    }
}

async fn scan(queue: &mpsc::Sender<Job>) -> Result<bool, String> {
    let (finished, completed) = oneshot::channel();
    queue
        .send(Job::Scan(Source::Cron, Some(finished)))
        .await
        .map_err(|_| "rule queue closed")?;
    completed.await.map_err(|_| "rule queue closed".into())
}
