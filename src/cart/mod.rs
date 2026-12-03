//! The cart and what can be applied to it: a coupon ([`coupons`]), a gift card and loyalty points
//! ([`tenders`]). VAT rates and display currencies ([`tax`], [`currency`]) live here too, next to
//! the cart's tax preview.
//!
//! A cart line keeps the unit price of the moment it was last added or updated, and the
//! summary flags lines whose product price changed since. Without a coupon, gift card or points
//! the summary is just `username, items, totalPrice, totalItems`.

pub(crate) mod coupons;
pub(crate) mod currency;
pub(crate) mod gift_cards;
pub(crate) mod loyalty;
pub(crate) mod tax;
pub(crate) mod tenders;

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use rust_decimal::Decimal;
use serde::Serialize;
use sqlx::{PgConnection, Row};

use crate::AppState;
use crate::body;
use crate::domain::DomainResult;
use crate::error::{ApiError, ApiResult};
use crate::params;
use crate::routing::{Access, Routes};
use crate::security::Principal;
use crate::users::{caller, json};
use crate::validation::Violations;

const BASE: &str = "/api/v1/cart";
const ITEM_NOT_FOUND: &str = "Cart item not found";
const CHANGED_CONCURRENTLY: &str = "Cart was changed concurrently, please retry";

pub(crate) fn routes(routes: &mut Routes) {
    use Access::Authenticated;
    let item = format!("{BASE}/items/{{productId}}");
    routes
        .route(Method::GET, BASE, Authenticated, get)
        .route(Method::DELETE, BASE, Authenticated, clear)
        .route(Method::POST, &format!("{BASE}/items"), Authenticated, add)
        .route(Method::PUT, &item, Authenticated, update)
        .route(Method::DELETE, &item, Authenticated, remove);
    coupons::routes(routes);
    gift_cards::routes(routes);
    loyalty::routes(routes);
    tax::routes(routes);
    currency::routes(routes);
}

/// `CartDto`. The optional fields are left out when null (`NON_NULL`).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CartDto {
    pub username: String,
    pub items: Vec<CartLine>,
    #[serde(serialize_with = "crate::money::number")]
    pub total_price: Decimal,
    pub total_items: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coupon_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coupon_valid: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coupon_message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(serialize_with = "crate::money::optional_number")]
    pub discount_amount: Option<Decimal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(serialize_with = "crate::money::optional_number")]
    pub total_after_discount: Option<Decimal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gift_card_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(serialize_with = "crate::money::optional_number")]
    pub gift_card_amount: Option<Decimal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub points_redeemed: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(serialize_with = "crate::money::optional_number")]
    pub points_amount: Option<Decimal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(serialize_with = "crate::money::optional_number")]
    pub amount_due: Option<Decimal>,
}

/// `CartItemDto` as a response: the price-change fields only when the price changed.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CartLine {
    pub product_id: i64,
    pub quantity: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price_changed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(serialize_with = "crate::money::optional_number")]
    pub unit_price: Option<Decimal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(serialize_with = "crate::money::optional_number")]
    pub current_price: Option<Decimal>,
}

/// A `cart_items` row with its product's current price.
#[derive(Debug, Clone)]
pub(crate) struct CartItem {
    pub product_id: i64,
    pub quantity: i32,
    /// The unit price the cart keeps and checkout charges.
    pub price: Decimal,
    pub current_price: Decimal,
}

