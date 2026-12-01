//! `StockLedgerClient`: the HTTP client of warehouse-service's stock ledger
//! (`/internal/v1/stock`). Every call sends `Authorization: Bearer <BACKEND_SERVICE_TOKEN>`
//! (when set), `X-Request-Id` and `traceparent`, and is bounded by the connect (2 s) and read
//! (5 s) timeouts.
//!
//! * 2xx: the parsed body;
//! * 404 and 409: [`LedgerError::Rejected`] with warehouse-service's `message` and `productId`;
//! * anything else (5xx, other statuses, timeouts, connection errors, unreadable bodies):
//!   [`LedgerError::Unavailable`], which callers answer with 503 `Inventory service unavailable`.

use chrono::NaiveDateTime;
use serde::Serialize;
use serde_json::Value;
use uuid::Uuid;

use crate::config::WarehouseConfig;
use crate::correlation;
use crate::domain::DomainError;

pub(crate) const UNAVAILABLE: &str = "Inventory service unavailable";
const BASE_PATH: &str = "/internal/v1/stock";

/// Why a ledger call did not succeed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LedgerError {
    /// `StockLedgerRejection`: warehouse-service answered 404 or 409.
    Rejected {
        status: u16,
        message: Option<String>,
        product_id: Option<i64>,
    },
    /// 503 `Inventory service unavailable`.
    Unavailable,
}

impl LedgerError {
    #[must_use]
    pub(crate) fn is_not_found(&self) -> bool {
        matches!(self, LedgerError::Rejected { status: 404, .. })
    }

    /// The exception message Java records (`RuntimeException.getMessage()`, or the class name
    /// when it has none).
    #[must_use]
    pub(crate) fn message(&self) -> String {
        match self {
            LedgerError::Rejected { message, .. } => message
                .clone()
                .unwrap_or_else(|| "StockLedgerRejection".to_owned()),
            LedgerError::Unavailable => UNAVAILABLE.to_owned(),
        }
    }
}

impl From<LedgerError> for DomainError {
    /// Where a caller does not map the rejection itself.
    fn from(error: LedgerError) -> Self {
        match error {
            LedgerError::Unavailable => DomainError::Unavailable(UNAVAILABLE.to_owned()),
            LedgerError::Rejected {
                status: 404,
                message,
                ..
            } => DomainError::NotFound(message.unwrap_or_default()),
            LedgerError::Rejected { message, .. } => {
                DomainError::Conflict(message.unwrap_or_default())
            }
        }
    }
}

/// `ReservedLineDto`: a product's level after the reservation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReservedLine {
    pub product_id: i64,
    pub quantity_after: i32,
    pub ledger_version: i64,
}

/// `AdjustStockRequestDto`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AdjustStockRequest {
    pub product_id: i64,
    pub delta: i32,
    pub reason: Option<String>,
    pub request_id: Uuid,
    pub actor: String,
}

/// `CreateStockItemRequestDto`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CreateStockItemRequest {
    pub initial_quantity: Option<i32>,
    pub actor: Option<String>,
    pub request_id: Uuid,
}

/// `StockLevelDto`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StockLevel {
    pub quantity: i32,
    pub ledger_version: i64,
}

/// `InventoryMovementType`.
pub(crate) const MOVEMENT_TYPES: [&str; 6] = [
    "INITIAL_STOCK",
    "ADMIN_ADJUSTMENT",
    "ORDER_DEDUCTED",
    "ORDER_RESTORED",
    "PURCHASE_RECEIVED",
    "RETURN_RESTOCKED",
];

/// `InventoryMovementDto` (the public movement; `LedgerMovementDto` adds the ledger version).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Movement {
    pub id: Option<i64>,
    pub product_id: Option<i64>,
    pub order_id: Option<i64>,
    #[serde(rename = "type")]
    pub kind: Option<&'static str>,
    pub delta: Option<i32>,
    pub quantity_after: Option<i32>,
    pub actor: Option<String>,
    pub reason: Option<String>,
    pub request_id: Option<Uuid>,
    #[serde(serialize_with = "serialize_local_date_time")]
    pub created_at: Option<NaiveDateTime>,
}

