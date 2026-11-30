//! warehouse-service owns the stock ledger; the backend keeps `products.stock_quantity` as a
//! projection of it (`docs/contract/protocols.md`, `INVENTORY_OWNERSHIP_CONTRACT.md`).
//!
//! * [`ledger`]: the HTTP client of `/internal/v1/stock` (`StockLedgerClient`).
//! * The outbox (`StockCommandOutbox`): `INITIAL_STOCK` and `DELETE` commands written in the
//!   transaction of the product change, table `stock_command_outbox`.
//! * The dispatcher (`StockCommandDispatcher`): sends due commands right after the commit that
//!   wrote them, every `warehouse.stock-commands.retry-interval` (after the initial delay), and
//!   a new product's command before the create response ([`Stock::send_now`]). Rows are claimed
//!   with `FOR UPDATE SKIP LOCKED` and a one-minute lease; the HTTP call runs with no
//!   transaction open; the outcome is written in another short transaction.
//! * The projection (`StockProjection`): applies a level only when its ledger version is newer.
//!
//! A level that takes a product from 0 to more is reported to the caller, which queues the
//! back-in-stock notifications (`StockReplenishedEvent`) after its commit.

pub(crate) mod ledger;

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use sqlx::{PgConnection, PgPool, Row};
use uuid::Uuid;

use crate::config::Config;
use crate::correlation::{self, Ids};
use crate::domain::DomainResult;

use ledger::{CreateStockItemRequest, LedgerClient, LedgerError};

const BATCH_SIZE: i64 = 50;
const MAX_ROUNDS: usize = 10;
const CLAIM_LEASE_SECONDS: i64 = 60;
pub(crate) const SUPERSEDED: &str = "Superseded by DELETE";

fn now() -> DateTime<Utc> {
    crate::users::tokens::now()
}

/// `StockCommandOutbox.initialStock` / `initialStockAfterCommit`: the pending `INITIAL_STOCK` of
/// a new product, in the caller's transaction; returns its id. The caller either sends it with
/// [`Stock::send_now`] after the commit (requests) or asks for [`Stock::dispatch_soon`] (seeding).
pub(crate) async fn record_initial_stock(
    conn: &mut PgConnection,
    product_id: i64,
    quantity: i32,
    actor: &str,
) -> DomainResult<i64> {
    record(
        conn,
        "INITIAL_STOCK",
        product_id,
        Some(quantity),
        Some(actor),
    )
    .await
}

/// `StockCommandOutbox.delete`: an `INITIAL_STOCK` of the product that was never sent is
/// superseded; then the `DELETE` command. The caller asks for [`Stock::dispatch_soon`] after
/// the commit.
pub(crate) async fn record_delete(conn: &mut PgConnection, product_id: i64) -> DomainResult<i64> {
    sqlx::query(
        "UPDATE stock_command_outbox SET status = 'DONE', processed_at = $2, last_error = $3 \
         WHERE product_id = $1 AND command = 'INITIAL_STOCK' AND status = 'PENDING' \
         AND attempts = 0",
    )
    .bind(product_id)
    .bind(now())
    .bind(SUPERSEDED)
    .execute(&mut *conn)
    .await?;
    record(conn, "DELETE", product_id, None, None).await
}

async fn record(
    conn: &mut PgConnection,
    command: &str,
    product_id: i64,
    quantity: Option<i32>,
    actor: Option<&str>,
) -> DomainResult<i64> {
    let ids = correlation::current_ids();
    let at = now();
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO stock_command_outbox (command, product_id, initial_quantity, actor, \
         request_id, status, attempts, next_attempt_at, last_error, correlation_request_id, \
         traceparent, created_at, processed_at) \
         VALUES ($1, $2, $3, $4, $5, 'PENDING', 0, $6, NULL, $7, $8, $6, NULL) RETURNING id",
    )
    .bind(command)
    .bind(product_id)
    .bind(quantity)
    .bind(actor)
    .bind(Uuid::new_v4())
    .bind(at)
    .bind(ids.as_ref().map(|ids| ids.request_id.clone()))
    .bind(ids.as_ref().map(Ids::traceparent))
    .fetch_one(&mut *conn)
    .await?;
    Ok(id)
}

