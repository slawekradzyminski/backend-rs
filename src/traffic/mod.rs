//! HTTP traffic monitoring (`TrafficLoggingFilter`, `HttpTrafficRecorder`, `TrafficCapturePolicy`,
//! `TrafficLogBuffer`, `TrafficSessionOwners`, `TrafficPublisher`, `TrafficLogService`,
//! `TrafficController`, `TrafficLogRetentionService`, `TrafficHistoryMasker`).
//!
//! Every request a documented handler answered (not the internal API, not the excluded paths,
//! not requests the security filters or the router refused) is captured after its response:
//! method, sanitised path and query, status, duration, headers and bodies with secrets masked
//! ([`sanitizer`]). Records are persisted in batches by a background flush (and before every
//! read), and published to the live feed ([`stomp`]) every 500 ms. A traffic session
//! (`X-Client-Session-Id`, or the `clientSessionId` cookie) is bound to the first user seen on it;
//! users read their own records plus the anonymous records of their own sessions.

pub(crate) mod protocol;
pub(crate) mod sanitizer;
pub(crate) mod stomp;

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{Extension, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use regex::Regex;
use serde::Serialize;
use serde_json::{Map, Value};
use sqlx::{PgPool, Row};

use crate::AppState;
use crate::catalog::PageDto;
use crate::config::TrafficConfig;
use crate::error::{ApiError, ApiResult};
use crate::params::Query;
use crate::routing::{Access, Routes};
use crate::security::Principal;
use crate::users::json;

use sanitizer::Sanitizer;

pub(crate) const SESSION_HEADER: &str = "x-client-session-id";
const SESSION_COOKIE: &str = "clientSessionId";
const STREAMING_PREFIXES: [&str; 2] = ["/api/v1/ollama/generate", "/api/v1/ollama/chat"];
const OWNER_CACHE_TTL: Duration = Duration::from_secs(3600);
const OWNER_CACHE_SIZE: usize = 10_000;

fn session_pattern() -> &'static Regex {
    static PATTERN: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    PATTERN.get_or_init(|| Regex::new(r"^[A-Za-z0-9_-]{16,128}$").expect("a pattern"))
}

/// `TrafficSession.validOrNull`.
#[must_use]
pub(crate) fn valid_session(value: Option<&str>) -> Option<String> {
    let trimmed = crate::validation::java_trim(value?);
    session_pattern()
        .is_match(trimmed)
        .then(|| trimmed.to_owned())
}

/// `TrafficSession.requireValid`.
pub(crate) fn require_session(value: Option<&str>) -> ApiResult<String> {
    valid_session(value)
        .ok_or_else(|| ApiError::Argument("A valid X-Client-Session-Id header is required".into()))
}

/// `TrafficSession.topic`.
#[must_use]
pub(crate) fn topic(session: &str) -> String {
    format!("/topic/traffic/{session}")
}

/// `TrafficEventDto`: what the live feed sends.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TrafficEvent {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protocol_details: Option<Value>,
    pub client_session_id: Option<String>,
    pub method: String,
    pub path: String,
    pub status: u16,
    pub duration_ms: i64,
    #[serde(serialize_with = "instant")]
    pub timestamp: DateTime<Utc>,
    #[serde(skip)]
    pub owner_username: Option<String>,
}

fn instant<S: serde::Serializer>(value: &DateTime<Utc>, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&crate::json::format_instant(*value))
}

/// A `traffic_log` row waiting to be written.
#[derive(Debug, Clone)]
pub(crate) struct Record {
    pub correlation_id: String,
    pub client_session_id: Option<String>,
    pub owner_username: Option<String>,
    pub timestamp: DateTime<Utc>,
    pub duration_ms: i64,
    pub method: String,
    pub path: String,
    pub query_string: Option<String>,
    pub status: i32,
    pub request_content_type: Option<String>,
    pub request_headers: String,
    pub request_body: sanitizer::Body,
    pub response_headers: String,
    pub response_content_type: Option<String>,
    pub response_body: sanitizer::Body,
}

/// What the pipeline hands over for one captured exchange.
pub(crate) struct Exchange {
    pub method: Method,
    pub raw_path: String,
    pub query: Option<String>,
    pub request_headers: HeaderMap,
    pub request_body: Vec<u8>,
    pub status: u16,
    pub response_headers: HeaderMap,
    pub response_body: Option<Vec<u8>>,
    pub duration_ms: i64,
    pub owner: Option<String>,
}

/// Marks a response a documented handler produced, with the authenticated user (`TrafficOwner`).
#[derive(Debug, Clone)]
pub(crate) struct Handled {
    pub owner: Option<String>,
}

/// `TrafficOwner.assign` by a handler: the sign-in is recorded as the verified user's traffic.
#[derive(Debug, Clone)]
pub(crate) struct Owner(pub String);

/// Marks a Spring Boot error page (`sendError`): recorded without body or content type.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SentError;

/// Marks a refusal Spring makes before the body binder reads the body (the content type, a path
/// or query argument that does not convert): without Logbook buffering, no request body is kept.
#[derive(Debug, Clone, Copy)]
pub(crate) struct BodyUnread;

/// Marks the router's own 404/405 answers (no handler ran).
#[derive(Debug, Clone, Copy)]
pub(crate) struct Unmatched;

/// The traffic state of one start.
pub(crate) struct Traffic {
    config: TrafficConfig,
    sanitizer: Sanitizer,
    pending: Mutex<VecDeque<Record>>,
    events: Mutex<VecDeque<TrafficEvent>>,
    owners: Mutex<HashMap<String, (String, std::time::Instant)>>,
    flush_lock: tokio::sync::Mutex<()>,
    pool: PgPool,
    pub(crate) feed: stomp::Hub,
    events_dropped: std::sync::atomic::AtomicU64,
    persistence_dropped: std::sync::atomic::AtomicU64,
    persistence_failed: std::sync::atomic::AtomicU64,
}

/// The traffic buffers' meters (`traffic.events.*`, `traffic.persistence.*`).
pub(crate) struct TrafficMeters {
    pub events_dropped: u64,
    pub events_pending: u64,
    pub persistence_dropped: u64,
    pub persistence_failed: u64,
    pub persistence_pending: u64,
}

