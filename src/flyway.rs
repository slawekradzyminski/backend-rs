//! A Flyway-compatible migrator for the backend's schema (`public`).
//!
//! Existing databases record every migration in `"public"."flyway_schema_history"` (the Flyway
//! layout). Running the scripts through `sqlx migrate` would keep another history table with
//! other checksums and re-run `V1` on those databases, so this module keeps Flyway's table,
//! checksums and order on PostgreSQL:
//!
//! 1. take Flyway's advisory lock for the history table (`77431708279161` plus the string hash
//!    of `"public"."flyway_schema_history"`, so any Flyway client excludes this one), retried
//!    like Flyway's `RetryStrategy` (50 retries, one second apart) before the start fails;
//! 2. validate the applied migrations against the scripts: a failed row, a checksum,
//!    description or type mismatch, an applied version without a script, or a script whose
//!    version is below the highest applied one but was never applied all refuse to start;
//!    applied versions above the newest script (a newer backend) are accepted;
//! 3. create the history table when it is missing; on a schema that already has objects (and
//!    `baseline-on-migrate`) insert the `<< Flyway Baseline >>` row at the baseline version;
//! 4. run `beforeMigrate.sql` in its own transaction, every time, never recorded;
//! 5. apply each pending script in its own transaction together with its history row.

use std::time::Instant;

use sqlx::postgres::PgConnection;
use sqlx::{Connection, Row};

use crate::config::{DatasourceConfig, FlywayConfig};
use crate::db;
use crate::json::utf16_hash_code;

/// One versioned migration (`V<version>__<description>.sql`).
pub struct Migration {
    pub version: i32,
    pub script: &'static str,
    pub sql: &'static str,
}

macro_rules! migration {
    ($version:literal, $file:literal) => {
        Migration {
            version: $version,
            script: $file,
            sql: include_str!(concat!("../migrations/", $file)),
        }
    };
}

/// The migrations in `migrations/`. They are applied and checksummed byte for byte: never
/// edit one, add a new version.
pub const MIGRATIONS: &[Migration] = &[
    migration!(1, "V1__baseline_schema.sql"),
    migration!(2, "V2__harden_refresh_tokens.sql"),
    migration!(3, "V3__lock_password_reset_tokens.sql"),
    migration!(4, "V4__enforce_inventory.sql"),
    migration!(5, "V5__index_commerce_and_traffic.sql"),
    migration!(6, "V6__store_traffic_payloads_as_text.sql"),
    migration!(7, "V7__commerce_and_fulfilment.sql"),
    migration!(8, "V8__order_fulfilment_state.sql"),
    migration!(9, "V9__email_retry_and_order_refunds.sql"),
    migration!(10, "V10__commerce_foundation.sql"),
    migration!(11, "V11__payments.sql"),
    migration!(12, "V12__loyalty_gift_cards.sql"),
    migration!(13, "V13__tax_and_currency.sql"),
    migration!(14, "V14__webhooks.sql"),
    migration!(15, "V15__product_search_indexes.sql"),
    migration!(16, "V16__domain_event_feed.sql"),
    migration!(17, "V17__correlation_ids.sql"),
    migration!(18, "V18__case_insensitive_user_identity.sql"),
    migration!(19, "V19__product_image_url_not_null.sql"),
    migration!(20, "V20__traffic_owner_and_masking.sql"),
    migration!(21, "V21__mfa_challenge_attempts.sql"),
    migration!(22, "V22__user_token_version.sql"),
    migration!(23, "V23__order_reservation_expiry.sql"),
    migration!(24, "V24__domain_event_span_id.sql"),
    migration!(25, "V25__stock_ledger_projection.sql"),
    migration!(26, "V26__stock_reservation_claims.sql"),
    migration!(27, "V27__domain_event_published_at.sql"),
    migration!(28, "V28__drop_frozen_inventory_movements.sql"),
    migration!(29, "V29__domain_event_feed_position.sql"),
    migration!(30, "V30__order_cancelled_email.sql"),
];

