//! Checkout, a small saga that never holds a database connection while it calls warehouse-service:
//!
//! 1. a read step validates the cart (or finds the order an idempotency key replays);
//! 2. the stock is reserved with no transaction open;
//! 3. a write transaction claims the reservation, stores the order with the reservation id,
//!    prices the coupon, VAT and tenders, applies the reserved levels to the projection, clears
//!    the cart and publishes `order.created`;
//! 4. the reservation is confirmed (or released when nothing was stored).
//!
//! A cart that changed between steps 1 and 3 starts the saga again, at most three times.

use std::collections::BTreeMap;

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::Response;
use chrono::Utc;
use regex::Regex;
use rust_decimal::Decimal;
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, Row};
use uuid::Uuid;

use crate::AppState;
use crate::body;
use crate::cart::{coupons, gift_cards, loyalty, tax, tenders};
use crate::catalog::local_now;
use crate::domain::{DomainError, DomainResult};
use crate::error::ApiResult;
use crate::events::{self, Effects, Event, Kind};
use crate::security::Principal;
use crate::stock::ledger::LedgerError;
use crate::users::caller;
use crate::validation::Violations;

use super::Order;

const MAX_CHECKOUT_ATTEMPTS: u32 = 3;
const IDEMPOTENCY_TTL_HOURS: i64 = 24;

/// `AddressDto` as bound and validated.
#[derive(Debug, Clone, Default)]
pub(crate) struct Address {
    pub street: Option<String>,
    pub city: Option<String>,
    pub state: Option<String>,
    pub zip_code: Option<String>,
    pub country: Option<String>,
}

fn zip_pattern() -> &'static Regex {
    static PATTERN: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(r"^(?:[0-9]{2}(?:-[0-9]{3})?|[0-9]{5}(?:-[0-9]{4})?)$").expect("a pattern")
    })
}

fn idempotency_pattern() -> &'static Regex {
    static PATTERN: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    PATTERN.get_or_init(|| Regex::new(r"^[A-Za-z0-9_-]{8,64}$").expect("a pattern"))
}

/// `@Valid @RequestBody AddressDto`.
fn bind_address(headers: &HeaderMap, bytes: &[u8]) -> ApiResult<Address> {
    let object = body::read_object(headers, bytes)?;
    let mut address = Address::default();
    for (key, value) in &object.fields {
        match key.as_str() {
            "street" => address.street = body::string(value, key)?,
            "city" => address.city = body::string(value, key)?,
            "state" => address.state = body::string(value, key)?,
            "zipCode" => address.zip_code = body::string(value, key)?,
            "country" => address.country = body::string(value, key)?,
            _ => {}
        }
    }
    validate_address(&address)?;
    Ok(address)
}

/// `@Valid AddressDto`.
pub(crate) fn validate_address(address: &Address) -> ApiResult<()> {
    let mut v = Violations::new();
    v.field("street", address.street.as_deref())
        .not_blank("Street is required")
        .size_max(255, "Street must be at most 255 characters");
    v.field("city", address.city.as_deref())
        .not_blank("City is required")
        .size_max(255, "City must be at most 255 characters");
    v.field("state", address.state.as_deref())
        .not_blank("State is required")
        .size_max(255, "State must be at most 255 characters");
    v.field("zipCode", address.zip_code.as_deref())
        .not_blank("Zip code is required")
        .pattern(zip_pattern(), "Invalid postal/zip code format");
    v.field("country", address.country.as_deref())
        .not_blank("Country is required")
        .size_max(255, "Country must be at most 255 characters");
    v.finish()
}

/// `OrderService.requestHash`: SHA-256 of the address fields joined by U+001F.
fn request_hash(address: &Address) -> String {
    let field = |value: &Option<String>| value.clone().unwrap_or_default();
    let canonical = [
        field(&address.street),
        field(&address.city),
        field(&address.state),
        field(&address.zip_code),
        field(&address.country),
    ]
    .join("\u{1f}");
    hex(&Sha256::digest(canonical.as_bytes()))
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::new(), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
}