impl Traffic {
    #[must_use]
    pub(crate) fn new(config: &TrafficConfig, pool: PgPool) -> Self {
        Traffic {
            sanitizer: Sanitizer {
                obfuscate_emails: config.obfuscate_emails,
                max_body_length: usize::try_from(config.max_body_length).unwrap_or(4000),
            },
            config: config.clone(),
            pending: Mutex::new(VecDeque::new()),
            events: Mutex::new(VecDeque::new()),
            owners: Mutex::new(HashMap::new()),
            flush_lock: tokio::sync::Mutex::new(()),
            pool,
            feed: stomp::Hub::default(),
            events_dropped: std::sync::atomic::AtomicU64::new(0),
            persistence_dropped: std::sync::atomic::AtomicU64::new(0),
            persistence_failed: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// `TrafficCapturePolicy` by path: not internal, not excluded, not GraphQL (its own filter),
    /// not the actuator or the live feed (no documented handler).
    #[must_use]
    pub(crate) fn may_capture(&self, path: &str) -> bool {
        if crate::internal::is_internal_path(path)
            || path == "/api/v1/graphql"
            // springdoc's documents, Swagger UI and GraphiQL are not documented handlers.
            || path.starts_with("/v3/api-docs")
            || path.starts_with("/swagger-ui")
            || path == "/api/v1/graphiql"
            || path.starts_with("/actuator")
            || path.starts_with("/api/v1/ws-traffic")
        {
            return false;
        }
        !self.config.excluded_paths.iter().any(|excluded| {
            path == excluded
                || path.starts_with(&if excluded.ends_with('/') {
                    excluded.clone()
                } else {
                    format!("{excluded}/")
                })
        })
    }

    /// `HttpTrafficRecorder.shouldCaptureResponseBody`.
    #[must_use]
    pub(crate) fn captures_response_body(path: &str, accept: Option<&str>) -> bool {
        if STREAMING_PREFIXES
            .iter()
            .any(|prefix| path.starts_with(prefix))
        {
            return false;
        }
        let Some(accept) = accept.filter(|a| !a.trim().is_empty()) else {
            return true;
        };
        !accept.split(',').any(|item| {
            let candidate = item.trim().split(';').next().unwrap_or("").trim();
            candidate.eq_ignore_ascii_case("text/event-stream")
                || candidate.eq_ignore_ascii_case("application/octet-stream")
                || candidate
                    .get(..6)
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case("image/"))
        })
    }

    /// `HttpTrafficRecorder.capture`: the record queued for persistence and the live feed.
    pub(crate) fn capture(&self, exchange: Exchange) {
        // Spring refuses a wildcard `Content-Type` (`*/*`, `application/*`) while parsing it,
        // before a handler is chosen, so such a request is never recorded.
        if header_text(&exchange.request_headers, "content-type").is_some_and(|value| {
            value
                .split(';')
                .next()
                .is_some_and(|essence| essence.split('/').any(|part| part.trim() == "*"))
        }) {
            return;
        }
        let timestamp = Utc::now();
        let session = client_session(&exchange.request_headers);
        let path = sanitizer::path(&exchange.raw_path);
        let response_content_type = header_text(&exchange.response_headers, "content-type");
        let response_text = if let Some(bytes) = &exchange.response_body {
            String::from_utf8_lossy(bytes).into_owned()
        } else {
            let media = response_content_type
                .as_deref()
                .filter(|t| !t.trim().is_empty())
                .map_or("application/octet-stream", |t| {
                    t.split(';').next().unwrap_or("").trim()
                });
            format!("[omitted for media type {media}]")
        };
        // The request body as cached by `ContentCachingRequestWrapper` (at most max-body-length bytes).
        // Multipart bodies are parsed by Tomcat around the wrapper, which then caches nothing.
        let multipart = header_text(&exchange.request_headers, "content-type")
            .is_some_and(|value| value.trim().to_ascii_lowercase().starts_with("multipart/"));
        let request_bytes: &[u8] = if multipart {
            &[]
        } else {
            &exchange.request_body
        };
        let cached = &request_bytes[..request_bytes.len().min(self.sanitizer.max_body_length)];
        let request_body = self
            .sanitizer
            .body(&exchange.raw_path, &String::from_utf8_lossy(cached));
        let response_body = self.sanitizer.body(&exchange.raw_path, &response_text);
        let event = TrafficEvent {
            protocol_details: None,
            client_session_id: session.clone(),
            method: exchange.method.to_string(),
            path: path.clone(),
            status: exchange.status,
            duration_ms: exchange.duration_ms,
            timestamp,
            owner_username: exchange.owner.clone(),
        };
        self.push_event(event);
        let record = Record {
            correlation_id: uuid::Uuid::new_v4().to_string(),
            client_session_id: session,
            owner_username: exchange.owner,
            timestamp,
            duration_ms: exchange.duration_ms,
            method: exchange.method.to_string(),
            path,
            query_string: self
                .sanitizer
                .query(&exchange.raw_path, exchange.query.as_deref()),
            status: i32::from(exchange.status),
            request_content_type: header_text(&exchange.request_headers, "content-type"),
            request_headers: self.serialize_headers(&exchange.request_headers, false),
            request_body,
            response_headers: self.serialize_headers(&exchange.response_headers, true),
            response_content_type,
            response_body,
        };
        self.enqueue(record);
    }

    /// Queues a live event (dropped when the queue is full).
    fn push_event(&self, event: TrafficEvent) {
        let mut events = self
            .events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if events.len() < usize::try_from(self.config.event_queue_capacity).unwrap_or(1000) {
            events.push_back(event);
        } else {
            self.events_dropped
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// The current values of the buffers' meters.
    pub(crate) fn meters(&self) -> TrafficMeters {
        let length = |queue: usize| u64::try_from(queue).unwrap_or(u64::MAX);
        TrafficMeters {
            events_dropped: self
                .events_dropped
                .load(std::sync::atomic::Ordering::Relaxed),
            events_pending: length(
                self.events
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .len(),
            ),
            persistence_dropped: self
                .persistence_dropped
                .load(std::sync::atomic::Ordering::Relaxed),
            persistence_failed: self
                .persistence_failed
                .load(std::sync::atomic::Ordering::Relaxed),
            persistence_pending: length(
                self.pending
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .len(),
            ),
        }
    }

    /// The headers as `{"Name": ["value", ...]}`, masked (response headers without the length).
    fn serialize_headers(&self, headers: &HeaderMap, response: bool) -> String {
        let mut grouped: Vec<(String, Vec<String>)> = Vec::new();
        for (name, value) in headers {
            // Java reads the response headers before the container adds the length.
            if response && name == axum::http::header::CONTENT_LENGTH {
                continue;
            }
            let display = title_case(name.as_str());
            let text = String::from_utf8_lossy(value.as_bytes()).into_owned();
            match grouped.iter_mut().find(|(n, _)| *n == display) {
                Some((_, values)) => values.push(text),
                None => grouped.push((display, vec![text])),
            }
        }
        let masked = self.sanitizer.headers(grouped);
        let mut map = Map::new();
        for (name, values) in masked {
            map.insert(
                name,
                Value::Array(values.into_iter().map(Value::String).collect()),
            );
        }
        crate::json::to_string(&Value::Object(map))
    }

    /// `TrafficLogBuffer.enqueue`: bounded columns, visible NULs, dropped when full.
    fn enqueue(&self, mut record: Record) {
        record.path = bounded(&record.path, 1024);
        record.query_string = record.query_string.map(|q| bounded(&q, 2000));
        record.method = bounded(&record.method, 16);
        record.request_content_type = record.request_content_type.map(|t| bounded(&t, 255));
        record.response_content_type = record.response_content_type.map(|t| bounded(&t, 255));
        record.request_body.text = visible_nulls(&record.request_body.text);
        record.response_body.text = visible_nulls(&record.response_body.text);
        record.request_headers = visible_nulls(&record.request_headers);
        record.response_headers = visible_nulls(&record.response_headers);
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if pending.len() < usize::try_from(self.config.persistence_queue_capacity).unwrap_or(1000) {
            pending.push_back(record);
        } else {
            self.persistence_dropped
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// `TrafficLogBuffer.flush`: one batch written, then its sessions bound.
    pub(crate) async fn flush(&self) -> usize {
        let _guard = self.flush_lock.lock().await;
        self.flush_batch().await
    }

    async fn flush_batch(&self) -> usize {
        let batch: Vec<Record> = {
            let mut pending = self
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let size = usize::try_from(self.config.persistence_batch_size)
                .unwrap_or(100)
                .min(pending.len());
            pending.drain(..size).collect()
        };
        if batch.is_empty() {
            return 0;
        }
        if let Err(error) = self.insert(&batch).await {
            self.persistence_failed.fetch_add(
                u64::try_from(batch.len()).unwrap_or(0),
                std::sync::atomic::Ordering::Relaxed,
            );
            tracing::warn!(
                "Could not persist {} traffic records; batch discarded: {error}",
                batch.len()
            );
        }
        for record in &batch {
            if let (Some(session), Some(owner)) =
                (&record.client_session_id, &record.owner_username)
                && let Err(error) = self.bind(session, owner).await
            {
                tracing::warn!("Could not bind a traffic session to its user: {error}");
            }
        }
        batch.len()
    }

    async fn insert(&self, batch: &[Record]) -> Result<(), sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        for record in batch {
            sqlx::query(
                "INSERT INTO traffic_log (client_session_id, correlation_id, duration_ms, method, path, \
                 query_string, request_body, request_headers, response_body, response_headers, status, \
                 timestamp, request_content_type, response_content_type, request_body_truncated, \
                 request_body_original_length, request_body_stored_length, response_body_truncated, \
                 response_body_original_length, response_body_stored_length, owner_username) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, \
                 $18, $19, $20, $21)",
            )
            .bind(&record.client_session_id)
            .bind(&record.correlation_id)
            .bind(record.duration_ms)
            .bind(&record.method)
            .bind(&record.path)
            .bind(&record.query_string)
            .bind(&record.request_body.text)
            .bind(&record.request_headers)
            .bind(&record.response_body.text)
            .bind(&record.response_headers)
            .bind(record.status)
            .bind(record.timestamp)
            .bind(&record.request_content_type)
            .bind(&record.response_content_type)
            .bind(record.request_body.truncated)
            .bind(record.request_body.original_length)
            .bind(record.request_body.stored_length)
            .bind(record.response_body.truncated)
            .bind(record.response_body.original_length)
            .bind(record.response_body.stored_length)
            .bind(&record.owner_username)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await
    }

    /// `TrafficLogBuffer.flushForRead`: everything queued so far.
    pub(crate) async fn flush_for_read(&self) {
        let _guard = self.flush_lock.lock().await;
        let batches = {
            let pending = self
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            pending.len().div_ceil(
                usize::try_from(self.config.persistence_batch_size)
                    .unwrap_or(100)
                    .max(1),
            )
        };
        for _ in 0..batches {
            self.flush_batch().await;
        }
    }

    fn cached_owner(&self, session: &str) -> Option<String> {
        let mut owners = self
            .owners
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match owners.get_mut(session) {
            Some((owner, seen)) if seen.elapsed() < OWNER_CACHE_TTL => {
                *seen = std::time::Instant::now();
                Some(owner.clone())
            }
            Some(_) => {
                owners.remove(session);
                None
            }
            None => None,
        }
    }

    fn cache_owner(&self, session: &str, owner: &str) {
        let mut owners = self
            .owners
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if owners.len() >= OWNER_CACHE_SIZE {
            owners.retain(|_, (_, seen)| seen.elapsed() < OWNER_CACHE_TTL);
            if owners.len() >= OWNER_CACHE_SIZE {
                owners.clear();
            }
        }
        owners.insert(
            session.to_owned(),
            (owner.to_owned(), std::time::Instant::now()),
        );
    }

    /// `TrafficSessionOwners.bind`: the session's user, binding it to `username` when new.
    pub(crate) async fn bind(&self, session: &str, username: &str) -> Result<String, sqlx::Error> {
        if let Some(cached) = self.cached_owner(session) {
            return Ok(cached);
        }
        let stored: Option<String> = sqlx::query_scalar(
            "SELECT username FROM traffic_session_owner WHERE client_session_id = $1",
        )
        .bind(session)
        .fetch_optional(&self.pool)
        .await?;
        let bound = if let Some(owner) = stored {
            owner
        } else {
            sqlx::query(
                "INSERT INTO traffic_session_owner (client_session_id, username, bound_at) \
                 VALUES ($1, $2, $3) ON CONFLICT (client_session_id) DO NOTHING",
            )
            .bind(session)
            .bind(username)
            .bind(Utc::now())
            .execute(&self.pool)
            .await?;
            sqlx::query_scalar(
                "SELECT username FROM traffic_session_owner WHERE client_session_id = $1",
            )
            .bind(session)
            .fetch_one(&self.pool)
            .await?
        };
        self.cache_owner(session, &bound);
        Ok(bound)
    }

    /// `TrafficSessionOwners.owner`.
    pub(crate) async fn owner(&self, session: &str) -> Result<Option<String>, sqlx::Error> {
        if let Some(cached) = self.cached_owner(session) {
            return Ok(Some(cached));
        }
        let stored: Option<String> = sqlx::query_scalar(
            "SELECT username FROM traffic_session_owner WHERE client_session_id = $1",
        )
        .bind(session)
        .fetch_optional(&self.pool)
        .await?;
        if let Some(owner) = &stored {
            self.cache_owner(session, owner);
        }
        Ok(stored)
    }

    /// `TrafficPublisher.broadcastTraffic`: queued events to the global topic (legacy public
    /// access) and to the session topic of the session's user.
    async fn publish(&self) {
        let capacity = usize::try_from(self.config.event_queue_capacity).unwrap_or(1000);
        for _ in 0..capacity {
            let Some(event) = self
                .events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .pop_front()
            else {
                return;
            };
            let body = crate::json::to_string(&event);
            if self.config.legacy_public_access {
                self.feed.send("/topic/traffic", &body);
            }
            if let Some(session) = &event.client_session_id {
                let user = self.owner(session).await.ok().flatten();
                let belongs = match &event.owner_username {
                    None => user.is_some(),
                    Some(owner) => user.as_ref().is_none_or(|user| user == owner),
                };
                if belongs {
                    self.feed.send(&topic(session), &body);
                }
            }
        }
    }

    /// `TrafficLogRetentionService.cleanupExpiredLogs`.
    async fn clean_up(&self) -> Result<(), sqlx::Error> {
        let cutoff =
            Utc::now() - chrono::Duration::from_std(self.config.retention).unwrap_or_default();
        sqlx::query("DELETE FROM traffic_log WHERE timestamp < $1")
            .bind(cutoff)
            .execute(&self.pool)
            .await?;
        let unbound = sqlx::query(
            "DELETE FROM traffic_session_owner owner WHERE owner.bound_at < $1 AND NOT EXISTS \
             (SELECT 1 FROM traffic_log log WHERE log.client_session_id = owner.client_session_id)",
        )
        .bind(cutoff)
        .execute(&self.pool)
        .await?
        .rows_affected();
        if unbound > 0 {
            self.owners
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clear();
        }
        Ok(())
    }

    /// The flush (every `app.traffic.persistence-flush-interval`), the publisher (every 500 ms)
    /// and the retention job (every `app.traffic.cleanup-interval`).
    pub(crate) fn start(self: &Arc<Self>) {
        let traffic = Arc::clone(self);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(traffic.config.persistence_flush_interval).await;
                traffic.flush().await;
            }
        });
        let traffic = Arc::clone(self);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(500)).await;
                traffic.publish().await;
            }
        });
        let traffic = Arc::clone(self);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(traffic.config.cleanup_interval).await;
                if let Err(error) = traffic.clean_up().await {
                    tracing::warn!("Traffic retention failed: {error}");
                }
            }
        });
    }
}