/// The SQL callback Flyway runs before every migrate (`beforeMigrate.sql`).
pub(crate) const BEFORE_MIGRATE: &str = include_str!("../migrations/beforeMigrate.sql");

pub(crate) const HISTORY_TABLE: &str = "flyway_schema_history";
const LOCK_MAGIC_NUM: i64 = 77_431_708_279_161;

impl Migration {
    /// Flyway's description: the file name between `__` and `.sql`, underscores as spaces.
    #[must_use]
    pub fn description(&self) -> String {
        self.script
            .split_once("__")
            .map_or("", |(_, rest)| rest)
            .trim_end_matches(".sql")
            .replace('_', " ")
    }

    #[must_use]
    pub fn checksum(&self) -> i32 {
        checksum(self.sql)
    }
}

/// Flyway's `ChecksumCalculator`: CRC32 over the UTF-8 bytes of every line without its line
/// break (`\n`, `\r` or `\r\n`) and without a leading byte-order mark, as a signed int.
#[must_use]
pub(crate) fn checksum(sql: &str) -> i32 {
    let mut crc = crc32fast::Hasher::new();
    let text = sql.strip_prefix('\u{feff}').unwrap_or(sql);
    for chunk in text.split(['\n', '\r']) {
        crc.update(chunk.as_bytes());
    }
    i32::from_ne_bytes(crc.finalize().to_ne_bytes())
}

/// The number of `PostgreSQLAdvisoryLockTemplate` for a history table: the magic number plus
/// `Table.toString().hashCode()` of the quoted name.
#[must_use]
pub fn lock_number(schema: &str) -> i64 {
    LOCK_MAGIC_NUM
        + i64::from(utf16_hash_code(&format!(
            "\"{schema}\".\"{HISTORY_TABLE}\""
        )))
}

/// What a migrate run did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    pub schema: String,
    pub created_history: bool,
    pub baselined: bool,
    pub applied: Vec<i32>,
}

/// A row of the history table.
#[derive(Debug, Clone)]
struct Applied {
    rank: i32,
    version: Option<String>,
    description: String,
    kind: String,
    checksum: Option<i32>,
    success: bool,
}

/// Flyway's `RetryStrategy`: 50 retries (`flyway.lockRetryCount`), one second apart.
pub(crate) const LOCK_RETRIES: u32 = 50;
pub(crate) const LOCK_RETRY_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);

/// `PostgreSQLAdvisoryLockTemplate.lock`: `pg_try_advisory_lock` until it succeeds, sleeping
/// `interval` between attempts, at most `retries` retries; then Flyway's error.
pub async fn acquire_lock(
    connection: &mut PgConnection,
    lock: i64,
    retries: u32,
    interval: std::time::Duration,
) -> Result<(), String> {
    let mut remaining = retries;
    loop {
        let locked: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
            .bind(lock)
            .fetch_one(&mut *connection)
            .await
            .map_err(sql_error("Unable to acquire PostgreSQL advisory lock"))?;
        if locked {
            return Ok(());
        }
        if remaining == 0 {
            return Err(
                "Number of retries exceeded while attempting to acquire PostgreSQL advisory lock"
                    .into(),
            );
        }
        remaining -= 1;
        tokio::time::sleep(interval).await;
    }
}

fn sql_error(context: &str) -> impl Fn(sqlx::Error) -> String + '_ {
    move |error| format!("{context}: {error}")
}

/// The first connection of a start. A database that is still starting (`57P03`, as during the
/// Postgres image's first initialisation) or not listening yet is retried for up to 30 s: the
/// JVM's slower start never met that window, a native binary does.
async fn connect_at_start(datasource: &DatasourceConfig) -> Result<PgConnection, sqlx::Error> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        match PgConnection::connect_with(&db::connect_options(datasource)).await {
            Ok(connection) => return Ok(connection),
            Err(error) if std::time::Instant::now() < deadline && starting_up(&error) => {
                tracing::info!("Database not ready yet ({error}); retrying");
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
            Err(error) => return Err(error),
        }
    }
}

