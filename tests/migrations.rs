//! The Flyway-compatible migrator against a disposable PostgreSQL 16: fresh databases,
//! baselines, validation failures, future versions and concurrent starts. The parity harness
//! (`scripts/parity/run.py --schema`) compares the result with the Java image's.

mod common;

use backend_rs::config::Config;
use backend_rs::flyway::{self, MIGRATIONS};
use sqlx::{Connection, PgPool, Row};

async fn setup() -> Option<(Config, PgPool)> {
    let (_, url) = common::fresh_database().await?;
    let config = Config::from_vars(common::local_env(&url, &[])).unwrap();
    let options = backend_rs::db::connect_options(&config.datasource);
    let pool = PgPool::connect_with(options).await.unwrap();
    Some((config, pool))
}

async fn migrate(config: &Config) -> Result<flyway::Outcome, String> {
    flyway::migrate(&config.datasource, &config.flyway).await
}

async fn history(
    pool: &PgPool,
) -> Vec<(
    i32,
    Option<String>,
    String,
    String,
    String,
    Option<i32>,
    String,
    bool,
)> {
    sqlx::query(
        "SELECT installed_rank, version, description, type, script, checksum, installed_by, success \
         FROM flyway_schema_history ORDER BY installed_rank",
    )
    .fetch_all(pool)
    .await
    .unwrap()
    .iter()
    .map(|row| {
        (
            row.get(0),
            row.get(1),
            row.get(2),
            row.get(3),
            row.get(4),
            row.get(5),
            row.get(6),
            row.get(7),
        )
    })
    .collect()
}

