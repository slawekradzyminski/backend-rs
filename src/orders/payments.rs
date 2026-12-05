//! Payments and refunds (`InternalPaymentController`, `InternalPaymentService`,
//! `PaymentSignatureVerifier`, `InternalRefundService`, `CardRefunds`, `OrderCancelledListener`,
//! `RefundBookedListener`, `CardFirstRefundSplitter` and the tender refund legs).
//!
//! payment-service reports final payment results to `POST /internal/v1/orders/{id}/payment`,
//! signed with `X-Payment-Signature: t=<epochSeconds>,v1=<hex>` over `t + "." + rawBody`.
//! Card refunds go the other way as `card-refund.requested` feed events, remembered in
//! `card_refund_requests` so later refunds know what is already on its way back.

use std::collections::BTreeMap;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::Response;
use chrono::Utc;
use hmac::{Hmac, Mac};
use rust_decimal::Decimal;
use serde::Serialize;
use serde_json::{Map, Value};
use sha2::Sha256;
use sqlx::{PgConnection, Row};
use uuid::Uuid;

use crate::AppState;
use crate::body;
use crate::cart::{coupons, gift_cards, loyalty, tax};
use crate::catalog::local_now;
use crate::decimal::ScaledDecimal;
use crate::domain::{DomainError, DomainResult};
use crate::error::{ApiError, ApiResult};
use crate::events::{self, Effects, Event, Kind};
use crate::money;
use crate::notifications::{self, Request};
use crate::validation::Violations;

use super::Order;
use super::internal::InternalOrderDto;
use super::listeners::refund_reference;

const SIGNATURE_HEADER: &str = "x-payment-signature";
const TOLERANCE_SECONDS: i64 = 300;
const NOT_PAYABLE: &str = "Order is not payable";
const DEFAULT_CURRENCY: &str = "USD";

/// `PaymentSignatureVerifier.verify`: a fresh timestamp and any matching `v1`, compared in
/// constant time; a blank secret rejects everything.
fn verify(secret: &str, header: Option<&str>, raw_body: &str, now: i64) -> bool {
    if secret.trim().is_empty() {
        return false;
    }
    let Some(header) = header else { return false };
    let mut timestamp: Option<i64> = None;
    let mut signatures: Vec<Vec<u8>> = Vec::new();
    for part in header.split(',') {
        let Some(eq) = part.find('=').filter(|eq| *eq > 0) else {
            continue;
        };
        let key = crate::validation::trim_controls(&part[..eq]);
        let value = crate::validation::trim_controls(&part[eq + 1..]);
        if key == "t" {
            if timestamp.is_some() {
                return false;
            }
            match parse_i64(value) {
                Some(t) => timestamp = Some(t),
                None => return false,
            }
        } else if key == "v1"
            && let Some(bytes) = parse_hex(value)
            && !bytes.is_empty()
        {
            signatures.push(bytes);
        }
    }
    let Some(timestamp) = timestamp else {
        return false;
    };
    if signatures.is_empty() {
        return false;
    }
    let mut mac =
        <Hmac<Sha256> as hmac::KeyInit>::new_from_slice(secret.as_bytes()).expect("any key length");
    mac.update(format!("{timestamp}.{raw_body}").as_bytes());
    let expected = mac.finalize().into_bytes();
    let mut matched = false;
    for presented in &signatures {
        matched |= bool::from(subtle::ConstantTimeEq::ct_eq(
            &expected[..],
            presented.as_slice(),
        ));
    }
    matched
        && now
            .checked_sub(timestamp)
            .is_some_and(|age| age.unsigned_abs() <= TOLERANCE_SECONDS.unsigned_abs())
}

/// `Long.parseLong`.
fn parse_i64(text: &str) -> Option<i64> {
    let digits = text.strip_prefix(['-', '+']).unwrap_or(text);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

/// `HexFormat.parseHex`: an even number of hex digits.
fn parse_hex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).ok())
        .collect()
}

/// `PaymentResultDto`, bound.
#[derive(Debug, Clone)]
struct PaymentResult {
    request_id: Uuid,
    payment_id: Uuid,
    status: &'static str,
    amount: Decimal,
    currency: Option<String>,
    failure_code: Option<String>,
}

/// The 400 of a payment result that does not bind or validate: a map of field to message.
fn invalid(errors: BTreeMap<String, String>) -> ApiError {
    let errors: Vec<(String, String)> = errors.into_iter().collect();
    ApiError::Validation(errors)
}

fn malformed() -> ApiError {
    invalid(BTreeMap::from([(
        "body".to_owned(),
        "Malformed payment result".to_owned(),
    )]))
}

