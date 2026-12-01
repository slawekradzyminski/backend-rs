//! The PostgreSQL connection pool, configured like the Java backend's `HikariCP` pool.

use std::time::Duration;

use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{ConnectOptions, PgPool};

use crate::config::DatasourceConfig;

/// Connection options for the configured datasource (`currentSchema` from the JDBC URL becomes
/// the `search_path`, as the JDBC driver sets it).
#[must_use]
pub fn connect_options(config: &DatasourceConfig) -> PgConnectOptions {
    let options = PgConnectOptions::new()
        .host(&config.host)
        .port(config.port)
        .database(&config.database)
        .username(&config.username)
        .password(&config.password)
        .application_name("backend-rs")
        .log_slow_statements(log::LevelFilter::Warn, Duration::from_secs(5));
    match &config.current_schema {
        Some(schema) => options.options([("search_path", schema.as_str())]),
        None => options,
    }
}

/// The pool, opened lazily, with `HikariCP`'s limits (`maximumPoolSize` 10, `idleTimeout`
/// 10 min, `maxLifetime` 30 min) and the backend's `connection-timeout` of 5 s, after which a
/// request answers 503 `Database unavailable`. sqlx has no separate login timeout: opening a
/// connection counts against the same 5 s.
///
/// One deliberate difference: Hikari's `minimumIdle` defaults to `maximumPoolSize`, so Java
/// keeps ten connections open from the start (a fixed pool). Here connections are opened on
/// demand and kept until idle (`min_connections(0)`): nothing a client sees depends on it, the
/// idle database load is lower, and a database that is down at start produces no background
/// reconnect noise.
#[must_use]
pub fn pool(config: &DatasourceConfig) -> PgPool {
    PgPoolOptions::new()
        .max_connections(config.maximum_pool_size.max(1))
        .min_connections(0)
        .idle_timeout(Duration::from_mins(10))
        .max_lifetime(Duration::from_mins(30))
        .acquire_timeout(config.connection_timeout)
        .connect_lazy_with(connect_options(config))
}

/// Whether the database answers within the pool's connection timeout
/// (`DataSourceHealthIndicator`).
pub(crate) async fn is_up(pool: &PgPool) -> bool {
    let check = async {
        let mut connection = pool.acquire().await?;
        sqlx::query("SELECT 1").execute(&mut *connection).await
    };
    let limit = pool.options().get_acquire_timeout() + Duration::from_secs(5);
    matches!(tokio::time::timeout(limit, check).await, Ok(Ok(_)))
}

/// `DatabaseUnavailable.isCause` for sqlx: no pooled connection in time, a refused or broken
/// connection, or `SQLState` class 08.
#[must_use]
pub(crate) fn is_unavailable(error: &sqlx::Error) -> bool {
    match error {
        sqlx::Error::PoolTimedOut
        | sqlx::Error::PoolClosed
        | sqlx::Error::Io(_)
        | sqlx::Error::Tls(_)
        | sqlx::Error::WorkerCrashed => true,
        sqlx::Error::Database(database) => database
            .code()
            .is_some_and(|code| code.starts_with("08") || code == "57P01" || code == "57P03"),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connection_failures_count_as_unavailable() {
        assert!(is_unavailable(&sqlx::Error::PoolTimedOut));
        assert!(is_unavailable(&sqlx::Error::PoolClosed));
        assert!(is_unavailable(&sqlx::Error::WorkerCrashed));
        assert!(is_unavailable(&sqlx::Error::Io(std::io::Error::from(
            std::io::ErrorKind::ConnectionRefused
        ))));
        assert!(!is_unavailable(&sqlx::Error::RowNotFound));
        assert!(!is_unavailable(&sqlx::Error::ColumnNotFound("x".into())));
        assert!(!is_unavailable(&sqlx::Error::Protocol("bad".into())));
    }
}
