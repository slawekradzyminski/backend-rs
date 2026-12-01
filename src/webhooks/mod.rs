//! Webhooks (`WebhookController`, `AdminWebhookController`, `WebhookInboxController`,
//! `WebhookService`, `WebhookInboxService`, `WebhookExportService`): signed HTTP callbacks of a
//! user's commerce events, with a delivery log, retries and built-in inboxes.
//!
//! * [`policy`]: the SSRF guard of targets.
//! * [`delivery`]: recording, claiming, sending and the outcome of deliveries, the retry job,
//!   and the after-commit fan-out of committed events ([`on_commerce_event`]).
//!
//! Secrets are `whsec_` plus 32 random bytes (base64url), stored encrypted with the MFA key.

pub(crate) mod delivery;
pub(crate) mod policy;

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use chrono::{DateTime, Utc};
use rand::Rng as _;
use serde::Serialize;
use serde_json::Value;
use sqlx::{PgConnection, Row};
use uuid::Uuid;

use crate::AppState;
use crate::body;
use crate::catalog::PageDto;
use crate::domain::{DomainError, DomainResult};
use crate::error::{ApiError, ApiResult};
use crate::events::Kind;
use crate::json::format_instant;
use crate::params::{self, Query};
use crate::routing::{Access, Routes};
use crate::security::Principal;
use crate::users::{caller, json, json_status};
use crate::validation::Violations;

pub(crate) use delivery::on_commerce_event;

const BASE: &str = "/api/v1/webhooks";
const INBOXES: &str = "/api/v1/webhook-inboxes";
pub(crate) const PING: &str = "webhook.ping";
pub(crate) const INBOX_PREFIX: &str = "inbox://";
const MAX_PAGE_SIZE: i64 = 100;
const DELIVERY_DISABLED: &str = "Webhook delivery is disabled on this backend";
const TEST_ENDPOINT: &str = "/api/v1/webhooks/test";
const REDELIVER_ENDPOINT: &str = "/api/v1/webhooks/redeliver";
const STATUSES: [&str; 3] = ["PENDING", "DELIVERED", "FAILED"];

pub(crate) fn routes(routes: &mut Routes) {
    use Access::{Admin, Authenticated, ServiceToken};
    let item = format!("{BASE}/{{id}}");
    routes
        .route(
            Method::GET,
            &format!("{BASE}/event-types"),
            Authenticated,
            event_types,
        )
        .route(Method::GET, BASE, Authenticated, list)
        .route(Method::POST, BASE, Authenticated, create)
        .route(Method::GET, &item, Authenticated, get)
        .route(Method::PUT, &item, Authenticated, update)
        .route(Method::DELETE, &item, Authenticated, delete)
        .route(
            Method::POST,
            &format!("{item}/rotate-secret"),
            Authenticated,
            rotate_secret,
        )
        .route(Method::POST, &format!("{item}/test"), Authenticated, test)
        .route(
            Method::GET,
            &format!("{item}/deliveries"),
            Authenticated,
            deliveries,
        )
        .route(
            Method::GET,
            &format!("{item}/deliveries/{{deliveryId}}"),
            Authenticated,
            get_delivery,
        )
        .route(
            Method::POST,
            &format!("{item}/deliveries/{{deliveryId}}/redeliver"),
            Authenticated,
            redeliver,
        )
        .route(Method::GET, "/api/v1/admin/webhooks", Admin, admin_list)
        .route(Method::POST, INBOXES, Authenticated, create_inbox)
        .route(Method::GET, INBOXES, Authenticated, list_inboxes)
        .route(
            Method::GET,
            &format!("{INBOXES}/{{token}}/requests"),
            Authenticated,
            inbox_requests,
        )
        .route(
            Method::DELETE,
            &format!("{INBOXES}/{{token}}"),
            Authenticated,
            delete_inbox,
        )
        .route(
            Method::GET,
            "/internal/v1/webhooks/export",
            ServiceToken,
            export,
        );
}

/// `WebhookEventTypes.all`: every commerce event offered to webhooks, then the ping.
fn event_type_list() -> Vec<(&'static str, &'static str)> {
    let mut types: Vec<(&'static str, &'static str)> = Kind::ALL
        .into_iter()
        .filter(|kind| kind.offered_to_webhooks())
        .map(|kind| {
            let description = match kind {
                Kind::OrderCreated => "An order was placed",
                Kind::OrderPaid => "An order was paid",
                Kind::OrderCancelled => "An order was cancelled",
                Kind::OrderShipped => "An order was shipped",
                Kind::OrderDelivered => "An order was delivered",
                Kind::RefundBooked => "A refund was booked for an order",
                Kind::PaymentFailed => "A payment attempt failed",
                _ => "A pending order's stock reservation expired and the order was cancelled",
            };
            (kind.wire_name(), description)
        })
        .collect();
    types.push((PING, "Sent by POST /api/v1/webhooks/{id}/test"));
    types
}