#[expect(
    clippy::ref_option,
    reason = "serde's `serialize_with` passes `&Option<T>`"
)]
fn serialize_local_date_time<S: serde::Serializer>(
    value: &Option<NaiveDateTime>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match value {
        Some(value) => serializer.serialize_str(&crate::json::format_local_date_time(*value)),
        None => serializer.serialize_none(),
    }
}

/// A movement with the product's ledger version after it (adjustment replies).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LedgerMovement {
    pub movement: Movement,
    pub ledger_version: Option<i64>,
}

/// A page of movements as `PageImpl` builds it from the ledger's answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MovementPage {
    pub content: Vec<Movement>,
    pub total: i64,
}

/// The client; cheap to clone.
#[derive(Debug, Clone)]
pub(crate) struct LedgerClient {
    http: reqwest::Client,
    base_url: String,
    bearer_token: String,
}

impl LedgerClient {
    #[must_use]
    pub(crate) fn new(config: &WarehouseConfig) -> Self {
        let http = reqwest::Client::builder()
            .connect_timeout(config.connect_timeout)
            .read_timeout(config.read_timeout)
            .redirect(reqwest::redirect::Policy::none())
            .http1_only()
            .build()
            .expect("an HTTP client");
        let bearer_token = config.backend_service_token.expose().trim().to_owned();
        if bearer_token.is_empty() {
            tracing::warn!(
                "BACKEND_SERVICE_TOKEN is not set: warehouse-service will reject stock commands \
                 and they will answer 503 {UNAVAILABLE}"
            );
        }
        LedgerClient {
            http,
            base_url: config.url.trim_end_matches('/').to_owned(),
            bearer_token,
        }
    }

    /// 2.1: deducts every line or nothing; 409 for the first short product, 404 for an unknown
    /// one. The reply's lines carry the levels the projection takes.
    pub(crate) async fn reserve(
        &self,
        reservation_id: Uuid,
        username: &str,
        lines: &[(i64, i32)],
    ) -> Result<Vec<ReservedLine>, LedgerError> {
        let request = serde_json::json!({
            "reservationId": reservation_id,
            "username": username,
            "lines": lines
                .iter()
                .map(|(product_id, quantity)| serde_json::json!({
                    "productId": product_id,
                    "quantity": quantity,
                }))
                .collect::<Vec<_>>(),
        });
        let body = self
            .call(
                reqwest::Method::POST,
                &format!("{BASE_PATH}/reservations"),
                Some(request.to_string()),
            )
            .await?;
        let Some(lines) = body["lines"].as_array() else {
            return Ok(Vec::new());
        };
        Ok(lines
            .iter()
            .filter_map(|line| {
                Some(ReservedLine {
                    product_id: long(&line["productId"])?,
                    quantity_after: int(&line["quantityAfter"])?,
                    ledger_version: long(&line["ledgerVersion"])?,
                })
            })
            .collect())
    }

    /// 2.2: ties the reservation to the order; idempotent.
    pub(crate) async fn confirm(
        &self,
        reservation_id: Uuid,
        order_id: i64,
    ) -> Result<(), LedgerError> {
        self.call(
            reqwest::Method::POST,
            &format!("{BASE_PATH}/reservations/{reservation_id}/confirm"),
            Some(serde_json::json!({ "orderId": order_id }).to_string()),
        )
        .await
        .map(|_| ())
    }

    /// 2.3: puts back the stock of an unconfirmed reservation; idempotent.
    pub(crate) async fn release(&self, reservation_id: Uuid) -> Result<(), LedgerError> {
        self.call(
            reqwest::Method::POST,
            &format!("{BASE_PATH}/reservations/{reservation_id}/release"),
            None,
        )
        .await
        .map(|_| ())
    }

    /// 2.4: an admin adjustment, with the ledger version after it.
    pub(crate) async fn adjust(
        &self,
        request: &AdjustStockRequest,
    ) -> Result<LedgerMovement, LedgerError> {
        let body = self
            .call(
                reqwest::Method::POST,
                &format!("{BASE_PATH}/adjustments"),
                Some(serde_json::to_string(request).unwrap_or_default()),
            )
            .await?;
        parse_ledger_movement(&body).ok_or(LedgerError::Unavailable)
    }

