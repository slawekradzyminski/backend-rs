//! The internal order API of warehouse-service and payment-service (`InternalOrderController`,
//! `InternalOrderService`, `InternalNotificationController`, `InternalNotificationService`).
//! Not in the `OpenAPI` document; guarded by the service token filter (`crate::internal`).

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use chrono::{NaiveDateTime, Utc};
use rust_decimal::Decimal;
use serde::Serialize;
use uuid::Uuid;

use crate::AppState;
use crate::body;
use crate::catalog::PageDto;
use crate::domain::{DomainError, DomainResult};
use crate::error::{ApiError, ApiResult};
use crate::events::Effects;
use crate::notifications::{self, Request};
use crate::params::{self, Query};
use crate::routing::{Access, Routes};
use crate::users::{json, store};
use crate::validation::Violations;

use super::{AddressDto, FULFILMENT_STATES, Order, STATUSES};

const BASE: &str = "/internal/v1/orders";
const MAX_PAGE_SIZE: i64 = 100;

pub(crate) fn routes(routes: &mut Routes) {
    use Access::ServiceToken;
    let item = format!("{BASE}/{{id}}");
    routes
        .route(
            Method::GET,
            &format!("{BASE}/by-reservation/{{reservationId}}"),
            ServiceToken,
            by_reservation,
        )
        .route(Method::GET, &item, ServiceToken, get)
        .route(Method::GET, BASE, ServiceToken, find)
        .route(
            Method::PUT,
            &format!("{item}/fulfilment"),
            ServiceToken,
            fulfilment,
        )
        .route(
            Method::POST,
            &format!("{item}/refunds"),
            ServiceToken,
            super::payments::refund,
        )
        .route(
            Method::POST,
            &format!("{item}/warehouse-cancel"),
            ServiceToken,
            warehouse_cancel,
        )
        .route(
            Method::POST,
            &format!("{item}/payment"),
            ServiceToken,
            super::payments::payment_result,
        )
        .route(
            Method::POST,
            "/internal/v1/notifications",
            ServiceToken,
            notify,
        );
}

/// The `{id}` of `/internal/v1/orders/{id}...`.
pub(crate) fn order_id(uri: &Uri) -> ApiResult<i64> {
    params::long_segment(uri, 4, "id")
}

/// `InternalOrderItemDto`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct InternalOrderItemDto {
    product_id: i64,
    product_name: String,
    category: String,
    quantity: i32,
    #[serde(serialize_with = "crate::money::number")]
    unit_price: Decimal,
}

fn local_date_time<S: serde::Serializer>(
    value: &NaiveDateTime,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&crate::json::format_local_date_time(*value))
}

/// `InternalOrderDto`: every field always present except `reservationExpiresAt`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct InternalOrderDto {
    id: i64,
    username: String,
    status: String,
    fulfilment_state: String,
    #[serde(serialize_with = "crate::money::number")]
    subtotal_amount: Decimal,
    #[serde(serialize_with = "crate::money::number")]
    discount_amount: Decimal,
    #[serde(serialize_with = "crate::money::number")]
    total_amount: Decimal,
    coupon_code: Option<String>,
    #[serde(serialize_with = "crate::money::number")]
    refunded_amount: Decimal,
    #[serde(serialize_with = "crate::money::number")]
    amount_due: Decimal,
    shipping_address: AddressDto,
    items: Vec<InternalOrderItemDto>,
    #[serde(serialize_with = "local_date_time")]
    created_at: NaiveDateTime,
    #[serde(serialize_with = "local_date_time")]
    updated_at: NaiveDateTime,
    #[serde(skip_serializing_if = "Option::is_none")]
    reservation_expires_at: Option<String>,
}

impl InternalOrderDto {
    #[must_use]
    pub(crate) fn from(order: &Order) -> Self {
        InternalOrderDto {
            id: order.id,
            username: order.username.clone(),
            status: order.status.clone(),
            fulfilment_state: order.fulfilment_state.clone(),
            subtotal_amount: order.subtotal_amount.unwrap_or(order.total_amount),
            discount_amount: order.discount_amount,
            total_amount: order.total_amount,
            coupon_code: order.coupon_code.clone(),
            refunded_amount: order.refunded_amount,
            amount_due: order.amount_due(),
            shipping_address: AddressDto::of(order),
            items: order
                .items
                .iter()
                .map(|item| InternalOrderItemDto {
                    product_id: item.product_id,
                    product_name: item.product_name.clone(),
                    category: item.category.clone(),
                    quantity: item.quantity,
                    unit_price: item.price,
                })
                .collect(),
            created_at: order.created_at,
            updated_at: order.updated_at,
            reservation_expires_at: order.reservation_expires_at.map(crate::events::utc_millis),
        }
    }
}