fn bounded(value: &str, limit: usize) -> String {
    let visible = visible_nulls(value);
    let mut units = 0;
    for (index, c) in visible.char_indices() {
        if units + c.len_utf16() > limit {
            return visible[..index].to_owned();
        }
        units += c.len_utf16();
    }
    visible
}

fn visible_nulls(value: &str) -> String {
    value.replace('\0', "\u{2400}")
}

fn header_text(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned())
}

/// `Content-Type` for `content-type`: the conventional spelling of a header name.
#[must_use]
pub(crate) fn title_case(name: &str) -> String {
    match name {
        "x-xss-protection" => return "X-XSS-Protection".to_owned(),
        "www-authenticate" => return "WWW-Authenticate".to_owned(),
        "etag" => return "ETag".to_owned(),
        _ => {}
    }
    name.split('-')
        .map(|part| {
            let mut chars = part.chars();
            chars.next().map_or_else(String::new, |first| {
                first.to_uppercase().collect::<String>() + chars.as_str()
            })
        })
        .collect::<Vec<_>>()
        .join("-")
}

/// `resolveClientSessionId`: the header, otherwise the `clientSessionId` cookie.
fn client_session(headers: &HeaderMap) -> Option<String> {
    if let Some(session) = valid_session(headers.get(SESSION_HEADER).and_then(|v| v.to_str().ok()))
    {
        return Some(session);
    }
    for cookies in headers.get_all("cookie") {
        let Ok(text) = cookies.to_str() else { continue };
        for pair in text.split(';') {
            if let Some((name, value)) = pair.trim().split_once('=')
                && name == SESSION_COOKIE
            {
                return valid_session(Some(value));
            }
        }
    }
    None
}

