//! Webhook deliveries (`WebhookDeliveryLog`, `WebhookDispatcher`, `WebhookHttpSender`,
//! `WebhookPayloads`, `WebhookSigner`, `WebhookRetryJob`, `WebhookEventListener` and the inbox
//! side of `WebhookInboxService`).
//!
//! A delivery row is written first (`PENDING`, with the request id and traceparent of the
//! request that queued it), then claimed for one attempt with a lease, sent with no transaction
//! open, and its outcome recorded: retries back off from `webhooks.initial-backoff` doubling up to
//! `webhooks.max-attempts`; `webhooks.auto-disable-after` consecutive failures disable the
//! subscription. Targets the SSRF guard refuses and missing inboxes end the delivery at once.
//! Each attempt connects to the addresses the guard vetted, sends `X-Webhook-Signature:
//! t=<epochSeconds>,v1=<hex>` (HMAC-SHA256 with the whole secret over `t + "." + body`) and
//! never follows redirects.

use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use hmac::{Hmac, Mac};
use serde::Serialize;
use serde_json::{Map, Value};
use sha2::Sha256;
use sqlx::{PgConnection, Row};
use uuid::Uuid;

use crate::AppState;
use crate::catalog::PageDto;
use crate::correlation;
use crate::domain::{DomainError, DomainResult};
use crate::events::Event;

use super::{PING, Subscription, inbox_token, instant, optional_instant, policy};

const USER_AGENT: &str = "AwesomeTesting-Webhooks/1.0";
const MAX_ERROR: usize = 1000;
const MAX_SNIPPET: usize = 500;
const MAX_BODY_BYTES: usize = 4 * 1024;
const MAX_INBOX_BODY_BYTES: usize = 16 * 1024;
const WEBHOOK_SPAN: &str = "deliver webhook";

/// A `webhook_deliveries` row.
#[derive(Debug, Clone)]
pub(crate) struct Delivery {
    pub id: Uuid,
    pub subscription_id: i64,
    pub event_id: Uuid,
    pub event_type: String,
    pub payload: String,
    pub status: String,
    pub attempts: i32,
    pub next_attempt_at: Option<DateTime<Utc>>,
    pub last_status_code: Option<i32>,
    pub last_error: Option<String>,
    pub response_snippet: Option<String>,
    pub duration_ms: Option<i64>,
    pub created_at: DateTime<Utc>,
    pub delivered_at: Option<DateTime<Utc>>,
    pub request_id: Option<String>,
    pub traceparent: Option<String>,
}

const COLUMNS: &str = "id, subscription_id, event_id, event_type, payload, status, attempts, \
     next_attempt_at, last_status_code, last_error, response_snippet, duration_ms, created_at, \
     delivered_at, request_id, traceparent";

impl Delivery {
    fn from_row(row: &sqlx::postgres::PgRow) -> Result<Self, sqlx::Error> {
        Ok(Delivery {
            id: row.try_get("id")?,
            subscription_id: row.try_get("subscription_id")?,
            event_id: row.try_get("event_id")?,
            event_type: row.try_get("event_type")?,
            payload: row.try_get("payload")?,
            status: row.try_get("status")?,
            attempts: row.try_get("attempts")?,
            next_attempt_at: row.try_get("next_attempt_at")?,
            last_status_code: row.try_get("last_status_code")?,
            last_error: row.try_get("last_error")?,
            response_snippet: row.try_get("response_snippet")?,
            duration_ms: row.try_get("duration_ms")?,
            created_at: row.try_get("created_at")?,
            delivered_at: row.try_get("delivered_at")?,
            request_id: row.try_get("request_id")?,
            traceparent: row.try_get("traceparent")?,
        })
    }
}

/// `WebhookDeliveryDto`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DeliveryDto {
    id: Uuid,
    subscription_id: i64,
    event_id: Uuid,
    event_type: String,
    status: String,
    attempts: i32,
    #[serde(serialize_with = "optional_instant")]
    next_attempt_at: Option<DateTime<Utc>>,
    last_status_code: Option<i32>,
    last_error: Option<String>,
    response_snippet: Option<String>,
    duration_ms: Option<i64>,
    payload: String,
    #[serde(serialize_with = "instant")]
    created_at: DateTime<Utc>,
    #[serde(serialize_with = "optional_instant")]
    delivered_at: Option<DateTime<Utc>>,
}