async fn count(pool: &PgPool, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

#[tokio::test]
async fn a_fresh_database_gets_all_29_migrations_and_flyways_history() {
    let Some((config, pool)) = setup().await else {
        return;
    };
    let outcome = migrate(&config).await.unwrap();
    assert!(outcome.created_history && !outcome.baselined);
    assert_eq!(outcome.applied, (1..=29).collect::<Vec<_>>());
    let rows = history(&pool).await;
    assert_eq!(rows.len(), 29);
    for (row, migration) in rows.iter().zip(MIGRATIONS) {
        assert_eq!(
            row.1.as_deref(),
            Some(migration.version.to_string().as_str())
        );
        assert_eq!(row.2, migration.description());
        assert_eq!(row.3, "SQL");
        assert_eq!(row.4, migration.script);
        assert_eq!(row.5, Some(migration.checksum()));
        assert_eq!(row.6, "postgres");
        assert!(row.7);
    }
    assert_eq!(rows[0].0, 1);
    assert_eq!(rows[28].0, 29);
    // 40 application tables plus the history table (data-config.md 1.6).
    let tables = count(
        &pool,
        "SELECT count(*) FROM information_schema.tables WHERE table_schema = 'public' AND table_type = 'BASE TABLE'",
    )
    .await;
    assert_eq!(tables, 41);
    assert_eq!(count(&pool, "SELECT count(*) FROM vat_rates").await, 32);
    // installed_on comes from the column default.
    let defaulted = count(
        &pool,
        "SELECT count(*) FROM flyway_schema_history WHERE installed_on > now() - interval '5 minutes'",
    )
    .await;
    assert_eq!(defaulted, 29);

    // A second start validates, runs the callback and changes nothing.
    let again = migrate(&config).await.unwrap();
    assert!(!again.created_history && again.applied.is_empty());
    assert_eq!(history(&pool).await, rows);
}

#[tokio::test]
async fn a_legacy_schema_without_history_is_baselined_at_version_1() {
    let Some((config, pool)) = setup().await else {
        return;
    };
    sqlx::raw_sql(MIGRATIONS[0].sql)
        .execute(&pool)
        .await
        .unwrap();
    let outcome = migrate(&config).await.unwrap();
    assert!(outcome.baselined);
    assert_eq!(outcome.applied, (2..=29).collect::<Vec<_>>());
    let rows = history(&pool).await;
    assert_eq!(
        rows[0],
        (
            1,
            Some("1".into()),
            "<< Flyway Baseline >>".into(),
            "BASELINE".into(),
            "<< Flyway Baseline >>".into(),
            None,
            "postgres".into(),
            true
        )
    );
    assert_eq!(rows.len(), 29);
    assert_eq!(rows[1].1.as_deref(), Some("2"));
    assert_eq!(rows[1].0, 2);
    assert_eq!(migrate(&config).await.unwrap().applied, Vec::<i32>::new());
}

#[tokio::test]
async fn a_non_empty_schema_without_baseline_on_migrate_is_refused() {
    let Some((mut config, pool)) = setup().await else {
        return;
    };
    sqlx::query("CREATE TABLE legacy (id int)")
        .execute(&pool)
        .await
        .unwrap();
    config.flyway.baseline_on_migrate = false;
    let error = migrate(&config).await.unwrap_err();
    assert!(error.contains("Found non-empty schema(s) \"public\" but no schema history table"));
}

#[tokio::test]
async fn validation_failures_stop_the_start() {
    let Some((config, pool)) = setup().await else {
        return;
    };
    migrate(&config).await.unwrap();

    sqlx::query("UPDATE flyway_schema_history SET checksum = 1 WHERE version = '2'")
        .execute(&pool)
        .await
        .unwrap();
    let error = migrate(&config).await.unwrap_err();
    assert!(
        error.contains("Migration checksum mismatch for migration version 2"),
        "{error}"
    );
    sqlx::query("UPDATE flyway_schema_history SET checksum = $1 WHERE version = '2'")
        .bind(MIGRATIONS[1].checksum())
        .execute(&pool)
        .await
        .unwrap();

    sqlx::query("UPDATE flyway_schema_history SET success = false WHERE version = '29'")
        .execute(&pool)
        .await
        .unwrap();
    let error = migrate(&config).await.unwrap_err();
    assert!(
        error.contains("Detected failed migration to version 29"),
        "{error}"
    );
    sqlx::query("UPDATE flyway_schema_history SET success = true WHERE version = '29'")
        .execute(&pool)
        .await
        .unwrap();

    sqlx::query("DELETE FROM flyway_schema_history WHERE version = '7'")
        .execute(&pool)
        .await
        .unwrap();
    let error = migrate(&config).await.unwrap_err();
    assert!(
        error.contains("Detected resolved migration not applied to database: 7"),
        "{error}"
    );
}

#[tokio::test]
async fn versions_from_a_newer_backend_are_accepted() {
    let Some((config, pool)) = setup().await else {
        return;
    };
    migrate(&config).await.unwrap();
    sqlx::query(
        "INSERT INTO flyway_schema_history (installed_rank, version, description, type, script, checksum, installed_by, execution_time, success) \
         VALUES (30, '30', 'from the future', 'SQL', 'V30__from_the_future.sql', 7, 'postgres', 1, true)",
    )
    .execute(&pool)
    .await
    .unwrap();
    let outcome = migrate(&config).await.unwrap();
    assert_eq!(outcome.applied, Vec::<i32>::new());
    assert_eq!(history(&pool).await.len(), 30);
}

#[tokio::test]
async fn a_failing_migration_rolls_back_without_a_history_row() {
    let Some((config, pool)) = setup().await else {
        return;
    };
    // V2 drops the old refresh-token column; a view depending on it makes V2 fail.
    sqlx::raw_sql(MIGRATIONS[0].sql)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("CREATE VIEW blocker AS SELECT token FROM refresh_token")
        .execute(&pool)
        .await
        .unwrap();
    let error = migrate(&config).await.unwrap_err();
    assert!(
        error.contains("Migration V2__harden_refresh_tokens.sql failed"),
        "{error}"
    );
    let rows = history(&pool).await;
    assert_eq!(rows.len(), 1, "only the baseline row: {rows:?}");
    let column: i64 = count(
        &pool,
        "SELECT count(*) FROM information_schema.columns WHERE table_name = 'refresh_token' AND column_name = 'token_hash'",
    )
    .await;
    assert_eq!(column, 0);
}

#[tokio::test]
async fn concurrent_starts_migrate_once() {
    let Some((config, pool)) = setup().await else {
        return;
    };
    let (first, second) = tokio::join!(migrate(&config), migrate(&config));
    let mut applied = [first.unwrap().applied.len(), second.unwrap().applied.len()];
    applied.sort_unstable();
    assert_eq!(applied, [0, 29]);
    assert_eq!(history(&pool).await.len(), 29);
}

#[tokio::test]
async fn a_held_lock_is_retried_then_refused() {
    let Some((config, pool)) = setup().await else {
        return;
    };
    let lock = flyway::lock_number("public");
    let mut holder = pool.acquire().await.unwrap();
    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(lock)
        .execute(&mut *holder)
        .await
        .unwrap();
    let options = backend_rs::db::connect_options(&config.datasource);
    let mut waiter = sqlx::PgConnection::connect_with(&options).await.unwrap();
    let pause = std::time::Duration::from_millis(50);
    let started = std::time::Instant::now();
    let refused = flyway::acquire_lock(&mut waiter, lock, 3, pause).await;
    assert_eq!(
        refused.unwrap_err(),
        "Number of retries exceeded while attempting to acquire PostgreSQL advisory lock"
    );
    assert!(started.elapsed() >= pause * 3);
    sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(lock)
        .execute(&mut *holder)
        .await
        .unwrap();
    flyway::acquire_lock(&mut waiter, lock, 3, pause)
        .await
        .unwrap();
}

#[tokio::test]
async fn description_type_and_dotted_versions_are_validated() {
    let Some((config, pool)) = setup().await else {
        return;
    };
    migrate(&config).await.unwrap();
    let exec = |sql: &'static str| {
        let pool = pool.clone();
        async move { sqlx::query(sql).execute(&pool).await.unwrap() }
    };
    exec("UPDATE flyway_schema_history SET description = 'renamed' WHERE version = '3'").await;
    let error = migrate(&config).await.unwrap_err();
    assert!(
        error.contains("Migration description mismatch for migration version 3"),
        "{error}"
    );
    exec("UPDATE flyway_schema_history SET description = 'lock password reset tokens' WHERE version = '3'").await;
    exec("UPDATE flyway_schema_history SET type = 'JDBC' WHERE version = '4'").await;
    let error = migrate(&config).await.unwrap_err();
    assert!(
        error.contains("Migration type mismatch for migration version 4"),
        "{error}"
    );
    exec("UPDATE flyway_schema_history SET type = 'SQL' WHERE version = '4'").await;
    // A point release below the newest script has no local file; one above it is future.
    exec(
        "INSERT INTO flyway_schema_history (installed_rank, version, description, type, script, checksum, installed_by, execution_time, success) \
         VALUES (30, '30.1', 'future point', 'SQL', 'V30_1__future_point.sql', 7, 'postgres', 1, true)",
    )
    .await;
    assert!(migrate(&config).await.is_ok());
    exec(
        "INSERT INTO flyway_schema_history (installed_rank, version, description, type, script, checksum, installed_by, execution_time, success) \
         VALUES (31, '7.1', 'hotfix', 'SQL', 'V7_1__hotfix.sql', 7, 'postgres', 1, true)",
    )
    .await;
    let error = migrate(&config).await.unwrap_err();
    assert!(
        error.contains("Detected applied migration not resolved locally: 7.1"),
        "{error}"
    );
    exec(
        "UPDATE flyway_schema_history SET success = false, version = '30.2' WHERE version = '7.1'",
    )
    .await;
    let error = migrate(&config).await.unwrap_err();
    assert!(
        error.contains("Detected failed migration to version 30.2"),
        "{error}"
    );
}
