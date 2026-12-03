//! Orders.
//!
//! * [`checkout`]: the checkout saga against warehouse-service's stock ledger, with
//!   idempotency keys.
//! * [`lifecycle`]: status changes, cancellation, fulfilment, reservation expiry and its job.
//! * [`listeners`]: what the synchronous event listeners do inside the order's transaction
//!   (tender ledger rows, card refunds, refund legs).
//! * [`payments`] and [`internal`]: the internal API of warehouse-service, payment-service and
//!   the notification-service.

pub(crate) mod checkout;
pub(crate) mod internal;
pub(crate) mod lifecycle;
pub(crate) mod listeners;
pub(crate) mod payments;

use axum::extract::{Extension, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::Response;
use chrono::{DateTime, NaiveDateTime, Utc};
use rust_decimal::Decimal;
use serde::Serialize;
use sqlx::{PgConnection, Row};
use uuid::Uuid;

use crate::AppState;
use crate::catalog::PageDto;
use crate::domain::{DomainError, DomainResult};
use crate::error::{ApiError, ApiResult};
use crate::events::OrderFacts;
use crate::json::format_local_date_time;
use crate::money;
use crate::params::{self, Query};
use crate::routing::{Access, Routes};
use crate::security::Principal;
use crate::users::{caller, json};

const BASE: &str = "/api/v1/orders";
pub(crate) const STATUSES: [&str; 5] = ["PENDING", "PAID", "SHIPPED", "DELIVERED", "CANCELLED"];
pub(crate) const FULFILMENT_STATES: [&str; 7] = [
    "NONE",
    "AWAITING_PICK",
    "PICKED",
    "PACKED",
    "SHIPPED",
    "DELIVERED",
    "CANCELLED",
];

pub(crate) fn not_found() -> DomainError {
    DomainError::NotFound("Order not found".into())
}

/// An `order_items` row with its product.
#[derive(Debug, Clone)]
pub(crate) struct Item {
    pub id: i64,
    pub product_id: i64,
    pub product_name: String,
    pub category: String,
    pub quantity: i32,
    pub price: Decimal,
}

/// An `orders` row (`OrderEntity`) with its items.
#[derive(Debug, Clone)]
pub(crate) struct Order {
    pub id: i64,
    pub username: String,
    pub status: String,
    pub total_amount: Decimal,
    pub subtotal_amount: Option<Decimal>,
    pub discount_amount: Decimal,
    pub coupon_code: Option<String>,
    pub refunded_amount: Decimal,
    pub tax_country: Option<String>,
    pub tax_rate: Option<Decimal>,
    pub tax_amount: Option<Decimal>,
    pub net_amount: Option<Decimal>,
    pub gift_card_code: Option<String>,
    pub gift_card_amount: Option<Decimal>,
    pub points_redeemed: Option<i64>,
    pub points_amount: Option<Decimal>,
    pub inventory_state: String,
    pub fulfilment_state: String,
    pub reservation_expires_at: Option<DateTime<Utc>>,
    #[expect(
        dead_code,
        reason = "internal only: never serialised, looked up in SQL"
    )]
    pub stock_reservation_id: Option<Uuid>,
    pub street: Option<String>,
    pub city: Option<String>,
    pub state: Option<String>,
    pub zip_code: Option<String>,
    pub country: Option<String>,
    pub created_at: NaiveDateTime,
    pub updated_at: NaiveDateTime,
    pub items: Vec<Item>,
}

pub(crate) const COLUMNS: &str = "id, username, status, total_amount, subtotal_amount, \
     discount_amount, coupon_code, refunded_amount, tax_country, tax_rate, tax_amount, net_amount, \
     gift_card_code, gift_card_amount, points_redeemed, points_amount, inventory_state, \
     fulfilment_state, reservation_expires_at, stock_reservation_id, street, city, state, \
     zip_code, country, created_at, updated_at";