/// The read API; with legacy public access (`/api/v1/traffic/**` permitted) anonymous callers
/// reach it too.
pub(crate) fn routes(routes: &mut Routes, legacy_public_access: bool) {
    let access = if legacy_public_access {
        Access::Public
    } else {
        Access::Authenticated
    };
    routes
        .route(Method::GET, "/api/v1/traffic/info", access, info)
        .route(Method::GET, "/api/v1/traffic/logs", access, logs)
        .route(
            Method::GET,
            "/api/v1/traffic/logs/{correlationId}",
            access,
            log_entry,
        );
    stomp::routes(routes);
}

fn session_header(headers: &HeaderMap) -> Option<String> {
    let values: Vec<&str> = headers
        .get_all(SESSION_HEADER)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .collect();
    (!values.is_empty()).then(|| values.join(","))
}

/// `resolveSession`: none for legacy public access without a header, otherwise a valid id.
fn resolve_session(state: &AppState, headers: &HeaderMap) -> ApiResult<Option<String>> {
    let header = session_header(headers);
    if state.config.traffic.legacy_public_access
        && header
            .as_deref()
            .is_none_or(|h| h.chars().all(char::is_whitespace))
    {
        return Ok(None);
    }
    require_session(header.as_deref()).map(Some)
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct TrafficInfo {
    web_socket_endpoint: &'static str,
    topic: String,
    description: &'static str,
}

async fn info(State(state): State<AppState>, headers: HeaderMap) -> ApiResult<Response> {
    let session = resolve_session(&state, &headers)?;
    json(
        &headers,
        &TrafficInfo {
            web_socket_endpoint: "/api/v1/ws-traffic",
            topic: session.map_or_else(|| "/topic/traffic".to_owned(), |s| topic(&s)),
            description: "Connect to the WebSocket endpoint and subscribe to the topic to receive real-time HTTP traffic events",
        },
    )
}

/// `TrafficLogEntryDto`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct LogEntry {
    correlation_id: String,
    #[serde(serialize_with = "instant")]
    timestamp: DateTime<Utc>,
    client_session_id: Option<String>,
    method: String,
    path: String,
    query_string: Option<String>,
    status: i32,
    duration_ms: i64,
    request_headers: Value,
    request_content_type: Option<String>,
    request_body: Value,
    request_body_truncated: bool,
    request_body_original_length: i32,
    request_body_stored_length: i32,
    response_headers: Value,
    response_content_type: Option<String>,
    response_body: Value,
    response_body_truncated: bool,
    response_body_original_length: i32,
    response_body_stored_length: i32,
}

