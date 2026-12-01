//! Outgoing email (`EmailService`, `EmailEventService`, `EmailRetryJob`, `EmailJmsTemplate`,
//! `LocalEmailOutbox`, `EmailController`, `LocalEmailOutboxController`).
//!
//! - An email to a known user is recorded first as an `email_event` row (`QUEUED`, with the
//!   JSON payload,
//!   the destination, the request id and `traceparent` of the request), under a share lock on
//!   the user row so a concurrent deletion either waits or wins.
//! - The send happens after a random training delay of 10 s to 10 min, under the ids of the
//!   request that queued it: `jms` publishes to Artemis ([`amqp`]), `local-outbox` keeps the
//!   email in memory (when `password-reset.local-outbox-enabled`). Success marks the event
//!   `SENT_TO_SMTP_SINK`, a failure `FAILED` with the reason and a backoff of
//!   `min(2^(n-1) min, 1 h)`; after 5 attempts it stays `FAILED`.
//! - The retry job (`app.email.retry.*`, every minute after one minute) claims at most 20 due
//!   events: failed ones whose backoff passed, and queued ones older than 20 minutes (a send
//!   lost in a restart), puts them back to `QUEUED` and sends them at once.

pub(crate) mod amqp;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use rand::RngExt;
use serde_json::{Map, Value};
use sqlx::{PgConnection, PgPool, Row};

use crate::AppState;
use crate::body::{self, Object};
use crate::config::{Config, EmailTransport};
use crate::correlation::{self, Ids};
use crate::domain::DomainResult;
use crate::error::{ApiError, ApiResult};
use crate::ratelimit::{Client, EMAIL_ENDPOINT};
use crate::routing::{Access, Routes};
use crate::security::Principal;
use crate::users::{self, tokens};
use crate::validation::Violations;

/// Failed sends are tried this many times in total.
const MAX_ATTEMPTS: i32 = 5;
/// Longer than the longest training delay, so in-flight sends are never taken for lost.
const STALE_QUEUED_AFTER: chrono::Duration = chrono::Duration::minutes(20);
const BATCH_SIZE: i64 = 20;
const MIN_DELAY_MILLIS: u64 = 10_000;
const MAX_DELAY_MILLIS: u64 = 600_000;
/// `JmsException.getMessage()` of a failed `convertAndSend` (broker unreachable or refusing).
const JMS_FAILURE: &str = "Uncategorized exception occurred during JMS processing";

/// `EmailTemplate`, in declaration order.
pub(crate) const TEMPLATES: [&str; 13] = [
    "GENERIC",
    "PASSWORD_RESET_REQUESTED",
    "PASSWORD_RESET_CONFIRMED",
    "BACK_IN_STOCK",
    "ORDER_SHIPPED",
    "ORDER_DELIVERED",
    "RETURN_UPDATED",
    "PAYMENT_RECEIVED",
    "PAYMENT_FAILED",
    "SHIPMENT_OUT_FOR_DELIVERY",
    "SHIPMENT_DELIVERY_FAILED",
    "LOYALTY_POINTS_EARNED",
    "GIFT_CARD_ISSUED",
];

/// `EmailDto`; `properties` keeps its order (a `LinkedHashMap` when read from JSON) and prints
/// as `{ }` when absent (the getter returns an empty map).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EmailDto {
    pub(crate) to: Option<String>,
    pub(crate) subject: Option<String>,
    pub(crate) message: Option<String>,
    pub(crate) template: Option<String>,
    pub(crate) properties: Vec<(String, Option<String>)>,
}

impl EmailDto {
    fn to_value(&self) -> Value {
        let text = |value: &Option<String>| value.clone().map_or(Value::Null, Value::String);
        let mut properties = Map::new();
        for (key, value) in &self.properties {
            properties.insert(key.clone(), text(value));
        }
        let mut map = Map::new();
        map.insert("to".into(), text(&self.to));
        map.insert("subject".into(), text(&self.subject));
        map.insert("message".into(), text(&self.message));
        map.insert("template".into(), text(&self.template));
        map.insert("properties".into(), Value::Object(properties));
        Value::Object(map)
    }