fn starting_up(error: &sqlx::Error) -> bool {
    match error {
        sqlx::Error::Database(database) => database.code().as_deref() == Some("57P03"),
        sqlx::Error::Io(io) => io.kind() == std::io::ErrorKind::ConnectionRefused,
        _ => false,
    }
}

/// Runs `flyway migrate` with the backend's settings on the configured database.
pub async fn migrate(
    datasource: &DatasourceConfig,
    flyway: &FlywayConfig,
) -> Result<Outcome, String> {
    let mut connection = connect_at_start(datasource)
        .await
        .map_err(sql_error("Unable to obtain connection from database"))?;
    let schema: String = sqlx::query_scalar("SELECT current_schema()::text")
        .fetch_one(&mut connection)
        .await
        .map_err(sql_error("Unable to read the current schema"))?;
    let lock = lock_number(&schema);
    acquire_lock(&mut connection, lock, LOCK_RETRIES, LOCK_RETRY_INTERVAL).await?;
    let result = migrate_locked(&mut connection, &schema, flyway).await;
    let _ = sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(lock)
        .execute(&mut connection)
        .await;
    let _ = connection.close().await;
    result
}

async fn history_exists(connection: &mut PgConnection, schema: &str) -> Result<bool, String> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n \
         ON n.oid = c.relnamespace WHERE n.nspname = $1 AND c.relname = $2 AND c.relkind IN ('r', 'p'))",
    )
    .bind(schema)
    .bind(HISTORY_TABLE)
    .fetch_one(connection)
    .await
    .map_err(sql_error("Unable to check for the schema history table"))
}

/// `PostgreSQLSchema.doEmpty`: no tables, views, sequences, types or functions of its own
/// (objects that belong to an extension do not count).
async fn schema_is_empty(connection: &mut PgConnection, schema: &str) -> Result<bool, String> {
    let has_objects: bool = sqlx::query_scalar(
        "SELECT EXISTS ( \
           SELECT c.oid FROM pg_catalog.pg_class c \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             LEFT JOIN pg_catalog.pg_depend d ON d.objid = c.oid AND d.deptype = 'e' \
           WHERE n.nspname = $1 AND d.objid IS NULL AND c.relkind IN ('r', 'v', 'S', 't', 'm', 'p', 'f') \
           UNION ALL \
           SELECT t.oid FROM pg_catalog.pg_type t \
             JOIN pg_catalog.pg_namespace n ON n.oid = t.typnamespace \
             LEFT JOIN pg_catalog.pg_depend d ON d.objid = t.oid AND d.deptype = 'e' \
           WHERE n.nspname = $1 AND d.objid IS NULL AND t.typcategory NOT IN ('A', 'C') \
           UNION ALL \
           SELECT p.oid FROM pg_catalog.pg_proc p \
             JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace \
             LEFT JOIN pg_catalog.pg_depend d ON d.objid = p.oid AND d.deptype = 'e' \
           WHERE n.nspname = $1 AND d.objid IS NULL)",
    )
    .bind(schema)
    .fetch_one(connection)
    .await
    .map_err(sql_error("Unable to check whether the schema is empty"))?;
    Ok(!has_objects)
}

/// `schema` is the database's own `current_schema()` (quoted as an identifier), never input.
async fn applied_migrations(
    connection: &mut PgConnection,
    schema: &str,
) -> Result<Vec<Applied>, String> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT installed_rank, version, description, type, checksum, success \
         FROM \"{schema}\".\"{HISTORY_TABLE}\" ORDER BY installed_rank"
    )))
    .fetch_all(connection)
    .await
    .map_err(sql_error("Unable to read the schema history table"))?;
    Ok(rows
        .iter()
        .map(|row| Applied {
            rank: row.get("installed_rank"),
            version: row.get("version"),
            description: row.get("description"),
            kind: row.get("type"),
            checksum: row.get("checksum"),
            success: row.get("success"),
        })
        .collect())
}