impl DeliveryDto {
    #[must_use]
    pub(crate) fn from(delivery: &Delivery) -> Self {
        DeliveryDto {
            id: delivery.id,
            subscription_id: delivery.subscription_id,
            event_id: delivery.event_id,
            event_type: delivery.event_type.clone(),
            status: delivery.status.clone(),
            attempts: delivery.attempts,
            next_attempt_at: delivery.next_attempt_at,
            last_status_code: delivery.last_status_code,
            last_error: delivery.last_error.clone(),
            response_snippet: delivery.response_snippet.clone(),
            duration_ms: delivery.duration_ms,
            payload: delivery.payload.clone(),
            created_at: delivery.created_at,
            delivered_at: delivery.delivered_at,
        }
    }
}

fn now() -> DateTime<Utc> {
    super::now()
}

/// `WebhookPayloads.body`: `{"id","type","createdAt","data"}`, `data` keys sorted.
fn payload_body(
    id: Uuid,
    kind: &str,
    created_at: DateTime<Utc>,
    data: &Map<String, Value>,
) -> String {
    let sorted: std::collections::BTreeMap<&str, &Value> =
        data.iter().map(|(k, v)| (k.as_str(), v)).collect();
    let mut body = Map::new();
    body.insert("id".into(), Value::String(id.to_string()));
    body.insert("type".into(), Value::String(kind.to_owned()));
    body.insert(
        "createdAt".into(),
        Value::String(crate::json::format_instant(crate::events::truncate_millis(
            created_at,
        ))),
    );
    body.insert(
        "data".into(),
        serde_json::to_value(sorted).unwrap_or(Value::Null),
    );
    crate::json::to_string(&Value::Object(body))
}

async fn save(
    conn: &mut PgConnection,
    subscription_id: i64,
    event_id: Uuid,
    kind: &str,
    payload: &str,
) -> DomainResult<Delivery> {
    let at = now();
    let ids = correlation::current_ids();
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "INSERT INTO webhook_deliveries (id, subscription_id, event_id, event_type, payload, \
         status, attempts, next_attempt_at, created_at, request_id, traceparent) \
         VALUES ($1, $2, $3, $4, $5, 'PENDING', 0, $6, $6, $7, $8) RETURNING {COLUMNS}"
    )))
    .bind(Uuid::new_v4())
    .bind(subscription_id)
    .bind(event_id)
    .bind(kind)
    .bind(payload)
    .bind(at)
    .bind(ids.as_ref().map(|ids| ids.request_id.clone()))
    .bind(correlation::current_traceparent())
    .fetch_one(&mut *conn)
    .await?;
    Ok(Delivery::from_row(&row)?)
}

/// `recordEvent`: one delivery per active subscription of the owner that names the type.
async fn record_event(state: &AppState, event: &Event) -> DomainResult<Vec<Uuid>> {
    let Some(username) = &event.username else {
        return Ok(Vec::new());
    };
    let kind = event.kind.wire_name();
    let mut tx = state.pool.begin().await?;
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {} FROM webhook_subscriptions WHERE username = $1 AND active = true ORDER BY id",
        super::SUBSCRIPTION_COLUMNS
    )))
    .bind(username)
    .fetch_all(&mut *tx)
    .await?;
    let mut created = Vec::new();
    let mut payload: Option<String> = None;
    for row in &rows {
        let subscription = Subscription::from_row(row)?;
        if !subscription.event_list().iter().any(|name| name == kind) {
            continue;
        }
        let body = payload
            .get_or_insert_with(|| payload_body(event.id, kind, event.occurred_at, &event.data))
            .clone();
        created.push(
            save(&mut tx, subscription.id, event.id, kind, &body)
                .await?
                .id,
        );
    }
    tx.commit().await?;
    Ok(created)
}

/// `recordPing`.
pub(crate) async fn record_ping(
    state: &AppState,
    subscription: &Subscription,
) -> DomainResult<Delivery> {
    let event_id = Uuid::new_v4();
    let mut data = Map::new();
    data.insert("subscriptionId".into(), Value::from(subscription.id));
    data.insert(
        "message".into(),
        Value::String("Webhook test from Awesome Testing".into()),
    );
    let payload = payload_body(event_id, PING, Utc::now(), &data);
    let mut conn = state.pool.acquire().await?;
    save(&mut conn, subscription.id, event_id, PING, &payload).await
}

