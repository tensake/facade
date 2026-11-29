use std::path::Path;

use sqlx::{
    SqlitePool,
    sqlite::{SqliteConnectOptions, SqlitePoolOptions},
};

use super::{Progress, Version, schema};

pub(crate) struct PreviewHistory(SqlitePool);

pub(crate) enum PreviewCandidate {
    Work {
        step: usize,
        match_path: Option<String>,
    },
    Skip(String),
}

impl PreviewHistory {
    pub(crate) async fn open(path: &Path) -> Result<Option<Self>, String> {
        match tokio::fs::metadata(path).await {
            Ok(_) => read_only(path).await.map(|(pool, _)| Some(Self(pool))),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(format!("could not inspect {}: {err}", path.display())),
        }
    }

    pub(crate) async fn checkpoints(
        &self,
        name: &str,
        revision: &str,
    ) -> Result<Vec<Progress>, String> {
        super::history::changed_checkpoints(&self.0, name, revision)
            .await
            .map_err(db_error)
    }

    pub(crate) async fn candidate(
        &self,
        name: &str,
        revision: &str,
        version: &Version,
    ) -> Result<PreviewCandidate, String> {
        let row = super::history::find_version(&self.0, name, revision, version, false)
            .await
            .map_err(db_error)?;
        if let Some(row) = row {
            if matches!(row.state.as_str(), "pending" | "retryable") && row.revision == revision {
                let progress = row.into_progress().map_err(db_error)?;
                if progress.current.is_current().await {
                    return Ok(PreviewCandidate::Work {
                        step: progress.next_step,
                        match_path: Some(progress.match_path().into_owned()),
                    });
                }
                return Ok(PreviewCandidate::Skip("saved file version changed".into()));
            }
            return Ok(PreviewCandidate::Skip(row.state));
        }
        if super::history::is_produced(&self.0, name, version, false)
            .await
            .map_err(db_error)?
        {
            return Ok(PreviewCandidate::Skip(
                "file version was produced by Facade".into(),
            ));
        }
        Ok(PreviewCandidate::Work {
            step: 0,
            match_path: None,
        })
    }
}

pub(super) async fn read_only(path: &Path) -> Result<(SqlitePool, i64), String> {
    let options = SqliteConnectOptions::new().filename(path).read_only(true);
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .map_err(|err| format!("could not read database {}: {err}", path.display()))?;
    let version = sqlx::query_scalar::<_, i64>("PRAGMA user_version")
        .fetch_one(&pool)
        .await
        .map_err(db_error)?;
    if !(schema::BASELINE..=schema::latest()).contains(&version) {
        return Err(format!(
            "database schema version {version}; supported versions are {} through {}",
            schema::BASELINE,
            schema::latest()
        ));
    }
    Ok((pool, version))
}

fn db_error(err: sqlx::Error) -> String {
    err.to_string()
}