#[derive(Debug, Serialize)]
struct EventTypeDto {
    name: &'static str,
    description: &'static str,
}

async fn event_types(headers: HeaderMap) -> ApiResult<Response> {
    let types: Vec<EventTypeDto> = event_type_list()
        .into_iter()
        .map(|(name, description)| EventTypeDto { name, description })
        .collect();
    json(&headers, &types)
}

/// `WebhookEventTypes.normalize`: trimmed, known, without repeats.
fn normalize_events(requested: &[Option<String>]) -> DomainResult<Vec<String>> {
    let known: Vec<&str> = event_type_list()
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    let mut result: Vec<String> = Vec::new();
    for name in requested {
        let trimmed = crate::validation::java_trim(name.as_deref().unwrap_or(""));
        if !known.contains(&trimmed) {
            return Err(DomainError::Invalid(format!(
                "Unknown event type '{trimmed}'. Allowed: {}",
                known.join(", ")
            )));
        }
        if !result.iter().any(|known| known == trimmed) {
            result.push(trimmed.to_owned());
        }
    }
    Ok(result)
}

/// A `webhook_subscriptions` row.
#[derive(Debug, Clone)]
pub(crate) struct Subscription {
    pub id: i64,
    pub username: String,
    pub url: String,
    pub description: Option<String>,
    pub events: String,
    pub secret: String,
    pub active: bool,
    pub consecutive_failures: i32,
    pub disabled_reason: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

pub(crate) const SUBSCRIPTION_COLUMNS: &str = "id, username, url, description, events, secret, \
     active, consecutive_failures, disabled_reason, created_at, updated_at";

impl Subscription {
    pub(crate) fn from_row(row: &sqlx::postgres::PgRow) -> Result<Self, sqlx::Error> {
        Ok(Subscription {
            id: row.try_get("id")?,
            username: row.try_get("username")?,
            url: row.try_get("url")?,
            description: row.try_get("description")?,
            events: row.try_get("events")?,
            secret: row.try_get("secret")?,
            active: row.try_get("active")?,
            consecutive_failures: row.try_get("consecutive_failures")?,
            disabled_reason: row.try_get("disabled_reason")?,
            created_at: row.try_get("created_at")?,
            updated_at: row.try_get("updated_at")?,
        })
    }

    /// `eventList`.
    #[must_use]
    pub(crate) fn event_list(&self) -> Vec<String> {
        self.events
            .split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .collect()
    }
}

fn instant<S: serde::Serializer>(value: &DateTime<Utc>, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&format_instant(*value))
}

#[expect(
    clippy::ref_option,
    reason = "serde's serialize_with passes &Option<T>"
)]
fn optional_instant<S: serde::Serializer>(
    value: &Option<DateTime<Utc>>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match value {
        Some(value) => serializer.serialize_str(&format_instant(*value)),
        None => serializer.serialize_none(),
    }
}

/// `WebhookSubscriptionDto`; the secret only right after create and rotate.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SubscriptionDto {
    id: i64,
    username: String,
    url: String,
    description: Option<String>,
    events: Vec<String>,
    active: bool,
    consecutive_failures: i32,
    disabled_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    secret: Option<String>,
    #[serde(serialize_with = "instant")]
    created_at: DateTime<Utc>,
    #[serde(serialize_with = "instant")]
    updated_at: DateTime<Utc>,
}

impl SubscriptionDto {
    fn from(subscription: &Subscription, secret: Option<String>) -> Self {
        SubscriptionDto {
            id: subscription.id,
            username: subscription.username.clone(),
            url: subscription.url.clone(),
            description: subscription.description.clone(),
            events: subscription.event_list(),
            active: subscription.active,
            consecutive_failures: subscription.consecutive_failures,
            disabled_reason: subscription.disabled_reason.clone(),
            secret,
            created_at: subscription.created_at,
            updated_at: subscription.updated_at,
        }
    }
}

/// `WebhookSecrets.randomToken`: base64url without padding.
fn random_token(bytes: usize) -> String {
    let mut buffer = vec![0_u8; bytes];
    rand::rng().fill_bytes(&mut buffer);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(buffer)
}

/// `WebhookSecrets.generate`.
fn new_secret() -> String {
    format!("whsec_{}", random_token(32))
}