/// `recordRedelivery`: the same event, type and body again.
pub(crate) async fn record_redelivery(
    state: &AppState,
    original: &Delivery,
) -> DomainResult<Delivery> {
    let mut conn = state.pool.acquire().await?;
    save(
        &mut conn,
        original.subscription_id,
        original.event_id,
        &original.event_type,
        &original.payload,
    )
    .await
}

/// `ownedDelivery`: 404 `Webhook delivery not found`.
pub(crate) async fn owned_delivery(
    conn: &mut PgConnection,
    subscription_id: i64,
    delivery_id: Uuid,
) -> DomainResult<Delivery> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM webhook_deliveries WHERE id = $1 AND subscription_id = $2"
    )))
    .bind(delivery_id)
    .bind(subscription_id)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(|| DomainError::NotFound("Webhook delivery not found".into()))?;
    Ok(Delivery::from_row(&row)?)
}

/// A page of a subscription's deliveries, newest first.
pub(crate) async fn page(
    conn: &mut PgConnection,
    subscription_id: i64,
    status: Option<&str>,
    page: i32,
    size: i32,
) -> DomainResult<PageDto<DeliveryDto>> {
    let total: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM webhook_deliveries WHERE subscription_id = $1 \
         AND ($2::text IS NULL OR status = $2)",
    )
    .bind(subscription_id)
    .bind(status)
    .fetch_one(&mut *conn)
    .await?;
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM webhook_deliveries WHERE subscription_id = $1 \
         AND ($2::text IS NULL OR status = $2) ORDER BY created_at DESC, id DESC LIMIT $3 OFFSET $4"
    )))
    .bind(subscription_id)
    .bind(status)
    .bind(i64::from(size))
    .bind(i64::from(page) * i64::from(size))
    .fetch_all(&mut *conn)
    .await?;
    let content = rows
        .iter()
        .map(|row| Delivery::from_row(row).map(|d| DeliveryDto::from(&d)))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(PageDto::new(content, page, size, total))
}

/// What one attempt needs (`WebhookDeliveryLog.Attempt`).
struct Attempt {
    delivery_id: Uuid,
    username: String,
    url: String,
    secret: String,
    event_type: String,
    payload: String,
    request_id: Option<String>,
    traceparent: Option<String>,
}

/// `DeliveryOutcome`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Outcome {
    success: bool,
    status_code: Option<i32>,
    error: Option<String>,
    snippet: Option<String>,
    duration_ms: i64,
    retryable: bool,
}

fn snippet(body: &str) -> Option<String> {
    if body.is_empty() {
        return None;
    }
    Some(truncate_utf16(body, MAX_SNIPPET))
}

/// The first `max` UTF-16 units of `text` (`String.substring`).
fn truncate_utf16(text: &str, max: usize) -> String {
    let mut units = 0;
    let mut end = text.len();
    for (index, c) in text.char_indices() {
        if units + c.len_utf16() > max {
            end = index;
            break;
        }
        units += c.len_utf16();
    }
    text[..end].to_owned()
}

impl Outcome {
    fn delivered(status: u16, body: &str, duration_ms: i64) -> Self {
        Outcome {
            success: true,
            status_code: Some(i32::from(status)),
            error: None,
            snippet: snippet(body),
            duration_ms,
            retryable: false,
        }
    }

    fn failed(status: Option<u16>, error: String, body: Option<&str>, duration_ms: i64) -> Self {
        Outcome {
            success: false,
            status_code: status.map(i32::from),
            error: Some(error),
            snippet: body.and_then(snippet),
            duration_ms,
            retryable: true,
        }
    }

    fn rejected(error: String, duration_ms: i64) -> Self {
        Outcome {
            success: false,
            status_code: None,
            error: Some(error),
            snippet: None,
            duration_ms,
            retryable: false,
        }
    }
}