impl Order {
    fn from_row(row: &sqlx::postgres::PgRow) -> Result<Self, sqlx::Error> {
        Ok(Order {
            id: row.try_get("id")?,
            username: row.try_get("username")?,
            status: row.try_get("status")?,
            total_amount: money::set_scale(row.try_get("total_amount")?, 2),
            subtotal_amount: cents(row.try_get("subtotal_amount")?),
            discount_amount: money::set_scale(row.try_get("discount_amount")?, 2),
            coupon_code: row.try_get("coupon_code")?,
            refunded_amount: money::set_scale(row.try_get("refunded_amount")?, 2),
            tax_country: row.try_get("tax_country")?,
            tax_rate: cents(row.try_get("tax_rate")?),
            tax_amount: cents(row.try_get("tax_amount")?),
            net_amount: cents(row.try_get("net_amount")?),
            gift_card_code: row.try_get("gift_card_code")?,
            gift_card_amount: cents(row.try_get("gift_card_amount")?),
            points_redeemed: row.try_get("points_redeemed")?,
            points_amount: cents(row.try_get("points_amount")?),
            inventory_state: row.try_get("inventory_state")?,
            fulfilment_state: row.try_get("fulfilment_state")?,
            reservation_expires_at: row.try_get("reservation_expires_at")?,
            stock_reservation_id: row.try_get("stock_reservation_id")?,
            street: row.try_get("street")?,
            city: row.try_get("city")?,
            state: row.try_get("state")?,
            zip_code: row.try_get("zip_code")?,
            country: row.try_get("country")?,
            created_at: row.try_get("created_at")?,
            updated_at: row.try_get("updated_at")?,
            items: Vec::new(),
        })
    }

    /// `OrderAmounts.hasTenders`.
    #[must_use]
    pub(crate) fn has_tenders(&self) -> bool {
        self.gift_card_amount.is_some() || self.points_amount.is_some()
    }

    /// `OrderAmounts.amountDue`: the total minus the gift card and points parts.
    #[must_use]
    pub(crate) fn amount_due(&self) -> Decimal {
        self.total_amount
            - self.gift_card_amount.unwrap_or(Decimal::ZERO)
            - self.points_amount.unwrap_or(Decimal::ZERO)
    }

    /// `FulfilmentState.orNone`.
    #[must_use]
    pub(crate) fn fulfilment(&self) -> &str {
        &self.fulfilment_state
    }

    #[must_use]
    pub(crate) fn facts(&self) -> OrderFacts {
        OrderFacts {
            id: self.id,
            username: self.username.clone(),
            status: self.status.clone(),
            total_amount: self.total_amount,
        }
    }
}

/// How the items are read (neither shape sorts, so the row order is the plan's): a join
/// (`orders LEFT JOIN order_items LEFT JOIN products`) for the order
/// reads, and the lazy collection (`order_items` alone) for orders loaded by id or locked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Items {
    FetchJoin,
    Lazy,
}

fn item_from_row(row: &sqlx::postgres::PgRow) -> Result<(i64, Item), sqlx::Error> {
    Ok((
        row.try_get("order_id")?,
        Item {
            id: row.try_get("id")?,
            product_id: row.try_get("product_id")?,
            product_name: row.try_get("name")?,
            category: row.try_get("category")?,
            quantity: row.try_get("quantity")?,
            price: money::set_scale(row.try_get("price")?, 2),
        },
    ))
}

/// A nullable `numeric(…, 2)` column with its scale (`0.00` reads back as `0`).
fn cents(value: Option<Decimal>) -> Option<Decimal> {
    value.map(|value| money::set_scale(value, 2))
}