    /// 2.5: creates the stock item of a product (the current item when it exists).
    pub(crate) async fn create_item(
        &self,
        product_id: i64,
        request: &CreateStockItemRequest,
    ) -> Result<StockLevel, LedgerError> {
        let body = self
            .call(
                reqwest::Method::PUT,
                &format!("{BASE_PATH}/items/{product_id}"),
                Some(serde_json::to_string(request).unwrap_or_default()),
            )
            .await?;
        let quantity = int(&body["quantity"]);
        let ledger_version = long(&body["ledgerVersion"]);
        match (quantity, ledger_version) {
            (Some(quantity), Some(ledger_version)) => Ok(StockLevel {
                quantity,
                ledger_version,
            }),
            // A record with primitive-free fields reads missing values as null; the projection
            // then fails to unbox them, which the dispatcher records as a failure.
            _ => Err(LedgerError::Unavailable),
        }
    }

    /// 2.6: deletes the stock item, its movements and reservations; idempotent.
    pub(crate) async fn delete_item(&self, product_id: i64) -> Result<(), LedgerError> {
        self.call(
            reqwest::Method::DELETE,
            &format!("{BASE_PATH}/items/{product_id}"),
            None,
        )
        .await
        .map(|_| ())
    }

    /// 2.7: a page of the product's movements, newest first.
    pub(crate) async fn movements(
        &self,
        product_id: i64,
        page: i32,
        size: i32,
    ) -> Result<MovementPage, LedgerError> {
        let body = self
            .call(
                reqwest::Method::GET,
                &format!("{BASE_PATH}/movements?productId={product_id}&page={page}&size={size}"),
                None,
            )
            .await?;
        let mut content = Vec::new();
        if let Some(items) = body.get("content").and_then(Value::as_array) {
            for item in items {
                content.push(
                    parse_ledger_movement(item)
                        .ok_or(LedgerError::Unavailable)?
                        .movement,
                );
            }
        }
        let total_node = if body.get("totalElements").is_some() {
            body.get("totalElements")
        } else {
            body.get("page").and_then(|page| page.get("totalElements"))
        };
        let total = total_node
            .and_then(Value::as_number)
            .and_then(serde_json::Number::as_i64)
            .unwrap_or_else(|| i64::try_from(content.len()).unwrap_or(0));
        // `PageImpl` corrects a total that the last page's content contradicts.
        let offset = i64::from(page) * i64::from(size);
        let total = if !content.is_empty() && offset + i64::from(size) > total {
            offset + i64::try_from(content.len()).unwrap_or(0)
        } else {
            total
        };
        Ok(MovementPage { content, total })
    }

    async fn call(
        &self,
        method: reqwest::Method,
        uri: &str,
        body: Option<String>,
    ) -> Result<Value, LedgerError> {
        let (request_id, traceparent, span) = correlation::outbound(method.as_str());
        let mut request = self
            .http
            .request(method.clone(), format!("{}{uri}", self.base_url))
            .header(reqwest::header::ACCEPT, "application/json")
            .header(correlation::REQUEST_ID_HEADER, request_id)
            .header(correlation::TRACEPARENT_HEADER, traceparent);
        if !self.bearer_token.is_empty() {
            request = request.bearer_auth(&self.bearer_token);
        }
        if let Some(body) = body {
            request = request
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(body);
        }
        let outcome = self.exchange(&method, uri, request).await;
        if let Some(span) = span {
            correlation::end_span(&span, outcome.as_ref().err().map(|_| "error"));
        }
        outcome
    }