/// `claim`: the lease, or nothing when another sender holds it, it is not due, or the
/// subscription is gone or disabled (the delivery then ends FAILED).
async fn claim(state: &AppState, delivery_id: Uuid) -> DomainResult<Option<Attempt>> {
    let config = &state.config.webhooks;
    let at = now();
    let lease = at
        + chrono::Duration::from_std(config.timeout * 2).unwrap_or_default()
        + chrono::Duration::seconds(30);
    let mut tx = state.pool.begin().await?;
    let claimed = sqlx::query(
        "UPDATE webhook_deliveries SET next_attempt_at = $2 WHERE id = $1 AND status = 'PENDING' \
         AND next_attempt_at <= $3",
    )
    .bind(delivery_id)
    .bind(lease)
    .bind(at)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if claimed != 1 {
        return Ok(None);
    }
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM webhook_deliveries WHERE id = $1"
    )))
    .bind(delivery_id)
    .fetch_one(&mut *tx)
    .await?;
    let delivery = Delivery::from_row(&row)?;
    let subscription = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {} FROM webhook_subscriptions WHERE id = $1",
        super::SUBSCRIPTION_COLUMNS
    )))
    .bind(delivery.subscription_id)
    .fetch_optional(&mut *tx)
    .await?
    .as_ref()
    .map(Subscription::from_row)
    .transpose()?;
    let Some(owner) = subscription.filter(|s| s.active) else {
        sqlx::query(
            "UPDATE webhook_deliveries SET status = 'FAILED', next_attempt_at = NULL, \
             last_error = 'Subscription is disabled' WHERE id = $1",
        )
        .bind(delivery_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        return Ok(None);
    };
    tx.commit().await?;
    let secret = state
        .mfa_encryptor
        .decrypt(&owner.secret)
        .map_err(|error| DomainError::Internal(format!("webhook secret: {error:?}")))?;
    Ok(Some(Attempt {
        delivery_id,
        username: owner.username,
        url: owner.url,
        secret,
        event_type: delivery.event_type,
        payload: delivery.payload,
        request_id: delivery.request_id,
        traceparent: delivery.traceparent,
    }))
}

/// `WebhookDeliveryLog.backoff`.
fn backoff(attempts: i32, initial: Duration) -> Duration {
    let shift = u32::try_from((attempts - 1).clamp(0, 20)).unwrap_or(0);
    initial * (1_u32 << shift)
}

/// `record`: the outcome of one attempt.
async fn record(state: &AppState, delivery_id: Uuid, outcome: &Outcome) -> DomainResult<Delivery> {
    let config = &state.config.webhooks;
    let at = now();
    let mut tx = state.pool.begin().await?;
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM webhook_deliveries WHERE id = $1 FOR NO KEY UPDATE"
    )))
    .bind(delivery_id)
    .fetch_one(&mut *tx)
    .await?;
    let mut delivery = Delivery::from_row(&row)?;
    delivery.attempts += 1;
    delivery.last_status_code = outcome.status_code;
    delivery.last_error = outcome
        .error
        .as_deref()
        .map(|e| truncate_utf16(e, MAX_ERROR));
    delivery.response_snippet.clone_from(&outcome.snippet);
    delivery.duration_ms = Some(outcome.duration_ms);
    let subscription = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {} FROM webhook_subscriptions WHERE id = $1 FOR NO KEY UPDATE",
        super::SUBSCRIPTION_COLUMNS
    )))
    .bind(delivery.subscription_id)
    .fetch_optional(&mut *tx)
    .await?
    .as_ref()
    .map(Subscription::from_row)
    .transpose()?;
    if outcome.success {
        "DELIVERED".clone_into(&mut delivery.status);
        delivery.delivered_at = Some(at);
        delivery.next_attempt_at = None;
        if let Some(owner) = &subscription
            && owner.consecutive_failures != 0
        {
            sqlx::query("UPDATE webhook_subscriptions SET consecutive_failures = 0 WHERE id = $1")
                .bind(owner.id)
                .execute(&mut *tx)
                .await?;
        }
    } else {
        let last = !outcome.retryable || delivery.attempts >= config.max_attempts;
        if last { "FAILED" } else { "PENDING" }.clone_into(&mut delivery.status);
        delivery.next_attempt_at = (!last).then(|| {
            at + chrono::Duration::from_std(backoff(delivery.attempts, config.initial_backoff))
                .unwrap_or_default()
        });
        if let Some(owner) = &subscription {
            let failures = owner.consecutive_failures + 1;
            if owner.active && failures >= config.auto_disable_after {
                let reason = format!(
                    "Disabled after {failures} consecutive failed deliveries; last error: {}",
                    outcome.error.as_deref().unwrap_or("null")
                );
                sqlx::query(
                    "UPDATE webhook_subscriptions SET consecutive_failures = $2, active = false, \
                     disabled_reason = $3, updated_at = $4 WHERE id = $1",
                )
                .bind(owner.id)
                .bind(failures)
                .bind(truncate_utf16(&reason, 500))
                .bind(at)
                .execute(&mut *tx)
                .await?;
            } else {
                sqlx::query(
                    "UPDATE webhook_subscriptions SET consecutive_failures = $2 WHERE id = $1",
                )
                .bind(owner.id)
                .bind(failures)
                .execute(&mut *tx)
                .await?;
            }
        }
    }
    sqlx::query(
        "UPDATE webhook_deliveries SET attempts = $2, last_status_code = $3, last_error = $4, \
         response_snippet = $5, duration_ms = $6, status = $7, delivered_at = $8, \
         next_attempt_at = $9 WHERE id = $1",
    )
    .bind(delivery.id)
    .bind(delivery.attempts)
    .bind(delivery.last_status_code)
    .bind(&delivery.last_error)
    .bind(&delivery.response_snippet)
    .bind(delivery.duration_ms)
    .bind(&delivery.status)
    .bind(delivery.delivered_at)
    .bind(delivery.next_attempt_at)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(delivery)
}

