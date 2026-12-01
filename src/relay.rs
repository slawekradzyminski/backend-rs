//! The outbox relay of the broker transport (`EventRelay`, `EventMessages`,
//! `docs/EVENT_BROKER_CONTRACT.md` in awesome-localstack). With `events.transport=broker` every
//! `domain_events` row without `published_at` goes to the Artemis multicast address
//! `events.broker.address`, in sequence order, and is then marked published:
//!
//! 1. a short read loads up to 100 unpublished rows;
//! 2. the messages are sent with no database connection held;
//! 3. a second short transaction marks them published.
//!
//! Delivery is at least once: a crash between 2 and 3 sends the batch again, and the broker's
//! duplicate detection (`_AMQ_DUPL_ID`, unless `events.broker.duplicate-detection=false`) or the
//! consumers' `processed_events` drop the copy. Rows recorded more than `events.broker.max-age`
//! ago are marked published without being sent. While the broker is unreachable the relay backs
//! off from one second to 30 and logs once per outage; requests are not affected.
//!
//! Java sends a batch in one transacted core session; Rust sends over AMQP 1.0 (the protocol
//! the sibling services use), each message settled by the broker before the next. A duplicate
//! id is then dropped by the broker silently instead of failing a transaction, so the
//! one-by-one fallback Java needs for `AMQ222059` has nothing to do here.

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use chrono::{DateTime, Utc};
use fe2o3_amqp::connection::ConnectionHandle;
use fe2o3_amqp::sasl_profile::SaslProfile;
use fe2o3_amqp::session::SessionHandle;
use fe2o3_amqp::types::messaging::{
    ApplicationProperties, Header, Message, Outcome, Properties, Target,
};
use fe2o3_amqp::types::primitives::{Array, Symbol, Timestamp};
use fe2o3_amqp::{Connection, Sender, Session};
use sqlx::{PgPool, Row};
use tokio::sync::Mutex;

use crate::AppState;
use crate::config::{Config, EventTransport};
use crate::email::amqp::broker_address;
use crate::events::{FEED_COLUMNS, FeedEvent};

const BATCH_SIZE: i64 = 100;
const MAX_BATCHES_PER_RUN: usize = 20;
const MAX_BACKOFF: Duration = Duration::from_secs(30);
const TIMEOUT: Duration = Duration::from_secs(10);

struct Link {
    connection: ConnectionHandle<()>,
    session: SessionHandle<()>,
    sender: Sender,
}

/// One unpublished row.
struct Pending {
    sequence: i64,
    event_id: uuid::Uuid,
    kind: String,
    order_id: Option<i64>,
    request_id: Option<String>,
    trace_id: Option<String>,
    span_id: Option<String>,
    recorded_at: DateTime<Utc>,
    body: String,
}

#[derive(Default)]
struct Backoff {
    delay: Duration,
    next_attempt: Option<tokio::time::Instant>,
    failing: bool,
}

/// The relay of one start.
pub(crate) struct Relay {
    enabled: bool,
    pool: PgPool,
    host: String,
    port: u16,
    user: String,
    password: String,
    address: String,
    max_age: Duration,
    duplicate_detection: bool,
    interval: Duration,
    initial_delay: Duration,
    link: Mutex<Option<Link>>,
    backoff: Mutex<Backoff>,
    /// `events.relay.pending`: events not yet published (broker transport).
    pub(crate) pending: AtomicI64,
    /// `events.relay.published`, `.skipped`, `.failures` and `.duplicates`.
    pub(crate) published: std::sync::atomic::AtomicU64,
    pub(crate) skipped: std::sync::atomic::AtomicU64,
    pub(crate) failures: std::sync::atomic::AtomicU64,
    pub(crate) duplicates: std::sync::atomic::AtomicU64,
}

