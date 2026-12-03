//! Coupons: the administrators' CRUD, applying a coupon to the cart and the cart's discount
//! preview. Codes are case-insensitive and stored upper-case. A coupon is checked when applied and
//! again whenever the cart is shown; checkout checks it a third time under a row lock.

use std::cmp::Ordering;

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use chrono::NaiveDateTime;
use regex::Regex;
use rust_decimal::Decimal;
use serde::Serialize;
use sqlx::{PgConnection, Row};

use crate::AppState;
use crate::body;
use crate::catalog::{PageDto, local_date_time, local_now, optional_local_date_time};
use crate::decimal::ScaledDecimal;
use crate::domain::{DomainError, DomainResult};
use crate::error::{ApiError, ApiResult};
use crate::money;
use crate::params::{self, Query};
use crate::routing::{Access, Routes};
use crate::security::Principal;
use crate::users::{caller, json, json_status};
use crate::validation::Violations;

const ADMIN_BASE: &str = "/api/v1/admin/coupons";
const CART_PATH: &str = "/api/v1/cart/coupon";
const TYPES: [&str; 2] = ["PERCENTAGE", "FIXED_AMOUNT"];
const NOT_FOUND: &str = "Coupon not found";

pub(crate) fn routes(routes: &mut Routes) {
    use Access::{Admin, Authenticated};
    let one = format!("{ADMIN_BASE}/{{id}}");
    routes
        .route(Method::GET, ADMIN_BASE, Admin, list)
        .route(Method::POST, ADMIN_BASE, Admin, create)
        .route(Method::GET, &one, Admin, get)
        .route(Method::PUT, &one, Admin, update)
        .route(Method::DELETE, &one, Admin, delete)
        .route(Method::PUT, CART_PATH, Authenticated, apply)
        .route(Method::DELETE, CART_PATH, Authenticated, remove);
}

/// A `coupons` row (`CouponEntity`).
#[derive(Debug, Clone)]
pub(crate) struct Coupon {
    pub id: i64,
    pub code: String,
    pub description: Option<String>,
    pub kind: String,
    pub value: Decimal,
    pub min_order_amount: Option<Decimal>,
    pub valid_from: Option<NaiveDateTime>,
    pub valid_until: Option<NaiveDateTime>,
    pub max_redemptions: Option<i32>,
    pub per_user_limit: i32,
    pub redemption_count: i32,
    pub active: bool,
    pub created_at: NaiveDateTime,
    pub updated_at: NaiveDateTime,
}

const COLUMNS: &str = "c.id, c.code, c.description, c.type, c.discount_value, c.min_order_amount, \
     c.valid_from, c.valid_until, c.max_redemptions, c.per_user_limit, c.redemption_count, \
     c.active, c.created_at, c.updated_at";

impl Coupon {
    fn from_row(row: &sqlx::postgres::PgRow) -> Result<Self, sqlx::Error> {
        Ok(Coupon {
            id: row.try_get("id")?,
            code: row.try_get("code")?,
            description: row.try_get("description")?,
            kind: row.try_get("type")?,
            value: row.try_get("discount_value")?,
            min_order_amount: row.try_get("min_order_amount")?,
            valid_from: row.try_get("valid_from")?,
            valid_until: row.try_get("valid_until")?,
            max_redemptions: row.try_get("max_redemptions")?,
            per_user_limit: row.try_get("per_user_limit")?,
            redemption_count: row.try_get("redemption_count")?,
            active: row.try_get("active")?,
            created_at: row.try_get("created_at")?,
            updated_at: row.try_get("updated_at")?,
        })
    }
}

/// `CouponService.normalize`.
fn normalize(code: &str) -> String {
    crate::validation::trim_controls(code).to_uppercase()
}

/// `CouponPricing.discount`: a percentage of the subtotal (half-up to cents) or the fixed
/// amount, never more than the subtotal.
#[must_use]
pub(crate) fn discount(kind: &str, value: Decimal, subtotal: Decimal) -> Decimal {
    if subtotal <= Decimal::ZERO {
        return money::zero_cents();
    }
    // Bug mode B05.
    if crate::bugs::on(crate::bugs::Bug::B05) && kind == "PERCENTAGE" {
        let raw = (subtotal * value / Decimal::ONE_HUNDRED)
            .round_dp_with_strategy(2, rust_decimal::RoundingStrategy::ToZero);
        return money::set_scale(raw.min(subtotal), 2);
    }
    let raw = if kind == "PERCENTAGE" {
        money::divide(subtotal * value, Decimal::ONE_HUNDRED, 2)
    } else {
        money::set_scale(value, 2)
    };
    money::set_scale(raw.min(subtotal), 2)
}