/// `WebhookDispatcher.dispatch`: claim, send under the queuing request's ids, record.
pub(crate) async fn dispatch(state: &AppState, delivery_id: Uuid) -> Option<Delivery> {
    let result: DomainResult<Option<Delivery>> = async {
        let Some(attempt) = claim(state, delivery_id).await? else {
            return Ok(None);
        };
        let request_id = attempt.request_id.clone();
        let traceparent = attempt.traceparent.clone();
        correlation::deliver(
            WEBHOOK_SPAN.to_owned(),
            request_id.as_deref(),
            traceparent.as_deref(),
            Vec::new(),
            async {
                let outcome = Box::pin(send(state, &attempt)).await;
                record(state, attempt.delivery_id, &outcome).await.map(Some)
            },
        )
        .await
    }
    .await;
    match result {
        Ok(found) => found,
        Err(error) => {
            tracing::error!("Webhook delivery {delivery_id} failed unexpectedly: {error}");
            None
        }
    }
}

/// `dispatchAll`: in the background when `webhooks.async-dispatch` is on.
async fn dispatch_all(state: &AppState, ids: Vec<Uuid>) {
    for id in ids {
        if state.config.webhooks.async_dispatch {
            let state = state.clone();
            let scope = correlation::current();
            tokio::spawn(async move {
                let work = dispatch(&state, id);
                match scope {
                    Some(scope) => {
                        Box::pin(correlation::run(scope, work)).await;
                    }
                    None => {
                        work.await;
                    }
                }
            });
        } else {
            Box::pin(dispatch(state, id)).await;
        }
    }
}

/// `sendNow`: the attempt's outcome, or the delivery as it is when it could not be claimed.
pub(crate) async fn send_now(state: &AppState, delivery: Delivery) -> DomainResult<DeliveryDto> {
    if let Some(attempted) = Box::pin(dispatch(state, delivery.id)).await {
        return Ok(DeliveryDto::from(&attempted));
    }
    let mut conn = state.pool.acquire().await?;
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM webhook_deliveries WHERE id = $1"
    )))
    .bind(delivery.id)
    .fetch_one(&mut *conn)
    .await?;
    Ok(DeliveryDto::from(&Delivery::from_row(&row)?))
}

/// `WebhookSigner.signatureHeader`.
fn signature_header(secret: &str, epoch_seconds: i64, body: &str) -> String {
    let mut mac =
        <Hmac<Sha256> as hmac::KeyInit>::new_from_slice(secret.as_bytes()).expect("any key length");
    mac.update(format!("{epoch_seconds}.{body}").as_bytes());
    let digest = mac.finalize().into_bytes();
    let hex = digest.iter().fold(String::new(), |mut out, b| {
        use std::fmt::Write;
        let _ = write!(out, "{b:02x}");
        out
    });
    format!("t={epoch_seconds},v1={hex}")
}

fn elapsed(started: Instant) -> i64 {
    i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX)
}