/// `GET /internal/v1/orders/by-reservation/{reservationId}`: the tombstone is committed first,
/// so a 404 is final; when an order exists the tombstone is removed again.
async fn by_reservation(
    State(state): State<AppState>,
    uri: Uri,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let raw = params::segment(&uri, 5);
    let reservation_id = body::parse_jackson_uuid(&raw).ok_or_else(|| {
        ApiError::Argument(format!(
            "Invalid reservationId '{}': must be a valid UUID",
            params::abbreviate(&raw)
        ))
    })?;
    let inserted = sqlx::query(
        "INSERT INTO stock_reservation_claims (reservation_id, created_at) VALUES ($1, $2) \
         ON CONFLICT (reservation_id) DO NOTHING",
    )
    .bind(reservation_id)
    .bind(Utc::now())
    .execute(&state.pool)
    .await?;
    if inserted.rows_affected() == 0 {
        tracing::debug!(
            "Reservation {reservation_id} already has a tombstone from an earlier reaper run"
        );
    }
    let order_id: Option<i64> =
        sqlx::query_scalar("SELECT id FROM orders WHERE stock_reservation_id = $1")
            .bind(reservation_id)
            .fetch_optional(&state.pool)
            .await?;
    let Some(order_id) = order_id else {
        return Err(super::not_found().into());
    };
    sqlx::query("DELETE FROM stock_reservation_claims WHERE reservation_id = $1")
        .bind(reservation_id)
        .execute(&state.pool)
        .await?;
    json(&headers, &serde_json::json!({ "orderId": order_id }))
}

async fn get(State(state): State<AppState>, uri: Uri, headers: HeaderMap) -> ApiResult<Response> {
    let id = order_id(&uri)?;
    let mut conn = state.pool.acquire().await?;
    let order = super::get(&mut conn, id, false).await?;
    json(&headers, &InternalOrderDto::from(&order))
}

/// `@RequestParam List<Long> ids`: comma-separated values, every parameter value.
pub(crate) fn parse_ids(query: &Query) -> ApiResult<Vec<i64>> {
    let raw = query.string("ids").unwrap_or_default();
    let mut ids = Vec::new();
    for part in raw.split(',') {
        if part.is_empty() {
            continue;
        }
        let id = params::parse_long(part).ok_or_else(|| {
            ApiError::Argument(format!(
                "Invalid ids '{}': must be an array",
                params::abbreviate(&raw)
            ))
        })?;
        ids.push(id);
    }
    Ok(ids)
}

/// `GET /internal/v1/orders`: `?ids=` (at most 100, sorted by id), otherwise a page of orders
/// in a status and fulfilment state, oldest first.
async fn find(State(state): State<AppState>, uri: Uri, headers: HeaderMap) -> ApiResult<Response> {
    let query = Query::of(&uri);
    let mut conn = state.pool.acquire().await?;
    if !query.values("ids").is_empty() {
        let mut ids = parse_ids(&query)?;
        if i64::try_from(ids.len()).unwrap_or(i64::MAX) > MAX_PAGE_SIZE {
            return Err(
                DomainError::Invalid(format!("At most {MAX_PAGE_SIZE} ids are allowed")).into(),
            );
        }
        ids.sort_unstable();
        ids.dedup();
        let orders = super::find_all(&mut conn, &ids).await?;
        let body: Vec<InternalOrderDto> = orders.iter().map(InternalOrderDto::from).collect();
        return json(&headers, &body);
    }
    let status = query.enumeration("status", &STATUSES)?.unwrap_or("PAID");
    let fulfilment = query
        .enumeration("fulfilment", &FULFILMENT_STATES)?
        .unwrap_or("NONE");
    let page = query.int("page", 0)?.max(0);
    let size = i64::from(query.int("size", 20)?).clamp(1, MAX_PAGE_SIZE);
    let total: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM orders WHERE status = $1 AND fulfilment_state = $2",
    )
    .bind(status)
    .bind(fulfilment)
    .fetch_one(&mut *conn)
    .await?;
    let ids: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM orders WHERE status = $1 AND fulfilment_state = $2 \
         ORDER BY created_at ASC, id ASC LIMIT $3 OFFSET $4",
    )
    .bind(status)
    .bind(fulfilment)
    .bind(size)
    .bind(i64::from(page) * size)
    .fetch_all(&mut *conn)
    .await?;
    let orders = super::find_all(&mut conn, &ids).await?;
    let size = i32::try_from(size).unwrap_or(1);
    json(
        &headers,
        &PageDto::new(
            orders.iter().map(InternalOrderDto::from).collect(),
            page,
            size,
            total,
        ),
    )
}