/// The user's cart lines, without an `ORDER BY`: the lines come in the order PostgreSQL
/// returns them.
pub(crate) async fn items(conn: &mut PgConnection, username: &str) -> DomainResult<Vec<CartItem>> {
    let rows =
        sqlx::query("SELECT product_id, quantity, price FROM cart_items WHERE username = $1")
            .bind(username)
            .fetch_all(&mut *conn)
            .await?;
    let ids: Vec<i64> = rows
        .iter()
        .map(|row| row.try_get("product_id"))
        .collect::<Result<_, _>>()?;
    let prices: std::collections::HashMap<i64, Decimal> =
        sqlx::query_as("SELECT id, price FROM products WHERE id = ANY($1)")
            .bind(&ids)
            .fetch_all(&mut *conn)
            .await?
            .into_iter()
            .collect();
    rows.iter()
        .map(|row| {
            let product_id: i64 = row.try_get("product_id")?;
            let price: Decimal = row.try_get("price")?;
            Ok(CartItem {
                product_id,
                quantity: row.try_get("quantity")?,
                price,
                current_price: prices.get(&product_id).copied().unwrap_or(price),
            })
        })
        .collect()
}

/// `CouponService.subtotal`: the kept unit prices times the quantities.
#[must_use]
pub(crate) fn subtotal(items: &[CartItem]) -> Decimal {
    items.iter().fold(Decimal::ZERO, |total, item| {
        total + item.price * Decimal::from(item.quantity)
    })
}

/// `CartService.getCart`: the lines, the coupon preview and the tender split.
pub(crate) async fn summary(conn: &mut PgConnection, username: &str) -> DomainResult<CartDto> {
    let items = items(conn, username).await?;
    let subtotal = subtotal(&items);
    let coupon = coupons::preview(conn, username, subtotal).await?;
    let discount = coupon
        .as_ref()
        .map_or(Decimal::ZERO, |preview| preview.discount);
    let mut cart = CartDto {
        username: username.to_owned(),
        items: items
            .iter()
            .map(|item| {
                let changed = item.price != item.current_price;
                CartLine {
                    product_id: item.product_id,
                    quantity: item.quantity,
                    price_changed: changed.then_some(true),
                    unit_price: changed.then_some(item.price),
                    current_price: changed.then_some(item.current_price),
                }
            })
            .collect(),
        total_price: subtotal,
        // Bug mode B09.
        total_items: if crate::bugs::on(crate::bugs::Bug::B09) {
            i32::try_from(items.len()).unwrap_or(i32::MAX)
        } else {
            items
                .iter()
                .fold(0i32, |total, item| total.wrapping_add(item.quantity))
        },
        coupon_code: None,
        coupon_valid: None,
        coupon_message: None,
        discount_amount: None,
        total_after_discount: None,
        gift_card_code: None,
        gift_card_amount: None,
        points_redeemed: None,
        points_amount: None,
        amount_due: None,
    };
    if let Some(preview) = coupon {
        cart.coupon_code = Some(preview.code);
        cart.coupon_valid = Some(preview.valid);
        cart.coupon_message = preview.message;
        cart.discount_amount = Some(discount);
        cart.total_after_discount = Some(subtotal - discount);
    }
    tenders::contribute(conn, username, subtotal - discount, &mut cart).await?;
    Ok(cart)
}

/// The user's cart as a JSON response.
pub(crate) async fn respond(
    state: &AppState,
    headers: &HeaderMap,
    username: &str,
) -> ApiResult<Response> {
    let mut conn = state.pool.acquire().await?;
    let cart = summary(&mut conn, username).await?;
    json(headers, &cart)
}

/// Whether the user's cart has no lines (`CartTenderService.requireItems`).
pub(crate) async fn is_empty(conn: &mut PgConnection, username: &str) -> DomainResult<bool> {
    let any: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM cart_items WHERE username = $1)")
            .bind(username)
            .fetch_one(&mut *conn)
            .await?;
    Ok(!any)
}

/// `CartExceptionHandler`: the cart wording of the concurrent-modification 409.
fn cart_error(error: ApiError) -> ApiError {
    match error {
        ApiError::Concurrent => ApiError::custom(StatusCode::CONFLICT, CHANGED_CONCURRENTLY),
        other => other,
    }
}

fn insufficient_stock(product_id: i64) -> ApiError {
    ApiError::Custom(
        StatusCode::CONFLICT,
        format!("Insufficient stock for product {product_id}"),
    )
}