    /// The JSON payload.
    #[must_use]
    pub(crate) fn to_json(&self) -> String {
        crate::json::to_string(&self.to_value())
    }

    /// A stored payload read back (`objectMapper.readValue(payload, EmailDto.class)`).
    fn from_json(text: &str) -> Option<Self> {
        let value: Value = serde_json::from_str(text).ok()?;
        let object = value.as_object()?;
        let text = |name: &str| object.get(name).and_then(Value::as_str).map(str::to_owned);
        let properties = object
            .get("properties")
            .and_then(Value::as_object)
            .map_or_else(Vec::new, |map| {
                map.iter()
                    .map(|(k, v)| (k.clone(), v.as_str().map(str::to_owned)))
                    .collect()
            });
        Some(EmailDto {
            to: text("to"),
            subject: text("subject"),
            message: text("message"),
            template: text("template"),
            properties,
        })
    }

    /// Lombok's `toString`, for the outbox log line.
    fn describe(&self) -> String {
        let text = |value: &Option<String>| value.clone().unwrap_or_else(|| "null".into());
        let properties = self
            .properties
            .iter()
            .map(|(k, v)| format!("{k}={}", text(v)))
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "EmailDto(to={}, subject={}, message={}, template={}, properties={{{properties}}})",
            text(&self.to),
            text(&self.subject),
            text(&self.message),
            text(&self.template)
        )
    }
}

/// `LocalEmailOutbox.StoredEmail`.
#[derive(Debug, Clone)]
struct StoredEmail {
    timestamp: DateTime<Utc>,
    destination: String,
    payload: EmailDto,
}

/// The email service of one start.
pub(crate) struct Emails {
    transport: EmailTransport,
    local_outbox_enabled: bool,
    outbox: Mutex<Vec<StoredEmail>>,
    producer: Option<amqp::EmailProducer>,
    pool: PgPool,
}

impl std::fmt::Debug for Emails {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Emails")
            .field("transport", &self.transport)
            .finish_non_exhaustive()
    }
}

/// `EmailEventService.backoff`.
fn backoff(attempts: i32) -> chrono::Duration {
    let shift = u32::try_from((attempts - 1).clamp(0, 10)).unwrap_or(0);
    chrono::Duration::minutes(1i64 << shift).min(chrono::Duration::hours(1))
}

/// `truncate`: at most 1000 UTF-16 units.
fn truncate(value: &str) -> String {
    let units: Vec<u16> = value.encode_utf16().collect();
    if units.len() <= 1000 {
        value.to_owned()
    } else {
        String::from_utf16_lossy(&units[..1000])
    }
}

impl Emails {
    #[must_use]
    pub(crate) fn new(config: &Config, pool: PgPool) -> Self {
        let transport = config.email.transport;
        Emails {
            transport,
            local_outbox_enabled: config.password_reset.local_outbox_enabled,
            outbox: Mutex::new(Vec::new()),
            producer: (transport == EmailTransport::Jms)
                .then(|| amqp::EmailProducer::new(&config.artemis)),
            pool,
        }
    }

    /// `LocalEmailOutboxAvailability.isActive`.
    #[must_use]
    pub(crate) fn outbox_active(&self) -> bool {
        self.transport == EmailTransport::LocalOutbox && self.local_outbox_enabled
    }