/// Microsecond precision, as the database stores it.
fn now() -> DateTime<Utc> {
    let now = Utc::now();
    now - chrono::Duration::nanoseconds(i64::from(now.timestamp_subsec_nanos() % 1000))
}

/// `WebhookCreateDto` / `WebhookUpdateDto`, validated.
struct SubscriptionRequest {
    url: String,
    events: Vec<Option<String>>,
    description: Option<String>,
    active: Option<bool>,
}

fn bind_subscription(headers: &HeaderMap, bytes: &[u8]) -> ApiResult<SubscriptionRequest> {
    let object = body::read_object(headers, bytes)?;
    let (mut url, mut events, mut description, mut active) = (None, None, None, None);
    for (key, value) in &object.fields {
        match key.as_str() {
            "url" => url = body::string(value, key)?,
            "events" => {
                events = match value {
                    Value::Null => None,
                    Value::Array(items) => {
                        let mut names = Vec::with_capacity(items.len());
                        for (index, item) in items.iter().enumerate() {
                            names.push(body::string(item, &format!("events[{index}]"))?);
                        }
                        Some(names)
                    }
                    _ => return Err(body::mismatch(key, "Must be an array")),
                };
            }
            "description" => description = body::string(value, key)?,
            "active" => active = body::boolean(value, key)?,
            _ => {}
        }
    }
    let mut v = Violations::new();
    v.field("url", url.as_deref())
        .not_blank("URL is required")
        .size_max(2048, "URL must be at most 2048 characters");
    match &events {
        None => v.add("events", "NotEmpty", "At least one event type is required"),
        Some(list) if list.is_empty() => {
            v.add("events", "NotEmpty", "At least one event type is required");
        }
        Some(list) if list.len() > 20 => {
            v.add("events", "Size", "At most 20 event types are allowed");
        }
        Some(_) => {}
    }
    v.field("description", description.as_deref())
        .size_max(255, "Description must be at most 255 characters");
    v.finish()?;
    Ok(SubscriptionRequest {
        url: url.unwrap_or_default(),
        events: events.unwrap_or_default(),
        description,
        active,
    })
}

/// `vettedUrl`: an inbox of the user, or a URL the SSRF guard accepts.
async fn vetted_url(
    state: &AppState,
    conn: &mut PgConnection,
    username: &str,
    url: &str,
) -> DomainResult<String> {
    let trimmed = crate::validation::java_trim(url).to_owned();
    if let Some(token) = inbox_token(&trimmed) {
        let owned: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM webhook_inboxes WHERE token = $1 AND username = $2)",
        )
        .bind(token)
        .bind(username)
        .fetch_one(&mut *conn)
        .await?;
        if !owned {
            return Err(DomainError::Invalid(
                "Webhook URL rejected: unknown inbox; create one with POST /api/v1/webhook-inboxes"
                    .into(),
            ));
        }
        return Ok(trimmed);
    }
    policy::check(&state.config.webhooks, &trimmed)
        .await
        .map_err(|reason| DomainError::Invalid(format!("Webhook URL rejected: {reason}")))?;
    Ok(trimmed)
}

/// `WebhookInboxService.token`: the token of an `inbox://` URL (prefix case-insensitive).
#[must_use]
pub(crate) fn inbox_token(url: &str) -> Option<&str> {
    let prefix = url.get(..INBOX_PREFIX.len())?;
    prefix
        .eq_ignore_ascii_case(INBOX_PREFIX)
        .then(|| &url[INBOX_PREFIX.len()..])
}

fn subscription_id(uri: &Uri) -> ApiResult<i64> {
    params::long_segment(uri, 4, "id")
}

/// `owned`: 404 for an unknown subscription, 403 for another user's.
async fn owned(conn: &mut PgConnection, username: &str, id: i64) -> DomainResult<Subscription> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {SUBSCRIPTION_COLUMNS} FROM webhook_subscriptions WHERE id = $1"
    )))
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(|| DomainError::NotFound("Webhook subscription not found".into()))?;
    let subscription = Subscription::from_row(&row)?;
    if subscription.username != username {
        return Err(DomainError::Forbidden(
            "You cannot access someone else's webhook subscription".into(),
        ));
    }
    Ok(subscription)
}

async fn active_owned(
    conn: &mut PgConnection,
    username: &str,
    id: i64,
) -> DomainResult<Subscription> {
    let subscription = owned(conn, username, id).await?;
    if !subscription.active {
        return Err(DomainError::Conflict(
            "Webhook subscription is disabled; enable it with PUT first".into(),
        ));
    }
    Ok(subscription)
}