    async fn exchange(
        &self,
        method: &reqwest::Method,
        uri: &str,
        request: reqwest::RequestBuilder,
    ) -> Result<Value, LedgerError> {
        let response = match request.send().await {
            Ok(response) => response,
            Err(error) => {
                tracing::warn!("warehouse-service {method} {uri} failed: {error}");
                return Err(LedgerError::Unavailable);
            }
        };
        let status = response.status().as_u16();
        let text = match response.text().await {
            Ok(text) => text,
            Err(error) => {
                tracing::warn!("warehouse-service {method} {uri} failed: {error}");
                return Err(LedgerError::Unavailable);
            }
        };
        if (200..300).contains(&status) {
            if text.trim().is_empty() {
                return Ok(Value::Object(serde_json::Map::new()));
            }
            return serde_json::from_str(&text).map_err(|error| {
                tracing::warn!("warehouse-service {method} {uri} failed: {error}");
                LedgerError::Unavailable
            });
        }
        if status == 404 || status == 409 {
            let error: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            return Err(LedgerError::Rejected {
                status,
                message: error
                    .get("message")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                product_id: error.get("productId").and_then(Value::as_i64),
            });
        }
        let abbreviated: String = if text.chars().count() <= 300 {
            text.clone()
        } else {
            format!("{}...", text.chars().take(300).collect::<String>())
        };
        if status >= 500 {
            tracing::warn!("warehouse-service {method} {uri} answered {status}: {abbreviated}");
        } else {
            tracing::error!(
                "warehouse-service {method} {uri} answered unexpected {status}: {abbreviated}"
            );
        }
        Err(LedgerError::Unavailable)
    }
}

fn long(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) => number.as_i64(),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

fn int(value: &Value) -> Option<i32> {
    long(value).and_then(|v| i32::try_from(v).ok())
}

/// `LedgerMovementDto` read leniently (unknown fields ignored); `None` when a present field has
/// a shape Jackson refuses (the call is then unavailable).
fn parse_ledger_movement(value: &Value) -> Option<LedgerMovement> {
    let optional_long = |name: &str| -> Option<Option<i64>> {
        match value.get(name) {
            None | Some(Value::Null) => Some(None),
            Some(node) => long(node).map(Some),
        }
    };
    let optional_int = |name: &str| -> Option<Option<i32>> {
        optional_long(name).and_then(|v| v.map(i32::try_from).transpose().ok())
    };
    let optional_string = |name: &str| -> Option<Option<String>> {
        match value.get(name) {
            None | Some(Value::Null) => Some(None),
            Some(Value::String(text)) => Some(Some(text.clone())),
            Some(Value::Number(number)) => Some(Some(number.to_string())),
            Some(Value::Bool(flag)) => Some(Some(flag.to_string())),
            Some(_) => None,
        }
    };
    let kind = match value.get("type") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(MOVEMENT_TYPES.iter().find(|t| **t == text)?),
        Some(_) => return None,
    };
    let request_id = match optional_string("requestId")? {
        None => None,
        Some(text) if text.is_empty() => None,
        Some(text) => Some(crate::body::parse_jackson_uuid(&text)?),
    };
    let created_at = match optional_string("createdAt")? {
        None => None,
        Some(text) => Some(parse_local_date_time(&text)?),
    };
    Some(LedgerMovement {
        movement: Movement {
            id: optional_long("id")?,
            product_id: optional_long("productId")?,
            order_id: optional_long("orderId")?,
            kind: kind.copied(),
            delta: optional_int("delta")?,
            quantity_after: optional_int("quantityAfter")?,
            actor: optional_string("actor")?,
            reason: optional_string("reason")?,
            request_id,
            created_at,
        },
        ledger_version: optional_long("ledgerVersion")?,
    })
}