const LOG_COLUMNS: &str = "correlation_id, timestamp, client_session_id, method, path, query_string, \
     status, duration_ms, request_headers, request_content_type, request_body, request_body_truncated, \
     request_body_original_length, request_body_stored_length, response_headers, \
     response_content_type, response_body, response_body_truncated, response_body_original_length, \
     response_body_stored_length, owner_username";

/// `TrafficLogMapper.parseJsonObject`.
fn json_object(raw: Option<&str>) -> Value {
    raw.filter(|raw| !raw.trim().is_empty())
        .and_then(|raw| serde_json::from_str(raw).ok())
        .unwrap_or_else(|| Value::Object(Map::new()))
}

/// `TrafficLogMapper.isJsonContentType`.
fn is_json(content_type: Option<&str>) -> bool {
    let Some(essence) = content_type
        .map(|t| {
            t.split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
        })
        .filter(|t| !t.is_empty())
    else {
        return false;
    };
    let Some((kind, subtype)) = essence.split_once('/') else {
        return false;
    };
    (kind == "application" || kind == "*") && (subtype == "json" || subtype == "*")
        || subtype.ends_with("+json")
}

/// `TrafficLogMapper.parseBody`: JSON for a JSON content type, otherwise text.
fn body_value(raw: Option<String>, content_type: Option<&str>) -> Value {
    let Some(raw) = raw else {
        return Value::String(String::new());
    };
    if is_json(content_type)
        && let Ok(mut value) = serde_json::from_str::<Value>(&raw)
    {
        as_read_tree(&mut value);
        return value;
    }
    Value::String(raw)
}

/// `ObjectMapper.readTree` reads a number with a fraction or an exponent as a `DoubleNode`:
/// `136.00` comes back as `136.0`. Integers keep their digits.
fn as_read_tree(value: &mut Value) {
    match value {
        Value::Number(number) => {
            let text = number.to_string();
            if text.contains(['.', 'e', 'E'])
                && let Some(double) = text
                    .parse::<f64>()
                    .ok()
                    .and_then(serde_json::Number::from_f64)
            {
                *number = double;
            }
        }
        Value::Array(items) => items.iter_mut().for_each(as_read_tree),
        Value::Object(map) => map.values_mut().for_each(as_read_tree),
        _ => {}
    }
}

fn entry_from_row(row: &sqlx::postgres::PgRow) -> Result<LogEntry, sqlx::Error> {
    let request_type: Option<String> = row.try_get("request_content_type")?;
    let response_type: Option<String> = row.try_get("response_content_type")?;
    let request_headers: Option<String> = row.try_get("request_headers")?;
    let response_headers: Option<String> = row.try_get("response_headers")?;
    Ok(LogEntry {
        correlation_id: row.try_get("correlation_id")?,
        timestamp: row.try_get("timestamp")?,
        client_session_id: row.try_get("client_session_id")?,
        method: row.try_get("method")?,
        path: row.try_get("path")?,
        query_string: row.try_get("query_string")?,
        status: row.try_get("status")?,
        duration_ms: row.try_get("duration_ms")?,
        request_headers: json_object(request_headers.as_deref()),
        request_body: body_value(row.try_get("request_body")?, request_type.as_deref()),
        request_content_type: request_type,
        request_body_truncated: row.try_get("request_body_truncated")?,
        request_body_original_length: row.try_get("request_body_original_length")?,
        request_body_stored_length: row.try_get("request_body_stored_length")?,
        response_headers: json_object(response_headers.as_deref()),
        response_body: body_value(row.try_get("response_body")?, response_type.as_deref()),
        response_content_type: response_type,
        response_body_truncated: row.try_get("response_body_truncated")?,
        response_body_original_length: row.try_get("response_body_original_length")?,
        response_body_stored_length: row.try_get("response_body_stored_length")?,
    })
}

/// `parseInstant`: an ISO-8601 instant; blank is none.
fn parse_instant(value: Option<String>) -> ApiResult<Option<DateTime<Utc>>> {
    let Some(value) = value.filter(|v| !v.trim().is_empty()) else {
        return Ok(None);
    };
    DateTime::parse_from_rfc3339(&value)
        .map(|at| Some(at.with_timezone(&Utc)))
        .map_err(|_| ApiError::Argument(format!("Invalid instant format: {value}")))
}

fn reader(principal: &Principal) -> Option<String> {
    principal.user().map(|user| user.username.clone())
}

/// Whether `reader` may also read the anonymous records of `session` (they own it).
async fn reads_anonymous(state: &AppState, reader: &str, session: Option<&str>) -> ApiResult<bool> {
    let Some(session) = session else {
        return Ok(false);
    };
    Ok(state
        .traffic
        .owner(session)
        .await?
        .is_some_and(|owner| owner == reader))
}