async fn list(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let username = caller(&principal)?.username.clone();
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {SUBSCRIPTION_COLUMNS} FROM webhook_subscriptions WHERE username = $1 ORDER BY id"
    )))
    .bind(&username)
    .fetch_all(&state.pool)
    .await?;
    let list = rows
        .iter()
        .map(|row| Subscription::from_row(row).map(|s| SubscriptionDto::from(&s, None)))
        .collect::<Result<Vec<_>, _>>()?;
    json(&headers, &list)
}

async fn create(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    bytes: Bytes,
) -> ApiResult<Response> {
    let request = bind_subscription(&headers, &bytes)?;
    let username = caller(&principal)?.username.clone();
    let config = &state.config.webhooks;
    let mut tx = state.pool.begin().await?;
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM webhook_subscriptions WHERE username = $1")
            .bind(&username)
            .fetch_one(&mut *tx)
            .await?;
    if count >= i64::from(config.max_subscriptions_per_user) {
        return Err(DomainError::Conflict(format!(
            "You can have at most {} webhook subscriptions",
            config.max_subscriptions_per_user
        ))
        .into());
    }
    let events = normalize_events(&request.events)?;
    let url = vetted_url(&state, &mut tx, &username, &request.url).await?;
    let secret = new_secret();
    let at = now();
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "INSERT INTO webhook_subscriptions (username, url, description, events, secret, active, \
         consecutive_failures, created_at, updated_at) VALUES ($1, $2, $3, $4, $5, true, 0, $6, $6) \
         RETURNING {SUBSCRIPTION_COLUMNS}"
    )))
    .bind(&username)
    .bind(&url)
    .bind(&request.description)
    .bind(events.join(","))
    .bind(state.mfa_encryptor.encrypt(&secret))
    .bind(at)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    let subscription = Subscription::from_row(&row)?;
    json_status(
        &headers,
        StatusCode::CREATED,
        &SubscriptionDto::from(&subscription, Some(secret)),
    )
}

async fn get(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    uri: Uri,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let id = subscription_id(&uri)?;
    let username = caller(&principal)?.username.clone();
    let mut conn = state.pool.acquire().await?;
    let subscription = owned(&mut conn, &username, id).await?;
    json(&headers, &SubscriptionDto::from(&subscription, None))
}

async fn update(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    uri: Uri,
    headers: HeaderMap,
    bytes: Bytes,
) -> ApiResult<Response> {
    let id = subscription_id(&uri)?;
    let request = bind_subscription(&headers, &bytes)?;
    let username = caller(&principal)?.username.clone();
    let mut tx = state.pool.begin().await?;
    let mut subscription = owned(&mut tx, &username, id).await?;
    let events = normalize_events(&request.events)?;
    subscription.url = vetted_url(&state, &mut tx, &username, &request.url).await?;
    subscription.events = events.join(",");
    subscription.description = request.description;
    if request.active == Some(true) && !subscription.active {
        subscription.active = true;
        subscription.consecutive_failures = 0;
        subscription.disabled_reason = None;
    } else if request.active == Some(false) {
        subscription.active = false;
    }
    subscription.updated_at = now();
    sqlx::query(
        "UPDATE webhook_subscriptions SET url = $2, events = $3, description = $4, active = $5, \
         consecutive_failures = $6, disabled_reason = $7, updated_at = $8 WHERE id = $1",
    )
    .bind(subscription.id)
    .bind(&subscription.url)
    .bind(&subscription.events)
    .bind(&subscription.description)
    .bind(subscription.active)
    .bind(subscription.consecutive_failures)
    .bind(&subscription.disabled_reason)
    .bind(subscription.updated_at)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    json(&headers, &SubscriptionDto::from(&subscription, None))
}