/// `CouponService.evaluate`: why the coupon cannot be used by `username` for `subtotal` now.
pub(crate) async fn evaluate(
    conn: &mut PgConnection,
    coupon: &Coupon,
    username: &str,
    subtotal: Decimal,
) -> DomainResult<Option<DomainError>> {
    let now = local_now();
    if !coupon.active {
        return Ok(Some(DomainError::Invalid("Coupon is not active".into())));
    }
    if coupon.valid_from.is_some_and(|from| now < from) {
        return Ok(Some(DomainError::Invalid("Coupon is not valid yet".into())));
    }
    // Bug mode B06.
    if crate::bugs::on(crate::bugs::Bug::B06)
        && coupon
            .valid_until
            .is_some_and(|until| now + chrono::Duration::hours(1) > until)
    {
        return Ok(Some(DomainError::Invalid("Coupon has expired".into())));
    }
    if coupon.valid_until.is_some_and(|until| now > until) {
        return Ok(Some(DomainError::Invalid("Coupon has expired".into())));
    }
    if coupon
        .max_redemptions
        .is_some_and(|max| coupon.redemption_count >= max)
    {
        return Ok(Some(DomainError::Conflict(
            "Coupon usage limit reached".into(),
        )));
    }
    let used: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM coupon_redemptions WHERE coupon_id = $1 AND username = $2",
    )
    .bind(coupon.id)
    .bind(username)
    .fetch_one(&mut *conn)
    .await?;
    if used >= i64::from(coupon.per_user_limit) {
        return Ok(Some(DomainError::Conflict(
            "Coupon already used the maximum number of times".into(),
        )));
    }
    if let Some(min) = coupon.min_order_amount
        && subtotal < min
    {
        return Ok(Some(DomainError::Invalid(format!(
            "Order subtotal must be at least {}",
            money::set_scale(min, 2)
        ))));
    }
    Ok(None)
}

/// `CouponQuote`: the coupon checkout redeems and its discount.
#[derive(Debug, Clone)]
pub(crate) struct Quote {
    pub coupon: Coupon,
    pub discount: Decimal,
}

/// `CouponService.quoteForCheckout`: the cart's coupon, locked and checked again; 409
/// `Applied coupon is no longer valid: ...` when it no longer qualifies.
pub(crate) async fn quote_for_checkout(
    conn: &mut PgConnection,
    username: &str,
    subtotal: Decimal,
) -> DomainResult<Option<Quote>> {
    let coupon_id: Option<i64> =
        sqlx::query_scalar("SELECT coupon_id FROM cart_coupons WHERE username = $1")
            .bind(username)
            .fetch_optional(&mut *conn)
            .await?;
    let Some(coupon_id) = coupon_id else {
        return Ok(None);
    };
    let coupon = lock(conn, coupon_id).await?;
    if let Some(failure) = evaluate(conn, &coupon, username, subtotal).await? {
        return Err(DomainError::Conflict(format!(
            "Applied coupon is no longer valid: {failure}"
        )));
    }
    Ok(Some(Quote {
        discount: discount(&coupon.kind, coupon.value, subtotal),
        coupon,
    }))
}

async fn lock(conn: &mut PgConnection, coupon_id: i64) -> DomainResult<Coupon> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM coupons c WHERE c.id = $1 FOR NO KEY UPDATE"
    )))
    .bind(coupon_id)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(|| DomainError::NotFound("Coupon not found".into()))?;
    Ok(Coupon::from_row(&row)?)
}