/// The headers of one attempt, in a fixed order.
fn attempt_headers(attempt: &Attempt) -> Vec<(String, String)> {
    let mut headers = vec![
        ("Content-Type".to_owned(), "application/json".to_owned()),
        ("User-Agent".to_owned(), USER_AGENT.to_owned()),
        ("X-Webhook-Id".to_owned(), attempt.delivery_id.to_string()),
        ("X-Webhook-Event".to_owned(), attempt.event_type.clone()),
        (
            "X-Webhook-Signature".to_owned(),
            signature_header(&attempt.secret, Utc::now().timestamp(), &attempt.payload),
        ),
    ];
    if let Some(ids) = correlation::current_ids() {
        headers.push(("X-Request-Id".to_owned(), ids.request_id.clone()));
        headers.push(("traceparent".to_owned(), ids.child_traceparent()));
    }
    headers
}

/// `WebhookDispatcher.send`: an inbox, or an HTTP POST to the vetted addresses.
async fn send(state: &AppState, attempt: &Attempt) -> Outcome {
    let started = Instant::now();
    let headers = attempt_headers(attempt);
    if let Some(token) = inbox_token(&attempt.url) {
        return match receive(state, token, &attempt.username, &headers, &attempt.payload).await {
            Ok(true) => Outcome::delivered(200, "{\"received\":true}", elapsed(started)),
            Ok(false) => Outcome::rejected("Webhook inbox not found".into(), elapsed(started)),
            Err(error) => Outcome::failed(
                None,
                format!("Request failed: {error}"),
                None,
                elapsed(started),
            ),
        };
    }
    let config = &state.config.webhooks;
    let target = match policy::check(config, &attempt.url).await {
        Ok(target) => target,
        Err(reason) => return Outcome::rejected(format!("Blocked: {reason}"), elapsed(started)),
    };
    match post(&target, &headers, &attempt.payload, config.timeout).await {
        Ok((status, body)) => {
            let duration = elapsed(started);
            if (200..300).contains(&status) {
                Outcome::delivered(status, &body, duration)
            } else {
                let error = if (300..400).contains(&status) {
                    format!("HTTP {status} (redirects are not followed)")
                } else {
                    format!("HTTP {status}")
                };
                Outcome::failed(Some(status), error, Some(&body), duration)
            }
        }
        Err(PostError::Timeout) => Outcome::failed(
            None,
            format!("Timed out after {} ms", config.timeout.as_millis()),
            None,
            elapsed(started),
        ),
        Err(PostError::Failed(message)) => Outcome::failed(
            None,
            format!("Request failed: {message}"),
            None,
            elapsed(started),
        ),
    }
}

enum PostError {
    Timeout,
    Failed(String),
}

/// `WebhookHttpSender.post`: pinned to the vetted addresses, no redirects, one deadline, at
/// most 4 KB of the body read.
async fn post(
    target: &policy::Target,
    headers: &[(String, String)],
    body: &str,
    timeout: Duration,
) -> Result<(u16, String), PostError> {
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .resolve_to_addrs(&target.host, &target.addresses)
        .timeout(timeout)
        .http1_only()
        .no_proxy()
        .build()
        .map_err(|error| PostError::Failed(error.to_string()))?;
    let deadline = tokio::time::Instant::now() + timeout;
    let mut request = client.post(target.url.clone()).body(body.to_owned());
    for (name, value) in headers {
        request = request.header(name.as_str(), value.as_str());
    }
    let classify = |error: reqwest::Error| {
        if error.is_timeout() {
            PostError::Timeout
        } else {
            let mut message = error.to_string();
            let mut source = std::error::Error::source(&error);
            while let Some(cause) = source {
                message = cause.to_string();
                source = cause.source();
            }
            PostError::Failed(message)
        }
    };
    let mut response = request.send().await.map_err(classify)?;
    let status = response.status().as_u16();
    let mut collected: Vec<u8> = Vec::new();
    while collected.len() < MAX_BODY_BYTES {
        let next = tokio::time::timeout_at(deadline, response.chunk()).await;
        match next {
            Ok(Ok(Some(chunk))) => collected.extend_from_slice(&chunk),
            _ => break,
        }
    }
    collected.truncate(MAX_BODY_BYTES);
    Ok((status, String::from_utf8_lossy(&collected).into_owned()))
}

/// `WebhookInboxService.limit`: at most 16 KB, never ending in a split character.
fn limit_body(body: &str) -> &str {
    if body.len() <= MAX_INBOX_BODY_BYTES {
        return body;
    }
    let mut end = MAX_INBOX_BODY_BYTES;
    while !body.is_char_boundary(end) {
        end -= 1;
    }
    &body[..end]
}