async fn delete(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    uri: Uri,
) -> ApiResult<Response> {
    let id = subscription_id(&uri)?;
    let username = caller(&principal)?.username.clone();
    let mut tx = state.pool.begin().await?;
    let subscription = owned(&mut tx, &username, id).await?;
    sqlx::query("DELETE FROM webhook_deliveries WHERE subscription_id = $1")
        .bind(subscription.id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM webhook_subscriptions WHERE id = $1")
        .bind(subscription.id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn rotate_secret(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    uri: Uri,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let id = subscription_id(&uri)?;
    let username = caller(&principal)?.username.clone();
    let mut tx = state.pool.begin().await?;
    let mut subscription = owned(&mut tx, &username, id).await?;
    let secret = new_secret();
    subscription.secret = state.mfa_encryptor.encrypt(&secret);
    subscription.updated_at = now();
    sqlx::query("UPDATE webhook_subscriptions SET secret = $2, updated_at = $3 WHERE id = $1")
        .bind(subscription.id)
        .bind(&subscription.secret)
        .bind(subscription.updated_at)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    json(
        &headers,
        &SubscriptionDto::from(&subscription, Some(secret)),
    )
}

fn check_rate(state: &AppState, endpoint: &str, policy: &str, username: &str) -> DomainResult<()> {
    let key = crate::validation::java_trim(username).to_lowercase();
    state.rate_limiter.check(endpoint, "username", &key, policy)
}

fn require_delivery_enabled(state: &AppState) -> DomainResult<()> {
    if state.config.webhooks.enabled {
        Ok(())
    } else {
        Err(DomainError::Conflict(DELIVERY_DISABLED.into()))
    }
}

/// `POST /api/v1/webhooks/{id}/test`: a `webhook.ping` sent now.
async fn test(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    uri: Uri,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let id = subscription_id(&uri)?;
    let username = caller(&principal)?.username.clone();
    check_rate(&state, TEST_ENDPOINT, "webhook-test-user", &username)?;
    let subscription = {
        let mut conn = state.pool.acquire().await?;
        active_owned(&mut conn, &username, id).await?
    };
    require_delivery_enabled(&state)?;
    let delivery = delivery::record_ping(&state, &subscription).await?;
    let sent = delivery::send_now(&state, delivery).await?;
    json_status(&headers, StatusCode::CREATED, &sent)
}

fn delivery_id(uri: &Uri) -> ApiResult<Uuid> {
    let raw = params::segment(uri, 6);
    body::parse_jackson_uuid(&raw).ok_or_else(|| {
        ApiError::Argument(format!(
            "Invalid deliveryId '{}': must be a valid UUID",
            params::abbreviate(&raw)
        ))
    })
}

async fn redeliver(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    uri: Uri,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let id = subscription_id(&uri)?;
    let delivery_id = delivery_id(&uri)?;
    let username = caller(&principal)?.username.clone();
    check_rate(
        &state,
        REDELIVER_ENDPOINT,
        "webhook-redeliver-user",
        &username,
    )?;
    let original = {
        let mut conn = state.pool.acquire().await?;
        active_owned(&mut conn, &username, id).await?;
        delivery::owned_delivery(&mut conn, id, delivery_id).await?
    };
    require_delivery_enabled(&state)?;
    let copy = delivery::record_redelivery(&state, &original).await?;
    let sent = delivery::send_now(&state, copy).await?;
    json_status(&headers, StatusCode::CREATED, &sent)
}

fn page_of(query: &Query, default_size: i32) -> ApiResult<(i32, i32)> {
    let page = query.int("page", 0)?.max(0);
    let size = i64::from(query.int("size", default_size)?).clamp(1, MAX_PAGE_SIZE);
    Ok((page, i32::try_from(size).unwrap_or(1)))
}

async fn deliveries(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    uri: Uri,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let id = subscription_id(&uri)?;
    let query = Query::of(&uri);
    let status = query.enumeration("status", &STATUSES)?;
    let (page, size) = page_of(&query, 20)?;
    let username = caller(&principal)?.username.clone();
    let mut conn = state.pool.acquire().await?;
    owned(&mut conn, &username, id).await?;
    let page = delivery::page(&mut conn, id, status, page, size).await?;
    json(&headers, &page)
}

async fn get_delivery(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    uri: Uri,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let id = subscription_id(&uri)?;
    let delivery_id = delivery_id(&uri)?;
    let username = caller(&principal)?.username.clone();
    let mut conn = state.pool.acquire().await?;
    owned(&mut conn, &username, id).await?;
    let found = delivery::owned_delivery(&mut conn, id, delivery_id).await?;
    json(&headers, &delivery::DeliveryDto::from(&found))
}

async fn admin_list(
    State(state): State<AppState>,
    uri: Uri,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let query = Query::of(&uri);
    let username = query.string("username");
    let (page, size) = page_of(&query, 20)?;
    let filter = username
        .as_deref()
        .filter(|name| !name.trim().is_empty())
        .map(|name| crate::validation::java_trim(name).to_owned());
    let mut conn = state.pool.acquire().await?;
    let (total, rows) = match &filter {
        None => (
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM webhook_subscriptions")
                .fetch_one(&mut *conn)
                .await?,
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "SELECT {SUBSCRIPTION_COLUMNS} FROM webhook_subscriptions ORDER BY id LIMIT $1 OFFSET $2"
            )))
            .bind(i64::from(size))
            .bind(i64::from(page) * i64::from(size))
            .fetch_all(&mut *conn)
            .await?,
        ),
        Some(name) => (
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM webhook_subscriptions WHERE username = $1",
            )
            .bind(name)
            .fetch_one(&mut *conn)
            .await?,
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "SELECT {SUBSCRIPTION_COLUMNS} FROM webhook_subscriptions WHERE username = $3 \
                 ORDER BY id LIMIT $1 OFFSET $2"
            )))
            .bind(i64::from(size))
            .bind(i64::from(page) * i64::from(size))
            .bind(name)
            .fetch_all(&mut *conn)
            .await?,
        ),
    };
    let content = rows
        .iter()
        .map(|row| Subscription::from_row(row).map(|s| SubscriptionDto::from(&s, None)))
        .collect::<Result<Vec<_>, _>>()?;
    json(&headers, &PageDto::new(content, page, size, total))
}