/// The items of the given orders.
async fn load_items(conn: &mut PgConnection, orders: &mut [Order], how: Items) -> DomainResult<()> {
    if orders.is_empty() {
        return Ok(());
    }
    let ids: Vec<i64> = orders.iter().map(|order| order.id).collect();
    let rows = match how {
        Items::FetchJoin => {
            // One order is bound as `o.id = $1`: the plan,
            // and with it the row order, differs from `= ANY`.
            let filter = if ids.len() == 1 {
                "o.id = $1"
            } else {
                "o.id = ANY($2)"
            };
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "SELECT i.id, o.id AS order_id, i.product_id, i.quantity, i.price, p.name, \
                 p.category FROM orders o LEFT JOIN order_items i ON o.id = i.order_id \
                 LEFT JOIN products p ON p.id = i.product_id WHERE {filter} AND i.id IS NOT NULL"
            )))
            .bind(ids[0])
            .bind(&ids)
            .fetch_all(&mut *conn)
            .await?
        }
        Items::Lazy => {
            sqlx::query(
                "SELECT i.id, i.order_id, i.product_id, i.quantity, i.price, \
                 (SELECT p.name FROM products p WHERE p.id = i.product_id) AS name, \
                 (SELECT p.category FROM products p WHERE p.id = i.product_id) AS category \
                 FROM order_items i WHERE i.order_id = ANY($1)",
            )
            .bind(&ids)
            .fetch_all(&mut *conn)
            .await?
        }
    };
    for row in &rows {
        let (order_id, item) = item_from_row(row)?;
        if let Some(order) = orders.iter_mut().find(|order| order.id == order_id) {
            order.items.push(item);
        }
    }
    Ok(())
}

/// One order with its items; `lock` takes `FOR NO KEY UPDATE` (which inserts referencing the
/// row do not block) and reads the items separately.
pub(crate) async fn find(
    conn: &mut PgConnection,
    id: i64,
    lock: bool,
) -> DomainResult<Option<Order>> {
    find_with(
        conn,
        id,
        lock,
        if lock { Items::Lazy } else { Items::FetchJoin },
    )
    .await
}

pub(crate) async fn find_with(
    conn: &mut PgConnection,
    id: i64,
    lock: bool,
    how: Items,
) -> DomainResult<Option<Order>> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM orders WHERE id = $1{}",
        if lock { " FOR NO KEY UPDATE" } else { "" }
    )))
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else { return Ok(None) };
    let mut orders = [Order::from_row(&row)?];
    load_items(conn, &mut orders, how).await?;
    let [order] = orders;
    Ok(Some(order))
}

/// [`find_with`] or 404 `Order not found`.
pub(crate) async fn get_with(conn: &mut PgConnection, id: i64, how: Items) -> DomainResult<Order> {
    find_with(conn, id, false, how).await?.ok_or_else(not_found)
}

/// [`find`] or 404 `Order not found`.
pub(crate) async fn get(conn: &mut PgConnection, id: i64, lock: bool) -> DomainResult<Order> {
    find(conn, id, lock).await?.ok_or_else(not_found)
}

/// Orders by id in the given order (missing ids are skipped).
pub(crate) async fn find_all(conn: &mut PgConnection, ids: &[i64]) -> DomainResult<Vec<Order>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM orders WHERE id = ANY($1)"
    )))
    .bind(ids)
    .fetch_all(&mut *conn)
    .await?;
    let mut loaded = rows
        .iter()
        .map(Order::from_row)
        .collect::<Result<Vec<_>, _>>()?;
    load_items(conn, &mut loaded, Items::FetchJoin).await?;
    let mut ordered = Vec::with_capacity(ids.len());
    for id in ids {
        if let Some(index) = loaded.iter().position(|order| order.id == *id) {
            ordered.push(loaded.swap_remove(index));
        }
    }
    Ok(ordered)
}

/// `AddressDto`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AddressDto {
    pub street: Option<String>,
    pub city: Option<String>,
    pub state: Option<String>,
    pub zip_code: Option<String>,
    pub country: Option<String>,
}