/// A lenient `UUID`: a canonical string; `""` is null.
fn lenient_uuid(value: &Value) -> Result<Option<Uuid>, ()> {
    match value {
        Value::Null => Ok(None),
        Value::String(text) if text.is_empty() => Ok(None),
        Value::String(text) => body::parse_uuid_lenient(text).map(Some).ok_or(()),
        _ => Err(()),
    }
}

/// A lenient `String`: scalars are coerced to text.
fn lenient_string(value: &Value) -> Result<Option<String>, ()> {
    match value {
        Value::Null => Ok(None),
        Value::String(text) => Ok(Some(text.clone())),
        Value::Bool(flag) => Ok(Some(flag.to_string())),
        Value::Number(number) => Ok(Some(number.to_string())),
        _ => Err(()),
    }
}

/// `objectMapper.readValue(rawBody, PaymentResultDto.class)` and `validator.validate`.
fn parse(raw: &str) -> ApiResult<PaymentResult> {
    let Ok(Value::Object(object)) = serde_json::from_str::<Value>(raw) else {
        return Err(malformed());
    };
    let (mut request_id, mut payment_id, mut status, mut amount, mut currency, mut failure_code) =
        (None, None, None, None, None, None);
    for (key, value) in &object {
        match key.as_str() {
            "requestId" => request_id = lenient_uuid(value).map_err(|()| malformed())?,
            "paymentId" => payment_id = lenient_uuid(value).map_err(|()| malformed())?,
            "status" => {
                status = body::enumeration(value, key, &["CAPTURED", "FAILED"])
                    .map_err(|_| malformed())?;
            }
            "amount" => amount = body::decimal(value, key).map_err(|_| malformed())?,
            "currency" => currency = lenient_string(value).map_err(|()| malformed())?,
            "failureCode" => failure_code = lenient_string(value).map_err(|()| malformed())?,
            _ => {}
        }
    }
    let mut errors = BTreeMap::new();
    if request_id.is_none() {
        errors.insert("requestId".into(), "requestId is required".into());
    }
    if payment_id.is_none() {
        errors.insert("paymentId".into(), "paymentId is required".into());
    }
    if status.is_none() {
        errors.insert("status".into(), "status is required".into());
    }
    match &amount {
        None => {
            errors.insert("amount".into(), "amount is required".into());
        }
        Some(value) if value.signum() < 0 => {
            errors.insert("amount".into(), "amount must not be negative".into());
        }
        Some(value) if !value.fits_digits(8, 2) => {
            errors.insert(
                "amount".into(),
                "amount must have at most 2 decimal places".into(),
            );
        }
        Some(_) => {}
    }
    if let Some(code) = &currency
        && !(code.len() == 3 && code.bytes().all(|b| b.is_ascii_uppercase()))
    {
        errors.insert(
            "currency".into(),
            "currency must be a three-letter ISO code".into(),
        );
    }
    if let Some(code) = &failure_code
        && code.encode_utf16().count() > 64
    {
        errors.insert(
            "failureCode".into(),
            "failureCode must be at most 64 characters".into(),
        );
    }
    if !errors.is_empty() {
        return Err(invalid(errors));
    }
    Ok(PaymentResult {
        request_id: request_id.unwrap_or_default(),
        payment_id: payment_id.unwrap_or_default(),
        status: status.unwrap_or("FAILED"),
        amount: amount.as_ref().map_or(Decimal::ZERO, money::from_scaled),
        currency,
        failure_code,
    })
}

/// `PaymentResultResponseDto`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct PaymentResultResponse {
    order_id: i64,
    order_status: String,
}

/// `consumes = application/json`: the content type must be compatible with it.
fn check_content_type(headers: &HeaderMap) -> ApiResult<()> {
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(|value| {
            value
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
        });
    match content_type.as_deref() {
        Some("application/json") => Ok(()),
        Some(other) if !other.is_empty() => Err(ApiError::Custom(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            format!("Content type {other} is not supported"),
        )),
        _ => Err(ApiError::Custom(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "Content type application/octet-stream is not supported".into(),
        )),
    }
}

/// `POST /internal/v1/orders/{id}/payment` (payment caller).
pub(crate) async fn payment_result(
    State(state): State<AppState>,
    uri: Uri,
    headers: HeaderMap,
    bytes: Bytes,
) -> ApiResult<Response> {
    let order_id = super::internal::order_id(&uri)?;
    check_content_type(&headers)?;
    if bytes.is_empty() {
        return Err(ApiError::Unreadable("error".into(), body::MISSING.into()));
    }
    let raw = String::from_utf8_lossy(&bytes);
    let signature = headers
        .get(SIGNATURE_HEADER)
        .and_then(|value| value.to_str().ok());
    if !verify(
        state.config.payment_webhook_secret.expose(),
        signature,
        &raw,
        Utc::now().timestamp(),
    ) {
        return Err(ApiError::custom(
            StatusCode::UNAUTHORIZED,
            "Invalid payment signature",
        ));
    }
    let result = parse(&raw)?;
    let response = apply(&state, order_id, &result).await?;
    crate::users::json(&headers, &response)
}