/// `LocalDateTime.parse` (`ISO_LOCAL_DATE_TIME`).
fn parse_local_date_time(text: &str) -> Option<NaiveDateTime> {
    for format in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M"] {
        if let Ok(value) = NaiveDateTime::parse_from_str(text, format) {
            return Some(value);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn movements_parse_like_jackson() {
        let value: Value = serde_json::from_str(
            r#"{"id":3,"productId":9,"orderId":null,"type":"ADMIN_ADJUSTMENT","delta":-2,
            "quantityAfter":8,"actor":"admin","reason":"Count","requestId":"6f1c3f0e-1111-4222-8333-444455556666",
            "createdAt":"2026-11-30T10:00:00.100","ledgerVersion":4,"extra":true}"#,
        )
        .unwrap();
        let parsed = parse_ledger_movement(&value).unwrap();
        assert_eq!(parsed.ledger_version, Some(4));
        assert_eq!(parsed.movement.kind, Some("ADMIN_ADJUSTMENT"));
        let json = crate::json::to_string(&parsed.movement);
        assert_eq!(
            json,
            r#"{"id":3,"productId":9,"orderId":null,"type":"ADMIN_ADJUSTMENT","delta":-2,"quantityAfter":8,"actor":"admin","reason":"Count","requestId":"6f1c3f0e-1111-4222-8333-444455556666","createdAt":"2026-11-30T10:00:00.1"}"#
        );
        let unknown: Value = serde_json::from_str(r#"{"type":"STOLEN"}"#).unwrap();
        assert!(parse_ledger_movement(&unknown).is_none());
    }
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// A one-request HTTP server on a free local port: answers `status` with `body` and returns
    /// the request it read.
    async fn serve(
        status: &'static str,
        body: &'static str,
    ) -> (String, tokio::task::JoinHandle<String>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let handle = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buffer = [0_u8; 4096];
            loop {
                let read = socket.read(&mut buffer).await.unwrap();
                request.extend_from_slice(&buffer[..read]);
                let text = String::from_utf8_lossy(&request).to_string();
                if let Some(end) = text.find("\r\n\r\n") {
                    let length = text[..end]
                        .lines()
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|value| value.trim().parse::<usize>().unwrap())
                        })
                        .unwrap_or(0);
                    if request.len() >= end + 4 + length {
                        break;
                    }
                }
                if read == 0 {
                    break;
                }
            }
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
            socket.shutdown().await.unwrap();
            String::from_utf8(request).unwrap()
        });
        (url, handle)
    }

    fn client(url: &str, token: &str) -> LedgerClient {
        let config = crate::config::Config::from_vars(
            [
                ("SPRING_PROFILES_ACTIVE".to_owned(), "local".to_owned()),
                ("WAREHOUSE_URL".to_owned(), format!("{url}/")),
                ("BACKEND_SERVICE_TOKEN".to_owned(), token.to_owned()),
            ]
            .into(),
        )
        .unwrap();
        LedgerClient::new(&config.warehouse)
    }

    #[tokio::test]
    async fn reservations_send_the_lines_and_read_the_levels() {
        let (url, request) = serve(
            "200 OK",
            r#"{"lines":[{"productId":1,"quantityAfter":4,"ledgerVersion":"7"},{"productId":2}]}"#,
        )
        .await;
        let id = Uuid::nil();
        let lines = client(&url, " test-token ")
            .reserve(id, "alice", &[(1, 2)])
            .await
            .unwrap();
        assert_eq!(
            lines,
            [ReservedLine {
                product_id: 1,
                quantity_after: 4,
                ledger_version: 7,
            }]
        );
        let request = request.await.unwrap();
        assert!(
            request.starts_with("POST /internal/v1/stock/reservations HTTP/1.1\r\n"),
            "{request}"
        );
        let lower = request.to_ascii_lowercase();
        assert!(
            lower.contains("authorization: bearer test-token\r\n"),
            "{request}"
        );
        assert!(lower.contains("content-type: application/json\r\n"));
        assert!(lower.contains("x-request-id: "));
        assert!(
            request.ends_with(
                r#"{"reservationId":"00000000-0000-0000-0000-000000000000","username":"alice","lines":[{"productId":1,"quantity":2}]}"#
            ),
            "{request}"
        );
    }

    #[tokio::test]
    async fn a_blank_token_sends_no_authorization() {
        let (url, request) = serve("204 No Content", "").await;
        client(&url, "  ").release(Uuid::nil()).await.unwrap();
        let request = request.await.unwrap();
        assert!(request.starts_with(
            "POST /internal/v1/stock/reservations/00000000-0000-0000-0000-000000000000/release "
        ));
        assert!(!request.to_ascii_lowercase().contains("authorization:"));
        assert!(!request.to_ascii_lowercase().contains("content-type:"));
    }

    #[tokio::test]
    async fn not_found_and_conflict_are_rejections() {
        let (url, _) = serve(
            "409 Conflict",
            r#"{"message":"Insufficient stock","productId":5}"#,
        )
        .await;
        let error = client(&url, "t").confirm(Uuid::nil(), 1).await.unwrap_err();
        assert_eq!(
            error,
            LedgerError::Rejected {
                status: 409,
                message: Some("Insufficient stock".into()),
                product_id: Some(5),
            }
        );
        assert!(!error.is_not_found());
        let (url, _) = serve("404 Not Found", "not json").await;
        let error = client(&url, "t").delete_item(5).await.unwrap_err();
        assert_eq!(
            error,
            LedgerError::Rejected {
                status: 404,
                message: None,
                product_id: None,
            }
        );
        assert!(error.is_not_found());
    }

    #[tokio::test]
    async fn other_statuses_and_bad_bodies_are_unavailable() {
        for (status, body) in [
            ("500 Internal Server Error", r#"{"message":"boom"}"#),
            ("400 Bad Request", r#"{"message":"bad"}"#),
            ("401 Unauthorized", ""),
            ("200 OK", "{not json"),
        ] {
            let (url, _) = serve(status, body).await;
            assert_eq!(
                client(&url, "t").confirm(Uuid::nil(), 1).await,
                Err(LedgerError::Unavailable),
                "{status}"
            );
        }
        // Nothing listens on the port any more.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        assert_eq!(
            client(&url, "t").delete_item(1).await,
            Err(LedgerError::Unavailable)
        );
    }

    #[tokio::test]
    async fn stock_items_need_both_numbers() {
        let request = CreateStockItemRequest {
            initial_quantity: Some(3),
            actor: Some("admin".into()),
            request_id: Uuid::nil(),
        };
        let (url, sent) = serve("200 OK", r#"{"quantity":3,"ledgerVersion":1}"#).await;
        assert_eq!(
            client(&url, "t").create_item(9, &request).await,
            Ok(StockLevel {
                quantity: 3,
                ledger_version: 1,
            })
        );
        let sent = sent.await.unwrap();
        assert!(sent.starts_with("PUT /internal/v1/stock/items/9 "));
        assert!(sent.ends_with(
            r#"{"initialQuantity":3,"actor":"admin","requestId":"00000000-0000-0000-0000-000000000000"}"#
        ));
        let (url, _) = serve("200 OK", r#"{"quantity":3}"#).await;
        assert_eq!(
            client(&url, "t").create_item(9, &request).await,
            Err(LedgerError::Unavailable)
        );
    }

    #[tokio::test]
    async fn adjustments_return_the_movement() {
        let adjust = AdjustStockRequest {
            product_id: 4,
            delta: -1,
            reason: None,
            request_id: Uuid::nil(),
            actor: "admin".into(),
        };
        let (url, _) = serve(
            "200 OK",
            r#"{"id":1,"type":"ADMIN_ADJUSTMENT","delta":-1,"ledgerVersion":3}"#,
        )
        .await;
        let movement = client(&url, "t").adjust(&adjust).await.unwrap();
        assert_eq!(movement.ledger_version, Some(3));
        assert_eq!(movement.movement.delta, Some(-1));
        let (url, _) = serve("200 OK", r#"{"type":"TELEPORTED"}"#).await;
        assert_eq!(
            client(&url, "t").adjust(&adjust).await,
            Err(LedgerError::Unavailable)
        );
    }

    #[tokio::test]
    async fn movement_pages_correct_a_contradicting_total() {
        let (url, sent) = serve(
            "200 OK",
            r#"{"content":[{"id":1},{"id":2}],"totalElements":50}"#,
        )
        .await;
        let page = client(&url, "t").movements(7, 0, 20).await.unwrap();
        assert_eq!(page.total, 50);
        assert_eq!(page.content.len(), 2);
        assert!(
            sent.await
                .unwrap()
                .starts_with("GET /internal/v1/stock/movements?productId=7&page=0&size=20 ")
        );
        // The last page: the offset plus what it holds.
        let (url, _) = serve(
            "200 OK",
            r#"{"content":[{"id":1}],"page":{"totalElements":10}}"#,
        )
        .await;
        assert_eq!(
            client(&url, "t").movements(7, 2, 20).await.unwrap().total,
            41
        );
        // No total: the content size.
        let (url, _) = serve("200 OK", r#"{"content":[{"id":1},{"id":2}]}"#).await;
        assert_eq!(
            client(&url, "t").movements(7, 0, 20).await.unwrap().total,
            2
        );
        let (url, _) = serve("200 OK", "{}").await;
        assert_eq!(
            client(&url, "t").movements(7, 0, 20).await.unwrap(),
            MovementPage {
                content: vec![],
                total: 0,
            }
        );
        let (url, _) = serve("200 OK", r#"{"content":[{"delta":"x"}]}"#).await;
        assert_eq!(
            client(&url, "t").movements(7, 0, 20).await,
            Err(LedgerError::Unavailable)
        );
    }

    #[test]
    fn errors_map_to_domain_errors() {
        let rejected = |status, message: Option<&str>| LedgerError::Rejected {
            status,
            message: message.map(str::to_owned),
            product_id: None,
        };
        assert_eq!(rejected(409, None).message(), "StockLedgerRejection");
        assert_eq!(rejected(409, Some("short")).message(), "short");
        assert_eq!(LedgerError::Unavailable.message(), UNAVAILABLE);
        assert_eq!(
            DomainError::from(LedgerError::Unavailable),
            DomainError::Unavailable(UNAVAILABLE.into())
        );
        assert_eq!(
            DomainError::from(rejected(404, Some("no item"))),
            DomainError::NotFound("no item".into())
        );
        assert_eq!(
            DomainError::from(rejected(409, None)),
            DomainError::Conflict(String::new())
        );
    }

    #[test]
    fn numbers_are_read_from_numbers_or_strings() {
        assert_eq!(long(&serde_json::json!(5)), Some(5));
        assert_eq!(long(&serde_json::json!(" 6 ")), Some(6));
        assert_eq!(long(&serde_json::json!(1.5)), None);
        assert_eq!(long(&serde_json::json!(true)), None);
        assert_eq!(int(&serde_json::json!(2_147_483_648_i64)), None);
        assert_eq!(int(&serde_json::json!("-3")), Some(-3));
    }

    #[test]
    fn movement_fields_are_lenient_but_typed() {
        let parse = |json: &str| parse_ledger_movement(&serde_json::from_str(json).unwrap());
        let empty = parse("{}").unwrap();
        assert_eq!(empty.movement.kind, None);
        assert_eq!(empty.ledger_version, None);
        let coerced = parse(r#"{"id":"12","actor":42,"reason":true,"requestId":""}"#).unwrap();
        assert_eq!(coerced.movement.id, Some(12));
        assert_eq!(coerced.movement.actor.as_deref(), Some("42"));
        assert_eq!(coerced.movement.reason.as_deref(), Some("true"));
        assert_eq!(coerced.movement.request_id, None);
        for bad in [
            r#"{"type":5}"#,
            r#"{"delta":3000000000}"#,
            r#"{"actor":[]}"#,
            r#"{"requestId":"nope"}"#,
            r#"{"createdAt":"yesterday"}"#,
            r#"{"id":{}}"#,
        ] {
            assert!(parse(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn local_date_times_parse_with_or_without_seconds() {
        let at = |text| parse_local_date_time(text).map(|t| t.to_string());
        assert_eq!(
            at("2026-01-02T03:04").as_deref(),
            Some("2026-01-02 03:04:00")
        );
        assert_eq!(
            at("2026-01-02T03:04:05").as_deref(),
            Some("2026-01-02 03:04:05")
        );
        assert_eq!(
            at("2026-01-02T03:04:05.123456").as_deref(),
            Some("2026-01-02 03:04:05.123456")
        );
        assert_eq!(at("2026-01-02 03:04:05"), None);
        assert_eq!(at("2026-01-02"), None);
        assert_eq!(at("2026-13-02T03:04"), None);
    }
}