async fn logs(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    uri: Uri,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let query = Query::of(&uri);
    let page = query.int("page", 0)?;
    let size = query.int("size", 10)?;
    let session = resolve_session(&state, &headers)?;
    let method = query.string("method");
    let status = query.optional_int("status")?;
    let path_contains = query.string("pathContains");
    let text = query.string("text");
    let from = parse_instant(query.string("from"))?;
    let to = parse_instant(query.string("to"))?;
    let size = size.clamp(1, state.config.traffic.max_page_size.max(1));
    if page < 0 {
        return Err(ApiError::Argument(
            "Page index must not be less than zero".into(),
        ));
    }
    let reader = reader(&principal);
    if reader.is_none() && !state.config.traffic.legacy_public_access {
        return json(
            &headers,
            &PageDto::<LogEntry>::new(Vec::new(), page, size, 0),
        );
    }
    state.traffic.flush_for_read().await;
    let mut filters: Vec<String> = Vec::new();
    let mut binds: Vec<Option<String>> = Vec::new();
    let mut bind = |value: Option<String>| {
        binds.push(value);
        format!("${}", binds.len())
    };
    if let Some(session) = &session {
        filters.push(format!(
            "client_session_id = {}",
            bind(Some(session.clone()))
        ));
    }
    if let Some(method) = method.filter(|m| !m.trim().is_empty()) {
        filters.push(format!(
            "lower(method) = {}",
            bind(Some(method.to_lowercase()))
        ));
    }
    if let Some(status) = status {
        filters.push(format!("status = {}::int", bind(Some(status.to_string()))));
    }
    if let Some(path) = path_contains.filter(|p| !p.trim().is_empty()) {
        filters.push(format!(
            "lower(path) LIKE {}",
            bind(Some(format!("%{}%", path.to_lowercase())))
        ));
    }
    if let Some(from) = from {
        filters.push(format!(
            "timestamp >= {}::timestamptz",
            bind(Some(from.to_rfc3339()))
        ));
    }
    if let Some(to) = to {
        filters.push(format!(
            "timestamp <= {}::timestamptz",
            bind(Some(to.to_rfc3339()))
        ));
    }
    if let Some(text) = text.filter(|t| !t.trim().is_empty()) {
        let like = bind(Some(format!("%{}%", text.to_lowercase())));
        filters.push(format!(
            "(lower(coalesce(path, '')) LIKE {like} OR lower(coalesce(client_session_id, '')) LIKE {like} \
             OR lower(coalesce(query_string, '')) LIKE {like} OR lower(coalesce(request_body, '')) LIKE {like} \
             OR lower(coalesce(response_body, '')) LIKE {like})"
        ));
    }
    if let Some(reader) = &reader {
        let anonymous = reads_anonymous(&state, reader, session.as_deref()).await?;
        let placeholder = bind(Some(reader.clone()));
        filters.push(if anonymous {
            format!("(owner_username = {placeholder} OR owner_username IS NULL)")
        } else {
            format!("owner_username = {placeholder}")
        });
    }
    let filter = if filters.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", filters.join(" AND "))
    };
    let count_sql = format!("SELECT count(*) FROM traffic_log {filter}");
    // The filter holds only fixed predicates with `$n` placeholders; every value is bound.
    let mut count =
        sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(count_sql.as_str())).persistent(false);
    for value in &binds {
        count = count.bind(value);
    }
    let total = count.fetch_one(&state.pool).await?;
    let sql = format!(
        "SELECT {LOG_COLUMNS} FROM traffic_log {filter} ORDER BY timestamp DESC, id DESC LIMIT {} OFFSET {}",
        size,
        i64::from(page) * i64::from(size)
    );
    let mut rows = sqlx::query(sqlx::AssertSqlSafe(sql.as_str())).persistent(false);
    for value in &binds {
        rows = rows.bind(value);
    }
    let content = rows
        .fetch_all(&state.pool)
        .await?
        .iter()
        .map(entry_from_row)
        .collect::<Result<Vec<_>, _>>()?;
    json(&headers, &PageDto::new(content, page, size, total))
}

async fn log_entry(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    uri: Uri,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let correlation_id = crate::params::segment(&uri, 5);
    let session = resolve_session(&state, &headers)?;
    let reader = reader(&principal);
    if reader.is_none() && !state.config.traffic.legacy_public_access {
        return Ok(StatusCode::NOT_FOUND.into_response());
    }
    state.traffic.flush_for_read().await;
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {LOG_COLUMNS} FROM traffic_log WHERE correlation_id = $1"
    )))
    .bind(&correlation_id)
    .fetch_optional(&state.pool)
    .await?;
    let Some(row) = row else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    let stored_session: Option<String> = row.try_get("client_session_id")?;
    let owner: Option<String> = row.try_get("owner_username")?;
    let visible = match &reader {
        None => session.is_none() || session == stored_session,
        Some(reader) => {
            let anonymous = reads_anonymous(&state, reader, session.as_deref()).await?;
            (session.is_none() || session == stored_session)
                && (owner.as_deref() == Some(reader.as_str()) || (anonymous && owner.is_none()))
        }
    };
    if !visible {
        return Ok(StatusCode::NOT_FOUND.into_response());
    }
    json(&headers, &entry_from_row(&row)?)
}