impl AddressDto {
    fn of(order: &Order) -> Self {
        AddressDto {
            street: order.street.clone(),
            city: order.city.clone(),
            state: order.state.clone(),
            zip_code: order.zip_code.clone(),
            country: order.country.clone(),
        }
    }
}

/// `OrderItemDto`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct OrderItemDto {
    id: i64,
    product_id: i64,
    quantity: i32,
    product_name: String,
    #[serde(serialize_with = "crate::money::number")]
    unit_price: Decimal,
    #[serde(serialize_with = "crate::money::number")]
    total_price: Decimal,
}

fn local_date_time<S: serde::Serializer>(
    value: &NaiveDateTime,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&format_local_date_time(*value))
}

/// `OrderDto`: the coupon, tax, tender and warehouse fields only when they apply.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OrderDto {
    id: i64,
    username: String,
    items: Vec<OrderItemDto>,
    #[serde(serialize_with = "crate::money::number")]
    total_amount: Decimal,
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "crate::money::optional_number"
    )]
    subtotal_amount: Option<Decimal>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "crate::money::optional_number"
    )]
    discount_amount: Option<Decimal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    coupon_code: Option<String>,
    status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    fulfilment_state: Option<String>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "crate::money::optional_number"
    )]
    refunded_amount: Option<Decimal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tax_country: Option<String>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "crate::money::optional_number"
    )]
    tax_rate: Option<Decimal>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "crate::money::optional_number"
    )]
    tax_amount: Option<Decimal>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "crate::money::optional_number"
    )]
    net_amount: Option<Decimal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    gift_card_code: Option<String>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "crate::money::optional_number"
    )]
    gift_card_amount: Option<Decimal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    points_redeemed: Option<i64>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "crate::money::optional_number"
    )]
    points_amount: Option<Decimal>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "crate::money::optional_number"
    )]
    amount_due: Option<Decimal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reservation_expires_at: Option<String>,
    shipping_address: AddressDto,
    #[serde(serialize_with = "local_date_time")]
    created_at: NaiveDateTime,
    #[serde(serialize_with = "local_date_time")]
    updated_at: NaiveDateTime,
}

impl OrderDto {
    /// `OrderDto.from`.
    #[must_use]
    pub(crate) fn from(order: &Order) -> Self {
        let has_coupon = order.coupon_code.is_some() || order.discount_amount > Decimal::ZERO;
        OrderDto {
            id: order.id,
            username: order.username.clone(),
            items: order
                .items
                .iter()
                .map(|item| OrderItemDto {
                    id: item.id,
                    product_id: item.product_id,
                    quantity: item.quantity,
                    product_name: item.product_name.clone(),
                    unit_price: item.price,
                    total_price: item.price * Decimal::from(item.quantity),
                })
                .collect(),
            total_amount: order.total_amount,
            subtotal_amount: has_coupon
                .then(|| order.subtotal_amount.unwrap_or(order.total_amount)),
            discount_amount: has_coupon.then_some(order.discount_amount),
            coupon_code: order.coupon_code.clone(),
            status: order.status.clone(),
            fulfilment_state: (order.fulfilment_state != "NONE")
                .then(|| order.fulfilment_state.clone()),
            refunded_amount: (!order.refunded_amount.is_zero()).then_some(order.refunded_amount),
            tax_country: order.tax_country.clone(),
            tax_rate: order.tax_rate,
            tax_amount: order.tax_amount,
            net_amount: order.net_amount,
            gift_card_code: order.gift_card_code.clone(),
            gift_card_amount: order.gift_card_amount,
            points_redeemed: order.points_redeemed,
            points_amount: order.points_amount,
            amount_due: order.has_tenders().then(|| order.amount_due()),
            reservation_expires_at: order.reservation_expires_at.map(crate::events::utc_millis),
            shipping_address: AddressDto::of(order),
            created_at: order.created_at,
            updated_at: order.updated_at,
        }
    }
}