/// `InternalPaymentService.apply`: the order locked, each request id handled once.
async fn apply(
    state: &AppState,
    order_id: i64,
    result: &PaymentResult,
) -> DomainResult<PaymentResultResponse> {
    if result.status == "FAILED"
        && result
            .failure_code
            .as_deref()
            .is_none_or(|code| code.chars().all(char::is_whitespace))
    {
        return Err(DomainError::Invalid(
            "failureCode is required for FAILED payments".into(),
        ));
    }
    let mut tx = state.pool.begin().await?;
    let mut order = super::get(&mut tx, order_id, true).await?;
    let previous = sqlx::query(
        "SELECT order_id, payment_id, status, order_status FROM payment_notifications \
         WHERE request_id = $1",
    )
    .bind(result.request_id)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(previous) = previous {
        let same = previous.try_get::<i64, _>("order_id")? == order_id
            && previous.try_get::<Uuid, _>("payment_id")? == result.payment_id
            && previous.try_get::<String, _>("status")? == result.status;
        if !same {
            return Err(DomainError::Conflict(
                "requestId already used with a different payment result".into(),
            ));
        }
        return Ok(PaymentResultResponse {
            order_id,
            order_status: previous.try_get("order_status")?,
        });
    }
    let mut effects = Effects::default();
    if result.status == "CAPTURED" {
        capture(state, &mut tx, &mut effects, &mut order, result).await?;
    } else {
        fail(state, &mut tx, &mut effects, &order, result).await?;
    }
    sqlx::query(
        "INSERT INTO payment_notifications (request_id, order_id, payment_id, status, \
         order_status, created_at) VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind(result.request_id)
    .bind(order_id)
    .bind(result.payment_id)
    .bind(result.status)
    .bind(&order.status)
    .bind(Utc::now())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    effects.run(state).await;
    Ok(PaymentResultResponse {
        order_id,
        order_status: order.status,
    })
}

/// `money`: two decimals, half up, plain.
fn plain_money(amount: Decimal) -> String {
    money::set_scale(amount, 2).to_string()
}

async fn captured_payment(
    conn: &mut PgConnection,
    order_id: i64,
) -> DomainResult<Option<(Uuid, Decimal)>> {
    Ok(sqlx::query_as(
        "SELECT payment_id, amount FROM order_payments WHERE order_id = $1 AND status = 'CAPTURED' \
         ORDER BY id LIMIT 1",
    )
    .bind(order_id)
    .fetch_optional(&mut *conn)
    .await?)
}

async fn payment_known(conn: &mut PgConnection, payment_id: Uuid) -> DomainResult<bool> {
    Ok(
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM order_payments WHERE payment_id = $1)")
            .bind(payment_id)
            .fetch_one(&mut *conn)
            .await?,
    )
}