    /// `EmailEventService.recordQueued`, in the caller's transaction: the event id, or `None`
    /// when the user is gone.
    pub(crate) async fn record_queued(
        &self,
        conn: &mut PgConnection,
        user_id: i32,
        email: &EmailDto,
        destination: &str,
        request_id: Option<uuid::Uuid>,
    ) -> DomainResult<Option<i32>> {
        let owner: Option<i32> =
            sqlx::query_scalar("SELECT id FROM app_user WHERE id = $1 FOR SHARE")
                .bind(user_id)
                .fetch_optional(&mut *conn)
                .await?;
        if owner.is_none() {
            return Ok(None);
        }
        let now = tokens::now();
        let ids = correlation::current_ids();
        let id: i32 = sqlx::query_scalar(
            "INSERT INTO email_event (created_at, failure_reason, recipient_email, status, type, \
             updated_at, user_id, destination, payload, attempts, next_attempt_at, request_id, \
             correlation_request_id, traceparent) \
             VALUES ($1, NULL, $2, 'QUEUED', $3, $1, $4, $5, $6, 0, NULL, $7, $8, $9) RETURNING id",
        )
        .bind(now)
        .bind(email.to.as_deref().unwrap_or(""))
        .bind(email.template.as_deref().unwrap_or("GENERIC"))
        .bind(user_id)
        .bind(destination)
        .bind(email.to_json())
        .bind(request_id)
        .bind(ids.as_ref().map(|ids| ids.request_id.clone()))
        .bind(ids.as_ref().map(Ids::traceparent))
        .fetch_one(&mut *conn)
        .await?;
        Ok(Some(id))
    }