/// `WebhookInboxService.receive`: stores the request when the inbox belongs to the owner,
/// keeping the newest `webhooks.inbox-request-limit` requests.
async fn receive(
    state: &AppState,
    token: &str,
    owner: &str,
    headers: &[(String, String)],
    body: &str,
) -> DomainResult<bool> {
    let mut tx = state.pool.begin().await?;
    let inbox: Option<i64> =
        sqlx::query_scalar("SELECT id FROM webhook_inboxes WHERE token = $1 AND username = $2")
            .bind(token)
            .bind(owner)
            .fetch_optional(&mut *tx)
            .await?;
    let Some(inbox) = inbox else {
        return Ok(false);
    };
    let mut stored = Map::new();
    for (name, value) in headers {
        stored.insert(name.clone(), Value::String(value.clone()));
    }
    sqlx::query(
        "INSERT INTO webhook_inbox_requests (inbox_id, received_at, headers, body) \
         VALUES ($1, $2, $3, $4)",
    )
    .bind(inbox)
    .bind(now())
    .bind(crate::json::to_string(&Value::Object(stored)))
    .bind(limit_body(body))
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "DELETE FROM webhook_inbox_requests WHERE inbox_id = $1 AND id NOT IN \
         (SELECT id FROM webhook_inbox_requests WHERE inbox_id = $1 ORDER BY id DESC LIMIT $2)",
    )
    .bind(inbox)
    .bind(i64::from(state.config.webhooks.inbox_request_limit))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(true)
}

/// `WebhookEventListener.onCommerceEvent` (after commit): the owner's deliveries, written in
/// their own transaction, then dispatched. Errors never reach the business request.
pub(crate) async fn on_commerce_event(state: &AppState, event: &Event) {
    if !state.config.webhooks.enabled || !event.kind.offered_to_webhooks() {
        return;
    }
    match record_event(state, event).await {
        Ok(ids) => Box::pin(dispatch_all(state, ids)).await,
        Err(error) => tracing::error!(
            "Could not record webhook deliveries for event {} ({}): {error}",
            event.id,
            event.kind.wire_name()
        ),
    }
}