async fn record_payment(
    conn: &mut PgConnection,
    order_id: i64,
    result: &PaymentResult,
) -> DomainResult<()> {
    sqlx::query(
        "INSERT INTO order_payments (order_id, payment_id, status, amount, currency, \
         failure_code, created_at) VALUES ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(order_id)
    .bind(result.payment_id)
    .bind(result.status)
    .bind(money::set_scale(result.amount, 2))
    .bind(result.currency.as_deref().unwrap_or(DEFAULT_CURRENCY))
    .bind(if result.status == "FAILED" {
        result.failure_code.clone()
    } else {
        None
    })
    .bind(Utc::now())
    .execute(&mut *conn)
    .await?;
    Ok(())
}

fn email_request_id(result: &PaymentResult) -> Uuid {
    crate::json::name_uuid_from_bytes(format!("payment-result:{}", result.request_id).as_bytes())
}

/// CAPTURED: a PENDING order whose amount due matches becomes PAID.
async fn capture(
    state: &AppState,
    conn: &mut PgConnection,
    effects: &mut Effects,
    order: &mut Order,
    result: &PaymentResult,
) -> DomainResult<()> {
    if let Some((payment_id, _)) = captured_payment(conn, order.id).await? {
        if payment_id == result.payment_id {
            return Ok(());
        }
        return Err(DomainError::Conflict(NOT_PAYABLE.into()));
    }
    if order.status != "PENDING" || payment_known(conn, result.payment_id).await? {
        return Err(DomainError::Conflict(NOT_PAYABLE.into()));
    }
    let due = order.amount_due();
    if result.amount != due {
        return Err(DomainError::Unprocessable(format!(
            "Payment amount {} does not match the amount due {}",
            plain_money(result.amount),
            plain_money(due)
        )));
    }
    order.status = "PAID".into();
    super::lifecycle::save(conn, order).await?;
    let currency = result
        .currency
        .clone()
        .unwrap_or_else(|| DEFAULT_CURRENCY.to_owned());
    record_payment(conn, order.id, result).await?;
    events::publish(
        conn,
        effects,
        Event::order(
            Kind::OrderPaid,
            &order.facts(),
            [("paymentId", Value::String(result.payment_id.to_string()))],
        ),
    )
    .await?;
    notifications::request(
        state,
        conn,
        effects,
        Request::new(
            Some(email_request_id(result)),
            &order.username,
            "PAYMENT_RECEIVED",
            &[
                ("orderId", order.id.to_string()),
                ("amount", plain_money(result.amount)),
                ("currency", currency),
            ],
        ),
    )
    .await
}

/// FAILED: the order stays as it is; a PENDING one gets `payment.failed` and an email.
async fn fail(
    state: &AppState,
    conn: &mut PgConnection,
    effects: &mut Effects,
    order: &Order,
    result: &PaymentResult,
) -> DomainResult<()> {
    if payment_known(conn, result.payment_id).await? {
        return Ok(());
    }
    record_payment(conn, order.id, result).await?;
    if order.status == "PENDING" {
        let code = result.failure_code.clone().unwrap_or_default();
        events::publish(
            conn,
            effects,
            Event::order(
                Kind::PaymentFailed,
                &order.facts(),
                [
                    ("paymentId", Value::String(result.payment_id.to_string())),
                    ("failureCode", Value::String(code.clone())),
                ],
            ),
        )
        .await?;
        notifications::request(
            state,
            conn,
            effects,
            Request::new(
                Some(email_request_id(result)),
                &order.username,
                "PAYMENT_FAILED",
                &[("orderId", order.id.to_string()), ("failureCode", code)],
            ),
        )
        .await?;
    }
    Ok(())
}

/// `CardRefunds.cardRefunded`.
async fn card_refunded(conn: &mut PgConnection, order_id: i64) -> DomainResult<Decimal> {
    Ok(sqlx::query_scalar(
        "SELECT COALESCE(SUM(amount), 0) FROM card_refund_requests WHERE order_id = $1",
    )
    .bind(order_id)
    .fetch_one(&mut *conn)
    .await?)
}

/// `CardRefunds.request`: the request row and its `card-refund.requested` event.
#[expect(
    clippy::too_many_arguments,
    reason = "the fields of the refund request"
)]
async fn request_card_refund(
    conn: &mut PgConnection,
    effects: &mut Effects,
    order_id: i64,
    username: Option<&str>,
    payment_id: Uuid,
    request_id: Uuid,
    amount: Decimal,
    reason: Option<&str>,
) -> DomainResult<()> {
    sqlx::query(
        "INSERT INTO card_refund_requests (request_id, order_id, payment_id, amount, reason, \
         created_at) VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind(request_id)
    .bind(order_id)
    .bind(payment_id)
    .bind(amount)
    .bind(reason)
    .bind(Utc::now())
    .execute(&mut *conn)
    .await?;
    let mut data = Map::new();
    data.insert("requestId".into(), Value::String(request_id.to_string()));
    data.insert("orderId".into(), Value::from(order_id));
    data.insert("amount".into(), events::decimal(amount));
    data.insert(
        "reason".into(),
        reason.map_or(Value::Null, |reason| Value::String(reason.to_owned())),
    );
    events::publish(
        conn,
        effects,
        Event::data(Kind::CardRefundRequested, username, Some(order_id), data),
    )
    .await
}

/// The id of the card refund a cancellation requests, at most one per order.
pub(crate) fn cancellation_request_id(order_id: i64) -> Uuid {
    crate::json::name_uuid_from_bytes(format!("cancel:{order_id}").as_bytes())
}

/// `OrderCancelledListener`: refunds what is left of a captured card payment, once per order.
pub(crate) async fn refund_cancelled(
    conn: &mut PgConnection,
    effects: &mut Effects,
    event: &Event,
) -> DomainResult<()> {
    let Some(order_id) = event.order_id else {
        return Ok(());
    };
    let Some((payment_id, amount)) = captured_payment(conn, order_id).await? else {
        return Ok(());
    };
    let request_id = cancellation_request_id(order_id);
    let requested: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM card_refund_requests WHERE request_id = $1)",
    )
    .bind(request_id)
    .fetch_one(&mut *conn)
    .await?;
    if requested {
        return Ok(());
    }
    let refundable = amount - card_refunded(conn, order_id).await?;
    if refundable > Decimal::ZERO {
        request_card_refund(
            conn,
            effects,
            order_id,
            event.username.as_deref(),
            payment_id,
            request_id,
            refundable,
            Some("Order cancelled"),
        )
        .await?;
    }
    Ok(())
}