/// A Flyway version (`7`, `7.1`, `2026.11.1`) as comparable numbers; `None` when it is not one.
fn version_parts(text: &str) -> Option<Vec<u64>> {
    let mut parts: Vec<u64> = text
        .split(['.', '_'])
        .map(|part| part.parse::<u64>().ok())
        .collect::<Option<_>>()?;
    // Flyway ignores trailing zeros (`7.0` is `7`).
    while parts.len() > 1 && parts.last() == Some(&0) {
        parts.pop();
    }
    Some(parts)
}

/// Flyway's `validate` against the history rows; `Err` is the start-up failure message.
fn validate(applied: &[Applied]) -> Result<(), String> {
    let mut problems = Vec::new();
    let newest_script = MIGRATIONS.last().map_or(0, |m| m.version);
    // Rows whose version is not a whole number (`7.1`, from another branch or a newer backend)
    // have no script here: below the newest script they are unresolved, above it future.
    for row in applied {
        let Some(text) = row.version.as_deref() else {
            continue;
        };
        if text.parse::<i32>().is_ok() || row.kind == "BASELINE" {
            continue;
        }
        let Some(parts) = version_parts(text) else {
            continue;
        };
        if !row.success {
            problems.push(format!(
                "Detected failed migration to version {text} ({}).\nPlease remove any half-completed changes then run repair to fix the schema history.",
                row.description
            ));
        } else if parts < vec![u64::try_from(newest_script).unwrap_or(0)] {
            problems.push(format!(
                "Detected applied migration not resolved locally: {text}.\nIf you removed this migration intentionally, run repair to mark the migration as deleted."
            ));
        }
    }
    let versioned: Vec<(i32, &Applied)> = applied
        .iter()
        .filter_map(|row| {
            let version = row.version.as_deref()?.parse::<i32>().ok()?;
            Some((version, row))
        })
        .collect();
    let baseline = versioned
        .iter()
        .filter(|(_, row)| row.kind == "BASELINE")
        .map(|(version, _)| *version)
        .max();
    for (version, row) in &versioned {
        if !row.success {
            problems.push(format!(
                "Detected failed migration to version {version} ({}).\nPlease remove any half-completed changes then run repair to fix the schema history.",
                row.description
            ));
            continue;
        }
        if row.kind == "BASELINE" {
            continue;
        }
        match MIGRATIONS.iter().find(|m| m.version == *version) {
            Some(migration) => {
                if row.kind != "SQL" {
                    problems.push(format!(
                        "Migration type mismatch for migration version {version}\n-> Applied to database : {}\n-> Resolved locally    : SQL",
                        row.kind
                    ));
                } else if row.checksum != Some(migration.checksum()) {
                    problems.push(format!(
                        "Migration checksum mismatch for migration version {version}\n-> Applied to database : {}\n-> Resolved locally    : {}\nEither revert the changes to the migration, or run repair to update the schema history.",
                        row.checksum.map_or_else(|| "null".to_owned(), |c| c.to_string()),
                        migration.checksum()
                    ));
                } else if row.description != migration.description() {
                    problems.push(format!(
                        "Migration description mismatch for migration version {version}\n-> Applied to database : {}\n-> Resolved locally    : {}\nEither revert the changes to the migration, or run repair to update the schema history.",
                        row.description,
                        migration.description()
                    ));
                }
            }
            // A version above every script was applied by a newer backend (`*:future`).
            None if *version > newest_script => {}
            None => problems.push(format!(
                "Detected applied migration not resolved locally: {version}.\nIf you removed this migration intentionally, run repair to mark the migration as deleted."
            )),
        }
    }
    let applied_max = versioned
        .iter()
        .filter(|(_, row)| row.success)
        .map(|(version, _)| *version)
        .max();
    if let Some(applied_max) = applied_max {
        for migration in MIGRATIONS {
            let done = versioned
                .iter()
                .any(|(version, _)| *version == migration.version);
            let below_baseline = baseline.is_some_and(|b| migration.version <= b);
            if !done && !below_baseline && migration.version < applied_max {
                problems.push(format!(
                    "Detected resolved migration not applied to database: {}.\nTo fix this error, either run migrate, or set -ignoreMigrationPatterns='*:ignored'.",
                    migration.version
                ));
            }
        }
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "Validate failed: Migrations have failed validation\n{}",
            problems.join("\n")
        ))
    }
}