async fn set_redemption_count(conn: &mut PgConnection, id: i64, count: i32) -> DomainResult<()> {
    sqlx::query("UPDATE coupons SET redemption_count = $2, updated_at = $3 WHERE id = $1")
        .bind(id)
        .bind(count)
        .bind(local_now())
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// `CouponService.recordRedemption`: one more use, the redemption row, the cart coupon gone.
pub(crate) async fn record_redemption(
    conn: &mut PgConnection,
    quote: &Quote,
    order_id: i64,
    username: &str,
) -> DomainResult<()> {
    set_redemption_count(conn, quote.coupon.id, quote.coupon.redemption_count + 1).await?;
    sqlx::query(
        "INSERT INTO coupon_redemptions (coupon_id, order_id, username, discount_amount, \
         created_at) VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(quote.coupon.id)
    .bind(order_id)
    .bind(username)
    .bind(quote.discount)
    .bind(local_now())
    .execute(&mut *conn)
    .await?;
    sqlx::query("DELETE FROM cart_coupons WHERE username = $1")
        .bind(username)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// `CouponService.releaseRedemption`: the order's redemption undone, if it had one.
pub(crate) async fn release_redemption(conn: &mut PgConnection, order_id: i64) -> DomainResult<()> {
    let redemption: Option<(i64, i64)> =
        sqlx::query_as("SELECT id, coupon_id FROM coupon_redemptions WHERE order_id = $1")
            .bind(order_id)
            .fetch_optional(&mut *conn)
            .await?;
    let Some((id, coupon_id)) = redemption else {
        return Ok(());
    };
    let coupon = lock(conn, coupon_id).await?;
    let count = (coupon.redemption_count - 1).max(0);
    if count != coupon.redemption_count {
        set_redemption_count(conn, coupon.id, count).await?;
    }
    sqlx::query("DELETE FROM coupon_redemptions WHERE id = $1")
        .bind(id)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// `CouponService.statusOf`: the effective status now.
fn status_of(coupon: &Coupon) -> &'static str {
    let now = local_now();
    if !coupon.active {
        "INACTIVE"
    } else if coupon.valid_from.is_some_and(|from| now < from) {
        "SCHEDULED"
    } else if coupon.valid_until.is_some_and(|until| now > until) {
        "EXPIRED"
    } else if coupon
        .max_redemptions
        .is_some_and(|max| coupon.redemption_count >= max)
    {
        "EXHAUSTED"
    } else {
        "ACTIVE"
    }
}

/// `CouponPreview`: the cart's coupon, whether it qualifies and the discount it gives.
#[derive(Debug, Clone)]
pub(crate) struct Preview {
    pub code: String,
    pub valid: bool,
    pub message: Option<String>,
    pub discount: Decimal,
}

/// `CouponService.preview`: the coupon applied to the cart, checked against `subtotal`.
pub(crate) async fn preview(
    conn: &mut PgConnection,
    username: &str,
    subtotal: Decimal,
) -> DomainResult<Option<Preview>> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM cart_coupons cc JOIN coupons c ON c.id = cc.coupon_id \
         WHERE cc.username = $1"
    )))
    .bind(username)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let coupon = Coupon::from_row(&row)?;
    Ok(Some(
        match evaluate(conn, &coupon, username, subtotal).await? {
            Some(failure) => Preview {
                code: coupon.code,
                valid: false,
                message: Some(failure.to_string()),
                discount: Decimal::ZERO,
            },
            None => Preview {
                discount: discount(&coupon.kind, coupon.value, subtotal),
                code: coupon.code,
                valid: true,
                message: None,
            },
        },
    ))
}

/// `CouponDto`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct CouponDto {
    id: i64,
    code: String,
    description: Option<String>,
    #[serde(rename = "type")]
    kind: String,
    #[serde(serialize_with = "crate::money::number")]
    value: Decimal,
    #[serde(serialize_with = "crate::money::optional_number")]
    min_order_amount: Option<Decimal>,
    #[serde(serialize_with = "optional_local_date_time")]
    valid_from: Option<NaiveDateTime>,
    #[serde(serialize_with = "optional_local_date_time")]
    valid_until: Option<NaiveDateTime>,
    max_redemptions: Option<i32>,
    per_user_limit: i32,
    redemption_count: i32,
    active: bool,
    status: &'static str,
    #[serde(serialize_with = "local_date_time")]
    created_at: NaiveDateTime,
    #[serde(serialize_with = "local_date_time")]
    updated_at: NaiveDateTime,
}

impl From<Coupon> for CouponDto {
    fn from(coupon: Coupon) -> Self {
        CouponDto {
            status: status_of(&coupon),
            id: coupon.id,
            code: coupon.code,
            description: coupon.description,
            kind: coupon.kind,
            value: coupon.value,
            min_order_amount: coupon.min_order_amount,
            valid_from: coupon.valid_from,
            valid_until: coupon.valid_until,
            max_redemptions: coupon.max_redemptions,
            per_user_limit: coupon.per_user_limit,
            redemption_count: coupon.redemption_count,
            active: coupon.active,
            created_at: coupon.created_at,
            updated_at: coupon.updated_at,
        }
    }
}