/// `WebhookInboxDto`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct InboxDto {
    token: String,
    url: String,
    #[serde(serialize_with = "instant")]
    created_at: DateTime<Utc>,
}

impl InboxDto {
    fn new(token: String, created_at: DateTime<Utc>) -> Self {
        InboxDto {
            url: format!("{INBOX_PREFIX}{token}"),
            token,
            created_at,
        }
    }
}

async fn create_inbox(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let username = caller(&principal)?.username.clone();
    let max = state.config.webhooks.max_inboxes_per_user;
    let mut tx = state.pool.begin().await?;
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM webhook_inboxes WHERE username = $1")
        .bind(&username)
        .fetch_one(&mut *tx)
        .await?;
    if count >= i64::from(max) {
        return Err(
            DomainError::Conflict(format!("You can have at most {max} webhook inboxes")).into(),
        );
    }
    let token = random_token(24);
    let at = now();
    sqlx::query("INSERT INTO webhook_inboxes (token, username, created_at) VALUES ($1, $2, $3)")
        .bind(&token)
        .bind(&username)
        .bind(at)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    json_status(&headers, StatusCode::CREATED, &InboxDto::new(token, at))
}

async fn list_inboxes(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let username = caller(&principal)?.username.clone();
    let rows: Vec<(String, DateTime<Utc>)> = sqlx::query_as(
        "SELECT token, created_at FROM webhook_inboxes WHERE username = $1 ORDER BY id",
    )
    .bind(&username)
    .fetch_all(&state.pool)
    .await?;
    let list: Vec<InboxDto> = rows
        .into_iter()
        .map(|(token, at)| InboxDto::new(token, at))
        .collect();
    json(&headers, &list)
}

/// The id of the user's inbox; 404 otherwise.
async fn owned_inbox(conn: &mut PgConnection, username: &str, token: &str) -> DomainResult<i64> {
    sqlx::query_scalar("SELECT id FROM webhook_inboxes WHERE token = $1 AND username = $2")
        .bind(token)
        .bind(username)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or_else(|| DomainError::NotFound("Webhook inbox not found".into()))
}

/// `WebhookInboxRequestDto`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct InboxRequestDto {
    id: i64,
    #[serde(serialize_with = "instant")]
    received_at: DateTime<Utc>,
    headers: serde_json::Map<String, Value>,
    body: String,
}

async fn inbox_requests(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    uri: Uri,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let username = caller(&principal)?.username.clone();
    let token = params::segment(&uri, 4);
    let mut conn = state.pool.acquire().await?;
    let inbox = owned_inbox(&mut conn, &username, &token).await?;
    let rows: Vec<(i64, DateTime<Utc>, String, String)> = sqlx::query_as(
        "SELECT id, received_at, headers, body FROM webhook_inbox_requests WHERE inbox_id = $1 \
         ORDER BY id DESC LIMIT $2",
    )
    .bind(inbox)
    .bind(i64::from(state.config.webhooks.inbox_request_limit))
    .fetch_all(&mut *conn)
    .await?;
    let list: Vec<InboxRequestDto> = rows
        .into_iter()
        .map(|(id, received_at, stored, body)| {
            let headers = match serde_json::from_str::<Value>(&stored) {
                Ok(Value::Object(map)) => map
                    .into_iter()
                    .map(|(k, v)| {
                        let text = v.as_str().map_or_else(|| v.to_string(), str::to_owned);
                        (k, Value::String(text))
                    })
                    .collect(),
                _ => serde_json::Map::new(),
            };
            InboxRequestDto {
                id,
                received_at,
                headers,
                body,
            }
        })
        .collect();
    json(&headers, &list)
}