pub(crate) fn routes(routes: &mut Routes) {
    use Access::{Admin, Authenticated};
    let item = format!("{BASE}/{{id}}");
    routes
        .route(Method::POST, BASE, Authenticated, checkout::create)
        .route(Method::GET, BASE, Authenticated, user_orders)
        .route(Method::GET, &item, Authenticated, get_order)
        .route(
            Method::PUT,
            &format!("{item}/status"),
            Admin,
            lifecycle::update_status,
        )
        .route(
            Method::POST,
            &format!("{item}/cancel"),
            Authenticated,
            lifecycle::cancel,
        )
        .route(Method::GET, &format!("{BASE}/admin"), Admin, all_orders)
        .route(
            Method::POST,
            "/api/v1/admin/orders/{id}/expire-reservation",
            Admin,
            lifecycle::expire_reservation,
        );
    internal::routes(routes);
}

/// The `{id}` path variable of `/api/v1/orders/{id}...`.
pub(crate) fn order_id(uri: &Uri) -> ApiResult<i64> {
    params::long_segment(uri, 4, "id")
}

/// `PageRequest.of(page, size)`.
fn page_request(page: i32, size: i32) -> ApiResult<(i64, i64)> {
    if page < 0 {
        return Err(ApiError::Argument(
            "Page index must not be less than zero".into(),
        ));
    }
    if size < 1 {
        return Err(ApiError::Argument(
            "Page size must not be less than one".into(),
        ));
    }
    Ok((i64::from(size), i64::from(page) * i64::from(size)))
}

/// A page of orders: the ids first (unsorted), then the
/// orders with their items in that order.
/// `filter` is one of the callers' constant `WHERE` clauses with `$1`; values are bound.
async fn page_of(
    conn: &mut PgConnection,
    filter: &str,
    binds: &[&str],
    page: i32,
    size: i32,
) -> ApiResult<PageDto<OrderDto>> {
    let (limit, offset) = page_request(page, size)?;
    let count_sql = format!("SELECT count(*) FROM orders {filter}");
    let mut count = sqlx::query_scalar(sqlx::AssertSqlSafe(count_sql.as_str()));
    for bind in binds {
        count = count.bind(*bind);
    }
    let total: i64 = count.fetch_one(&mut *conn).await?;
    let ids: Vec<i64> = if offset >= total {
        Vec::new()
    } else {
        let n = binds.len();
        let sql = format!(
            "SELECT id FROM orders {filter} LIMIT ${} OFFSET ${}",
            n + 1,
            n + 2
        );
        let mut query = sqlx::query_scalar(sqlx::AssertSqlSafe(sql.as_str()));
        for bind in binds {
            query = query.bind(*bind);
        }
        query.bind(limit).bind(offset).fetch_all(&mut *conn).await?
    };
    let orders = find_all(conn, &ids).await?;
    Ok(PageDto::new(
        orders.iter().map(OrderDto::from).collect(),
        page,
        size,
        total,
    ))
}

async fn user_orders(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    uri: Uri,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let username = caller(&principal)?.username.clone();
    let query = Query::of(&uri);
    let page = query.int("page", 0)?;
    let size = query.int("size", 10)?;
    let status = query.enumeration("status", &STATUSES)?;
    let mut conn = state.pool.acquire().await?;
    let page = match status {
        None => page_of(&mut conn, "WHERE username = $1", &[&username], page, size).await?,
        // Bug mode B11.
        Some(status) if crate::bugs::on(crate::bugs::Bug::B11) => {
            page_of(
                &mut conn,
                "WHERE username = $1 AND (status = $2 OR status = 'CANCELLED')",
                &[&username, status],
                page,
                size,
            )
            .await?
        }
        Some(status) => {
            page_of(
                &mut conn,
                "WHERE username = $1 AND status = $2",
                &[&username, status],
                page,
                size,
            )
            .await?
        }
    };
    json(&headers, &page)
}