/// `TrafficHistoryMasker`: masks stored history with the current rules once, then records the
/// rules version.
pub(crate) async fn mask_history(
    pool: &PgPool,
    sanitizer: &Sanitizer,
) -> Result<usize, sqlx::Error> {
    let version: Option<i32> =
        sqlx::query_scalar("SELECT rules_version FROM traffic_masking_state WHERE id = 1")
            .fetch_optional(pool)
            .await?;
    if version.is_some_and(|v| v >= sanitizer::RULES_VERSION) {
        return Ok(0);
    }
    let mut changed = 0;
    let mut last_id: i64 = 0;
    loop {
        let rows = sqlx::query(
            "SELECT id, path, query_string, request_headers, request_body, response_headers, response_body \
             FROM traffic_log WHERE id > $1 ORDER BY id LIMIT 500",
        )
        .bind(last_id)
        .fetch_all(pool)
        .await?;
        if rows.is_empty() {
            break;
        }
        for row in &rows {
            let id: i64 = row.try_get("id")?;
            last_id = id;
            let path: String = row.try_get("path")?;
            let query: Option<String> = row.try_get("query_string")?;
            let request_headers: Option<String> = row.try_get("request_headers")?;
            let request_body: Option<String> = row.try_get("request_body")?;
            let response_headers: Option<String> = row.try_get("response_headers")?;
            let response_body: Option<String> = row.try_get("response_body")?;
            let masked_path = sanitizer::path(&path);
            let masked_query = sanitizer.query(&path, query.as_deref());
            let masked_request_headers = request_headers
                .as_deref()
                .map(|h| mask_stored_headers(sanitizer, h));
            let masked_request_body = request_body
                .as_deref()
                .map(|b| sanitizer.mask_stored_body(&path, b));
            let masked_response_headers = response_headers
                .as_deref()
                .map(|h| mask_stored_headers(sanitizer, h));
            let masked_response_body = response_body
                .as_deref()
                .map(|b| sanitizer.mask_stored_body(&path, b));
            if masked_path == path
                && masked_query == query
                && masked_request_headers == request_headers
                && masked_request_body == request_body
                && masked_response_headers == response_headers
                && masked_response_body == response_body
            {
                continue;
            }
            let length = |text: &Option<String>| {
                text.as_deref().map_or(0, |t| {
                    i32::try_from(t.encode_utf16().count()).unwrap_or(i32::MAX)
                })
            };
            sqlx::query(
                "UPDATE traffic_log SET path = $2, query_string = $3, request_headers = $4, request_body = $5, \
                 request_body_stored_length = $6, response_headers = $7, response_body = $8, \
                 response_body_stored_length = $9 WHERE id = $1",
            )
            .bind(id)
            .bind(&masked_path)
            .bind(&masked_query)
            .bind(&masked_request_headers)
            .bind(&masked_request_body)
            .bind(length(&masked_request_body))
            .bind(&masked_response_headers)
            .bind(&masked_response_body)
            .bind(length(&masked_response_body))
            .execute(pool)
            .await?;
            changed += 1;
        }
    }
    sqlx::query(
        "INSERT INTO traffic_masking_state (id, rules_version) VALUES (1, $1) \
         ON CONFLICT (id) DO UPDATE SET rules_version = EXCLUDED.rules_version",
    )
    .bind(sanitizer::RULES_VERSION)
    .execute(pool)
    .await?;
    tracing::info!(
        "Masked {changed} stored traffic records with masking rules version {}",
        sanitizer::RULES_VERSION
    );
    Ok(changed)
}

/// `maskHeaders`: the stored name-to-values map masked; anything else becomes `{}`.
fn mask_stored_headers(sanitizer: &Sanitizer, stored: &str) -> String {
    if stored.trim().is_empty() {
        return stored.to_owned();
    }
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(stored) else {
        return "{}".to_owned();
    };
    let mut headers = Vec::new();
    for (name, values) in &map {
        let Value::Array(values) = values else {
            return "{}".to_owned();
        };
        let mut texts = Vec::new();
        for value in values {
            match value {
                Value::String(text) => texts.push(text.clone()),
                _ => return "{}".to_owned(),
            }
        }
        headers.push((name.clone(), texts));
    }
    let masked = sanitizer.headers(headers.clone());
    if masked == headers {
        return stored.to_owned();
    }
    let mut out = Map::new();
    for (name, values) in masked {
        out.insert(
            name,
            Value::Array(values.into_iter().map(Value::String).collect()),
        );
    }
    crate::json::to_string(&Value::Object(out))
}