/// `PUT /internal/v1/orders/{id}/fulfilment` with `{"state": ...}`.
async fn fulfilment(
    State(state): State<AppState>,
    uri: Uri,
    headers: HeaderMap,
    bytes: Bytes,
) -> ApiResult<Response> {
    let id = order_id(&uri)?;
    let object = body::read_object(&headers, &bytes)?;
    let mut target = None;
    for (key, value) in &object.fields {
        if key == "state" {
            target = body::enumeration(value, key, &FULFILMENT_STATES)?;
        }
    }
    if target.is_none() {
        return Err(ApiError::Validation(vec![(
            "state".into(),
            "state is required".into(),
        )]));
    }
    let order = super::lifecycle::apply_fulfilment(&state, id, target).await?;
    json(&headers, &InternalOrderDto::from(&order))
}

async fn warehouse_cancel(
    State(state): State<AppState>,
    uri: Uri,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let id = order_id(&uri)?;
    let order = super::lifecycle::cancel_for_warehouse(&state, id).await?;
    json(&headers, &InternalOrderDto::from(&order))
}

const WAREHOUSE_TEMPLATES: [&str; 5] = [
    "ORDER_SHIPPED",
    "ORDER_DELIVERED",
    "RETURN_UPDATED",
    "SHIPMENT_OUT_FOR_DELIVERY",
    "SHIPMENT_DELIVERY_FAILED",
];

/// `InternalNotificationDto`, validated.
struct NotificationRequest {
    request_id: Uuid,
    username: String,
    template: &'static str,
    properties: Vec<(String, String)>,
}

fn bind_notification(headers: &HeaderMap, bytes: &[u8]) -> ApiResult<NotificationRequest> {
    let object = body::read_object(headers, bytes)?;
    let (mut request_id, mut username, mut template, mut properties) = (None, None, None, None);
    for (key, value) in &object.fields {
        match key.as_str() {
            "requestId" => request_id = body::uuid(value, key)?,
            "username" => username = body::string(value, key)?,
            "template" => template = body::enumeration(value, key, &crate::email::TEMPLATES)?,
            "properties" => {
                properties = match value {
                    serde_json::Value::Null => None,
                    serde_json::Value::Object(map) => {
                        let mut entries = Vec::new();
                        for (name, value) in map {
                            let path = format!("properties.{name}");
                            if let Some(text) = body::string(value, &path)? {
                                entries.push((name.clone(), text));
                            }
                        }
                        Some(entries)
                    }
                    _ => return Err(body::mismatch(key, "Invalid value")),
                };
            }
            _ => {}
        }
    }
    let mut v = Violations::new();
    if request_id.is_none() {
        v.add("requestId", "NotNull", "requestId is required");
    }
    v.field("username", username.as_deref())
        .not_blank("username is required");
    if template.is_none() {
        v.add("template", "NotNull", "template is required");
    }
    if properties.as_ref().is_some_and(|p| p.len() > 20) {
        v.add("properties", "Size", "at most 20 properties are allowed");
    }
    v.finish()?;
    Ok(NotificationRequest {
        request_id: request_id.unwrap_or_default(),
        username: username.unwrap_or_default(),
        template: template.unwrap_or("GENERIC"),
        properties: properties.unwrap_or_default(),
    })
}

/// `POST /internal/v1/notifications`: 202; a repeated request id is a no-op.
async fn notify(
    State(state): State<AppState>,
    headers: HeaderMap,
    bytes: Bytes,
) -> ApiResult<Response> {
    let request = bind_notification(&headers, &bytes)?;
    queue_notification(&state, request).await?;
    Ok(StatusCode::ACCEPTED.into_response())
}