async fn delete_inbox(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    uri: Uri,
) -> ApiResult<Response> {
    let username = caller(&principal)?.username.clone();
    let token = params::segment(&uri, 4);
    let mut tx = state.pool.begin().await?;
    let inbox = owned_inbox(&mut tx, &username, &token).await?;
    sqlx::query("DELETE FROM webhook_inbox_requests WHERE inbox_id = $1")
        .bind(inbox)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM webhook_inboxes WHERE id = $1")
        .bind(inbox)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// `WebhookExportDto`: subscriptions (secrets decrypted) and inboxes by id.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ExportSubscription {
    id: i64,
    username: String,
    url: String,
    events: Vec<String>,
    secret: Option<String>,
    active: bool,
    description: Option<String>,
    #[serde(serialize_with = "instant")]
    created_at: DateTime<Utc>,
    #[serde(serialize_with = "instant")]
    updated_at: DateTime<Utc>,
    consecutive_failures: i32,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ExportInbox {
    token: String,
    username: String,
    #[serde(serialize_with = "instant")]
    created_at: DateTime<Utc>,
}

#[derive(Debug, Serialize)]
struct Export {
    subscriptions: Vec<ExportSubscription>,
    inboxes: Vec<ExportInbox>,
}

/// `GET /internal/v1/webhooks/export` (notification caller).
async fn export(State(state): State<AppState>, headers: HeaderMap) -> ApiResult<Response> {
    let mut conn = state.pool.acquire().await?;
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {SUBSCRIPTION_COLUMNS} FROM webhook_subscriptions ORDER BY id"
    )))
    .fetch_all(&mut *conn)
    .await?;
    let mut subscriptions = Vec::with_capacity(rows.len());
    for row in &rows {
        let subscription = Subscription::from_row(row)?;
        subscriptions.push(ExportSubscription {
            id: subscription.id,
            events: subscription.event_list(),
            secret: state.mfa_encryptor.decrypt(&subscription.secret).ok(),
            username: subscription.username,
            url: subscription.url,
            active: subscription.active,
            description: subscription.description,
            created_at: subscription.created_at,
            updated_at: subscription.updated_at,
            consecutive_failures: subscription.consecutive_failures,
        });
    }
    let inboxes: Vec<(String, String, DateTime<Utc>)> =
        sqlx::query_as("SELECT token, username, created_at FROM webhook_inboxes ORDER BY id")
            .fetch_all(&mut *conn)
            .await?;
    json(
        &headers,
        &Export {
            subscriptions,
            inboxes: inboxes
                .into_iter()
                .map(|(token, username, created_at)| ExportInbox {
                    token,
                    username,
                    created_at,
                })
                .collect(),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_normalize_like_java() {
        let names = |list: &[&str]| -> Vec<Option<String>> {
            list.iter().map(|s| Some((*s).to_owned())).collect()
        };
        assert_eq!(
            normalize_events(&names(&[" order.paid ", "order.paid", "webhook.ping"])).unwrap(),
            vec!["order.paid".to_owned(), "webhook.ping".to_owned()]
        );
        let error = normalize_events(&names(&["card-refund.requested"])).unwrap_err();
        assert!(error.to_string().starts_with(
            "Unknown event type 'card-refund.requested'. Allowed: order.created, order.paid"
        ));
        assert_eq!(inbox_token("INBOX://abc"), Some("abc"));
        assert_eq!(inbox_token("https://x"), None);
        assert_eq!(random_token(24).len(), 32);
        assert!(new_secret().starts_with("whsec_"));
    }

    fn json_headers() -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("application/json"),
        );
        headers
    }

    fn violations(body: &str) -> Vec<(String, String)> {
        match bind_subscription(&json_headers(), body.as_bytes()) {
            Err(ApiError::Validation(errors)) => errors,
            Err(other) => panic!("{other:?}"),
            Ok(_) => panic!("{body} bound"),
        }
    }

    #[test]
    fn event_types_list_the_offered_events_then_the_ping() {
        let names: Vec<&str> = event_type_list()
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        assert_eq!(names.first(), Some(&"order.created"));
        assert_eq!(names.last(), Some(&PING));
        assert_eq!(names.len(), 9);
        assert!(!names.contains(&"notification.requested"));
        assert!(
            event_type_list()
                .iter()
                .all(|(_, description)| !description.is_empty())
        );
    }

    #[test]
    fn null_or_unknown_event_names_are_refused() {
        let error = normalize_events(&[None]).unwrap_err();
        assert!(
            error.to_string().starts_with("Unknown event type ''."),
            "{error}"
        );
        let error = normalize_events(&[Some("ORDER.PAID".into())]).unwrap_err();
        assert!(
            error
                .to_string()
                .ends_with("order.reservation-expired, webhook.ping"),
            "{error}"
        );
        assert_eq!(normalize_events(&[]).unwrap(), Vec::<String>::new());
    }

    #[test]
    fn subscriptions_bind_and_validate() {
        let bound = bind_subscription(
            &json_headers(),
            br#"{"url":"https://a.io/h","events":["order.paid",null],"description":"d","active":"false"}"#,
        )
        .ok()
        .unwrap();
        assert_eq!(bound.url, "https://a.io/h");
        assert_eq!(bound.events, vec![Some("order.paid".to_owned()), None]);
        assert_eq!(bound.description.as_deref(), Some("d"));
        assert_eq!(bound.active, Some(false));
        assert_eq!(
            violations("{}"),
            vec![
                (
                    "events".to_owned(),
                    "At least one event type is required".to_owned()
                ),
                ("url".to_owned(), "URL is required".to_owned()),
            ]
        );
        assert_eq!(
            violations(r#"{"url":"https://a.io","events":[]}"#),
            vec![(
                "events".to_owned(),
                "At least one event type is required".to_owned()
            )]
        );
        let many = vec!["\"order.paid\""; 21].join(",");
        assert_eq!(
            violations(&format!(r#"{{"url":"https://a.io","events":[{many}]}}"#)),
            vec![(
                "events".to_owned(),
                "At most 20 event types are allowed".to_owned()
            )]
        );
        let long_url = format!("https://a.io/{}", "x".repeat(2040));
        assert_eq!(
            violations(&format!(
                r#"{{"url":"{long_url}","events":["order.paid"]}}"#
            )),
            vec![(
                "url".to_owned(),
                "URL must be at most 2048 characters".to_owned()
            )]
        );
        let description = "d".repeat(256);
        assert_eq!(
            violations(&format!(
                r#"{{"url":"https://a.io","events":["order.paid"],"description":"{description}"}}"#
            )),
            vec![(
                "description".to_owned(),
                "Description must be at most 255 characters".to_owned()
            )]
        );
    }

    #[test]
    fn subscription_fields_must_have_their_json_types() {
        let mismatch = |body: &str| {
            bind_subscription(&json_headers(), body.as_bytes())
                .err()
                .unwrap()
        };
        assert_eq!(
            mismatch(r#"{"events":"order.paid"}"#),
            body::mismatch("events", "Must be an array")
        );
        assert_eq!(
            mismatch(r#"{"events":[1]}"#),
            body::mismatch("events[0]", "Must be a string")
        );
        assert_eq!(
            mismatch(r#"{"active":"maybe"}"#),
            body::mismatch("active", "Must be true or false")
        );
    }

    #[test]
    fn inbox_tokens_need_the_whole_prefix() {
        assert_eq!(inbox_token("inbox://"), Some(""));
        assert_eq!(inbox_token("Inbox://t-1"), Some("t-1"));
        assert_eq!(inbox_token("inbox:/t"), None);
        assert_eq!(inbox_token("inb"), None);
        assert_eq!(inbox_token("ińbox://t"), None);
    }

    #[test]
    fn delivery_ids_and_pages_are_parsed_from_the_request() {
        let id = Uuid::new_v4();
        let uri: Uri = format!("/api/v1/webhooks/7/deliveries/{id}/redeliver")
            .parse()
            .unwrap();
        assert_eq!(subscription_id(&uri).unwrap(), 7);
        assert_eq!(delivery_id(&uri).unwrap(), id);
        let bad: Uri = "/api/v1/webhooks/x/deliveries/nope/redeliver"
            .parse()
            .unwrap();
        assert_eq!(
            delivery_id(&bad).unwrap_err(),
            ApiError::Argument("Invalid deliveryId 'nope': must be a valid UUID".into())
        );
        assert_eq!(
            subscription_id(&bad).unwrap_err(),
            ApiError::Argument("Invalid id 'x': must be a whole number".into())
        );
        let page = |query: &str| {
            page_of(
                &Query::of(&format!("/x?{query}").parse::<Uri>().unwrap()),
                20,
            )
        };
        assert_eq!(page("").unwrap(), (0, 20));
        assert_eq!(page("page=-3&size=0").unwrap(), (0, 1));
        assert_eq!(page("page=2&size=1000").unwrap(), (2, 100));
        assert!(page("size=big").is_err());
    }

    #[test]
    fn timestamps_have_microsecond_precision() {
        assert_eq!(now().timestamp_subsec_nanos() % 1000, 0);
        let secret = new_secret();
        assert_eq!(secret.len(), "whsec_".len() + 43);
        assert!(
            secret["whsec_".len()..]
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        );
        assert_ne!(new_secret(), secret);
    }
}