/// `StockProjection.apply` on a product the transaction locks: `None` for an unknown product or
/// a level that is not newer, otherwise whether the product came back in stock (0 to more,
/// Java's `StockReplenishedEvent`, which the caller queues after commit). Only a changed
/// quantity writes the row (version and `updated_at` move exactly when the stock does).
pub(crate) async fn apply_level(
    conn: &mut PgConnection,
    product_id: i64,
    quantity: i32,
    ledger_version: i64,
) -> DomainResult<Option<bool>> {
    let row = sqlx::query(
        "SELECT stock_quantity, stock_ledger_version FROM products WHERE id = $1 FOR NO KEY UPDATE",
    )
    .bind(product_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let previous: i32 = row.try_get("stock_quantity")?;
    let current_version: i64 = row.try_get("stock_ledger_version")?;
    if ledger_version <= current_version {
        return Ok(None);
    }
    let advanced = sqlx::query(
        "UPDATE products SET stock_ledger_version = $2 WHERE id = $1 AND stock_ledger_version < $2",
    )
    .bind(product_id)
    .bind(ledger_version)
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if advanced == 0 {
        return Ok(None);
    }
    if previous == quantity {
        return Ok(Some(false));
    }
    sqlx::query(
        "UPDATE products SET stock_quantity = $2, version = version + 1, updated_at = $3 \
         WHERE id = $1",
    )
    .bind(product_id)
    .bind(quantity)
    .bind(crate::catalog::local_now())
    .execute(&mut *conn)
    .await?;
    Ok(Some(previous == 0 && quantity > 0))
}

/// A claimed command, detached from its row.
#[derive(Debug, Clone)]
struct Claimed {
    id: i64,
    command: String,
    product_id: i64,
    initial_quantity: Option<i32>,
    actor: Option<String>,
    request_id: Uuid,
    correlation_request_id: Option<String>,
    traceparent: Option<String>,
}

/// `AsyncConfig`'s scheduler pool size.
const SCHEDULER_THREADS: usize = 4;

/// The ledger client and the dispatcher.
#[derive(Debug)]
pub(crate) struct Stock {
    pool: PgPool,
    pub(crate) ledger: LedgerClient,
    enabled: bool,
    retry_interval: Duration,
    initial_delay: Duration,
    abandoned_async: bool,
    /// Background dispatches run on Java's `app-scheduler` pool of 4 threads: at most 4 at once,
    /// the rest queue. Unbounded, a burst of commits floods warehouse-service's small pool.
    scheduler: tokio::sync::Semaphore,
}

impl Stock {
    #[must_use]
    pub(crate) fn new(config: &Config, pool: PgPool) -> Self {
        Stock {
            pool,
            ledger: LedgerClient::new(&config.warehouse),
            enabled: config.warehouse.stock_commands_enabled,
            retry_interval: config.warehouse.stock_commands_retry_interval,
            initial_delay: config.warehouse.stock_commands_initial_delay,
            abandoned_async: config.warehouse.abandoned_reservations_async,
            scheduler: tokio::sync::Semaphore::new(SCHEDULER_THREADS),
        }
    }

    /// The scheduled run (`fixedDelay` retry interval after the initial delay).
    pub(crate) fn start(self: &Arc<Self>) {
        let stock = Arc::clone(self);
        tokio::spawn(async move {
            tokio::time::sleep(stock.initial_delay).await;
            loop {
                if stock.enabled {
                    stock.dispatch_quietly().await;
                }
                tokio::time::sleep(stock.retry_interval).await;
            }
        });
    }

    /// `dispatchSoon`: due rows sent in the background now (after a commit that wrote rows).
    pub(crate) fn dispatch_soon(self: &Arc<Self>) {
        if !self.enabled {
            return;
        }
        let stock = Arc::clone(self);
        tokio::spawn(async move { stock.dispatch_quietly().await });
    }

    async fn dispatch_quietly(&self) {
        let Ok(_thread) = self.scheduler.acquire().await else {
            return;
        };
        let work = self.dispatch_due();
        if let Err(error) = Box::pin(correlation::run_with_ids(Ids::generate(), work)).await {
            tracing::warn!("Stock command dispatch failed; retrying on the next run: {error}");
        }
    }

    /// `dispatchDue`: batch after batch, so a command that waited for an older command of the
    /// same product goes out as soon as that one completes; the number of completed rows.
    pub(crate) async fn dispatch_due(&self) -> DomainResult<usize> {
        let mut done = 0;
        for _ in 0..MAX_ROUNDS {
            let claimed = self.claim().await?;
            if claimed.is_empty() {
                break;
            }
            for command in claimed {
                if self.send(command).await {
                    done += 1;
                }
            }
        }
        Ok(done)
    }

    /// `sendNow`: one pending row sent now (the initial stock of a new product, before the
    /// create response); false when it is held elsewhere, done, or the call failed (the row then
    /// waits for the scheduled retry).
    pub(crate) async fn send_now(&self, command_id: i64) -> bool {
        let claimed = match self.claim_one(command_id).await {
            Ok(claimed) => claimed,
            Err(error) => {
                tracing::warn!("Stock command {command_id} could not be claimed: {error}");
                return false;
            }
        };
        match claimed {
            Some(command) => self.send(command).await,
            None => false,
        }
    }

    /// `sendPendingInitialStock`: the oldest pending `INITIAL_STOCK` command of the product sent
    /// now; false when there is none or the send failed.
    pub(crate) async fn send_pending_initial_stock(&self, product_id: i64) -> bool {
        let pending: Result<Option<i64>, sqlx::Error> = sqlx::query_scalar(
            "SELECT id FROM stock_command_outbox WHERE product_id = $1 \
             AND command = 'INITIAL_STOCK' AND status = 'PENDING' ORDER BY id ASC LIMIT 1",
        )
        .bind(product_id)
        .fetch_optional(&self.pool)
        .await;
        match pending {
            Ok(Some(id)) => self.send_now(id).await,
            Ok(None) => false,
            Err(error) => {
                tracing::warn!(
                    "Pending initial stock of product {product_id} not readable: {error}"
                );
                false
            }
        }
    }

    /// `AbandonedReservations.release`: gives back a reservation whose reserve call had an
    /// unknown outcome, in the background (or at once with
    /// `warehouse.abandoned-reservations.async=false`). Best effort: the reaper is the backstop.
    pub(crate) async fn release_abandoned(self: &Arc<Self>, reservation_id: Uuid) {
        let stock = Arc::clone(self);
        let work = async move {
            match stock.ledger.release(reservation_id).await {
                Ok(()) => tracing::info!(
                    "Released stock reservation {reservation_id} after its reserve call failed"
                ),
                Err(error) => tracing::warn!(
                    "Could not release stock reservation {reservation_id} after its reserve call \
                     failed; warehouse-service's reaper will: {}",
                    error.message()
                ),
            }
        };
        if self.abandoned_async {
            let scope = crate::correlation::current();
            tokio::spawn(async move {
                match scope {
                    Some(scope) => crate::correlation::run(scope, work).await,
                    None => work.await,
                }
            });
        } else {
            work.await;
        }
    }

    async fn claim(&self) -> DomainResult<Vec<Claimed>> {
        let at = now();
        let mut tx = self.pool.begin().await?;
        let rows = sqlx::query(
            "SELECT c.id, c.command, c.product_id, c.initial_quantity, c.actor, c.request_id, \
             c.correlation_request_id, c.traceparent FROM stock_command_outbox c \
             WHERE c.status = 'PENDING' AND c.next_attempt_at <= $1 AND NOT EXISTS \
             (SELECT o.id FROM stock_command_outbox o WHERE o.product_id = c.product_id \
             AND o.status = 'PENDING' AND o.id < c.id) \
             ORDER BY c.id LIMIT $2 FOR UPDATE SKIP LOCKED",
        )
        .bind(at)
        .bind(BATCH_SIZE)
        .fetch_all(&mut *tx)
        .await?;
        let mut claimed = Vec::with_capacity(rows.len());
        for row in rows {
            let command = claimed_from(&row)?;
            lease(&mut tx, command.id, at).await?;
            claimed.push(command);
        }
        tx.commit().await?;
        Ok(claimed)
    }

    async fn claim_one(&self, command_id: i64) -> DomainResult<Option<Claimed>> {
        let mut tx = self.pool.begin().await?;
        let row = sqlx::query(
            "SELECT id, command, product_id, initial_quantity, actor, request_id, \
             correlation_request_id, traceparent FROM stock_command_outbox \
             WHERE id = $1 AND status = 'PENDING' FOR UPDATE SKIP LOCKED",
        )
        .bind(command_id)
        .fetch_optional(&mut *tx)
        .await?;
        let claimed = match row {
            Some(row) => {
                let command = claimed_from(&row)?;
                lease(&mut tx, command.id, now()).await?;
                Some(command)
            }
            None => None,
        };
        tx.commit().await?;
        Ok(claimed)
    }

    /// Sends one claimed command under its request's correlation ids.
    async fn send(&self, command: Claimed) -> bool {
        let ids = Ids::from_headers(
            command.correlation_request_id.as_deref(),
            command.traceparent.as_deref(),
        );
        let id = command.id;
        let outcome = Box::pin(correlation::run_with_ids(ids, self.deliver(&command))).await;
        match outcome {
            Ok(()) => {
                if let Err(error) = self.complete(id).await {
                    tracing::warn!("Stock command {id} could not be completed: {error}");
                    return false;
                }
                true
            }
            Err(message) => {
                tracing::warn!(
                    "Stock command {id} {} for product {} failed (retrying in {:?}): {message}",
                    command.command,
                    command.product_id,
                    self.retry_interval
                );
                if let Err(error) = self.fail(id, &message).await {
                    tracing::warn!("Stock command {id} could not be rescheduled: {error}");
                }
                false
            }
        }
    }

    async fn deliver(&self, command: &Claimed) -> Result<(), String> {
        if command.command == "DELETE" {
            return self
                .ledger
                .delete_item(command.product_id)
                .await
                .map_err(|error| error.message());
        }
        let exists: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM products WHERE id = $1)")
                .bind(command.product_id)
                .fetch_one(&self.pool)
                .await
                .map_err(|error| error.to_string())?;
        if !exists {
            tracing::info!(
                "Product {} was deleted before its initial stock reached warehouse-service",
                command.product_id
            );
            return Ok(());
        }
        let level = self
            .ledger
            .create_item(
                command.product_id,
                &CreateStockItemRequest {
                    initial_quantity: command.initial_quantity,
                    actor: command.actor.clone(),
                    request_id: command.request_id,
                },
            )
            .await
            .map_err(|error: LedgerError| error.message())?;
        let mut tx = self.pool.begin().await.map_err(|error| error.to_string())?;
        // A new item starts at the product's own quantity, so it never comes back in stock here.
        apply_level(
            &mut tx,
            command.product_id,
            level.quantity,
            level.ledger_version,
        )
        .await
        .map_err(|error| error.to_string())?;
        tx.commit().await.map_err(|error| error.to_string())?;
        Ok(())
    }

    async fn complete(&self, id: i64) -> DomainResult<()> {
        sqlx::query(
            "UPDATE stock_command_outbox SET status = 'DONE', processed_at = $2, last_error = NULL \
             WHERE id = $1",
        )
        .bind(id)
        .bind(now())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn fail(&self, id: i64, message: &str) -> DomainResult<()> {
        let retry = chrono::Duration::from_std(self.retry_interval)
            .unwrap_or_else(|_| chrono::Duration::seconds(5));
        let units: Vec<u16> = message.encode_utf16().collect();
        let message = if units.len() <= 500 {
            message.to_owned()
        } else {
            String::from_utf16_lossy(&units[..500])
        };
        sqlx::query(
            "UPDATE stock_command_outbox SET next_attempt_at = $2, last_error = $3 WHERE id = $1",
        )
        .bind(id)
        .bind(now() + retry)
        .bind(message)
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}

fn claimed_from(row: &sqlx::postgres::PgRow) -> DomainResult<Claimed> {
    Ok(Claimed {
        id: row.try_get("id")?,
        command: row.try_get("command")?,
        product_id: row.try_get("product_id")?,
        initial_quantity: row.try_get("initial_quantity")?,
        actor: row.try_get("actor")?,
        request_id: row.try_get("request_id")?,
        correlation_request_id: row.try_get("correlation_request_id")?,
        traceparent: row.try_get("traceparent")?,
    })
}

/// The claim: one more attempt, the next one a lease ahead.
async fn lease(conn: &mut PgConnection, id: i64, at: DateTime<Utc>) -> DomainResult<()> {
    sqlx::query(
        "UPDATE stock_command_outbox SET attempts = attempts + 1, next_attempt_at = $2 WHERE id = $1",
    )
    .bind(id)
    .bind(at + chrono::Duration::seconds(CLAIM_LEASE_SECONDS))
    .execute(&mut *conn)
    .await?;
    Ok(())
}
