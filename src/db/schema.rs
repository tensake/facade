use sqlx::{AssertSqlSafe, SqlitePool, raw_sql};

pub(super) const BASELINE: i64 = 1;
const SCHEMA: &str = include_str!("schema.sql");
const MIGRATIONS: &[(i64, &str)] = &[
    (2, include_str!("migrations/002_exec_move_target.sql")),
    (3, include_str!("migrations/003_checkpoint_match_path.sql")),
];

pub(super) async fn initialize(pool: &SqlitePool) -> Result<(), String> {
    let mut transaction = pool.begin_with("BEGIN IMMEDIATE").await.map_err(db_error)?;
    let mut version = sqlx::query_scalar::<_, i64>("PRAGMA user_version")
        .fetch_one(&mut *transaction)
        .await
        .map_err(db_error)?;
    if version > latest() {
        return Err(format!(
            "database schema version {version} is newer than supported version {}",
            latest()
        ));
    }

    if version == 0 {
        let has_tables = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name NOT GLOB 'sqlite_*')",
        )
        .fetch_one(&mut *transaction)
        .await
        .map_err(db_error)?;
        if has_tables {
            return Err("database contains tables but has no Facade schema version".into());
        }
        raw_sql(SCHEMA)
            .execute(&mut *transaction)
            .await
            .map_err(db_error)?;
        version = BASELINE;
    }
    for &(target, migration) in MIGRATIONS {
        if target <= version {
            continue;
        }
        if target != version + 1 {
            return Err(format!(
                "missing migration from schema version {version} to {}",
                version + 1
            ));
        }
        raw_sql(migration)
            .execute(&mut *transaction)
            .await
            .map_err(db_error)?;
        version = target;
    }
    // SQLite does not accept bind parameters in this PRAGMA. Only an integer is interpolated.
    sqlx::query(AssertSqlSafe(format!("PRAGMA user_version = {version}")))
        .execute(&mut *transaction)
        .await
        .map_err(db_error)?;
    transaction.commit().await.map_err(db_error)
}

pub(super) fn latest() -> i64 {
    MIGRATIONS.last().map_or(BASELINE, |(version, _)| *version)
}

fn db_error(err: sqlx::Error) -> String {
    err.to_string()
}