/// The sanitizer of a configuration, for the start-up masking.
#[must_use]
pub(crate) fn sanitizer_for(config: &TrafficConfig) -> Sanitizer {
    Sanitizer {
        obfuscate_emails: config.obfuscate_emails,
        max_body_length: usize::try_from(config.max_body_length).unwrap_or(4000),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_json_bodies_read_back_with_doubles() {
        let value = body_value(
            Some(
                r#"{"total":136.00,"rate":2.000000,"id":7,"big":1E+3,"items":[{"p":42.50}]}"#
                    .into(),
            ),
            Some("application/json"),
        );
        assert_eq!(
            serde_json::to_string(&value).unwrap(),
            r#"{"total":136.0,"rate":2.0,"id":7,"big":1000.0,"items":[{"p":42.5}]}"#
        );
    }

    #[test]
    fn sessions_and_media_types_follow_java() {
        assert_eq!(
            valid_session(Some("  abcdefghijklmnop ")),
            Some("abcdefghijklmnop".into())
        );
        assert_eq!(valid_session(Some("short")), None);
        assert!(!Traffic::captures_response_body(
            "/api/v1/ollama/chat",
            None
        ));
        assert!(!Traffic::captures_response_body("/x", Some("image/png")));
        assert!(Traffic::captures_response_body(
            "/x",
            Some("application/json, */*")
        ));
        assert_eq!(title_case("x-request-id"), "X-Request-Id");
        assert!(is_json(Some("application/problem+json")));
        assert!(!is_json(Some("text/plain")));
        assert_eq!(bounded("a\0b", 2), "a\u{2400}");
    }

    fn traffic(excluded: &str) -> Traffic {
        let config = crate::config::Config::from_vars(
            [
                ("SPRING_PROFILES_ACTIVE".to_owned(), "local".to_owned()),
                ("APP_TRAFFIC_EXCLUDED_PATHS".to_owned(), excluded.to_owned()),
            ]
            .into(),
        )
        .unwrap();
        let pool = PgPool::connect_lazy("postgres://user:pass@127.0.0.1:1/none").unwrap();
        Traffic::new(&config.traffic, pool)
    }

    #[tokio::test]
    async fn infrastructure_and_excluded_paths_are_not_captured() {
        let traffic = traffic("/api/v1/qr,/api/v1/ping/");
        for skipped in [
            "/internal/v1/events",
            "/api/v1/graphql",
            "/api/v1/graphiql",
            "/v3/api-docs",
            "/swagger-ui/index.html",
            "/actuator/health",
            "/api/v1/ws-traffic/info",
            "/api/v1/qr",
            "/api/v1/qr/create",
            "/api/v1/ping/x",
        ] {
            assert!(!traffic.may_capture(skipped), "{skipped}");
        }
        for captured in ["/api/v1/products", "/api/v1/qrx", "/api/v1/graphql/x", "/"] {
            assert!(traffic.may_capture(captured), "{captured}");
        }
    }

    #[tokio::test]
    async fn headers_are_grouped_title_cased_and_masked() {
        let traffic = traffic("");
        let mut headers = HeaderMap::new();
        headers.append("accept", "a".parse().unwrap());
        headers.append("accept", "b".parse().unwrap());
        headers.insert("authorization", "Bearer x".parse().unwrap());
        headers.insert("content-length", "5".parse().unwrap());
        let request = traffic.serialize_headers(&headers, false);
        assert_eq!(
            request,
            r#"{"Accept":["a","b"],"Authorization":["***"],"Content-Length":["5"]}"#
        );
        let response = traffic.serialize_headers(&headers, true);
        assert!(!response.contains("Content-Length"), "{response}");
        assert_eq!(traffic.serialize_headers(&HeaderMap::new(), false), "{}");
    }

    #[test]
    fn response_bodies_skip_streams_binaries_and_images() {
        for accept in [
            "text/event-stream",
            "TEXT/EVENT-STREAM;q=1",
            "application/json, application/octet-stream",
            "IMAGE/webp",
        ] {
            assert!(
                !Traffic::captures_response_body("/x", Some(accept)),
                "{accept}"
            );
        }
        assert!(Traffic::captures_response_body("/x", Some("  ")));
        assert!(Traffic::captures_response_body("/x", Some("img")));
        assert!(!Traffic::captures_response_body(
            "/api/v1/ollama/generate",
            None
        ));
        assert!(!Traffic::captures_response_body(
            "/api/v1/ollama/chat/tools/definitions",
            None
        ));
    }

    #[test]
    fn sessions_come_from_the_header_or_the_cookie() {
        let session = "abcdefghijklmnop";
        let mut headers = HeaderMap::new();
        assert_eq!(client_session(&headers), None);
        headers.insert(
            "cookie",
            format!("a=1; clientSessionId={session}").parse().unwrap(),
        );
        assert_eq!(client_session(&headers).as_deref(), Some(session));
        headers.insert(SESSION_HEADER, "header-session-0001".parse().unwrap());
        assert_eq!(
            client_session(&headers).as_deref(),
            Some("header-session-0001")
        );
        // An invalid header falls back to the cookie.
        headers.insert(SESSION_HEADER, "bad".parse().unwrap());
        assert_eq!(client_session(&headers).as_deref(), Some(session));
        assert_eq!(valid_session(Some(&"a".repeat(129))), None);
        assert_eq!(valid_session(Some("abcdefghijklmno!")), None);
        assert_eq!(valid_session(None), None);
        assert_eq!(
            require_session(Some("bad")).unwrap_err(),
            ApiError::Argument("A valid X-Client-Session-Id header is required".into())
        );
        assert_eq!(topic(session), "/topic/traffic/abcdefghijklmnop");
    }

    #[test]
    fn header_names_take_their_conventional_spelling() {
        assert_eq!(title_case("etag"), "ETag");
        assert_eq!(title_case("www-authenticate"), "WWW-Authenticate");
        assert_eq!(title_case("x-xss-protection"), "X-XSS-Protection");
        assert_eq!(title_case("content-type"), "Content-Type");
        assert_eq!(title_case("a--b"), "A--B");
        assert_eq!(title_case(""), "");
    }

    #[test]
    fn stored_values_read_back_as_json_or_text() {
        assert_eq!(json_object(None), Value::Object(Map::new()));
        assert_eq!(json_object(Some(" ")), Value::Object(Map::new()));
        assert_eq!(json_object(Some("{bad")), Value::Object(Map::new()));
        assert_eq!(json_object(Some(r#"{"A":["1"]}"#))["A"][0], "1");
        assert_eq!(
            body_value(None, Some("application/json")),
            Value::String(String::new())
        );
        assert_eq!(
            body_value(Some("{bad".into()), Some("application/json")),
            Value::String("{bad".into())
        );
        assert_eq!(
            body_value(Some("{}".into()), Some("text/plain")),
            Value::String("{}".into())
        );
        assert!(is_json(Some("*/*")));
        assert!(is_json(Some("application/*; charset=x")));
        assert!(!is_json(Some("")));
        assert!(!is_json(None));
        assert!(!is_json(Some("json")));
    }

    #[test]
    fn instants_parse_as_rfc3339_and_blank_is_none() {
        assert_eq!(parse_instant(None).unwrap(), None);
        assert_eq!(parse_instant(Some("  ".into())).unwrap(), None);
        assert_eq!(
            parse_instant(Some("2026-11-10T12:00:00+01:00".into()))
                .unwrap()
                .unwrap()
                .to_rfc3339(),
            "2026-11-10T11:00:00+00:00"
        );
        assert_eq!(
            parse_instant(Some("yesterday".into())).unwrap_err(),
            ApiError::Argument("Invalid instant format: yesterday".into())
        );
    }

    #[test]
    fn bounded_values_keep_whole_characters() {
        assert_eq!(bounded("abc", 10), "abc");
        assert_eq!(bounded("a\u{1F600}", 2), "a");
        assert_eq!(bounded("\0\0", 1), "\u{2400}");
        assert_eq!(visible_nulls("x\0y"), "x\u{2400}y");
    }

    #[tokio::test]
    async fn stored_headers_are_re_masked_or_reset() {
        let s = sanitizer::Sanitizer {
            obfuscate_emails: false,
            max_body_length: 10,
        };
        assert_eq!(mask_stored_headers(&s, ""), "");
        assert_eq!(mask_stored_headers(&s, "[1]"), "{}");
        assert_eq!(mask_stored_headers(&s, r#"{"A":"x"}"#), "{}");
        assert_eq!(mask_stored_headers(&s, r#"{"A":[1]}"#), "{}");
        let clean = r#"{ "Accept": ["x"] }"#;
        assert_eq!(mask_stored_headers(&s, clean), clean);
        assert_eq!(
            mask_stored_headers(&s, r#"{"Cookie":["a=1"],"Accept":["x"]}"#),
            r#"{"Cookie":["***"],"Accept":["x"]}"#
        );
        let config = crate::config::Config::from_vars(
            [("SPRING_PROFILES_ACTIVE".to_owned(), "local".to_owned())].into(),
        )
        .unwrap();
        let built = sanitizer_for(&config.traffic);
        assert_eq!(
            built.max_body_length,
            usize::try_from(config.traffic.max_body_length).unwrap()
        );
    }
}