async fn create_history(
    connection: &mut PgConnection,
    schema: &str,
    baseline: Option<(&str, &str, &str)>,
) -> Result<(), String> {
    let mut tx = connection
        .begin()
        .await
        .map_err(sql_error("Unable to start a transaction"))?;
    // Flyway 12's PostgreSQL createTable.sql.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE TABLE \"{schema}\".\"{HISTORY_TABLE}\" (\n\
         \x20   \"installed_rank\" INT NOT NULL,\n\
         \x20   \"version\" VARCHAR(50),\n\
         \x20   \"description\" VARCHAR(200) NOT NULL,\n\
         \x20   \"type\" VARCHAR(20) NOT NULL,\n\
         \x20   \"script\" VARCHAR(1000) NOT NULL,\n\
         \x20   \"checksum\" INTEGER,\n\
         \x20   \"installed_by\" VARCHAR(100) NOT NULL,\n\
         \x20   \"installed_on\" TIMESTAMP NOT NULL DEFAULT now(),\n\
         \x20   \"execution_time\" INTEGER NOT NULL,\n\
         \x20   \"success\" BOOLEAN NOT NULL\n\
         );\n\
         ALTER TABLE \"{schema}\".\"{HISTORY_TABLE}\" ADD CONSTRAINT \"{HISTORY_TABLE}_pk\" PRIMARY KEY (\"installed_rank\");\n\
         CREATE INDEX \"{HISTORY_TABLE}_s_idx\" ON \"{schema}\".\"{HISTORY_TABLE}\" (\"success\");"
    )))
    .execute(&mut *tx)
    .await
    .map_err(sql_error("Unable to create the schema history table"))?;
    if let Some((version, description, user)) = baseline {
        insert_history(
            &mut tx,
            schema,
            &HistoryRow {
                rank: 1,
                version,
                description,
                kind: "BASELINE",
                script: description,
                checksum: None,
                user,
                millis: 0,
            },
        )
        .await?;
    }
    tx.commit()
        .await
        .map_err(sql_error("Unable to create the schema history table"))
}

struct HistoryRow<'a> {
    rank: i32,
    version: &'a str,
    description: &'a str,
    kind: &'a str,
    script: &'a str,
    checksum: Option<i32>,
    user: &'a str,
    millis: i32,
}

async fn insert_history(
    connection: &mut PgConnection,
    schema: &str,
    row: &HistoryRow<'_>,
) -> Result<(), String> {
    // As Flyway's JdbcTableSchemaHistory inserts it: `installed_on` from the column default.
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "INSERT INTO \"{schema}\".\"{HISTORY_TABLE}\" (\"installed_rank\", \"version\", \"description\", \
         \"type\", \"script\", \"checksum\", \"installed_by\", \"execution_time\", \"success\") \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, true)"
    )))
    .bind(row.rank)
    .bind(row.version)
    .bind(row.description)
    .bind(row.kind)
    .bind(row.script)
    .bind(row.checksum)
    .bind(row.user)
    .bind(row.millis)
    .execute(connection)
    .await
    .map(|_| ())
    .map_err(sql_error("Unable to insert a row into the schema history table"))
}

fn elapsed(started: Instant) -> String {
    let millis = started.elapsed().as_millis();
    format!(
        "{:02}:{:02}.{:03}s",
        millis / 60_000,
        (millis / 1000) % 60,
        millis % 1000
    )
}