/// `WebhookRetryJob`: due deliveries every `webhooks.retry.interval`.
pub(crate) fn start_retry_job(state: &AppState) {
    let config = &state.config.webhooks;
    if !config.enabled || !config.retry_enabled {
        return;
    }
    let (initial, interval) = (config.retry_initial_delay, config.retry_interval);
    let batch = i64::from(config.retry_batch_size);
    let state = state.clone();
    tokio::spawn(async move {
        tokio::time::sleep(initial).await;
        loop {
            let due: Result<Vec<Uuid>, sqlx::Error> = sqlx::query_scalar(
                "SELECT id FROM webhook_deliveries WHERE status = 'PENDING' AND next_attempt_at <= $1 \
                 ORDER BY next_attempt_at, created_at LIMIT $2",
            )
            .bind(Utc::now())
            .bind(batch)
            .fetch_all(&state.pool)
            .await;
            match due {
                Ok(ids) => {
                    if !ids.is_empty() {
                        tracing::info!("Retrying {} webhook deliveries", ids.len());
                    }
                    for id in ids {
                        Box::pin(dispatch(&state, id)).await;
                    }
                }
                Err(error) => tracing::warn!("Webhook retry run failed: {error}"),
            }
            tokio::time::sleep(interval).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signatures_backoff_and_bodies() {
        let header = signature_header("whsec_x", 1_700_000_000, "{}");
        assert!(header.starts_with("t=1700000000,v1="));
        assert_eq!(header.len(), "t=1700000000,v1=".len() + 64);
        assert_eq!(backoff(1, Duration::from_secs(60)), Duration::from_secs(60));
        assert_eq!(
            backoff(3, Duration::from_secs(60)),
            Duration::from_secs(240)
        );
        let mut data = Map::new();
        data.insert("status".into(), Value::String("PAID".into()));
        data.insert("orderId".into(), Value::from(1));
        let body = payload_body(
            Uuid::nil(),
            "order.paid",
            "2026-11-10T20:40:33.120456Z".parse().unwrap(),
            &data,
        );
        assert_eq!(
            body,
            r#"{"id":"00000000-0000-0000-0000-000000000000","type":"order.paid","createdAt":"2026-11-10T20:40:33.120Z","data":{"orderId":1,"status":"PAID"}}"#
        );
        assert_eq!(truncate_utf16("abcdef", 3), "abc");
        assert_eq!(limit_body("x"), "x");
    }

    #[test]
    fn signatures_are_hmac_sha256_of_time_and_body() {
        assert_eq!(
            signature_header("whsec_test", 1_700_000_000, r#"{"a":1}"#),
            "t=1700000000,v1=38877139021993b830af32feea6e18a8da83eb2f6e49ee50bd9e4cf4ca4d3789"
        );
        // Another time, body or secret changes the digest.
        let base = signature_header("s", 1, "b");
        assert_ne!(signature_header("s", 2, "b")[4..], base[4..]);
        assert_ne!(signature_header("s", 1, "c"), base);
        assert_ne!(signature_header("t", 1, "b"), base);
        assert!(signature_header("", 0, "").starts_with("t=0,v1="));
    }

    #[test]
    fn backoff_doubles_from_the_initial_delay_and_stops_doubling_after_twenty() {
        let initial = Duration::from_secs(30);
        assert_eq!(backoff(0, initial), initial);
        assert_eq!(backoff(-3, initial), initial);
        assert_eq!(backoff(2, initial), Duration::from_mins(1));
        assert_eq!(backoff(21, initial), initial * (1 << 20));
        assert_eq!(backoff(i32::MAX, initial), initial * (1 << 20));
    }

    #[test]
    fn snippets_keep_500_utf16_units() {
        assert_eq!(snippet(""), None);
        assert_eq!(snippet("ok").as_deref(), Some("ok"));
        assert_eq!(snippet(&"a".repeat(600)).unwrap().len(), 500);
        // A surrogate pair that would straddle the limit is left out whole.
        let text = format!("{}\u{1F600}", "a".repeat(499));
        assert_eq!(snippet(&text).unwrap(), "a".repeat(499));
        assert_eq!(truncate_utf16("é€", 1), "é");
        assert_eq!(truncate_utf16("abc", 0), "");
        assert_eq!(truncate_utf16("abc", 10), "abc");
    }

    #[test]
    fn outcomes_say_whether_to_retry() {
        let delivered = Outcome::delivered(204, "", 12);
        assert!(delivered.success);
        assert!(!delivered.retryable);
        assert_eq!(delivered.status_code, Some(204));
        assert_eq!(delivered.snippet, None);
        let failed = Outcome::failed(Some(503), "HTTP 503".into(), Some("busy"), 5);
        assert!(!failed.success);
        assert!(failed.retryable);
        assert_eq!(failed.snippet.as_deref(), Some("busy"));
        let timeout = Outcome::failed(None, "timeout".into(), None, 5);
        assert_eq!(timeout.status_code, None);
        let rejected = Outcome::rejected("blocked address".into(), 0);
        assert!(!rejected.retryable);
        assert_eq!(rejected.error.as_deref(), Some("blocked address"));
    }

    #[test]
    fn inbox_bodies_are_cut_at_16_kib_on_a_character_boundary() {
        let exact = "x".repeat(MAX_INBOX_BODY_BYTES);
        assert_eq!(limit_body(&exact).len(), MAX_INBOX_BODY_BYTES);
        let long = "x".repeat(MAX_INBOX_BODY_BYTES + 10);
        assert_eq!(limit_body(&long).len(), MAX_INBOX_BODY_BYTES);
        // A two-byte character across the limit is dropped whole.
        let split = format!("{}é", "x".repeat(MAX_INBOX_BODY_BYTES - 1));
        assert_eq!(limit_body(&split).len(), MAX_INBOX_BODY_BYTES - 1);
    }

    #[test]
    fn payload_data_keys_are_sorted_and_nested_values_kept() {
        let mut data = Map::new();
        data.insert(
            "z".into(),
            serde_json::from_str(r#"{"b":1,"a":[1.50]}"#).unwrap(),
        );
        data.insert("a".into(), Value::Null);
        let body = payload_body(
            Uuid::nil(),
            "webhook.test",
            "2026-11-10T20:40:33Z".parse().unwrap(),
            &data,
        );
        assert!(
            body.ends_with(
                r#""createdAt":"2026-11-10T20:40:33Z","data":{"a":null,"z":{"b":1,"a":[1.50]}}}"#
            ),
            "{body}"
        );
    }
}