/// `RefundBookedListener` with `CardFirstRefundSplitter`: the card first, up to what is still
/// refundable on the captured payment, then the gift card, then loyalty points.
pub(crate) async fn split_refund(
    conn: &mut PgConnection,
    effects: &mut Effects,
    event: &Event,
    request_id: Uuid,
) -> DomainResult<()> {
    let order_id = event.order_id.unwrap_or_default();
    let amount: Decimal = event
        .data
        .get("amount")
        .map(Value::to_string)
        .and_then(|text| text.parse().ok())
        .unwrap_or_default();
    let order = super::get_with(conn, order_id, super::Items::Lazy).await?;
    let reference: Option<String> =
        sqlx::query_scalar("SELECT reference FROM order_refunds WHERE request_id = $1")
            .bind(request_id)
            .fetch_optional(&mut *conn)
            .await?;
    let captured = captured_payment(conn, order_id).await?;
    let card_refundable = match captured {
        Some((_, paid)) => (paid - card_refunded(conn, order_id).await?).max(Decimal::ZERO),
        None => Decimal::ZERO,
    };
    let amount = money::set_scale(amount, 2);
    let card = amount
        .min(money::set_scale(card_refundable, 2))
        .max(Decimal::ZERO);
    let mut remaining = amount - card;
    let mut gift_card = Decimal::ZERO;
    if remaining > Decimal::ZERO {
        let taken = gift_cards::restorable(conn, &order)
            .await?
            .min(remaining)
            .max(Decimal::ZERO);
        gift_card = money::set_scale(taken, 2).max(Decimal::ZERO).min(remaining);
        remaining -= gift_card;
    }
    let mut points = Decimal::ZERO;
    if remaining > Decimal::ZERO {
        let taken = loyalty::value_of(loyalty::restorable_points(conn, &order).await?)
            .min(remaining)
            .max(Decimal::ZERO);
        points = money::set_scale(taken, 2).max(Decimal::ZERO).min(remaining);
    }
    if card > Decimal::ZERO
        && let Some((payment_id, _)) = captured
    {
        request_card_refund(
            conn,
            effects,
            order_id,
            Some(&order.username),
            payment_id,
            request_id,
            card,
            reference.as_deref(),
        )
        .await?;
    }
    let reference = refund_reference(request_id);
    if gift_card > Decimal::ZERO {
        gift_cards::restore(conn, &order, money::set_scale(gift_card, 2), &reference).await?;
    }
    if points > Decimal::ZERO {
        loyalty::restore_redeemed(conn, &order, loyalty::points_for(points), &reference).await?;
    }
    Ok(())
}

/// `OrderRefundDto`, validated.
struct RefundRequest {
    request_id: Uuid,
    amount: Decimal,
    reference: String,
}

fn bind_refund(headers: &HeaderMap, bytes: &[u8]) -> ApiResult<RefundRequest> {
    let object = body::read_object(headers, bytes)?;
    let (mut request_id, mut amount, mut reference): (
        Option<Uuid>,
        Option<ScaledDecimal>,
        Option<String>,
    ) = (None, None, None);
    for (key, value) in &object.fields {
        match key.as_str() {
            "requestId" => request_id = body::uuid(value, key)?,
            "amount" => amount = body::decimal(value, key)?,
            "reference" => reference = body::string(value, key)?,
            _ => {}
        }
    }
    let mut v = Violations::new();
    if request_id.is_none() {
        v.add("requestId", "NotNull", "requestId is required");
    }
    match &amount {
        None => v.add("amount", "NotNull", "amount is required"),
        Some(value) => {
            if value
                .compare(&ScaledDecimal::parse("0.01").expect("a constant decimal"))
                .is_lt()
            {
                v.add("amount", "DecimalMin", "amount must be at least 0.01");
            }
            if !value.fits_digits(8, 2) {
                v.add(
                    "amount",
                    "Digits",
                    "amount must have at most 2 decimal places",
                );
            }
        }
    }
    v.field("reference", reference.as_deref())
        .not_blank("reference is required")
        .size_max(255, "reference must be at most 255 characters");
    v.finish()?;
    Ok(RefundRequest {
        request_id: request_id.unwrap_or_default(),
        amount: amount.as_ref().map_or(Decimal::ZERO, money::from_scaled),
        reference: crate::validation::trim_controls(&reference.unwrap_or_default()).to_owned(),
    })
}