/// `@RequestHeader(value = "Idempotency-Key", required = false) String`: several values are
/// joined with commas.
fn idempotency_key(headers: &HeaderMap) -> Option<String> {
    let values: Vec<&str> = headers
        .get_all("idempotency-key")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .collect();
    (!values.is_empty()).then(|| values.join(","))
}

/// `POST /api/v1/orders`.
pub(crate) async fn create(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    bytes: Bytes,
) -> ApiResult<Response> {
    let address = bind_address(&headers, &bytes)?;
    let key = idempotency_key(&headers);
    let username = caller(&principal)?.username.clone();
    let (order, replayed) = create_order(&state, &username, &address, key.as_deref()).await?;
    let mut response = super::respond(&headers, StatusCode::CREATED, &order)?;
    if replayed {
        response
            .headers_mut()
            .insert("Idempotent-Replayed", HeaderValue::from_static("true"));
    }
    Ok(response)
}

enum Attempt {
    Done(Box<Order>, bool),
    CartChanged,
}

/// `OrderService.createOrder`: the order and whether it replays an earlier one.
pub(crate) async fn create_order(
    state: &AppState,
    username: &str,
    address: &Address,
    key: Option<&str>,
) -> DomainResult<(Order, bool)> {
    if key.is_some_and(|key| !idempotency_pattern().is_match(key)) {
        return Err(DomainError::Invalid(
            "Idempotency-Key must be 8-64 letters, digits, hyphens or underscores".into(),
        ));
    }
    let mut attempt = 1;
    loop {
        if let Attempt::Done(order, replayed) =
            attempt_checkout(state, username, address, key).await?
        {
            return Ok((*order, replayed));
        }
        if attempt >= MAX_CHECKOUT_ATTEMPTS {
            return Err(DomainError::Conflict(
                "Cart changed during checkout; please try again".into(),
            ));
        }
        attempt += 1;
    }
}

/// A cart line as checkout reads it.
#[derive(Debug, Clone)]
struct CartLine {
    product_id: i64,
    quantity: i32,
    price: Decimal,
    stock: i32,
}

async fn cart_lines(
    conn: &mut PgConnection,
    username: &str,
    lock: bool,
) -> DomainResult<Vec<CartLine>> {
    // No ORDER BY: the rows come in physical order.
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT c.product_id, c.quantity, c.price, p.stock_quantity FROM cart_items c \
         JOIN products p ON p.id = c.product_id WHERE c.username = $1{}",
        if lock { " FOR NO KEY UPDATE OF c" } else { "" }
    )))
    .bind(username)
    .fetch_all(&mut *conn)
    .await?;
    rows.iter()
        .map(|row| {
            Ok(CartLine {
                product_id: row.try_get("product_id")?,
                quantity: row.try_get("quantity")?,
                price: row.try_get("price")?,
                stock: row.try_get("stock_quantity")?,
            })
        })
        .collect::<Result<Vec<_>, sqlx::Error>>()
        .map_err(Into::into)
}

/// `quantitiesOf`: quantity per product, in product id order.
fn quantities(lines: &[CartLine]) -> BTreeMap<i64, i32> {
    let mut quantities = BTreeMap::new();
    for line in lines {
        let total = quantities.entry(line.product_id).or_insert(0_i32);
        *total = total.wrapping_add(line.quantity);
    }
    quantities
}

/// The order an unexpired idempotency key of the user points to; 409 when it was used with
/// another address.
async fn prior_order(
    conn: &mut PgConnection,
    username: &str,
    key: &str,
    hash: &str,
    only_unexpired: bool,
) -> DomainResult<Option<Order>> {
    let row: Option<(i64, String, chrono::NaiveDateTime)> = sqlx::query_as(
        "SELECT order_id, request_hash, created_at FROM order_idempotency_keys \
         WHERE username = $1 AND idempotency_key = $2",
    )
    .bind(username)
    .bind(key)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((order_id, stored_hash, created_at)) = row else {
        return Ok(None);
    };
    if only_unexpired && created_at < local_now() - chrono::Duration::hours(IDEMPOTENCY_TTL_HOURS) {
        return Ok(None);
    }
    if stored_hash != hash {
        return Err(DomainError::Conflict(
            "Idempotency-Key was already used with a different request".into(),
        ));
    }
    super::find_with(conn, order_id, false, super::Items::Lazy).await
}