/// `CouponRequestDto`, validated.
#[derive(Debug, Clone)]
struct CouponRequest {
    code: String,
    description: Option<String>,
    kind: &'static str,
    value: Decimal,
    min_order_amount: Option<Decimal>,
    valid_from: Option<NaiveDateTime>,
    valid_until: Option<NaiveDateTime>,
    max_redemptions: Option<i32>,
    per_user_limit: Option<i32>,
    active: Option<bool>,
}

fn decimal(text: &str) -> ScaledDecimal {
    ScaledDecimal::parse(text).expect("a constant decimal")
}

fn code_pattern() -> &'static Regex {
    static PATTERN: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    PATTERN.get_or_init(|| Regex::new("^[A-Za-z0-9-]{3,32}$").expect("a valid pattern"))
}

fn bind_request(headers: &HeaderMap, bytes: &[u8]) -> ApiResult<CouponRequest> {
    let object = body::read_object(headers, bytes)?;
    let (mut code, mut description, mut kind, mut value, mut min_order) =
        (None, None, None, None, None);
    let (mut from, mut until, mut max, mut per_user, mut active) = (None, None, None, None, None);
    for (key, field) in &object.fields {
        match key.as_str() {
            "code" => code = body::string(field, key)?,
            "description" => description = body::string(field, key)?,
            "type" => kind = body::enumeration(field, key, &TYPES)?,
            "value" => value = body::decimal(field, key)?,
            "minOrderAmount" => min_order = body::decimal(field, key)?,
            "validFrom" => from = body::local_date_time(field, key)?,
            "validUntil" => until = body::local_date_time(field, key)?,
            "maxRedemptions" => max = body::integer(field, key)?,
            "perUserLimit" => per_user = body::integer(field, key)?,
            "active" => active = body::boolean(field, key)?,
            _ => {}
        }
    }
    let mut v = Violations::new();
    v.field("code", code.as_deref())
        .not_blank("Coupon code is required")
        .pattern(
            code_pattern(),
            "Coupon code must be 3-32 letters, digits or hyphens",
        );
    v.field("description", description.as_deref())
        .size_max(255, "Description cannot exceed 255 characters");
    if kind.is_none() {
        v.add("type", "NotNull", "Coupon type is required");
    }
    match &value {
        None => v.add("value", "NotNull", "Coupon value is required"),
        Some(amount) => {
            if amount.compare(&decimal("0.01")) == Ordering::Less {
                v.add("value", "DecimalMin", "Coupon value must be greater than 0");
            }
            if !amount.fits_digits(8, 2) {
                v.add(
                    "value",
                    "Digits",
                    "Coupon value must have at most 8 digits and 2 decimals",
                );
            }
        }
    }
    if let Some(amount) = &min_order {
        if amount.signum() < 0 {
            v.add(
                "minOrderAmount",
                "DecimalMin",
                "Minimum order amount cannot be negative",
            );
        }
        if !amount.fits_digits(8, 2) {
            v.add(
                "minOrderAmount",
                "Digits",
                "Minimum order amount must have at most 8 digits and 2 decimals",
            );
        }
    }
    if max.is_some_and(|m| m < 1) {
        v.add(
            "maxRedemptions",
            "Min",
            "Maximum redemptions must be at least 1",
        );
    }
    if per_user.is_some_and(|m| m < 1) {
        v.add("perUserLimit", "Min", "Per-user limit must be at least 1");
    }
    v.finish()?;
    Ok(CouponRequest {
        code: normalize(&code.unwrap_or_default()),
        description,
        kind: kind.unwrap_or("PERCENTAGE"),
        value: value.as_ref().map_or(Decimal::ZERO, money::from_scaled),
        min_order_amount: min_order.as_ref().map(money::from_scaled),
        valid_from: from,
        valid_until: until,
        max_redemptions: max,
        per_user_limit: per_user,
        active,
    })
}

/// `CouponService.validateDefinition`.
fn validate_definition(request: &CouponRequest) -> ApiResult<()> {
    if request.kind == "PERCENTAGE" && request.value > Decimal::ONE_HUNDRED {
        return Err(ApiError::custom(
            StatusCode::BAD_REQUEST,
            "Percentage coupons cannot exceed 100",
        ));
    }
    if let (Some(from), Some(until)) = (request.valid_from, request.valid_until)
        && until <= from
    {
        return Err(ApiError::custom(
            StatusCode::BAD_REQUEST,
            "validUntil must be after validFrom",
        ));
    }
    Ok(())
}