async fn all_orders(
    State(state): State<AppState>,
    uri: Uri,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let query = Query::of(&uri);
    let status = query.enumeration("status", &STATUSES)?;
    let page = query.int("page", 0)?;
    let size = query.int("size", 10)?;
    let mut conn = state.pool.acquire().await?;
    let page = match status {
        None => page_of(&mut conn, "", &[], page, size).await?,
        Some(status) => page_of(&mut conn, "WHERE status = $1", &[status], page, size).await?,
    };
    json(&headers, &page)
}

async fn get_order(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    uri: Uri,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let id = order_id(&uri)?;
    let user = caller(&principal)?;
    let mut conn = state.pool.acquire().await?;
    // The admin reads the order by id (lazy items); the customer through the fetch join.
    let how = if user.is_admin() {
        Items::Lazy
    } else {
        Items::FetchJoin
    };
    let order = find_with(&mut conn, id, false, how).await?;
    // Bug mode B10.
    if crate::bugs::on(crate::bugs::Bug::B10) {
        let order = order.ok_or_else(not_found)?;
        return json(&headers, &OrderDto::from(&order));
    }
    let order = order
        .filter(|order| user.is_admin() || order.username == user.username)
        .ok_or_else(not_found)?;
    json(&headers, &OrderDto::from(&order))
}