async fn get(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let username = caller(&principal)?.username.clone();
    respond(&state, &headers, &username).await
}

async fn clear(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
) -> ApiResult<Response> {
    let username = caller(&principal)?.username.clone();
    clear_cart(&state, &username).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// `CartService.clearCart`: the lines, the coupon and the tenders.
pub(crate) async fn clear_cart(state: &AppState, username: &str) -> ApiResult<()> {
    let mut tx = state.pool.begin().await?;
    for table in ["cart_items", "cart_coupons", "cart_tenders"] {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {table} WHERE username = $1"
        )))
        .bind(username)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// `CartService.removeFromCart`: 404 `Cart item not found` without the line.
pub(crate) async fn remove_line(
    state: &AppState,
    username: &str,
    product_id: i64,
) -> ApiResult<()> {
    let deleted = sqlx::query("DELETE FROM cart_items WHERE username = $1 AND product_id = $2")
        .bind(username)
        .bind(product_id)
        .execute(&state.pool)
        .await
        .map_err(|error| cart_error(error.into()))?
        .rows_affected();
    if deleted == 0 {
        return Err(ApiError::custom(StatusCode::NOT_FOUND, ITEM_NOT_FOUND));
    }
    Ok(())
}

/// The add request (`CartItemDto`); the read-only price fields are ignored on input.
fn bind_add(headers: &HeaderMap, bytes: &[u8]) -> ApiResult<(i64, i32)> {
    let object = body::read_object(headers, bytes)?;
    let (mut product_id, mut quantity) = (None, None);
    for (key, value) in &object.fields {
        match key.as_str() {
            "productId" => product_id = body::long(value, key)?,
            "quantity" => quantity = body::integer(value, key)?,
            _ => {}
        }
    }
    let mut v = Violations::new();
    if product_id.is_none() {
        v.add("productId", "NotNull", "must not be null");
    }
    match quantity {
        None => v.add("quantity", "NotNull", "must not be null"),
        Some(q) if q < 1 => v.add("quantity", "Min", "must be greater than or equal to 1"),
        Some(_) => {}
    }
    v.finish()?;
    Ok((product_id.unwrap_or_default(), quantity.unwrap_or_default()))
}

async fn add(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    bytes: Bytes,
) -> ApiResult<Response> {
    let (product_id, quantity) = bind_add(&headers, &bytes)?;
    let username = caller(&principal)?.username.clone();
    add_item(&state, &username, product_id, quantity)
        .await
        .map_err(cart_error)?;
    respond(&state, &headers, &username).await
}

pub(crate) async fn add_item(
    state: &AppState,
    username: &str,
    product_id: i64,
    quantity: i32,
) -> ApiResult<()> {
    let mut tx = state.pool.begin().await?;
    let product: Option<(Decimal, i32)> =
        sqlx::query_as("SELECT price, stock_quantity FROM products WHERE id = $1")
            .bind(product_id)
            .fetch_optional(&mut *tx)
            .await?;
    let Some((price, stock)) = product else {
        return Err(ApiError::custom(StatusCode::NOT_FOUND, "Product not found"));
    };
    // Locked: two parallel adds to the same line both count.
    let line: Option<(i64, i32)> = sqlx::query_as(
        "SELECT id, quantity FROM cart_items WHERE username = $1 AND product_id = $2 FOR NO KEY UPDATE",
    )
    .bind(username)
    .bind(product_id)
    .fetch_optional(&mut *tx)
    .await?;
    // The addition wraps, and the stock check then refuses the negative quantity.
    let new_quantity = line.map_or(quantity, |(_, current)| current.wrapping_add(quantity));
    // Bug mode B08.
    let new_quantity = if crate::bugs::on(crate::bugs::Bug::B08) {
        quantity
    } else {
        new_quantity
    };
    if new_quantity < 0 || new_quantity > stock {
        return Err(insufficient_stock(product_id));
    }
    match line {
        Some((id, _)) => {
            sqlx::query(
                "UPDATE cart_items SET quantity = $1, price = $2, version = version + 1 WHERE id = $3",
            )
            .bind(new_quantity)
            .bind(price)
            .bind(id)
            .execute(&mut *tx)
            .await?;
        }
        None => {
            sqlx::query(
                "INSERT INTO cart_items (price, quantity, username, version, product_id) \
                 VALUES ($1, $2, $3, 0, $4)",
            )
            .bind(price)
            .bind(new_quantity)
            .bind(username)
            .bind(product_id)
            .execute(&mut *tx)
            .await?;
        }
    }
    tx.commit().await?;
    Ok(())
}