async fn find(conn: &mut PgConnection, id: i64) -> ApiResult<Coupon> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM coupons c WHERE c.id = $1"
    )))
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?;
    match row {
        Some(row) => Ok(Coupon::from_row(&row)?),
        None => Err(ApiError::custom(StatusCode::NOT_FOUND, NOT_FOUND)),
    }
}

async fn code_taken(conn: &mut PgConnection, code: &str) -> ApiResult<bool> {
    Ok(
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM coupons WHERE code = $1)")
            .bind(code)
            .fetch_one(&mut *conn)
            .await?,
    )
}

fn code_exists() -> ApiError {
    ApiError::custom(StatusCode::CONFLICT, "Coupon code already exists")
}

fn id_of(uri: &Uri) -> ApiResult<i64> {
    params::long_segment(uri, 5, "id")
}

async fn list(State(state): State<AppState>, uri: Uri, headers: HeaderMap) -> ApiResult<Response> {
    let query = Query::of(&uri);
    let page = query.int("page", 0)?.max(0);
    let size = query.int("size", 20)?.clamp(1, 100);
    let mut conn = state.pool.acquire().await?;
    let total: i64 = sqlx::query_scalar("SELECT count(*) FROM coupons")
        .fetch_one(&mut *conn)
        .await?;
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM coupons c ORDER BY c.id DESC LIMIT $1 OFFSET $2"
    )))
    .bind(i64::from(size))
    .bind(i64::from(page) * i64::from(size))
    .fetch_all(&mut *conn)
    .await?;
    let content = rows
        .iter()
        .map(|row| Coupon::from_row(row).map(CouponDto::from))
        .collect::<Result<Vec<_>, _>>()?;
    json(&headers, &PageDto::new(content, page, size, total))
}

async fn get(State(state): State<AppState>, uri: Uri, headers: HeaderMap) -> ApiResult<Response> {
    let id = id_of(&uri)?;
    let mut conn = state.pool.acquire().await?;
    json(&headers, &CouponDto::from(find(&mut conn, id).await?))
}

async fn create(
    State(state): State<AppState>,
    headers: HeaderMap,
    bytes: Bytes,
) -> ApiResult<Response> {
    let request = bind_request(&headers, &bytes)?;
    validate_definition(&request)?;
    let mut tx = state.pool.begin().await?;
    if code_taken(&mut tx, &request.code).await? {
        return Err(code_exists());
    }
    let now = local_now();
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO coupons (code, description, type, discount_value, min_order_amount, \
         valid_from, valid_until, max_redemptions, per_user_limit, redemption_count, active, \
         version, created_at, updated_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, 0, $10, 0, $11, $11) RETURNING id",
    )
    .bind(&request.code)
    .bind(&request.description)
    .bind(request.kind)
    .bind(request.value)
    .bind(request.min_order_amount)
    .bind(request.valid_from)
    .bind(request.valid_until)
    .bind(request.max_redemptions)
    .bind(request.per_user_limit.unwrap_or(1))
    .bind(request.active.unwrap_or(true))
    .bind(now)
    .fetch_one(&mut *tx)
    .await?;
    let coupon = find(&mut tx, id).await?;
    tx.commit().await?;
    json_status(&headers, StatusCode::CREATED, &CouponDto::from(coupon))
}

async fn update(
    State(state): State<AppState>,
    uri: Uri,
    headers: HeaderMap,
    bytes: Bytes,
) -> ApiResult<Response> {
    let id = id_of(&uri)?;
    let request = bind_request(&headers, &bytes)?;
    let mut tx = state.pool.begin().await?;
    let coupon = find(&mut tx, id).await?;
    validate_definition(&request)?;
    if request.code != coupon.code && code_taken(&mut tx, &request.code).await? {
        return Err(code_exists());
    }
    sqlx::query(
        "UPDATE coupons SET code = $1, description = $2, type = $3, discount_value = $4, \
         min_order_amount = $5, valid_from = $6, valid_until = $7, max_redemptions = $8, \
         per_user_limit = $9, active = $10, updated_at = $11, version = version + 1 \
         WHERE id = $12",
    )
    .bind(&request.code)
    .bind(&request.description)
    .bind(request.kind)
    .bind(request.value)
    .bind(request.min_order_amount)
    .bind(request.valid_from)
    .bind(request.valid_until)
    .bind(request.max_redemptions)
    .bind(request.per_user_limit.unwrap_or(1))
    .bind(request.active.unwrap_or(true))
    .bind(local_now())
    .bind(id)
    .execute(&mut *tx)
    .await?;
    let coupon = find(&mut tx, id).await?;
    tx.commit().await?;
    json(&headers, &CouponDto::from(coupon))
}