async fn attempt_checkout(
    state: &AppState,
    username: &str,
    address: &Address,
    key: Option<&str>,
) -> DomainResult<Attempt> {
    let hash = request_hash(address);
    // Step 1, read only.
    let planned = {
        let mut conn = state.pool.acquire().await?;
        let lines = cart_lines(&mut conn, username, false).await?;
        if let Some(key) = key
            && let Some(order) = prior_order(&mut conn, username, key, &hash, true).await?
        {
            return Ok(Attempt::Done(Box::new(order), true));
        }
        if lines.is_empty() {
            return Err(DomainError::Invalid("Cart is empty".into()));
        }
        let quantities = quantities(&lines);
        // Fast 409 against the projection; warehouse-service decides at the reservation.
        for (product_id, quantity) in &quantities {
            let stock = lines
                .iter()
                .find(|line| line.product_id == *product_id)
                .map_or(0, |line| line.stock);
            if *quantity < 0 || *quantity > stock {
                return Err(DomainError::Conflict(format!(
                    "Insufficient stock for product {product_id}"
                )));
            }
        }
        quantities
    };
    // Step 2, no transaction open.
    let reservation_id = Uuid::new_v4();
    let reserved = match reserve(state, reservation_id, username, &planned).await {
        Ok(lines) => lines,
        Err((error, unknown_outcome)) => {
            if unknown_outcome {
                // The reserve may have deducted the stock before its answer was lost.
                state.stock.release_abandoned(reservation_id).await;
            }
            return Err(error);
        }
    };
    // Step 3.
    let mut effects = Effects::default();
    let placed = place_order(
        state,
        username,
        address,
        key,
        &hash,
        &planned,
        reservation_id,
        &reserved,
        &mut effects,
    )
    .await;
    match placed {
        Ok(Placement::Created(order)) => {
            effects.run(state).await;
            confirm_quietly(state, reservation_id, order.id).await;
            Ok(Attempt::Done(Box::new(order), false))
        }
        Ok(Placement::Replayed(order)) => {
            release_quietly(state, reservation_id).await;
            Ok(Attempt::Done(Box::new(order), true))
        }
        Ok(Placement::CartChanged) => {
            release_quietly(state, reservation_id).await;
            Ok(Attempt::CartChanged)
        }
        Err(error) => {
            release_quietly(state, reservation_id).await;
            Err(error)
        }
    }
}

/// `reserve` with `reserveOrSendInitialStock`: a product warehouse-service does not know yet
/// gets its pending `INITIAL_STOCK` command sent and the reservation tried once more. The error
/// says whether the outcome is unknown (503: the reserve may have happened).
async fn reserve(
    state: &AppState,
    reservation_id: Uuid,
    username: &str,
    quantities: &BTreeMap<i64, i32>,
) -> Result<Vec<crate::stock::ledger::ReservedLine>, (DomainError, bool)> {
    let lines: Vec<(i64, i32)> = quantities.iter().map(|(p, q)| (*p, *q)).collect();
    let mut outcome = state
        .stock
        .ledger
        .reserve(reservation_id, username, &lines)
        .await;
    if let Err(LedgerError::Rejected {
        status: 404,
        product_id: Some(product_id),
        ..
    }) = &outcome
        && state.stock.send_pending_initial_stock(*product_id).await
    {
        outcome = state
            .stock
            .ledger
            .reserve(reservation_id, username, &lines)
            .await;
    }
    outcome.map_err(|error| match error {
        LedgerError::Unavailable => (
            DomainError::Unavailable(crate::stock::ledger::UNAVAILABLE.into()),
            true,
        ),
        LedgerError::Rejected { status: 404, .. } => {
            (DomainError::NotFound("Product not found".into()), false)
        }
        LedgerError::Rejected { product_id, .. } => {
            let short = product_id.unwrap_or_else(|| *quantities.keys().next().unwrap_or(&0));
            (
                DomainError::Conflict(format!("Insufficient stock for product {short}")),
                false,
            )
        }
    })
}