/// Responds with the order as `OrderDto`.
pub(crate) fn respond(
    headers: &HeaderMap,
    status: StatusCode,
    order: &Order,
) -> ApiResult<Response> {
    crate::users::json_status(headers, status, &OrderDto::from(order))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn d(text: &str) -> Decimal {
        text.parse().unwrap()
    }

    /// A delivered order of two lines without coupon, tax or tenders.
    pub(crate) fn order() -> Order {
        let at = chrono::NaiveDate::from_ymd_opt(2026, 1, 2)
            .unwrap()
            .and_hms_opt(3, 4, 5)
            .unwrap();
        let item = |id, product_id, quantity, price: &str| Item {
            id,
            product_id,
            product_name: format!("Product {product_id}"),
            category: "Home".into(),
            quantity,
            price: d(price),
        };
        Order {
            id: 10,
            username: "client".into(),
            status: "DELIVERED".into(),
            total_amount: d("25.00"),
            subtotal_amount: None,
            discount_amount: d("0.00"),
            coupon_code: None,
            refunded_amount: d("0.00"),
            tax_country: None,
            tax_rate: None,
            tax_amount: None,
            net_amount: None,
            gift_card_code: None,
            gift_card_amount: None,
            points_redeemed: None,
            points_amount: None,
            inventory_state: "DEDUCTED".into(),
            fulfilment_state: "NONE".into(),
            reservation_expires_at: None,
            stock_reservation_id: None,
            street: Some("Main 1".into()),
            city: Some("Town".into()),
            state: Some("ST".into()),
            zip_code: Some("12-345".into()),
            country: Some("PL".into()),
            created_at: at,
            updated_at: at,
            items: vec![item(1, 7, 2, "10.00"), item(2, 3, 1, "5.00")],
        }
    }

    #[test]
    fn amount_due_subtracts_the_tenders() {
        let mut order = order();
        assert!(!order.has_tenders());
        assert_eq!(order.amount_due(), d("25.00"));
        order.gift_card_amount = Some(d("10.00"));
        assert!(order.has_tenders());
        assert_eq!(order.amount_due().to_string(), "15.00");
        order.gift_card_amount = None;
        order.points_amount = Some(d("0.00"));
        assert!(order.has_tenders());
        order.points_amount = Some(d("5.50"));
        assert_eq!(order.amount_due().to_string(), "19.50");
        let facts = order.facts();
        assert_eq!((facts.id, facts.status.as_str()), (10, "DELIVERED"));
        assert_eq!(order.fulfilment(), "NONE");
    }

    #[test]
    fn a_plain_order_omits_the_optional_fields() {
        assert_eq!(
            crate::json::to_string(&OrderDto::from(&order())),
            concat!(
                r#"{"id":10,"username":"client","items":["#,
                r#"{"id":1,"productId":7,"quantity":2,"productName":"Product 7","unitPrice":10.00,"totalPrice":20.00},"#,
                r#"{"id":2,"productId":3,"quantity":1,"productName":"Product 3","unitPrice":5.00,"totalPrice":5.00}],"#,
                r#""totalAmount":25.00,"status":"DELIVERED","#,
                r#""shippingAddress":{"street":"Main 1","city":"Town","state":"ST","zipCode":"12-345","country":"PL"},"#,
                r#""createdAt":"2026-01-02T03:04:05","updatedAt":"2026-01-02T03:04:05"}"#
            )
        );
    }

    #[test]
    fn coupons_tenders_and_fulfilment_add_their_fields() {
        let mut order = order();
        order.discount_amount = d("5.00");
        order.subtotal_amount = None;
        order.refunded_amount = d("1.00");
        order.fulfilment_state = "PICKED".into();
        order.points_redeemed = Some(100);
        order.points_amount = Some(d("1.00"));
        order.reservation_expires_at =
            Some(chrono::DateTime::from_timestamp_millis(1_700_000_000_123).unwrap());
        let json: serde_json::Value =
            serde_json::from_str(&crate::json::to_string(&OrderDto::from(&order))).unwrap();
        // Without a stored subtotal the total stands in for it.
        assert_eq!(json["subtotalAmount"].to_string(), "25.00");
        assert_eq!(json["discountAmount"].to_string(), "5.00");
        assert!(json.get("couponCode").is_none());
        assert_eq!(json["fulfilmentState"], "PICKED");
        assert_eq!(json["refundedAmount"].to_string(), "1.00");
        assert_eq!(json["pointsRedeemed"], 100);
        assert_eq!(json["amountDue"].to_string(), "24.00");
        assert_eq!(json["reservationExpiresAt"], "2023-11-14T22:13:20.123Z");
        assert!(json.get("giftCardAmount").is_none());

        let mut coupon_only = self::order();
        coupon_only.coupon_code = Some("SAVE".into());
        let json: serde_json::Value =
            serde_json::from_str(&crate::json::to_string(&OrderDto::from(&coupon_only))).unwrap();
        assert_eq!(json["couponCode"], "SAVE");
        assert_eq!(json["discountAmount"].to_string(), "0.00");
    }

    #[test]
    fn page_requests_become_limit_and_offset() {
        assert_eq!(page_request(0, 20).unwrap(), (20, 0));
        assert_eq!(page_request(3, 10).unwrap(), (10, 30));
        assert_eq!(
            page_request(i32::MAX, i32::MAX).unwrap(),
            (
                i64::from(i32::MAX),
                i64::from(i32::MAX) * i64::from(i32::MAX)
            )
        );
        assert_eq!(
            page_request(-1, 20),
            Err(ApiError::Argument(
                "Page index must not be less than zero".into()
            ))
        );
        assert_eq!(
            page_request(0, 0),
            Err(ApiError::Argument(
                "Page size must not be less than one".into()
            ))
        );
    }

    #[test]
    fn ids_and_scales() {
        assert_eq!(
            order_id(&"/api/v1/orders/42/cancel".parse().unwrap()).unwrap(),
            42
        );
        assert!(order_id(&"/api/v1/orders/abc".parse().unwrap()).is_err());
        assert_eq!(cents(Some(d("0"))).unwrap().to_string(), "0.00");
        assert_eq!(cents(Some(d("1.005"))).unwrap().to_string(), "1.01");
        assert_eq!(cents(None), None);
        assert_eq!(not_found(), DomainError::NotFound("Order not found".into()));
    }
}