async fn delete(State(state): State<AppState>, uri: Uri) -> ApiResult<Response> {
    let id = id_of(&uri)?;
    let mut tx = state.pool.begin().await?;
    find(&mut tx, id).await?;
    let redeemed: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM coupon_redemptions WHERE coupon_id = $1)")
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
    if redeemed {
        return Err(ApiError::custom(
            StatusCode::CONFLICT,
            "Coupon has redemptions; deactivate it instead",
        ));
    }
    // `cart_coupons` rows go with it (ON DELETE CASCADE).
    sqlx::query("DELETE FROM coupons WHERE id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// `ApplyCouponDto`.
fn bind_code(headers: &HeaderMap, bytes: &[u8]) -> ApiResult<String> {
    let object = body::read_object(headers, bytes)?;
    let mut code = None;
    for (key, value) in &object.fields {
        if key == "code" {
            code = body::string(value, key)?;
        }
    }
    let mut v = Violations::new();
    v.field("code", code.as_deref())
        .not_blank("Coupon code is required")
        .size_max(64, "Coupon code is too long");
    v.finish()?;
    Ok(code.unwrap_or_default())
}

async fn apply(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    bytes: Bytes,
) -> ApiResult<Response> {
    let raw_code = bind_code(&headers, &bytes)?;
    let username = caller(&principal)?.username.clone();
    let mut tx = state.pool.begin().await?;
    let items = super::items(&mut tx, &username).await?;
    if super::subtotal(&items).is_zero() {
        return Err(ApiError::custom(StatusCode::BAD_REQUEST, "Cart is empty"));
    }
    let subtotal = super::subtotal(&items);
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM coupons c WHERE c.code = $1"
    )))
    .bind(normalize(&raw_code))
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else {
        return Err(ApiError::custom(StatusCode::NOT_FOUND, NOT_FOUND));
    };
    let coupon = Coupon::from_row(&row)?;
    if let Some(failure) = evaluate(&mut tx, &coupon, &username, subtotal).await? {
        return Err(failure.into());
    }
    sqlx::query(
        "INSERT INTO cart_coupons (username, coupon_id, applied_at) VALUES ($1, $2, $3) \
         ON CONFLICT (username) DO UPDATE SET coupon_id = EXCLUDED.coupon_id, \
         applied_at = EXCLUDED.applied_at",
    )
    .bind(&username)
    .bind(coupon.id)
    .bind(local_now())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    super::respond(&state, &headers, &username).await
}