enum Placement {
    Created(Order),
    Replayed(Order),
    CartChanged,
}

/// `claimReservation`: the claim row is inserted and deleted at once, but its key stays locked
/// until commit; a reaper tombstone makes the insert fail (409).
async fn claim_reservation(conn: &mut PgConnection, reservation_id: Uuid) -> DomainResult<()> {
    let inserted = sqlx::query(
        "INSERT INTO stock_reservation_claims (reservation_id, created_at) VALUES ($1, $2)",
    )
    .bind(reservation_id)
    .bind(Utc::now())
    .execute(&mut *conn)
    .await;
    match inserted {
        Ok(_) => {}
        Err(error) => {
            return Err(match DomainError::from(error) {
                DomainError::DataIntegrity => DomainError::Conflict(
                    "Stock reservation expired during checkout; please try again".into(),
                ),
                other => other,
            });
        }
    }
    sqlx::query("DELETE FROM stock_reservation_claims WHERE reservation_id = $1")
        .bind(reservation_id)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// The order's amounts while it is priced (`OrderEntity` before `save`).
#[derive(Debug, Default)]
struct Pricing {
    total: Decimal,
    tax: Option<(String, Decimal, Decimal, Decimal)>,
    gift_card: Option<(String, Decimal)>,
    points: Option<(i64, Decimal)>,
}

/// `VatCheckoutContributor`: the VAT contained in the total, for a known country.
async fn contribute_vat(
    conn: &mut PgConnection,
    address: &Address,
    pricing: &mut Pricing,
) -> DomainResult<()> {
    let country = address.country.clone().unwrap_or_default();
    pricing.tax = match tax::rate_for(conn, &country).await? {
        Some(rate) => {
            let (rate_value, tax_amount, net) = vat_of(pricing.total, rate.rate);
            Some((rate.country_code, rate_value, tax_amount, net))
        }
        None => None,
    };
    Ok(())
}

/// The rate, tax and net amount of the order's VAT.
fn vat_of(total: Decimal, rate: Decimal) -> (Decimal, Decimal, Decimal) {
    // Bug mode B13.
    if crate::bugs::on(crate::bugs::Bug::B13) {
        let gross = crate::money::set_scale(total, 2);
        let rate = crate::money::set_scale(rate, 2);
        let tax = crate::money::divide(gross * rate, Decimal::ONE_HUNDRED, 2);
        return (rate, tax, gross - tax);
    }
    tax::vat_breakdown(total, rate)
}

/// `TenderCheckoutContributor`: pays part of the order with the cart's gift card and points.
async fn contribute_tenders(
    conn: &mut PgConnection,
    username: &str,
    pricing: &mut Pricing,
) -> DomainResult<()> {
    let selection: Option<(Option<String>, Option<i64>)> = sqlx::query_as(
        "SELECT gift_card_code, points FROM cart_tenders WHERE username = $1 FOR NO KEY UPDATE",
    )
    .bind(username)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((code, points)) = selection else {
        return Ok(());
    };
    let mut card = match &code {
        Some(code) => Some(gift_cards::lock_for_checkout(conn, code).await?),
        None => None,
    };
    let split = tenders::split(
        pricing.total,
        card.as_ref().map(|card| card.balance),
        points,
    );
    if let Some(redeemed) = split.points_redeemed
        && redeemed > 0
    {
        loyalty::debit_for_checkout(conn, username, redeemed).await?;
        pricing.points = Some((redeemed, split.points_amount.unwrap_or_default()));
    }
    if let (Some(card), Some(amount)) = (card.as_mut(), split.gift_card_amount)
        && amount > Decimal::ZERO
    {
        gift_cards::debit(conn, card, amount).await?;
        pricing.gift_card = Some((card.code.clone(), amount));
    }
    sqlx::query("DELETE FROM cart_tenders WHERE username = $1")
        .bind(username)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

#[expect(clippy::too_many_arguments, reason = "the saga's state, passed as is")]
async fn place_order(
    state: &AppState,
    username: &str,
    address: &Address,
    key: Option<&str>,
    hash: &str,
    planned: &BTreeMap<i64, i32>,
    reservation_id: Uuid,
    reserved: &[crate::stock::ledger::ReservedLine],
    effects: &mut Effects,
) -> DomainResult<Placement> {
    let mut tx = state.pool.begin().await?;
    claim_reservation(&mut tx, reservation_id).await?;
    let lines = cart_lines(&mut tx, username, true).await?;
    if let Some(key) = key {
        sqlx::query(
            "DELETE FROM order_idempotency_keys WHERE username = $1 AND idempotency_key = $2 \
             AND created_at < $3",
        )
        .bind(username)
        .bind(key)
        .bind(local_now() - chrono::Duration::hours(IDEMPOTENCY_TTL_HOURS))
        .execute(&mut *tx)
        .await?;
        if let Some(order) = prior_order(&mut tx, username, key, hash, false).await? {
            tx.commit().await?;
            return Ok(Placement::Replayed(order));
        }
    }
    if lines.is_empty() {
        return Err(DomainError::Invalid("Cart is empty".into()));
    }
    if quantities(&lines) != *planned {
        return Ok(Placement::CartChanged);
    }
    let subtotal = lines.iter().fold(Decimal::ZERO, |sum, line| {
        sum + line.price * Decimal::from(line.quantity)
    });
    let quote = coupons::quote_for_checkout(&mut tx, username, subtotal).await?;
    let discount = quote.as_ref().map_or(Decimal::ZERO, |quote| quote.discount);
    let mut pricing = Pricing {
        total: subtotal - discount,
        ..Pricing::default()
    };
    contribute_vat(&mut tx, address, &mut pricing).await?;
    contribute_tenders(&mut tx, username, &mut pricing).await?;
    let now = local_now();
    let expires_at = state.config.reservation.enabled.then(|| {
        events::truncate_millis(
            Utc::now()
                + chrono::Duration::from_std(state.config.reservation.ttl).unwrap_or_default(),
        )
    });
    let (tax_country, tax_rate, tax_amount, net_amount) = match pricing.tax {
        Some((country, rate, tax, net)) => (Some(country), Some(rate), Some(tax), Some(net)),
        None => (None, None, None, None),
    };
    let order_id: i64 = sqlx::query_scalar(
        "INSERT INTO orders (created_at, city, country, state, street, zip_code, status, \
         total_amount, updated_at, username, inventory_state, subtotal_amount, discount_amount, \
         coupon_code, fulfilment_state, refunded_amount, gift_card_code, gift_card_amount, \
         points_redeemed, points_amount, tax_country, tax_rate, tax_amount, net_amount, \
         reservation_expires_at, stock_reservation_id) \
         VALUES ($1, $2, $3, $4, $5, $6, 'PENDING', $7, $1, $8, 'DEDUCTED', $9, $10, $11, 'NONE', \
         0, $12, $13, $14, $15, $16, $17, $18, $19, $20, $21) RETURNING id",
    )
    .bind(now)
    .bind(&address.city)
    .bind(&address.country)
    .bind(&address.state)
    .bind(&address.street)
    .bind(&address.zip_code)
    .bind(pricing.total)
    .bind(username)
    .bind(subtotal)
    .bind(discount)
    .bind(quote.as_ref().map(|quote| quote.coupon.code.clone()))
    .bind(pricing.gift_card.as_ref().map(|(code, _)| code.clone()))
    .bind(pricing.gift_card.as_ref().map(|(_, amount)| *amount))
    .bind(pricing.points.map(|(points, _)| points))
    .bind(pricing.points.map(|(_, amount)| amount))
    .bind(tax_country)
    .bind(tax_rate)
    .bind(tax_amount)
    .bind(net_amount)
    .bind(expires_at)
    .bind(reservation_id)
    .fetch_one(&mut *tx)
    .await?;
    for line in &lines {
        sqlx::query(
            "INSERT INTO order_items (price, quantity, order_id, product_id) VALUES ($1, $2, $3, $4)",
        )
        .bind(line.price)
        .bind(line.quantity)
        .bind(order_id)
        .bind(line.product_id)
        .execute(&mut *tx)
        .await?;
    }
    // The reserved levels, products locked in id order.
    let mut levels: Vec<_> = reserved.to_vec();
    levels.sort_by_key(|line| line.product_id);
    for line in levels {
        crate::stock::apply_level(
            &mut tx,
            line.product_id,
            line.quantity_after,
            line.ledger_version,
        )
        .await?;
    }
    if let Some(quote) = &quote {
        coupons::record_redemption(&mut tx, quote, order_id, username).await?;
    }
    sqlx::query("DELETE FROM cart_items WHERE username = $1")
        .bind(username)
        .execute(&mut *tx)
        .await?;
    if let Some(key) = key {
        sqlx::query(
            "INSERT INTO order_idempotency_keys (username, idempotency_key, request_hash, \
             order_id, created_at) VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(username)
        .bind(key)
        .bind(hash)
        .bind(order_id)
        .bind(local_now())
        .execute(&mut *tx)
        .await?;
    }
    let order = super::get_with(&mut tx, order_id, super::Items::Lazy).await?;
    events::publish(
        &mut tx,
        effects,
        Event::order(Kind::OrderCreated, &order.facts(), []),
    )
    .await?;
    tx.commit().await?;
    Ok(Placement::Created(order))
}

/// Step 4: ties the reservation to the order; the reaper confirms it when this fails.
async fn confirm_quietly(state: &AppState, reservation_id: Uuid, order_id: i64) {
    if let Err(error) = state.stock.ledger.confirm(reservation_id, order_id).await {
        tracing::warn!(
            "Could not confirm stock reservation {reservation_id} of order {order_id}; \
             warehouse-service's reaper will: {}",
            error.message()
        );
    }
}

/// Step 5: gives back a reservation no order was stored for; the reaper releases it otherwise.
async fn release_quietly(state: &AppState, reservation_id: Uuid) {
    if let Err(error) = state.stock.ledger.release(reservation_id).await {
        tracing::warn!(
            "Could not release stock reservation {reservation_id}; warehouse-service's reaper \
             will: {}",
            error.message()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bug_mode_b13_adds_vat_on_top() {
        let d = |text: &str| text.parse::<Decimal>().unwrap();
        let text = |(rate, tax, net): (Decimal, Decimal, Decimal)| {
            (rate.to_string(), tax.to_string(), net.to_string())
        };
        let expected =
            |rate: &str, tax: &str, net: &str| (rate.to_owned(), tax.to_owned(), net.to_owned());
        assert_eq!(
            text(vat_of(d("100.00"), d("23"))),
            expected("23.00", "18.70", "81.30")
        );
        crate::bugs::with_mode(true, || {
            assert_eq!(
                text(vat_of(d("100.00"), d("23"))),
                expected("23.00", "23.00", "77.00")
            );
        });
    }

    #[test]
    fn the_request_hash_is_stable() {
        let address = Address {
            street: Some("Main 1".into()),
            city: Some("Town".into()),
            state: None,
            zip_code: Some("12-345".into()),
            country: Some("PL".into()),
        };
        let hash = request_hash(&address);
        assert_eq!(hash.len(), 64);
        let expected: String = hex(&Sha256::digest(
            "Main 1\u{1f}Town\u{1f}\u{1f}12-345\u{1f}PL".as_bytes(),
        ));
        assert_eq!(hash, expected);
        assert!(zip_pattern().is_match("12345-6789"));
        assert!(!zip_pattern().is_match("1234"));
        assert!(idempotency_pattern().is_match("abc-DEF_12"));
        assert!(!idempotency_pattern().is_match("short"));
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

    fn address(json: &str) -> ApiResult<Address> {
        bind_address(&json_headers(), json.as_bytes())
    }

    #[test]
    fn addresses_need_every_field() {
        let ok = address(
            r#"{"street":"Main 1","city":"Town","state":"ST","zipCode":"12345","country":"PL"}"#,
        )
        .unwrap();
        assert_eq!(ok.zip_code.as_deref(), Some("12345"));
        assert_eq!(
            errors(address("{}")),
            [
                ("city".to_owned(), "City is required".to_owned()),
                ("country".to_owned(), "Country is required".to_owned()),
                ("state".to_owned(), "State is required".to_owned()),
                ("street".to_owned(), "Street is required".to_owned()),
                ("zipCode".to_owned(), "Zip code is required".to_owned()),
            ]
        );
    }

    #[test]
    fn zip_codes_are_polish_or_us() {
        for ok in ["12", "12-345", "12345", "12345-6789"] {
            assert!(zip_pattern().is_match(ok), "{ok}");
        }
        for bad in [
            "",
            "1",
            "123",
            "12-34",
            "1234-5678",
            "12345-678",
            "ab-cde",
            " 12345",
            "12345\n",
        ] {
            assert!(!zip_pattern().is_match(bad), "{bad:?}");
        }
        let found = errors(address(
            r#"{"street":"s","city":"c","state":"s","zipCode":"1234","country":"PL"}"#,
        ));
        assert_eq!(
            found,
            [(
                "zipCode".to_owned(),
                "Invalid postal/zip code format".to_owned()
            )]
        );
    }

    #[test]
    fn long_fields_are_rejected() {
        let long = "x".repeat(256);
        let found = errors(address(&format!(
            r#"{{"street":"{long}","city":"{long}","state":"{long}","zipCode":"12345","country":"{long}"}}"#
        )));
        assert_eq!(fields(&found), ["city", "country", "state", "street"]);
        assert!(
            address(&format!(
                r#"{{"street":"{0}","city":"c","state":"s","zipCode":"12345","country":"PL"}}"#,
                "x".repeat(255)
            ))
            .is_ok()
        );
    }

    #[test]
    fn idempotency_keys() {
        assert!(idempotency_pattern().is_match(&"k".repeat(64)));
        assert!(!idempotency_pattern().is_match(&"k".repeat(65)));
        assert!(!idempotency_pattern().is_match("1234567"));
        assert!(!idempotency_pattern().is_match("key with spaces"));
        let mut headers = HeaderMap::new();
        assert_eq!(idempotency_key(&headers), None);
        headers.append("idempotency-key", HeaderValue::from_static("first-key"));
        headers.append("idempotency-key", HeaderValue::from_static("second"));
        assert_eq!(
            idempotency_key(&headers).as_deref(),
            Some("first-key,second")
        );
    }

    #[test]
    fn the_request_hash_depends_on_every_field() {
        let base = Address {
            street: Some("a".into()),
            city: Some("b".into()),
            state: Some("c".into()),
            zip_code: Some("12".into()),
            country: Some("d".into()),
        };
        let other = Address {
            country: Some("e".into()),
            ..base.clone()
        };
        assert_ne!(request_hash(&base), request_hash(&other));
        assert_eq!(
            request_hash(&Address::default()),
            hex(&Sha256::digest("\u{1f}\u{1f}\u{1f}\u{1f}".as_bytes()))
        );
        assert_eq!(hex(&[0, 15, 255]), "000fff");
    }

    #[test]
    fn quantities_are_summed_per_product_in_id_order() {
        let line = |product_id, quantity| CartLine {
            product_id,
            quantity,
            price: Decimal::ONE,
            stock: 0,
        };
        let summed = quantities(&[line(9, 1), line(2, 3), line(9, 4)]);
        assert_eq!(summed.into_iter().collect::<Vec<_>>(), [(2, 3), (9, 5)]);
        // Quantities add as wrapping i32s.
        let wrapped = quantities(&[line(1, i32::MAX), line(1, 1)]);
        assert_eq!(wrapped[&1], i32::MIN);
    }
}