async fn queue_notification(state: &AppState, request: NotificationRequest) -> DomainResult<()> {
    if !WAREHOUSE_TEMPLATES.contains(&request.template) {
        return Err(DomainError::Invalid(
            "template must be ORDER_SHIPPED, ORDER_DELIVERED, RETURN_UPDATED, \
             SHIPMENT_OUT_FOR_DELIVERY or SHIPMENT_DELIVERY_FAILED"
                .into(),
        ));
    }
    notifications::validate(request.template, &request.properties)?;
    let mut tx = state.pool.begin().await?;
    if store::find_by_username(&mut tx, &request.username)
        .await?
        .is_none()
    {
        return Err(DomainError::NotFound("User not found".into()));
    }
    if notifications::email_recorded(&mut tx, request.request_id).await? {
        return Ok(());
    }
    let mut effects = Effects::default();
    let NotificationRequest {
        request_id,
        username,
        template,
        properties,
    } = request;
    notifications::request(
        state,
        &mut tx,
        &mut effects,
        Request {
            request_id: Some(request_id),
            username,
            template,
            properties,
        },
    )
    .await?;
    tx.commit().await?;
    effects.run(state).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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

    use crate::orders::tests::{d, order};

    #[test]
    fn internal_orders_always_carry_the_amounts() {
        let mut order = order();
        order.coupon_code = None;
        order.gift_card_amount = Some(d("5.00"));
        let json = crate::json::to_string(&InternalOrderDto::from(&order));
        assert_eq!(
            json,
            concat!(
                r#"{"id":10,"username":"client","status":"DELIVERED","fulfilmentState":"NONE","#,
                r#""subtotalAmount":25.00,"discountAmount":0.00,"totalAmount":25.00,"couponCode":null,"#,
                r#""refundedAmount":0.00,"amountDue":20.00,"#,
                r#""shippingAddress":{"street":"Main 1","city":"Town","state":"ST","zipCode":"12-345","country":"PL"},"#,
                r#""items":[{"productId":7,"productName":"Product 7","category":"Home","quantity":2,"unitPrice":10.00},"#,
                r#"{"productId":3,"productName":"Product 3","category":"Home","quantity":1,"unitPrice":5.00}],"#,
                r#""createdAt":"2026-01-02T03:04:05","updatedAt":"2026-01-02T03:04:05"}"#
            )
        );
    }

    #[test]
    fn id_lists_are_comma_separated_longs() {
        let ids = |q: &str| parse_ids(&Query::of(&format!("/x?{q}").parse::<Uri>().unwrap()));
        assert_eq!(ids("ids=3,1,2").unwrap(), [3, 1, 2]);
        assert_eq!(ids("ids=,5,,").unwrap(), [5]);
        assert_eq!(ids("ids=").unwrap(), Vec::<i64>::new());
        assert_eq!(ids("").unwrap(), Vec::<i64>::new());
        assert_eq!(
            ids("ids=1,x"),
            Err(ApiError::Argument(
                "Invalid ids '1,x': must be an array".into()
            ))
        );
        assert_eq!(
            order_id(&"/internal/v1/orders/9".parse().unwrap()).unwrap(),
            9
        );
    }

    #[test]
    fn notifications_need_an_id_a_user_and_a_template() {
        let bind = |json: &str| bind_notification(&json_headers(), json.as_bytes());
        let request = bind(
            r#"{"requestId":"6f1c7a1e-0000-4000-8000-000000000001","username":"bob",
                "template":"GENERIC","properties":{"a":"1","skip":null}}"#,
        )
        .unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(request.username, "bob");
        assert_eq!(request.template, "GENERIC");
        assert_eq!(request.properties, [("a".to_owned(), "1".to_owned())]);
        assert_eq!(
            request.request_id.to_string(),
            "6f1c7a1e-0000-4000-8000-000000000001"
        );
        assert_eq!(
            errors(bind("{}")),
            [
                ("requestId".to_owned(), "requestId is required".to_owned()),
                ("template".to_owned(), "template is required".to_owned()),
                ("username".to_owned(), "username is required".to_owned()),
            ]
        );
        let many: Vec<String> = (0..21).map(|i| format!(r#""p{i}":"v""#)).collect();
        let found = errors(bind(&format!(
            r#"{{"requestId":"6f1c7a1e-0000-4000-8000-000000000001","username":"bob","template":"GENERIC","properties":{{{}}}}}"#,
            many.join(",")
        )));
        assert_eq!(fields(&found), ["properties"]);
        assert!(matches!(
            bind(r#"{"properties":[]}"#),
            Err(ApiError::Unreadable(..))
        ));
        assert!(matches!(
            bind(r#"{"properties":{"a":{}}}"#),
            Err(ApiError::Unreadable(..))
        ));
        assert!(matches!(
            bind(r#"{"template":"NOPE"}"#),
            Err(ApiError::Unreadable(..))
        ));
    }
}