fn path_product_id(uri: &Uri) -> ApiResult<i64> {
    params::long_segment(uri, 5, "productId")
}

/// The update request (`UpdateCartItemDto`).
fn bind_update(headers: &HeaderMap, bytes: &[u8]) -> ApiResult<i32> {
    let object = body::read_object(headers, bytes)?;
    let mut quantity = None;
    for (key, value) in &object.fields {
        if key == "quantity" {
            quantity = body::integer(value, key)?;
        }
    }
    let mut v = Violations::new();
    match quantity {
        None => v.add("quantity", "NotNull", "must not be null"),
        Some(q) if q < 0 => v.add("quantity", "Min", "Quantity cannot be negative"),
        Some(_) => {}
    }
    v.finish()?;
    Ok(quantity.unwrap_or_default())
}

async fn update(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    uri: Uri,
    headers: HeaderMap,
    bytes: Bytes,
) -> ApiResult<Response> {
    let product_id = path_product_id(&uri)?;
    let quantity = bind_update(&headers, &bytes)?;
    let username = caller(&principal)?.username.clone();
    update_item(&state, &username, product_id, quantity)
        .await
        .map_err(cart_error)?;
    respond(&state, &headers, &username).await
}

pub(crate) async fn update_item(
    state: &AppState,
    username: &str,
    product_id: i64,
    quantity: i32,
) -> ApiResult<()> {
    let mut tx = state.pool.begin().await?;
    // Locked so parallel quantity updates of one line apply one after another.
    let line: Option<(i64, i32, Decimal, Decimal, i32)> = sqlx::query_as(
        "SELECT c.id, c.quantity, c.price, p.price, p.stock_quantity FROM cart_items c \
         JOIN products p ON p.id = c.product_id \
         WHERE c.username = $1 AND c.product_id = $2 FOR NO KEY UPDATE OF c",
    )
    .bind(username)
    .bind(product_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((id, current_quantity, kept_price, price, stock)) = line else {
        return Err(ApiError::custom(StatusCode::NOT_FOUND, ITEM_NOT_FOUND));
    };
    if quantity == 0 {
        sqlx::query("DELETE FROM cart_items WHERE id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
    } else {
        if quantity > stock {
            return Err(insufficient_stock(product_id));
        }
        // Write (and bump the version) only when something changed.
        if quantity == current_quantity && kept_price == price {
            tx.commit().await?;
            return Ok(());
        }
        sqlx::query(
            "UPDATE cart_items SET quantity = $1, price = $2, version = version + 1 WHERE id = $3",
        )
        .bind(quantity)
        .bind(price)
        .bind(id)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

async fn remove(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    uri: Uri,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let product_id = path_product_id(&uri)?;
    let username = caller(&principal)?.username.clone();
    remove_line(&state, &username, product_id).await?;
    respond(&state, &headers, &username).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(text: &str) -> Decimal {
        text.parse().unwrap()
    }

    #[test]
    fn the_subtotal_keeps_the_price_scale() {
        let line = |price: &str, quantity| CartItem {
            product_id: 1,
            quantity,
            price: d(price),
            current_price: d(price),
        };
        assert_eq!(subtotal(&[]).to_string(), "0");
        assert_eq!(
            subtotal(&[line("10.00", 2), line("0.99", 1)]).to_string(),
            "20.99"
        );
    }

    #[test]
    fn a_plain_cart_has_four_fields() {
        let cart = CartDto {
            username: "u".into(),
            items: vec![CartLine {
                product_id: 1,
                quantity: 2,
                price_changed: None,
                unit_price: None,
                current_price: None,
            }],
            total_price: d("20.00"),
            total_items: 2,
            coupon_code: None,
            coupon_valid: None,
            coupon_message: None,
            discount_amount: None,
            total_after_discount: None,
            gift_card_code: None,
            gift_card_amount: None,
            points_redeemed: None,
            points_amount: None,
            amount_due: None,
        };
        assert_eq!(
            crate::json::to_string(&cart),
            r#"{"username":"u","items":[{"productId":1,"quantity":2}],"totalPrice":20.00,"totalItems":2}"#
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
            Err(ApiError::Validation(errors)) => errors,
            Err(other) => panic!("expected a validation error, got {other:?}"),
            Ok(_) => panic!("expected a validation error, the body was accepted"),
        }
    }

    #[test]
    fn subtotals_add_scales_like_big_decimal() {
        let line = |price: &str, quantity| CartItem {
            product_id: 1,
            quantity,
            price: d(price),
            current_price: d("0"),
        };
        assert_eq!(subtotal(&[line("1.5", 3)]).to_string(), "4.5");
        assert_eq!(
            subtotal(&[line("1.5", 0), line("2.25", 2)]).to_string(),
            "4.50"
        );
        // The kept price counts, not the current one.
        assert_eq!(subtotal(&[line("9.99", 1)]).to_string(), "9.99");
    }

    #[test]
    fn add_requests_need_a_product_and_a_positive_quantity() {
        let bind = |json: &str| bind_add(&json_headers(), json.as_bytes());
        assert_eq!(
            bind(r#"{"productId":7,"quantity":2,"price":1}"#).unwrap(),
            (7, 2)
        );
        assert_eq!(
            errors(bind("{}")),
            [
                ("productId".to_owned(), "must not be null".to_owned()),
                ("quantity".to_owned(), "must not be null".to_owned()),
            ]
        );
        assert_eq!(
            errors(bind(r#"{"productId":1,"quantity":0}"#)),
            [(
                "quantity".to_owned(),
                "must be greater than or equal to 1".to_owned()
            )]
        );
        assert!(matches!(
            bind(r#"{"productId":1,"quantity":1.5}"#),
            Err(ApiError::Unreadable(..))
        ));
    }

    #[test]
    fn update_requests_allow_zero() {
        let bind = |json: &str| bind_update(&json_headers(), json.as_bytes());
        assert_eq!(bind(r#"{"quantity":0}"#).unwrap(), 0);
        assert_eq!(
            errors(bind(r#"{"quantity":-1}"#)),
            [(
                "quantity".to_owned(),
                "Quantity cannot be negative".to_owned()
            )]
        );
        assert_eq!(
            errors(bind(r#"{"quantity":null}"#)),
            [("quantity".to_owned(), "must not be null".to_owned())]
        );
    }

    #[test]
    fn cart_errors_use_the_cart_wording() {
        assert_eq!(
            cart_error(ApiError::Concurrent),
            ApiError::custom(StatusCode::CONFLICT, CHANGED_CONCURRENTLY)
        );
        assert_eq!(cart_error(ApiError::Conflict), ApiError::Conflict);
        assert_eq!(
            insufficient_stock(9),
            ApiError::Custom(
                StatusCode::CONFLICT,
                "Insufficient stock for product 9".into()
            )
        );
        assert_eq!(
            path_product_id(&"/api/v1/cart/items/12".parse().unwrap()).unwrap(),
            12
        );
        assert!(path_product_id(&"/api/v1/cart/items/x".parse().unwrap()).is_err());
    }
}