async fn remove(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let username = caller(&principal)?.username.clone();
    sqlx::query("DELETE FROM cart_coupons WHERE username = $1")
        .bind(&username)
        .execute(&state.pool)
        .await?;
    super::respond(&state, &headers, &username).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bug_mode_b05_rounds_percentages_down() {
        assert_eq!(
            discount("PERCENTAGE", d("15"), d("33.33")).to_string(),
            "5.00"
        );
        crate::bugs::with_mode(true, || {
            assert_eq!(
                discount("PERCENTAGE", d("15"), d("33.33")).to_string(),
                "4.99"
            );
            assert_eq!(
                discount("PERCENTAGE", d("10.00"), d("99.99")).to_string(),
                "9.99"
            );
            assert_eq!(
                discount("FIXED_AMOUNT", d("5"), d("20.00")).to_string(),
                "5.00"
            );
            assert_eq!(discount("PERCENTAGE", d("10"), d("0")).to_string(), "0.00");
        });
    }

    fn d(text: &str) -> Decimal {
        text.parse().unwrap()
    }

    #[test]
    fn discounts_follow_coupon_pricing() {
        assert_eq!(
            discount("PERCENTAGE", d("10.00"), d("99.99")).to_string(),
            "10.00"
        );
        assert_eq!(
            discount("PERCENTAGE", d("15"), d("33.33")).to_string(),
            "5.00"
        );
        assert_eq!(
            discount("FIXED_AMOUNT", d("50"), d("20.00")).to_string(),
            "20.00"
        );
        assert_eq!(
            discount("FIXED_AMOUNT", d("5"), d("20.00")).to_string(),
            "5.00"
        );
        assert_eq!(discount("PERCENTAGE", d("10"), d("0")).to_string(), "0.00");
    }

    #[test]
    fn codes_are_trimmed_and_upper_cased() {
        assert_eq!(normalize("  welcome10 "), "WELCOME10");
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
            Err(ApiError::Validation(errors)) => errors,
            Err(other) => panic!("expected a validation error, got {other:?}"),
            Ok(_) => panic!("expected a validation error, the body was accepted"),
        }
    }

    fn fields(errors: &[(String, String)]) -> Vec<&str> {
        errors.iter().map(|(field, _)| field.as_str()).collect()
    }

    fn request(json: &str) -> ApiResult<CouponRequest> {
        bind_request(&json_headers(), json.as_bytes())
    }

    fn coupon(kind: &str) -> Coupon {
        let at = chrono::NaiveDate::from_ymd_opt(2020, 1, 1)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap();
        Coupon {
            id: 1,
            code: "SAVE10".into(),
            description: None,
            kind: kind.into(),
            value: d("10"),
            min_order_amount: None,
            valid_from: None,
            valid_until: None,
            max_redemptions: None,
            per_user_limit: 1,
            redemption_count: 0,
            active: true,
            created_at: at,
            updated_at: at,
        }
    }

    #[test]
    fn percentage_discounts_round_half_up_and_never_exceed_the_subtotal() {
        assert_eq!(
            discount("PERCENTAGE", d("12.5"), d("0.10")).to_string(),
            "0.01"
        );
        assert_eq!(
            discount("PERCENTAGE", d("33"), d("0.05")).to_string(),
            "0.02"
        );
        assert_eq!(
            discount("PERCENTAGE", d("100"), d("19.99")).to_string(),
            "19.99"
        );
        assert_eq!(
            discount("PERCENTAGE", d("150"), d("10.00")).to_string(),
            "10.00"
        );
        assert_eq!(
            discount("FIXED_AMOUNT", d("5.555"), d("10")).to_string(),
            "5.56"
        );
        assert_eq!(
            discount("FIXED_AMOUNT", d("5"), d("-1")).to_string(),
            "0.00"
        );
        // Anything but PERCENTAGE is a fixed amount.
        assert_eq!(discount("UNKNOWN", d("3"), d("10")).to_string(), "3.00");
    }

    #[test]
    fn normalisation_is_trim_and_unicode_upper_case() {
        assert_eq!(normalize("\tsave-10\n"), "SAVE-10");
        assert_eq!(normalize("straße"), "STRASSE");
        assert_eq!(normalize(""), "");
    }

    #[test]
    fn statuses_follow_activity_dates_and_redemptions() {
        let past = chrono::NaiveDate::from_ymd_opt(2000, 1, 1)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap();
        let future = chrono::NaiveDate::from_ymd_opt(2999, 1, 1)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap();
        assert_eq!(status_of(&coupon("PERCENTAGE")), "ACTIVE");
        let mut c = coupon("PERCENTAGE");
        c.active = false;
        c.valid_from = Some(future);
        assert_eq!(status_of(&c), "INACTIVE");
        let mut c = coupon("PERCENTAGE");
        c.valid_from = Some(future);
        assert_eq!(status_of(&c), "SCHEDULED");
        let mut c = coupon("PERCENTAGE");
        c.valid_until = Some(past);
        assert_eq!(status_of(&c), "EXPIRED");
        let mut c = coupon("PERCENTAGE");
        c.max_redemptions = Some(2);
        c.redemption_count = 2;
        assert_eq!(status_of(&c), "EXHAUSTED");
        c.redemption_count = 1;
        assert_eq!(status_of(&c), "ACTIVE");
    }

    #[test]
    fn a_valid_request_is_normalised() {
        let request = request(
            r#"{"code":"summer-25","type":"FIXED_AMOUNT","value":"5.5","minOrderAmount":0,
                "maxRedemptions":1,"perUserLimit":1,"active":false,"unknown":[]}"#,
        )
        .unwrap();
        assert_eq!(request.code, "SUMMER-25");
        assert_eq!(request.kind, "FIXED_AMOUNT");
        assert_eq!(request.value.to_string(), "5.5");
        assert_eq!(
            request.min_order_amount.map(|m| m.to_string()).as_deref(),
            Some("0")
        );
        assert_eq!(request.active, Some(false));
        // The pattern sees the untrimmed code.
        assert_eq!(
            fields(&errors(bind_request(
                &json_headers(),
                br#"{"code":" summer-25 ","type":"PERCENTAGE","value":1}"#
            ))),
            ["code"]
        );
    }

    #[test]
    fn missing_fields_are_reported_in_rank_order() {
        let errors = errors(request("{}"));
        assert_eq!(
            errors,
            [
                ("code".to_owned(), "Coupon code is required".to_owned()),
                ("type".to_owned(), "Coupon type is required".to_owned()),
                ("value".to_owned(), "Coupon value is required".to_owned()),
            ]
        );
    }

    #[test]
    fn coupon_values_and_limits_are_bounded() {
        let found = errors(request(
            r#"{"code":"ab","type":"PERCENTAGE","value":0,"minOrderAmount":-1,
                "maxRedemptions":0,"perUserLimit":0}"#,
        ));
        assert_eq!(
            fields(&found),
            [
                "code",
                "value",
                "maxRedemptions",
                "minOrderAmount",
                "perUserLimit"
            ]
        );
        let found = errors(request(
            r#"{"code":"OK1","type":"PERCENTAGE","value":123456789.999}"#,
        ));
        assert_eq!(
            found,
            [(
                "value".to_owned(),
                "Coupon value must have at most 8 digits and 2 decimals".to_owned()
            )]
        );
        assert_eq!(
            fields(&errors(request(&format!(
                r#"{{"code":"{}","type":"PERCENTAGE","value":1}}"#,
                "A".repeat(33)
            )))),
            ["code"]
        );
        assert!(
            request(&format!(
                r#"{{"code":"{}","type":"PERCENTAGE","value":0.01}}"#,
                "A".repeat(32)
            ))
            .is_ok()
        );
        assert_eq!(
            fields(&errors(request(&format!(
                r#"{{"code":"ABC","type":"PERCENTAGE","value":1,"description":"{}"}}"#,
                "d".repeat(256)
            )))),
            ["description"]
        );
    }

    #[test]
    fn unknown_types_and_wrong_json_types_are_unreadable() {
        assert!(matches!(
            request(r#"{"code":"ABC","type":"BOGUS","value":1}"#),
            Err(ApiError::Unreadable(..))
        ));
        assert!(matches!(
            request(r#"{"code":5,"type":"PERCENTAGE","value":1}"#),
            Err(ApiError::Unreadable(..))
        ));
        assert!(matches!(request("[]"), Err(ApiError::Unreadable(..))));
    }

    #[test]
    fn definitions_cap_percentages_and_order_dates() {
        let mut request = request(r#"{"code":"ABC","type":"PERCENTAGE","value":100}"#).unwrap();
        assert!(validate_definition(&request).is_ok());
        request.value = d("100.01");
        assert_eq!(
            validate_definition(&request),
            Err(ApiError::custom(
                StatusCode::BAD_REQUEST,
                "Percentage coupons cannot exceed 100"
            ))
        );
        request.kind = "FIXED_AMOUNT";
        assert!(validate_definition(&request).is_ok());
        let day = |n| {
            chrono::NaiveDate::from_ymd_opt(2030, 1, n)
                .unwrap()
                .and_hms_opt(0, 0, 0)
                .unwrap()
        };
        request.valid_from = Some(day(2));
        request.valid_until = Some(day(2));
        assert_eq!(
            validate_definition(&request),
            Err(ApiError::custom(
                StatusCode::BAD_REQUEST,
                "validUntil must be after validFrom"
            ))
        );
        request.valid_until = Some(day(3));
        assert!(validate_definition(&request).is_ok());
        request.valid_from = None;
        request.valid_until = Some(day(1));
        assert!(validate_definition(&request).is_ok());
    }

    #[test]
    fn the_apply_body_needs_a_short_code() {
        let bind = |json: &str| bind_code(&json_headers(), json.as_bytes());
        assert_eq!(bind(r#"{"code":" save10 "}"#).unwrap(), " save10 ");
        assert_eq!(
            errors(bind(r#"{"code":"  "}"#)),
            [("code".to_owned(), "Coupon code is required".to_owned())]
        );
        assert_eq!(
            errors(bind(&format!(r#"{{"code":"{}"}}"#, "x".repeat(65)))),
            [("code".to_owned(), "Coupon code is too long".to_owned())]
        );
        assert_eq!(fields(&errors(bind("{}"))), ["code"]);
    }
}