/// `POST /internal/v1/orders/{id}/refunds` (`InternalRefundService.refund`): books a refund of a
/// delivered order; a replayed request id returns the order unchanged.
pub(crate) async fn refund(
    State(state): State<AppState>,
    uri: Uri,
    headers: HeaderMap,
    bytes: Bytes,
) -> ApiResult<Response> {
    let order_id = super::internal::order_id(&uri)?;
    let request = bind_refund(&headers, &bytes)?;
    let mut tx = state.pool.begin().await?;
    let mut order = super::get(&mut tx, order_id, true).await?;
    let previous: Option<(i64, Decimal)> =
        sqlx::query_as("SELECT order_id, amount FROM order_refunds WHERE request_id = $1")
            .bind(request.request_id)
            .fetch_optional(&mut *tx)
            .await?;
    if let Some((previous_order, previous_amount)) = previous {
        if previous_order != order_id || previous_amount != request.amount {
            return Err(DomainError::Conflict(
                "requestId already used with a different refund".into(),
            )
            .into());
        }
        return crate::users::json(&headers, &InternalOrderDto::from(&order));
    }
    if order.status != "DELIVERED" {
        return Err(DomainError::Conflict(format!(
            "Only delivered orders can be refunded; order is {}",
            order.status
        ))
        .into());
    }
    let refundable = order.total_amount - order.refunded_amount;
    if request.amount > refundable {
        return Err(DomainError::Conflict(format!(
            "Refund of {} exceeds the refundable amount of {refundable}",
            request.amount
        ))
        .into());
    }
    sqlx::query(
        "INSERT INTO order_refunds (order_id, request_id, amount, reference, created_at, \
         tax_amount) VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind(order_id)
    .bind(request.request_id)
    .bind(request.amount)
    .bind(&request.reference)
    .bind(local_now())
    .bind(order.tax_rate.map(|rate| tax::tax_in(request.amount, rate)))
    .execute(&mut *tx)
    .await?;
    order.refunded_amount += request.amount;
    if order.refunded_amount == order.total_amount {
        coupons::release_redemption(&mut tx, order_id).await?;
    }
    super::lifecycle::save(&mut tx, &mut order).await?;
    let mut effects = Effects::default();
    events::publish(
        &mut tx,
        &mut effects,
        Event::order(
            Kind::RefundBooked,
            &order.facts(),
            [
                ("amount", events::decimal(request.amount)),
                ("requestId", Value::String(request.request_id.to_string())),
            ],
        ),
    )
    .await?;
    tx.commit().await?;
    effects.run(&state).await;
    crate::users::json(&headers, &InternalOrderDto::from(&order))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sign(secret: &str, t: i64, body: &str) -> String {
        let mut mac = <Hmac<Sha256> as hmac::KeyInit>::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(format!("{t}.{body}").as_bytes());
        let hex: String = mac
            .finalize()
            .into_bytes()
            .iter()
            .fold(String::new(), |mut out, b| {
                use std::fmt::Write;
                let _ = write!(out, "{b:02x}");
                out
            });
        format!("t={t},v1={hex}")
    }

    #[test]
    fn signatures_follow_the_verifier() {
        let header = sign("s", 1000, "{}");
        assert!(verify("s", Some(&header), "{}", 1100));
        assert!(!verify("s", Some(&header), "{}", 1400));
        assert!(!verify("", Some(&header), "{}", 1000));
        assert!(!verify("s", Some(&header), "{ }", 1000));
        assert!(verify("s", Some(&format!("v1=00,{header}")), "{}", 1000));
        assert!(!verify("s", Some(&format!("t=1,{header}")), "{}", 1000));
        assert!(!verify("s", None, "{}", 1000));
    }

    #[test]
    fn results_bind_leniently() {
        let parsed = parse(
            r#"{"requestId":"6f1c7a1e-0000-4000-8000-000000000001","paymentId":"6f1c7a1e-0000-4000-8000-000000000002","status":"CAPTURED","amount":"12.5"}"#,
        )
        .unwrap();
        assert_eq!(parsed.amount.to_string(), "12.5");
        assert_eq!(parse("[]").unwrap_err(), malformed());
        let ApiError::Validation(errors) = parse(r#"{"amount":-1,"currency":"usd"}"#).unwrap_err()
        else {
            panic!()
        };
        let fields: Vec<&str> = errors.iter().map(|(f, _)| f.as_str()).collect();
        assert_eq!(
            fields,
            ["amount", "currency", "paymentId", "requestId", "status"]
        );
    }
    fn json_headers() -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("application/json"),
        );
        headers
    }

    /// The validation map of a rejected body.
    fn errors<T>(result: ApiResult<T>) -> Vec<(String, String)> {
        match result {
            Err(crate::error::ApiError::Validation(errors)) => errors,
            Err(other) => panic!("expected a validation error, got {other:?}"),
            Ok(_) => panic!("expected a validation error, the body was accepted"),
        }
    }

    fn fields(errors: &[(String, String)]) -> Vec<&str> {
        errors.iter().map(|(field, _)| field.as_str()).collect()
    }

    const REQUEST: &str = "6f1c7a1e-0000-4000-8000-000000000001";
    const PAYMENT: &str = "6f1c7a1e-0000-4000-8000-000000000002";

    fn result(extra: &str) -> String {
        format!(
            r#"{{"requestId":"{REQUEST}","paymentId":"{PAYMENT}","status":"CAPTURED","amount":10{extra}}}"#
        )
    }

    #[test]
    fn signature_headers_are_parsed_leniently() {
        let header = sign("s", 1000, "{}");
        let v1 = header.split_once(",v1=").unwrap().1;
        assert!(verify(
            "s",
            Some(&format!(" t = 1000 , v1 = {v1} ")),
            "{}",
            1000
        ));
        assert!(verify("s", Some(&format!("v1={v1},t=1000")), "{}", 1000));
        assert!(verify(
            "s",
            Some(&format!("t=1000,v1={},junk,=x,v2=ab", v1.to_uppercase())),
            "{}",
            1000
        ));
        assert!(verify("s", Some(&format!("t=+1000,v1={v1}")), "{}", 1000));
        // Exactly at the tolerance on either side.
        assert!(verify("s", Some(&header), "{}", 700));
        assert!(verify("s", Some(&header), "{}", 1300));
        assert!(!verify("s", Some(&header), "{}", 1301));
        assert!(!verify("s", Some(&header), "{}", 699));
    }

    #[test]
    fn incomplete_or_ambiguous_headers_fail() {
        let header = sign("s", 1000, "{}");
        let v1 = header.split_once(",v1=").unwrap().1;
        for bad in [
            String::new(),
            format!("v1={v1}"),
            "t=1000".to_owned(),
            format!("t=abc,v1={v1}"),
            format!("t=1000,v1={}", &v1[1..]),
            format!("t=1000,v1=zz{}", &v1[2..]),
            "t=1000,v1=".to_owned(),
            format!("t=1000,t=1000,v1={v1}"),
        ] {
            assert!(!verify("s", Some(&bad), "{}", 1000), "{bad}");
        }
        assert!(!verify("   ", Some(&header), "{}", 1000));
        assert!(!verify("other", Some(&header), "{}", 1000));
    }

    #[test]
    fn extreme_timestamps_are_rejected_without_overflow() {
        let header = sign("s", i64::MIN, "{}");
        assert!(!verify("s", Some(&header), "{}", 1000));
    }

    #[test]
    fn hex_and_longs_parse() {
        assert_eq!(parse_hex(""), Some(vec![]));
        assert_eq!(parse_hex("00ffA0"), Some(vec![0, 255, 160]));
        assert_eq!(parse_hex("abc"), None);
        assert_eq!(parse_hex("+f"), None);
        assert_eq!(parse_hex("éé"), None);
        assert_eq!(parse_i64("-5"), Some(-5));
        assert_eq!(parse_i64("+5"), Some(5));
        assert_eq!(parse_i64("9223372036854775808"), None);
        assert_eq!(parse_i64(" 5"), None);
        assert_eq!(parse_i64("-"), None);
    }

    #[test]
    fn results_coerce_scalars_and_ignore_unknown_fields() {
        let parsed = parse(&result(r#","currency":"EUR","failureCode":42,"extra":[1]"#)).unwrap();
        assert_eq!(parsed.status, "CAPTURED");
        assert_eq!(parsed.amount.to_string(), "10");
        assert_eq!(parsed.currency.as_deref(), Some("EUR"));
        assert_eq!(parsed.failure_code.as_deref(), Some("42"));
        assert_eq!(parsed.request_id.to_string(), REQUEST);
        assert_eq!(parsed.payment_id.to_string(), PAYMENT);
        let failed = parse(&format!(
            r#"{{"requestId":"{REQUEST}","paymentId":"{PAYMENT}","status":1,"amount":0,"failureCode":true}}"#
        ))
        .unwrap();
        assert_eq!(failed.status, "FAILED");
        assert_eq!(failed.failure_code.as_deref(), Some("true"));
    }

    #[test]
    fn unreadable_results_are_malformed() {
        for raw in [
            "",
            "null",
            "\"x\"",
            r#"{"requestId":"not-a-uuid"}"#,
            r#"{"requestId":5}"#,
            r#"{"status":"PENDING"}"#,
            r#"{"amount":"ten"}"#,
            r#"{"currency":{}}"#,
            r#"{"failureCode":[]}"#,
        ] {
            assert_eq!(parse(raw).unwrap_err(), malformed(), "{raw}");
        }
        assert_eq!(
            malformed(),
            ApiError::Validation(vec![("body".into(), "Malformed payment result".into())])
        );
    }

    #[test]
    fn result_values_are_validated() {
        assert_eq!(
            errors(parse(&result(".001"))),
            [(
                "amount".to_owned(),
                "amount must have at most 2 decimal places".to_owned()
            )]
        );
        assert_eq!(
            errors(parse(&result(r#","currency":"EURO""#))),
            [(
                "currency".to_owned(),
                "currency must be a three-letter ISO code".to_owned()
            )]
        );
        assert_eq!(
            errors(parse(&result(&format!(
                r#","failureCode":"{}""#,
                "x".repeat(65)
            )))),
            [(
                "failureCode".to_owned(),
                "failureCode must be at most 64 characters".to_owned()
            )]
        );
        assert!(parse(&result(&format!(r#","failureCode":"{}""#, "x".repeat(64)))).is_ok());
        // An empty id is null, so it is required.
        assert_eq!(
            fields(&errors(parse(&format!(
                r#"{{"requestId":"","paymentId":"{PAYMENT}","status":"CAPTURED","amount":1}}"#
            )))),
            ["requestId"]
        );
    }

    #[test]
    fn only_json_is_consumed() {
        let with = |value: &'static str| {
            let mut headers = HeaderMap::new();
            headers.insert(
                header::CONTENT_TYPE,
                axum::http::HeaderValue::from_static(value),
            );
            check_content_type(&headers)
        };
        assert_eq!(with("application/json"), Ok(()));
        assert_eq!(with("Application/JSON; charset=utf-8"), Ok(()));
        assert_eq!(
            with("text/plain"),
            Err(ApiError::Custom(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "Content type text/plain is not supported".into()
            ))
        );
        assert_eq!(
            check_content_type(&HeaderMap::new()),
            Err(ApiError::Custom(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "Content type application/octet-stream is not supported".into()
            ))
        );
        assert_eq!(with(" ;x=y"), check_content_type(&HeaderMap::new()));
    }

    #[test]
    fn money_and_email_ids() {
        assert_eq!(plain_money("5".parse().unwrap()), "5.00");
        assert_eq!(plain_money("5.005".parse().unwrap()), "5.01");
        let parsed = parse(&result("")).unwrap();
        let id = email_request_id(&parsed);
        assert_eq!(id, email_request_id(&parsed));
        assert_eq!(id.get_version_num(), 3);
        assert_ne!(id, parsed.request_id);
    }

    #[test]
    fn refunds_need_an_id_an_amount_and_a_reference() {
        let bind = |json: &str| bind_refund(&json_headers(), json.as_bytes());
        let request = bind(&format!(
            r#"{{"requestId":"{REQUEST}","amount":"2.50","reference":"  RMA-1 "}}"#
        ))
        .unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(request.amount.to_string(), "2.50");
        assert_eq!(request.reference, "RMA-1");
        assert_eq!(
            errors(bind("{}")),
            [
                ("amount".to_owned(), "amount is required".to_owned()),
                ("reference".to_owned(), "reference is required".to_owned()),
                ("requestId".to_owned(), "requestId is required".to_owned()),
            ]
        );
        assert_eq!(
            errors(bind(&format!(
                r#"{{"requestId":"{REQUEST}","amount":0,"reference":"r"}}"#
            ))),
            [(
                "amount".to_owned(),
                "amount must be at least 0.01".to_owned()
            )]
        );
        assert_eq!(
            errors(bind(&format!(
                r#"{{"requestId":"{REQUEST}","amount":1.001,"reference":"r"}}"#
            ))),
            [(
                "amount".to_owned(),
                "amount must have at most 2 decimal places".to_owned()
            )]
        );
        assert_eq!(
            fields(&errors(bind(&format!(
                r#"{{"requestId":"{REQUEST}","amount":1,"reference":"{}"}}"#,
                "r".repeat(256)
            )))),
            ["reference"]
        );
    }
}