impl Relay {
    #[must_use]
    pub(crate) fn new(config: &Config, pool: PgPool) -> Self {
        let (host, port) = broker_address(&config.artemis.broker_url);
        Relay {
            enabled: matches!(config.events.transport, EventTransport::Broker),
            pool,
            host,
            port,
            user: config.artemis.user.clone(),
            password: config.artemis.password.expose().to_owned(),
            address: config.events.broker_address.clone(),
            max_age: config.events.max_age,
            duplicate_detection: config.events.duplicate_detection,
            interval: config.events.relay_interval,
            initial_delay: config.events.relay_initial_delay,
            link: Mutex::new(None),
            backoff: Mutex::new(Backoff::default()),
            pending: AtomicI64::new(0),
            published: std::sync::atomic::AtomicU64::new(0),
            skipped: std::sync::atomic::AtomicU64::new(0),
            failures: std::sync::atomic::AtomicU64::new(0),
            duplicates: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// The scheduled relay (`events.broker.relay-interval` after the initial delay).
    pub(crate) fn start(self: &Arc<Self>) {
        if !self.enabled {
            return;
        }
        let relay = Arc::clone(self);
        tokio::spawn(async move {
            tokio::time::sleep(relay.initial_delay).await;
            loop {
                Box::pin(relay.relay()).await;
                tokio::time::sleep(relay.interval).await;
            }
        });
    }

    /// Publishes the backlog (up to 20 batches) unless the relay is backing off.
    pub(crate) async fn relay(&self) -> usize {
        {
            let backoff = self.backoff.lock().await;
            if backoff
                .next_attempt
                .is_some_and(|at| tokio::time::Instant::now() < at)
            {
                return 0;
            }
        }
        let mut sent = 0;
        for _ in 0..MAX_BATCHES_PER_RUN {
            let batch = match self.load().await {
                Ok(batch) => batch,
                Err(error) => {
                    self.fail("database", &error).await;
                    return sent;
                }
            };
            if batch.is_empty() {
                break;
            }
            let size = batch.len();
            match Box::pin(self.publish(batch)).await {
                Ok(count) => sent += count,
                Err((what, error)) => {
                    self.fail(what, &error).await;
                    return sent;
                }
            }
            let left = self.pending.load(Ordering::Relaxed) - i64::try_from(size).unwrap_or(0);
            self.pending.store(left.max(0), Ordering::Relaxed);
            if i64::try_from(size).unwrap_or(0) < BATCH_SIZE {
                break;
            }
        }
        self.recover().await;
        sent
    }

    async fn load(&self) -> Result<Vec<Pending>, String> {
        let mut conn = self.pool.acquire().await.map_err(|e| e.to_string())?;
        let count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM domain_events WHERE published_at IS NULL")
                .fetch_one(&mut *conn)
                .await
                .map_err(|e| e.to_string())?;
        self.pending.store(count, Ordering::Relaxed);
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {FEED_COLUMNS}, recorded_at FROM domain_events WHERE published_at IS NULL \
             ORDER BY sequence ASC LIMIT $1"
        )))
        .bind(BATCH_SIZE)
        .fetch_all(&mut *conn)
        .await
        .map_err(|e| e.to_string())?;
        rows.iter()
            .map(|row| -> Result<Pending, sqlx::Error> {
                let event = FeedEvent::from_row(row, "sequence")?;
                Ok(Pending {
                    sequence: event.sequence,
                    event_id: event.id,
                    kind: event.kind.clone(),
                    order_id: event.order_id,
                    request_id: event.request_id.clone(),
                    trace_id: event.trace_id.clone(),
                    span_id: event.span_id.clone(),
                    recorded_at: row.try_get("recorded_at")?,
                    body: crate::json::to_string(&event),
                })
            })
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())
    }

    async fn mark_published(&self, sequences: &[i64]) -> Result<(), String> {
        sqlx::query(
            "UPDATE domain_events SET published_at = $2 WHERE sequence = ANY($1) \
             AND published_at IS NULL",
        )
        .bind(sequences)
        .bind(Utc::now())
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(|e| e.to_string())
    }

    async fn publish(&self, batch: Vec<Pending>) -> Result<usize, (&'static str, String)> {
        let cutoff = Utc::now() - chrono::Duration::from_std(self.max_age).unwrap_or_default();
        let (stale, fresh): (Vec<Pending>, Vec<Pending>) = batch
            .into_iter()
            .partition(|event| event.recorded_at < cutoff);
        if !stale.is_empty() {
            let sequences: Vec<i64> = stale.iter().map(|event| event.sequence).collect();
            self.mark_published(&sequences)
                .await
                .map_err(|e| ("database", e))?;
            self.skipped
                .fetch_add(stale.len() as u64, Ordering::Relaxed);
            tracing::warn!(
                "Marked {} event(s) recorded before {cutoff} as published without sending them \
                 (events.broker.max-age {:?}); consumers recover them from the feed",
                stale.len(),
                self.max_age
            );
        }
        if fresh.is_empty() {
            return Ok(0);
        }
        for event in &fresh {
            Box::pin(self.send(event))
                .await
                .map_err(|e| ("broker", e))?;
        }
        let sequences: Vec<i64> = fresh.iter().map(|event| event.sequence).collect();
        self.mark_published(&sequences)
            .await
            .map_err(|e| ("database", e))?;
        self.published
            .fetch_add(fresh.len() as u64, Ordering::Relaxed);
        tracing::debug!(
            "Published {} event(s) up to #{} to {}",
            fresh.len(),
            sequences.last().copied().unwrap_or_default(),
            self.address
        );
        Ok(fresh.len())
    }

    /// `EventRelay.storedTraceparent`: the writing span, when both ids are well formed.
    fn stored_traceparent(event: &Pending) -> Option<String> {
        match (&event.trace_id, &event.span_id) {
            (Some(trace), Some(span)) if trace.len() == 32 && span.len() == 16 => {
                Some(format!("00-{trace}-{span}-01"))
            }
            _ => None,
        }
    }

    /// One message in a `publish <type>` producer span parented by the writing request.
    async fn send(&self, event: &Pending) -> Result<(), String> {
        let stored = Self::stored_traceparent(event);
        Box::pin(crate::correlation::deliver(
            format!("publish {}", event.kind),
            event.request_id.as_deref(),
            stored.as_deref(),
            Vec::new(),
            async {
                Box::pin(self.send_message(event, crate::correlation::current_traceparent())).await
            },
        ))
        .await
    }

    /// `EventMessages.toMessage`: the feed's JSON as the body; type, event id, sequence, order
    /// id and traceparent as properties; the order as the message group; the event id as the
    /// duplicate id; the writing request id as the correlation id.
    async fn send_message(
        &self,
        event: &Pending,
        traceparent: Option<String>,
    ) -> Result<(), String> {
        let mut guard = self.link.lock().await;
        if guard.is_none() {
            *guard = Some(self.connect().await?);
        }
        let Some(link) = guard.as_mut() else {
            return Err("No broker link".into());
        };
        let group = event.order_id.map_or_else(
            || format!("event-{}", event.event_id),
            |id| format!("order-{id}"),
        );
        let mut properties = Properties::builder()
            .message_id(format!("ID:{}", uuid::Uuid::new_v4()))
            .creation_time(Timestamp::from_milliseconds(Utc::now().timestamp_millis()))
            .group_id(group.clone());
        if let Some(request_id) = &event.request_id {
            properties = properties.correlation_id(request_id.clone());
        }
        let mut application = ApplicationProperties::builder()
            .insert("type", event.kind.clone())
            .insert("eventId", event.event_id.to_string())
            .insert("sequence", event.sequence)
            .insert("JMSXGroupID", group);
        if let Some(order_id) = event.order_id {
            application = application.insert("orderId", order_id);
        }
        if self.duplicate_detection {
            application = application.insert("_AMQ_DUPL_ID", event.event_id.to_string());
        }
        if let Some(traceparent) = traceparent {
            application = application.insert("traceparent", traceparent);
        }
        let message = Message::builder()
            .header(Header {
                durable: true,
                ..Header::default()
            })
            .properties(properties.build())
            .application_properties(application.build())
            .value(event.body.clone())
            .build();
        let failure = match tokio::time::timeout(TIMEOUT, link.sender.send(message)).await {
            Ok(Ok(Outcome::Accepted(_))) => return Ok(()),
            Ok(Ok(other)) => format!(
                "The broker did not accept event #{}: {other:?}",
                event.sequence
            ),
            Ok(Err(error)) => format!("Send failed: {error}"),
            Err(_) => "Timed out waiting for the broker".to_owned(),
        };
        if let Some(mut broken) = guard.take() {
            let _ = broken.sender.close().await;
            let _ = broken.session.end().await;
            let _ = broken.connection.close().await;
        }
        Err(failure)
    }

    async fn connect(&self) -> Result<Link, String> {
        let url = format!("amqp://{}:{}", self.host, self.port);
        let connecting = Connection::builder()
            .container_id(format!("backend-events-{}", uuid::Uuid::new_v4()))
            .sasl_profile(SaslProfile::Plain {
                username: self.user.clone(),
                password: self.password.clone(),
            })
            .open(url.as_str());
        let mut connection = tokio::time::timeout(TIMEOUT, connecting)
            .await
            .map_err(|_| format!("Timed out connecting to {url}"))?
            .map_err(|error| format!("Cannot connect to {url}: {error}"))?;
        let mut session = Session::begin(&mut connection)
            .await
            .map_err(|error| format!("Cannot open a session on {url}: {error}"))?;
        // `createTopic(address)`: the multicast address the consumers' queues are bound to.
        let target = Target::builder()
            .address(self.address.clone())
            .capabilities(Array::from(vec![Symbol::from("topic")]))
            .build();
        let sender = Sender::builder()
            .name(format!("events-{}", uuid::Uuid::new_v4()))
            .target(target)
            .attach(&mut session)
            .await
            .map_err(|error| format!("Cannot attach to {}: {error}", self.address))?;
        Ok(Link {
            connection,
            session,
            sender,
        })
    }

    async fn fail(&self, what: &str, error: &str) {
        self.failures.fetch_add(1, Ordering::Relaxed);
        let mut backoff = self.backoff.lock().await;
        backoff.delay = if backoff.delay.is_zero() {
            Duration::from_secs(1)
        } else {
            (backoff.delay * 2).min(MAX_BACKOFF)
        };
        backoff.next_attempt = Some(tokio::time::Instant::now() + backoff.delay);
        if backoff.failing {
            tracing::debug!(
                "Event relay still failing ({error}); next attempt in {:?}",
                backoff.delay
            );
        } else {
            backoff.failing = true;
            tracing::warn!(
                "Event relay cannot reach the {what} ({error}); {} event(s) wait, retrying with \
                 backoff up to {} s",
                self.pending.load(Ordering::Relaxed),
                MAX_BACKOFF.as_secs()
            );
        }
    }

    async fn recover(&self) {
        let mut backoff = self.backoff.lock().await;
        if backoff.failing {
            tracing::info!(
                "Event relay reached the broker again; {} event(s) still pending",
                self.pending.load(Ordering::Relaxed)
            );
        }
        *backoff = Backoff::default();
    }
}