async fn migrate_locked(
    connection: &mut PgConnection,
    schema: &str,
    flyway: &FlywayConfig,
) -> Result<Outcome, String> {
    let user: String = sqlx::query_scalar("SELECT current_user::text")
        .fetch_one(&mut *connection)
        .await
        .map_err(sql_error("Unable to read the current user"))?;
    let mut outcome = Outcome {
        schema: schema.to_owned(),
        created_history: false,
        baselined: false,
        applied: Vec::new(),
    };
    let exists = history_exists(connection, schema).await?;
    let started = Instant::now();
    if exists {
        let applied = applied_migrations(connection, schema).await?;
        if flyway.validate_on_migrate {
            validate(&applied)?;
        }
        tracing::info!(
            "Successfully validated {} migrations (execution time {})",
            MIGRATIONS.len(),
            elapsed(started)
        );
    } else {
        tracing::info!("Schema history table \"{schema}\".\"{HISTORY_TABLE}\" does not exist yet");
        tracing::info!(
            "Successfully validated {} migrations (execution time {})",
            MIGRATIONS.len(),
            elapsed(started)
        );
        let empty = schema_is_empty(connection, schema).await?;
        if empty {
            tracing::info!(
                "All configured schemas are empty; a baseline marker will not be added to Flyway's schema history table."
            );
            tracing::info!("Creating Schema History table \"{schema}\".\"{HISTORY_TABLE}\" ...");
            create_history(connection, schema, None).await?;
        } else if flyway.baseline_on_migrate {
            tracing::info!(
                "Creating Schema History table \"{schema}\".\"{HISTORY_TABLE}\" with baseline ..."
            );
            create_history(
                connection,
                schema,
                Some((
                    &flyway.baseline_version,
                    &flyway.baseline_description,
                    &user,
                )),
            )
            .await?;
            tracing::info!(
                "Successfully baselined schema with version: {}",
                flyway.baseline_version
            );
            outcome.baselined = true;
        } else {
            return Err(format!(
                "Found non-empty schema(s) \"{schema}\" but no schema history table. Use baseline() or set baselineOnMigrate to true to initialize the schema history table."
            ));
        }
        outcome.created_history = true;
    }

    tracing::info!("Executing SQL callback: beforeMigrate - ");
    let mut tx = connection
        .begin()
        .await
        .map_err(sql_error("Unable to start a transaction"))?;
    sqlx::raw_sql(BEFORE_MIGRATE)
        .execute(&mut *tx)
        .await
        .map_err(sql_error("Error while executing beforeMigrate callback"))?;
    tx.commit()
        .await
        .map_err(sql_error("Error while executing beforeMigrate callback"))?;

    let applied = applied_migrations(connection, schema).await?;
    let current = applied
        .iter()
        .filter(|row| row.success)
        .filter_map(|row| row.version.as_deref()?.parse::<i32>().ok())
        .max();
    let current_text = current.map_or_else(|| "<< Empty Schema >>".to_owned(), |v| v.to_string());
    tracing::info!("Current version of schema \"{schema}\": {current_text}");
    let mut next_rank = applied.iter().map(|row| row.rank).max().unwrap_or(0) + 1;
    let started = Instant::now();
    for migration in MIGRATIONS {
        if current.is_some_and(|version| migration.version <= version) {
            continue;
        }
        let description = migration.description();
        tracing::info!(
            "Migrating schema \"{schema}\" to version \"{} - {description}\"",
            migration.version
        );
        let step = Instant::now();
        let mut tx = connection
            .begin()
            .await
            .map_err(sql_error("Unable to start a transaction"))?;
        if let Err(error) = sqlx::raw_sql(migration.sql).execute(&mut *tx).await {
            let _ = tx.rollback().await;
            return Err(format!(
                "Migration {} failed\n-------------------------------------\nSQL State  : {}\nMessage    : {error}\nChanges successfully rolled back.",
                migration.script,
                error
                    .as_database_error()
                    .and_then(|db| db.code().map(std::borrow::Cow::into_owned))
                    .unwrap_or_default()
            ));
        }
        let millis = i32::try_from(step.elapsed().as_millis()).unwrap_or(i32::MAX);
        let version = migration.version.to_string();
        insert_history(
            &mut tx,
            schema,
            &HistoryRow {
                rank: next_rank,
                version: &version,
                description: &description,
                kind: "SQL",
                script: migration.script,
                checksum: Some(migration.checksum()),
                user: &user,
                millis,
            },
        )
        .await?;
        tx.commit()
            .await
            .map_err(sql_error(&format!("Migration {} failed", migration.script)))?;
        outcome.applied.push(migration.version);
        next_rank += 1;
    }
    if let Some(last) = outcome.applied.last() {
        tracing::info!(
            "Successfully applied {} migrations to schema \"{schema}\", now at version v{last} (execution time {})",
            outcome.applied.len(),
            elapsed(started)
        );
    } else {
        tracing::info!("Schema \"{schema}\" is up to date. No migration necessary.");
    }
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksums_match_the_recorded_history() {
        // The checksums recorded in every existing `flyway_schema_history`.
        let expected = [
            1_505_951_929,
            926_178_474,
            1_579_759_830,
            1_735_922_057,
            550_214_163,
            -1_666_872_186,
            -2_070_961_049,
            1_283_177_706,
            -770_494_420,
            -819_819_550,
            -1_233_648_833,
            -1_305_416_169,
            -1_453_882_763,
            360_572_375,
            1_530_820_359,
            -1_144_138_433,
            -293_665_035,
            -258_993_360,
            -498_214_486,
            952_205_777,
            -495_796_584,
            956_622_927,
            -1_816_813_551,
            -1_171_008_049,
            -913_050_089,
            -1_909_752_729,
            -1_648_814_475,
            -851_459_528,
            -26_654_959,
            824_654_311,
        ];
        let actual: Vec<i32> = MIGRATIONS.iter().map(Migration::checksum).collect();
        assert_eq!(actual, expected);
        let versions: Vec<i32> = MIGRATIONS.iter().map(|m| m.version).collect();
        assert_eq!(versions, (1..=30).collect::<Vec<_>>());
    }

    #[test]
    fn checksums_ignore_line_breaks_and_the_bom() {
        assert_eq!(checksum("a\nb\n"), checksum("a\r\nb"));
        assert_eq!(checksum("a\rb"), checksum("ab"));
        assert_eq!(checksum("\u{feff}a\nb"), checksum("a\nb"));
        assert_eq!(checksum(""), 0);
    }

    #[test]
    fn descriptions_follow_flyway() {
        assert_eq!(MIGRATIONS[0].description(), "baseline schema");
        assert_eq!(MIGRATIONS[28].description(), "domain event feed position");
    }

    #[test]
    fn the_lock_number_is_flyways() {
        // As seen in pg_locks during a Flyway run: classid 18028, objid 4163491309.
        assert_eq!(lock_number("public"), 77_433_833_903_597);
        assert_eq!(lock_number("public") >> 32, 18_028);
        assert_eq!(lock_number("public") & 0xffff_ffff, 4_163_491_309);
    }

    fn row(rank: i32, version: i32, success: bool) -> Applied {
        let migration = &MIGRATIONS[usize::try_from(version - 1).unwrap()];
        Applied {
            rank,
            version: Some(version.to_string()),
            description: migration.description(),
            kind: "SQL".into(),
            checksum: Some(migration.checksum()),
            success,
        }
    }

    #[test]
    fn validation_refuses_what_flyway_refuses() {
        let all: Vec<Applied> = (1..=29).map(|v| row(v, v, true)).collect();
        assert!(validate(&all).is_ok());
        let mut mismatch = all.clone();
        mismatch[1].checksum = Some(1);
        let error = validate(&mismatch).unwrap_err();
        assert!(
            error.contains("Migration checksum mismatch for migration version 2"),
            "{error}"
        );
        let mut failed = all[..5].to_vec();
        failed[4].success = false;
        assert!(
            validate(&failed)
                .unwrap_err()
                .contains("Detected failed migration to version 5")
        );
        let gap: Vec<Applied> = all.iter().filter(|r| r.rank != 7).cloned().collect();
        assert!(
            validate(&gap)
                .unwrap_err()
                .contains("Detected resolved migration not applied to database: 7")
        );
        let mut described = all.clone();
        described[0].description = "other".into();
        assert!(
            validate(&described)
                .unwrap_err()
                .contains("description mismatch")
        );
    }

    #[test]
    fn future_versions_and_baselines_are_accepted() {
        let mut future: Vec<Applied> = (1..=30).map(|v| row(v, v, true)).collect();
        future.push(Applied {
            rank: 31,
            version: Some("31".into()),
            description: "from a newer backend".into(),
            kind: "SQL".into(),
            checksum: Some(42),
            success: true,
        });
        assert!(validate(&future).is_ok());
        let mut baselined = vec![Applied {
            rank: 1,
            version: Some("1".into()),
            description: "<< Flyway Baseline >>".into(),
            kind: "BASELINE".into(),
            checksum: None,
            success: true,
        }];
        assert!(validate(&baselined).is_ok());
        baselined.extend((2..=29).map(|v| row(v, v, true)));
        assert!(validate(&baselined).is_ok());
    }

    fn dotted(rank: i32, version: &str, success: bool) -> Applied {
        Applied {
            rank,
            version: Some(version.into()),
            description: "branch".into(),
            kind: "SQL".into(),
            checksum: Some(1),
            success,
        }
    }

    #[test]
    fn versions_compare_as_numbers_without_trailing_zeros() {
        assert_eq!(version_parts("7"), Some(vec![7]));
        assert_eq!(version_parts("7.0.0"), Some(vec![7]));
        assert_eq!(version_parts("7_1"), Some(vec![7, 1]));
        assert_eq!(version_parts("2026.11.1"), Some(vec![2026, 11, 1]));
        assert_eq!(version_parts("0"), Some(vec![0]));
        assert_eq!(version_parts("7.a"), None);
        assert_eq!(version_parts(""), None);
        assert_eq!(version_parts("7."), None);
        assert!(version_parts("7.10") > version_parts("7.9"));
    }

    #[test]
    fn dotted_versions_are_unresolved_below_the_newest_script_and_future_above() {
        let all: Vec<Applied> = (1..=30).map(|v| row(v, v, true)).collect();
        let mut below = all.clone();
        below.push(dotted(31, "7.1", true));
        assert!(
            validate(&below)
                .unwrap_err()
                .contains("Detected applied migration not resolved locally: 7.1")
        );
        let mut above = all.clone();
        above.push(dotted(31, "30.1", true));
        assert!(validate(&above).is_ok());
        let mut failed = all;
        failed.push(dotted(31, "30.1", false));
        assert!(
            validate(&failed)
                .unwrap_err()
                .contains("Detected failed migration to version 30.1 (branch)")
        );
    }

    #[test]
    fn type_and_null_checksum_mismatches_are_reported() {
        let mut all: Vec<Applied> = (1..=29).map(|v| row(v, v, true)).collect();
        all[2].kind = "JDBC".into();
        all[3].checksum = None;
        let error = validate(&all).unwrap_err();
        assert!(
            error.contains("Migration type mismatch for migration version 3"),
            "{error}"
        );
        assert!(error.contains("-> Applied to database : null"), "{error}");
    }

    #[test]
    fn an_empty_or_partial_history_is_valid() {
        assert!(validate(&[]).is_ok());
        let first_five: Vec<Applied> = (1..=5).map(|v| row(v, v, true)).collect();
        assert!(validate(&first_five).is_ok());
        // Rows without a version (repeatables) are ignored.
        let mut with_null = first_five;
        with_null.push(Applied {
            rank: 6,
            version: None,
            description: "repeatable".into(),
            kind: "SQL".into(),
            checksum: Some(1),
            success: true,
        });
        assert!(validate(&with_null).is_ok());
    }

    #[test]
    fn every_migration_has_a_description_and_a_distinct_version() {
        for migration in MIGRATIONS {
            let description = migration.description();
            assert!(!description.is_empty(), "{}", migration.script);
            assert!(!description.contains('_'), "{description}");
            assert!(
                migration
                    .script
                    .starts_with(&format!("V{}__", migration.version)),
                "{}",
                migration.script
            );
        }
        assert_ne!(lock_number("other"), lock_number("public"));
    }
}