    /// `sendEmail` after the event was recorded (or without one for an anonymous email): the
    /// delayed send, under the current request's ids.
    pub(crate) fn schedule(
        self: &Arc<Self>,
        event_id: Option<i32>,
        email: EmailDto,
        destination: String,
    ) {
        let delay = rand::rng().random_range(MIN_DELAY_MILLIS..MAX_DELAY_MILLIS);
        tracing::info!(
            "Delaying email send by {} minutes and {} seconds",
            delay / 60_000,
            delay % 60_000 / 1000
        );
        let ids = correlation::current_ids();
        let emails = Arc::clone(self);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(delay)).await;
            let work = emails.deliver(event_id, &email, &destination);
            match ids {
                Some(ids) => {
                    let resumed =
                        Ids::from_headers(Some(&ids.request_id), Some(&ids.traceparent()));
                    Box::pin(correlation::run_with_ids(resumed, work)).await;
                }
                None => Box::pin(work).await,
            }
        });
    }

    /// `deliver`: the transport, then the event's status.
    async fn deliver(&self, event_id: Option<i32>, email: &EmailDto, destination: &str) {
        let to = email.to.clone().unwrap_or_default();
        let sent = if let Some(producer) = &self.producer {
            producer.send(destination, email.to_json()).await
        } else {
            {
                tracing::info!(
                    "Local email outbox - not sending to {destination} with payload {}",
                    email.describe()
                );
                if self.local_outbox_enabled {
                    self.outbox
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push(StoredEmail {
                            timestamp: tokens::now(),
                            destination: destination.to_owned(),
                            payload: email.clone(),
                        });
                }
                Ok(())
            }
        };
        let Some(event_id) = event_id else {
            match sent {
                Ok(()) => tracing::info!("Email sent to {to}"),
                Err(error) => tracing::error!("Email sending failed for {to}: {error}"),
            }
            return;
        };
        let recorded = match &sent {
            Ok(()) => self.mark_sent(event_id).await,
            // Java stores the message of Spring's `UncategorizedJmsException` (the broker client's
            // detail stays in the log, as it does there).
            Err(_) => self.mark_failed(event_id, JMS_FAILURE).await,
        };
        match sent {
            Ok(()) => tracing::info!("Email sent to {to}"),
            Err(error) => tracing::error!("Email sending failed for {to}: {error}"),
        }
        if let Err(error) = recorded {
            tracing::error!("Cannot record the email event {event_id}: {error}");
        }
    }

    async fn mark_sent(&self, event_id: i32) -> DomainResult<()> {
        sqlx::query(
            "UPDATE email_event SET status = 'SENT_TO_SMTP_SINK', failure_reason = NULL, \
             next_attempt_at = NULL, updated_at = $2 WHERE id = $1",
        )
        .bind(event_id)
        .bind(tokens::now())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn mark_failed(&self, event_id: i32, reason: &str) -> DomainResult<()> {
        let mut tx = self.pool.begin().await?;
        let attempts: Option<i32> =
            sqlx::query_scalar("SELECT attempts FROM email_event WHERE id = $1")
                .bind(event_id)
                .fetch_optional(&mut *tx)
                .await?;
        if let Some(attempts) = attempts {
            let now = tokens::now();
            let attempts = attempts + 1;
            let next = (attempts < MAX_ATTEMPTS).then(|| now + backoff(attempts));
            sqlx::query(
                "UPDATE email_event SET status = 'FAILED', failure_reason = $2, attempts = $3, \
                 next_attempt_at = $4, updated_at = $5 WHERE id = $1",
            )
            .bind(event_id)
            .bind(truncate(reason))
            .bind(attempts)
            .bind(next)
            .bind(now)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// `claimDue` and the redelivery of each claimed event under its stored ids.
    pub(crate) async fn retry_due(&self) -> DomainResult<()> {
        let now = tokens::now();
        let mut tx = self.pool.begin().await?;
        let rows = sqlx::query(
            "SELECT id, payload, destination, correlation_request_id, traceparent FROM email_event \
             WHERE payload IS NOT NULL AND destination IS NOT NULL \
               AND ((status = 'FAILED' AND attempts < $1 AND next_attempt_at <= $2) \
                 OR (status = 'QUEUED' AND updated_at < $3)) \
             ORDER BY id LIMIT $4",
        )
        .bind(MAX_ATTEMPTS)
        .bind(now)
        .bind(now - STALE_QUEUED_AFTER)
        .bind(BATCH_SIZE)
        .fetch_all(&mut *tx)
        .await?;
        let mut due = Vec::with_capacity(rows.len());
        for row in rows {
            let id: i32 = row.try_get("id")?;
            sqlx::query(
                "UPDATE email_event SET status = 'QUEUED', next_attempt_at = NULL, \
                 updated_at = $2 WHERE id = $1",
            )
            .bind(id)
            .bind(now)
            .execute(&mut *tx)
            .await?;
            let payload: String = row.try_get("payload")?;
            let destination: String = row.try_get("destination")?;
            let request_id: Option<String> = row.try_get("correlation_request_id")?;
            let traceparent: Option<String> = row.try_get("traceparent")?;
            due.push((id, payload, destination, request_id, traceparent));
        }
        tx.commit().await?;
        if !due.is_empty() {
            tracing::info!("Retrying {} email(s)", due.len());
        }
        for (id, payload, destination, request_id, traceparent) in due {
            let Some(email) = EmailDto::from_json(&payload) else {
                self.mark_failed(id, "Unreadable payload").await?;
                continue;
            };
            let ids = Ids::from_headers(request_id.as_deref(), traceparent.as_deref());
            Box::pin(correlation::run_with_ids(
                ids,
                self.deliver(Some(id), &email, &destination),
            ))
            .await;
        }
        Ok(())
    }

    /// The `EmailRetryJob` schedule.
    pub(crate) fn start_retry_job(self: &Arc<Self>, config: &Config) {
        if !config.email.retry_enabled {
            return;
        }
        let emails = Arc::clone(self);
        let initial = config.email.retry_initial_delay;
        let interval = config.email.retry_interval;
        tokio::spawn(async move {
            tokio::time::sleep(initial).await;
            loop {
                let ids = Ids::generate();
                if let Err(error) =
                    Box::pin(correlation::run_with_ids(ids, emails.retry_due())).await
                {
                    tracing::error!("Email retry failed: {error}");
                }
                tokio::time::sleep(interval).await;
            }
        });
    }

    fn outbox_json(&self) -> Value {
        let stored = self
            .outbox
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        Value::Array(
            stored
                .into_iter()
                .map(|email| {
                    let mut map = Map::new();
                    map.insert(
                        "timestamp".into(),
                        Value::String(crate::json::format_instant(email.timestamp)),
                    );
                    map.insert("destination".into(), Value::String(email.destination));
                    map.insert("payload".into(), email.payload.to_value());
                    Value::Object(map)
                })
                .collect(),
        )
    }
}

/// `EmailService.sendEmail(email, destination, user)` from a handler: records the event in
/// `conn`'s transaction; the caller schedules the send with [`Emails::schedule`] after commit.
pub(crate) async fn queue_for_user(
    state: &AppState,
    conn: &mut PgConnection,
    user_id: i32,
    email: &EmailDto,
) -> DomainResult<Option<Option<i32>>> {
    let id = state
        .emails
        .record_queued(
            conn,
            user_id,
            email,
            &state.config.artemis.email_destination,
            None,
        )
        .await?;
    if id.is_none() {
        tracing::info!(
            "Not sending {} email: user {user_id} was deleted",
            email.template.as_deref().unwrap_or("null")
        );
        return Ok(None);
    }
    Ok(Some(id))
}

pub(crate) fn routes(routes: &mut Routes) {
    use Access::Authenticated;
    routes
        .route(Method::POST, "/api/v1/email", Authenticated, send_email)
        .route(
            Method::GET,
            "/api/v1/local/email/outbox",
            Authenticated,
            get_outbox,
        )
        .route(
            Method::DELETE,
            "/api/v1/local/email/outbox",
            Authenticated,
            clear_outbox,
        );
}

/// `EmailDto` from a request body, bound in document order.
fn bind(object: &Object) -> ApiResult<EmailDto> {
    let mut email = EmailDto {
        to: None,
        subject: None,
        message: None,
        template: None,
        properties: Vec::new(),
    };
    for (key, value) in &object.fields {
        match key.as_str() {
            "to" => email.to = body::string(value, key)?,
            "subject" => email.subject = body::string(value, key)?,
            "message" => email.message = body::string(value, key)?,
            "template" => {
                email.template = match value {
                    Value::Null => None,
                    Value::String(name) if TEMPLATES.contains(&name.as_str()) => Some(name.clone()),
                    // Jackson reads an integer as the constant's ordinal.
                    Value::Number(number)
                        if number
                            .as_u64()
                            .and_then(|index| usize::try_from(index).ok())
                            .is_some_and(|index| index < TEMPLATES.len()) =>
                    {
                        number
                            .as_u64()
                            .and_then(|index| usize::try_from(index).ok())
                            .map(|index| TEMPLATES[index].to_owned())
                    }
                    _ => {
                        return Err(body::mismatch(
                            "template",
                            &format!("Must be one of: {}", TEMPLATES.join(", ")),
                        ));
                    }
                };
            }
            "properties" => {
                email.properties = match value {
                    Value::Null => Vec::new(),
                    Value::Object(map) => {
                        let mut properties: Vec<(String, Option<String>)> = Vec::new();
                        for (name, item) in map {
                            let text = body::string(item, &format!("properties.{name}"))?;
                            properties.retain(|(existing, _)| existing != name);
                            properties.push((name.clone(), text));
                        }
                        properties
                    }
                    _ => return Err(body::mismatch("properties", "Invalid value")),
                };
            }
            _ => {}
        }
    }
    let mut v = Violations::new();
    v.field("to", email.to.as_deref())
        .not_blank("Recipient is required")
        .email("Invalid email format");
    v.field("subject", email.subject.as_deref())
        .not_blank("Email subject is required");
    v.field("message", email.message.as_deref())
        .not_blank("Email content is required");
    v.finish()?;
    Ok(email)
}

async fn send_email(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Extension(client): Extension<Client>,
    headers: HeaderMap,
    bytes: Bytes,
) -> ApiResult<Response> {
    let object = body::read_object(&headers, &bytes)?;
    let email = bind(&object)?;
    let caller = principal.user();
    state.rate_limiter.check_user_or_ip(
        &client,
        caller.map(|user| user.username.as_str()),
        EMAIL_ENDPOINT,
        "email-user",
    )?;
    if email.template.as_deref().is_some_and(|t| t != "GENERIC")
        && !caller.is_some_and(crate::security::User::is_admin)
    {
        return Err(ApiError::Unreadable(
            "template".into(),
            "Only GENERIC emails can be sent".into(),
        ));
    }
    let destination = state.config.artemis.email_destination.clone();
    let mut event_id = None;
    if let Some(caller) = caller {
        let mut tx = state.pool.begin().await?;
        let user = crate::users::store::find_by_username(&mut tx, &caller.username).await?;
        if let Some(user) = user {
            match queue_for_user(&state, &mut tx, user.id, &email).await? {
                Some(id) => event_id = id,
                None => return Ok(StatusCode::OK.into_response()),
            }
        }
        tx.commit().await?;
    }
    state.emails.schedule(event_id, email, destination);
    Ok(StatusCode::OK.into_response())
}

/// `requireAccessKey` after `@PreAuthorize("hasRole('ADMIN')")`.
fn outbox_access(state: &AppState, principal: &Principal, headers: &HeaderMap) -> ApiResult<()> {
    let caller = users::caller(principal)?;
    if !caller.is_admin() {
        return Err(ApiError::custom(
            StatusCode::FORBIDDEN,
            crate::error::ACCESS_DENIED,
        ));
    }
    if !state.emails.outbox_active() {
        return Err(ApiError::BootError(StatusCode::NOT_FOUND));
    }
    let reset = &state.config.password_reset;
    if !reset.require_outbox_access_key {
        return Ok(());
    }
    let supplied = headers
        .get("x-local-outbox-key")
        .map_or(&[][..], axum::http::HeaderValue::as_bytes);
    let expected = reset.outbox_access_key.as_bytes();
    let same: bool = subtle::ConstantTimeEq::ct_eq(expected, supplied).into();
    if same {
        Ok(())
    } else {
        Err(ApiError::custom(
            StatusCode::FORBIDDEN,
            crate::error::ACCESS_DENIED,
        ))
    }
}

async fn get_outbox(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    outbox_access(&state, &principal, &headers)?;
    users::json(&headers, &state.emails.outbox_json())
}

async fn clear_outbox(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    outbox_access(&state, &principal, &headers)?;
    state
        .emails
        .outbox
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
    Ok(StatusCode::OK.into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_and_truncation_follow_java() {
        assert_eq!(backoff(1), chrono::Duration::minutes(1));
        assert_eq!(backoff(4), chrono::Duration::minutes(8));
        assert_eq!(backoff(7), chrono::Duration::hours(1));
        assert_eq!(truncate(&"x".repeat(1200)).len(), 1000);
    }

    #[test]
    fn payloads_round_trip() {
        let email = EmailDto {
            to: Some("a@b.c".into()),
            subject: Some("S".into()),
            message: Some("M\n".into()),
            template: None,
            properties: Vec::new(),
        };
        assert_eq!(
            email.to_json(),
            r#"{"to":"a@b.c","subject":"S","message":"M\n","template":null,"properties":{}}"#
        );
        let back = EmailDto::from_json(&email.to_json()).unwrap();
        assert_eq!(back, email);
    }

    fn bound(json: &str) -> ApiResult<EmailDto> {
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("application/json"),
        );
        bind(&body::read_object(&headers, json.as_bytes()).unwrap())
    }

    const VALID: &str = r#""to":"a@example.com","subject":"Hi","message":"Body""#;

    #[test]
    fn backoff_starts_at_a_minute_and_caps_at_an_hour() {
        assert_eq!(backoff(0), chrono::Duration::minutes(1));
        assert_eq!(backoff(-5), chrono::Duration::minutes(1));
        assert_eq!(backoff(2), chrono::Duration::minutes(2));
        assert_eq!(backoff(6), chrono::Duration::minutes(32));
        assert_eq!(backoff(i32::MAX), chrono::Duration::hours(1));
    }

    #[test]
    fn truncation_counts_utf16_units() {
        assert_eq!(truncate(""), "");
        assert_eq!(truncate(&"x".repeat(1000)), "x".repeat(1000));
        let emoji = "\u{1F600}".repeat(500);
        assert_eq!(truncate(&emoji), emoji);
        let cut = truncate(&"\u{1F600}".repeat(501));
        assert_eq!(cut.encode_utf16().count(), 1000);
    }

    #[test]
    fn a_valid_email_binds_with_template_and_properties() {
        let email = bound(&format!(
            r#"{{{VALID},"template":"PAYMENT_RECEIVED","properties":{{"b":"2","a":null,"b":"3"}},"extra":1}}"#
        ))
        .unwrap();
        assert_eq!(email.to.as_deref(), Some("a@example.com"));
        assert_eq!(email.template.as_deref(), Some("PAYMENT_RECEIVED"));
        // A repeated key keeps its first position and takes its last value.
        assert_eq!(
            email.properties,
            vec![
                ("b".to_owned(), Some("3".to_owned())),
                ("a".to_owned(), None)
            ]
        );
        let by_ordinal = bound(&format!(r#"{{{VALID},"template":0}}"#)).unwrap();
        assert_eq!(by_ordinal.template.as_deref(), Some(TEMPLATES[0]));
        let null = bound(&format!(r#"{{{VALID},"template":null,"properties":null}}"#)).unwrap();
        assert_eq!(null.template, None);
        assert_eq!(null.properties, Vec::new());
    }

    #[test]
    fn unknown_templates_and_bad_property_types_are_refused() {
        let allowed = format!("Must be one of: {}", TEMPLATES.join(", "));
        for template in ["\"generic\"", "99", "-1", "1.0", "true", "\"\""] {
            assert_eq!(
                bound(&format!(r#"{{{VALID},"template":{template}}}"#)).unwrap_err(),
                body::mismatch("template", &allowed),
                "{template}"
            );
        }
        assert_eq!(
            bound(&format!(r#"{{{VALID},"properties":[]}}"#)).unwrap_err(),
            body::mismatch("properties", "Invalid value")
        );
        assert_eq!(
            bound(&format!(r#"{{{VALID},"properties":{{"n":1}}}}"#)).unwrap_err(),
            body::mismatch("properties.n", "Must be a string")
        );
        assert_eq!(
            bound(r#"{"to":5}"#).unwrap_err(),
            body::mismatch("to", "Must be a string")
        );
    }

    #[test]
    fn recipient_subject_and_message_are_validated() {
        let ApiError::Validation(errors) = bound("{}").unwrap_err() else {
            panic!("expected validation errors");
        };
        let fields: Vec<&str> = errors.iter().map(|(field, _)| field.as_str()).collect();
        assert!(fields.contains(&"to"), "{errors:?}");
        assert!(fields.contains(&"subject"), "{errors:?}");
        assert!(fields.contains(&"message"), "{errors:?}");
        let ApiError::Validation(errors) =
            bound(r#"{"to":"not-an-email","subject":"s","message":"m"}"#).unwrap_err()
        else {
            panic!("expected validation errors");
        };
        assert_eq!(
            errors,
            vec![("to".to_owned(), "Invalid email format".to_owned())]
        );
    }

    #[test]
    fn stored_payloads_tolerate_missing_and_mistyped_fields() {
        let email =
            EmailDto::from_json(r#"{"to":"x","subject":1,"properties":{"a":"1","b":2}}"#).unwrap();
        assert_eq!(email.to.as_deref(), Some("x"));
        assert_eq!(email.subject, None);
        assert_eq!(
            email.properties,
            vec![
                ("a".to_owned(), Some("1".to_owned())),
                ("b".to_owned(), None)
            ]
        );
        assert_eq!(EmailDto::from_json("[]"), None);
        assert_eq!(EmailDto::from_json("not json"), None);
    }

    #[test]
    fn descriptions_print_like_lombok() {
        let email = EmailDto {
            to: Some("a@b.c".into()),
            subject: None,
            message: Some("m".into()),
            template: Some("GENERIC".into()),
            properties: vec![("k".into(), Some("v".into())), ("n".into(), None)],
        };
        assert_eq!(
            email.describe(),
            "EmailDto(to=a@b.c, subject=null, message=m, template=GENERIC, properties={k=v, n=null})"
        );
        assert_eq!(
            email.to_json(),
            r#"{"to":"a@b.c","subject":null,"message":"m","template":"GENERIC","properties":{"k":"v","n":null}}"#
        );
    }
}