/// Starts the relay of `state` (broker transport only).
pub(crate) fn start(state: &AppState) {
    state.relay.start();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn relay() -> Relay {
        let config =
            Config::from_vars([("SPRING_PROFILES_ACTIVE".to_owned(), "local".to_owned())].into())
                .unwrap();
        let pool = PgPool::connect_lazy("postgres://user:pass@127.0.0.1:1/none").unwrap();
        Relay::new(&config, pool)
    }

    fn pending(trace_id: Option<&str>, span_id: Option<&str>) -> Pending {
        Pending {
            sequence: 1,
            event_id: uuid::Uuid::nil(),
            kind: "order.paid".into(),
            order_id: Some(1),
            request_id: None,
            trace_id: trace_id.map(str::to_owned),
            span_id: span_id.map(str::to_owned),
            recorded_at: Utc::now(),
            body: "{}".into(),
        }
    }

    #[test]
    fn stored_traceparents_need_both_ids_at_full_length() {
        let trace = "0af7651916cd43dd8448eb211c80319c";
        let span = "b7ad6b7169203331";
        assert_eq!(
            Relay::stored_traceparent(&pending(Some(trace), Some(span))).as_deref(),
            Some("00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01")
        );
        assert_eq!(Relay::stored_traceparent(&pending(Some(trace), None)), None);
        assert_eq!(Relay::stored_traceparent(&pending(None, Some(span))), None);
        assert_eq!(
            Relay::stored_traceparent(&pending(Some(&trace[1..]), Some(span))),
            None
        );
        assert_eq!(
            Relay::stored_traceparent(&pending(Some(trace), Some("abc"))),
            None
        );
    }

    #[tokio::test(start_paused = true)]
    async fn failures_back_off_exponentially_up_to_thirty_seconds() {
        let relay = relay();
        let mut delays = Vec::new();
        for _ in 0..7 {
            relay.fail("broker", "refused").await;
            delays.push(relay.backoff.lock().await.delay.as_secs());
        }
        assert_eq!(delays, [1, 2, 4, 8, 16, 30, 30]);
        assert_eq!(relay.failures.load(Ordering::Relaxed), 7);
        assert!(relay.backoff.lock().await.failing);
        relay.recover().await;
        let backoff = relay.backoff.lock().await;
        assert!(!backoff.failing);
        assert!(backoff.delay.is_zero());
        assert!(backoff.next_attempt.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_run_during_the_backoff_does_nothing() {
        let relay = relay();
        relay.fail("database", "down").await;
        // Within the one-second backoff the relay neither loads nor counts another failure.
        assert_eq!(relay.relay().await, 0);
        assert_eq!(relay.failures.load(Ordering::Relaxed), 1);
    }
}
