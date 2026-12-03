//! Loyalty points: the account, its ledger and redeeming points in the cart. One point is earned
//! per full 1.00 of a paid order and 100 points are worth 1.00. Paid orders earn points after
//! commit ([`earn_for_order`]); cancellations and refunds restore redeemed points and revoke earned
//! ones.

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::Response;
use chrono::NaiveDateTime;
use rust_decimal::Decimal;
use serde::Serialize;
use sqlx::{PgConnection, Row};

use crate::AppState;
use crate::body;
use crate::catalog::{PageDto, local_date_time, local_now};
use crate::domain::{DomainError, DomainResult};
use crate::error::{ApiError, ApiResult};
use crate::params::Query;
use crate::routing::{Access, Routes};
use crate::security::Principal;
use crate::users::{caller, json};
use crate::validation::Violations;

const BASE: &str = "/api/v1/loyalty";
const CART_PATH: &str = "/api/v1/cart/loyalty-points";
const REDEEM_STEP: i64 = 100;

pub(crate) fn routes(routes: &mut Routes) {
    use Access::Authenticated;
    routes
        .route(Method::GET, BASE, Authenticated, account)
        .route(
            Method::GET,
            &format!("{BASE}/transactions"),
            Authenticated,
            transactions,
        )
        .route(Method::PUT, CART_PATH, Authenticated, apply)
        .route(Method::DELETE, CART_PATH, Authenticated, remove);
}

/// `LoyaltyPoints.valueOf`: 100 points = 1.00.
#[must_use]
pub(crate) fn value_of(points: i64) -> Decimal {
    Decimal::new(points, 2)
}

/// `LoyaltyPoints.pointsFor`: the points worth exactly `amount` (at most two decimals).
#[must_use]
pub(crate) fn points_for(amount: Decimal) -> i64 {
    // At scale 2 the mantissa is the amount in cents.
    i64::try_from(crate::money::set_scale(amount, 2).mantissa()).unwrap_or(i64::MAX)
}

/// `LoyaltyPoints.tierFor`.
#[must_use]
fn tier_for(lifetime_earned: i64) -> &'static str {
    // Bug mode B01.
    if crate::bugs::on(crate::bugs::Bug::B01) && lifetime_earned == 1_000 {
        return "BRONZE";
    }
    if lifetime_earned >= 5_000 {
        "GOLD"
    } else if lifetime_earned >= 1_000 {
        "SILVER"
    } else {
        "BRONZE"
    }
}

/// `LoyaltyService.balanceOf`: zero for a user who never earned points.
pub(crate) async fn balance_of(conn: &mut PgConnection, username: &str) -> DomainResult<i64> {
    let balance: Option<i64> =
        sqlx::query_scalar("SELECT balance FROM loyalty_accounts WHERE username = $1")
            .bind(username)
            .fetch_optional(&mut *conn)
            .await?;
    Ok(balance.unwrap_or(0))
}

/// `LoyaltyPoints.earnedFor`: one point per full 1.00.
#[must_use]
pub(crate) fn earned_for(total: Decimal) -> i64 {
    if total <= Decimal::ZERO {
        return 0;
    }
    i64::try_from(total.floor().mantissa() / 10_i128.pow(total.floor().scale())).unwrap_or(i64::MAX)
}

/// `LoyaltyPoints.revocableFor`: the share of `earned` that `refunded_so_far` is of `total`,
/// rounded down.
#[must_use]
pub(crate) fn revocable_for(earned: i64, total: Decimal, refunded_so_far: Decimal) -> i64 {
    if earned <= 0 || total <= Decimal::ZERO || refunded_so_far <= Decimal::ZERO {
        return 0;
    }
    if refunded_so_far >= total {
        return earned;
    }
    let share = (Decimal::from(earned) * refunded_so_far / total).floor();
    i64::try_from(share.mantissa() / 10_i128.pow(share.scale())).unwrap_or(0)
}

/// `LoyaltyService.orderReference`.
#[must_use]
pub(crate) fn order_reference(order_id: i64) -> String {
    format!("order:{order_id}")
}

/// The account's balance, locked (`findByUsernameForUpdate`).
async fn lock_account(conn: &mut PgConnection, username: &str) -> DomainResult<Option<(i64, i64)>> {
    Ok(sqlx::query_as(
        "SELECT balance, lifetime_earned FROM loyalty_accounts WHERE username = $1 FOR NO KEY UPDATE",
    )
    .bind(username)
    .fetch_optional(&mut *conn)
    .await?)
}

async fn set_account(
    conn: &mut PgConnection,
    username: &str,
    balance: i64,
    lifetime: i64,
) -> DomainResult<()> {
    sqlx::query(
        "UPDATE loyalty_accounts SET balance = $2, lifetime_earned = $3, updated_at = $4 \
         WHERE username = $1",
    )
    .bind(username)
    .bind(balance)
    .bind(lifetime)
    .bind(local_now())
    .execute(&mut *conn)
    .await?;
    Ok(())
}

async fn record(
    conn: &mut PgConnection,
    username: &str,
    kind: &str,
    points: i64,
    balance_after: i64,
    order_id: i64,
    reference: &str,
) -> DomainResult<()> {
    sqlx::query(
        "INSERT INTO loyalty_transactions (username, type, points, balance_after, order_id, \
         reference, created_at) VALUES ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(username)
    .bind(kind)
    .bind(points)
    .bind(balance_after)
    .bind(order_id)
    .bind(reference)
    .bind(local_now())
    .execute(&mut *conn)
    .await?;
    Ok(())
}

async fn transaction_points(
    conn: &mut PgConnection,
    username: &str,
    kind: &str,
    reference: &str,
) -> DomainResult<Option<i64>> {
    Ok(sqlx::query_scalar(
        "SELECT points FROM loyalty_transactions \
         WHERE username = $1 AND type = $2 AND reference = $3 LIMIT 1",
    )
    .bind(username)
    .bind(kind)
    .bind(reference)
    .fetch_optional(&mut *conn)
    .await?)
}

async fn sum_for_order(
    conn: &mut PgConnection,
    username: &str,
    order_id: i64,
    kind: &str,
) -> DomainResult<i64> {
    let sum: Decimal = sqlx::query_scalar(
        "SELECT COALESCE(SUM(points), 0)::numeric FROM loyalty_transactions \
         WHERE username = $1 AND order_id = $2 AND type = $3",
    )
    .bind(username)
    .bind(order_id)
    .bind(kind)
    .fetch_one(&mut *conn)
    .await?;
    Ok(i64::try_from(sum.mantissa()).unwrap_or(0))
}

const CHECKOUT_FAILURE: &str = "Applied loyalty points are no longer available: ";

/// `LoyaltyService.debitForCheckout`: 409 when the balance is too small.
pub(crate) async fn debit_for_checkout(
    conn: &mut PgConnection,
    username: &str,
    points: i64,
) -> DomainResult<()> {
    match lock_account(conn, username).await? {
        Some((balance, lifetime)) if balance >= points => {
            set_account(conn, username, balance - points, lifetime).await
        }
        _ => Err(DomainError::Conflict(format!(
            "{CHECKOUT_FAILURE}Insufficient loyalty points"
        ))),
    }
}

/// `LoyaltyService.recordRedemption`: the REDEEMED row of a saved order, once.
pub(crate) async fn record_redemption(
    conn: &mut PgConnection,
    order: &crate::orders::Order,
) -> DomainResult<()> {
    let reference = order_reference(order.id);
    if transaction_points(conn, &order.username, "REDEEMED", &reference)
        .await?
        .is_some()
    {
        return Ok(());
    }
    let balance = balance_of(conn, &order.username).await?;
    let points = order.points_redeemed.unwrap_or(0);
    record(
        conn,
        &order.username,
        "REDEEMED",
        -points,
        balance,
        order.id,
        &reference,
    )
    .await
}

/// `LoyaltyService.restoreRedeemed`: up to `max_points` of what the order redeemed minus
/// earlier restores; a repeated reference returns the first amount.
pub(crate) async fn restore_redeemed(
    conn: &mut PgConnection,
    order: &crate::orders::Order,
    max_points: i64,
    reference: &str,
) -> DomainResult<i64> {
    let Some(redeemed) = order.points_redeemed else {
        return Ok(0);
    };
    if max_points <= 0 {
        return Ok(0);
    }
    let Some((balance, lifetime)) = lock_account(conn, &order.username).await? else {
        return Ok(0);
    };
    if let Some(previous) = transaction_points(conn, &order.username, "RESTORED", reference).await?
    {
        return Ok(previous);
    }
    let restored_before = sum_for_order(conn, &order.username, order.id, "RESTORED").await?;
    let points = (redeemed - restored_before).min(max_points);
    if points <= 0 {
        return Ok(0);
    }
    set_account(conn, &order.username, balance + points, lifetime).await?;
    record(
        conn,
        &order.username,
        "RESTORED",
        points,
        balance + points,
        order.id,
        reference,
    )
    .await?;
    Ok(points)
}

/// `LoyaltyService.restorablePoints`.
pub(crate) async fn restorable_points(
    conn: &mut PgConnection,
    order: &crate::orders::Order,
) -> DomainResult<i64> {
    let Some(redeemed) = order.points_redeemed else {
        return Ok(0);
    };
    let restored = sum_for_order(conn, &order.username, order.id, "RESTORED").await?;
    Ok((redeemed - restored).max(0))
}

/// `LoyaltyService.revokeEarned`: takes back the share of the earned points that matches the
/// share of the total refunded so far; never below a zero balance.
pub(crate) async fn revoke_earned(
    conn: &mut PgConnection,
    order: &crate::orders::Order,
    reference: &str,
    refunded_so_far: Decimal,
) -> DomainResult<i64> {
    let username = &order.username;
    let earned = sum_for_order(conn, username, order.id, "EARNED").await?;
    if earned <= 0 {
        return Ok(0);
    }
    let Some((balance, lifetime)) = lock_account(conn, username).await? else {
        return Ok(0);
    };
    if let Some(previous) = transaction_points(conn, username, "REVOKED", reference).await? {
        return Ok(-previous);
    }
    let revoked_before = -sum_for_order(conn, username, order.id, "REVOKED").await?;
    let due = revocable_for(earned, order.total_amount, refunded_so_far) - revoked_before;
    let points = due.min(balance);
    if points <= 0 {
        return Ok(0);
    }
    set_account(conn, username, balance - points, lifetime).await?;
    record(
        conn,
        username,
        "REVOKED",
        -points,
        balance - points,
        order.id,
        reference,
    )
    .await?;
    Ok(points)
}

/// `LoyaltyAccountCreator.ensureExists`: in its own transaction, a concurrent creation is fine.
async fn ensure_exists(state: &AppState, username: &str) -> DomainResult<()> {
    let now = local_now();
    sqlx::query(
        "INSERT INTO loyalty_accounts (username, balance, lifetime_earned, created_at, updated_at) \
         VALUES ($1, 0, 0, $2, $2) ON CONFLICT (username) DO NOTHING",
    )
    .bind(username)
    .bind(now)
    .execute(&state.pool)
    .await?;
    Ok(())
}

/// `LoyaltyService.earnForOrder` (after the paying transaction committed, in its own): one point
/// per full 1.00 of the part not paid with points, once per order, then the
/// `LOYALTY_POINTS_EARNED` email.
pub(crate) async fn earn_for_order(state: &AppState, order_id: i64) -> DomainResult<i64> {
    let mut tx = state.pool.begin().await?;
    let Some(order) = crate::orders::find(&mut tx, order_id, true).await? else {
        return Ok(0);
    };
    if order.status == "CANCELLED" || order.status == "PENDING" {
        return Ok(0);
    }
    let points = earned_for(order.total_amount - order.points_amount.unwrap_or(Decimal::ZERO));
    if points == 0 {
        return Ok(0);
    }
    let username = order.username.clone();
    let reference = order_reference(order_id);
    ensure_exists(state, &username).await?;
    let (balance, lifetime) = lock_account(&mut tx, &username)
        .await?
        .ok_or_else(|| DomainError::Internal(format!("loyalty account of {username} vanished")))?;
    if transaction_points(&mut tx, &username, "EARNED", &reference)
        .await?
        .is_some()
    {
        return Ok(0);
    }
    let balance = balance + points;
    set_account(&mut tx, &username, balance, lifetime + points).await?;
    record(
        &mut tx, &username, "EARNED", points, balance, order_id, &reference,
    )
    .await?;
    let mut effects = crate::events::Effects::default();
    crate::notifications::request(
        state,
        &mut tx,
        &mut effects,
        crate::notifications::Request::new(
            Some(crate::json::name_uuid_from_bytes(
                format!("loyalty-earned:{reference}").as_bytes(),
            )),
            &username,
            "LOYALTY_POINTS_EARNED",
            &[
                ("points", points.to_string()),
                ("balance", balance.to_string()),
                ("orderId", order_id.to_string()),
            ],
        ),
    )
    .await?;
    tx.commit().await?;
    effects.run(state).await;
    Ok(points)
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct AccountDto {
    balance: i64,
    lifetime_earned: i64,
    tier: &'static str,
    #[serde(serialize_with = "crate::money::number")]
    value_of_balance: Decimal,
}

async fn account(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let username = caller(&principal)?.username.clone();
    let row: Option<(i64, i64)> =
        sqlx::query_as("SELECT balance, lifetime_earned FROM loyalty_accounts WHERE username = $1")
            .bind(&username)
            .fetch_optional(&state.pool)
            .await?;
    let (balance, lifetime_earned) = row.unwrap_or((0, 0));
    json(
        &headers,
        &AccountDto {
            balance,
            lifetime_earned,
            tier: tier_for(lifetime_earned),
            value_of_balance: value_of(balance),
        },
    )
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct TransactionDto {
    id: i64,
    #[serde(rename = "type")]
    kind: String,
    points: i64,
    balance_after: i64,
    order_id: Option<i64>,
    #[serde(serialize_with = "local_date_time")]
    created_at: NaiveDateTime,
}

async fn transactions(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    uri: Uri,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let username = caller(&principal)?.username.clone();
    let query = Query::of(&uri);
    let page = query.int("page", 0)?.max(0);
    let size = query.int("size", 20)?.clamp(1, 100);
    let mut conn = state.pool.acquire().await?;
    let total: i64 =
        sqlx::query_scalar("SELECT count(*) FROM loyalty_transactions WHERE username = $1")
            .bind(&username)
            .fetch_one(&mut *conn)
            .await?;
    let rows = sqlx::query(
        "SELECT id, type, points, balance_after, order_id, created_at FROM loyalty_transactions \
         WHERE username = $1 ORDER BY id DESC LIMIT $2 OFFSET $3",
    )
    .bind(&username)
    .bind(i64::from(size))
    .bind(i64::from(page) * i64::from(size))
    .fetch_all(&mut *conn)
    .await?;
    let content = rows
        .iter()
        .map(|row| {
            Ok(TransactionDto {
                id: row.try_get("id")?,
                kind: row.try_get("type")?,
                points: row.try_get("points")?,
                balance_after: row.try_get("balance_after")?,
                order_id: row.try_get("order_id")?,
                created_at: row.try_get("created_at")?,
            })
        })
        .collect::<Result<Vec<_>, sqlx::Error>>()?;
    json(&headers, &PageDto::new(content, page, size, total))
}

/// `ApplyLoyaltyPointsDto`.
fn bind_points(headers: &HeaderMap, bytes: &[u8]) -> ApiResult<i64> {
    let object = body::read_object(headers, bytes)?;
    let mut points = None;
    for (key, value) in &object.fields {
        if key == "points" {
            points = body::long(value, key)?;
        }
    }
    let mut v = Violations::new();
    match points {
        None => v.add("points", "NotNull", "Points are required"),
        Some(p) if p < 100 => v.add("points", "Min", "Points must be at least 100"),
        Some(p) if p > 100_000_000 => v.add("points", "Max", "Points cannot exceed 100000000"),
        Some(_) => {}
    }
    v.finish()?;
    Ok(points.unwrap_or_default())
}

async fn apply(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    bytes: Bytes,
) -> ApiResult<Response> {
    let points = bind_points(&headers, &bytes)?;
    let username = caller(&principal)?.username.clone();
    let mut tx = state.pool.begin().await?;
    if super::is_empty(&mut tx, &username).await? {
        return Err(ApiError::custom(StatusCode::BAD_REQUEST, "Cart is empty"));
    }
    if points < REDEEM_STEP || points % REDEEM_STEP != 0 {
        return Err(ApiError::custom(
            StatusCode::BAD_REQUEST,
            "Points must be a whole multiple of 100",
        ));
    }
    if balance_of(&mut tx, &username).await? < points {
        return Err(ApiError::custom(
            StatusCode::CONFLICT,
            "Insufficient loyalty points",
        ));
    }
    super::tenders::set_points(&mut tx, &username, points).await?;
    tx.commit().await?;
    super::respond(&state, &headers, &username).await
}

async fn remove(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let username = caller(&principal)?.username.clone();
    let mut tx = state.pool.begin().await?;
    super::tenders::clear_part(&mut tx, &username, "points").await?;
    tx.commit().await?;
    super::respond(&state, &headers, &username).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bug_mode_b01_keeps_bronze_at_one_thousand() {
        assert_eq!(tier_for(1_000), "SILVER");
        crate::bugs::with_mode(true, || {
            assert_eq!(tier_for(1_000), "BRONZE");
            assert_eq!(tier_for(1_001), "SILVER");
            assert_eq!(tier_for(999), "BRONZE");
            assert_eq!(tier_for(5_000), "GOLD");
        });
    }

    #[test]
    fn points_and_money_convert_at_one_cent() {
        assert_eq!(value_of(1250).to_string(), "12.50");
        assert_eq!(value_of(0).to_string(), "0.00");
        assert_eq!(points_for("12.50".parse().unwrap()), 1250);
        assert_eq!(points_for("0.00".parse().unwrap()), 0);
        assert_eq!(tier_for(999), "BRONZE");
        assert_eq!(tier_for(1000), "SILVER");
        assert_eq!(tier_for(5000), "GOLD");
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

    fn d(text: &str) -> Decimal {
        text.parse().unwrap()
    }

    #[test]
    fn points_for_rounds_to_cents() {
        assert_eq!(points_for(d("0.005")), 1);
        assert_eq!(points_for(d("0.004")), 0);
        assert_eq!(points_for(d("1")), 100);
        assert_eq!(points_for(d("-2.50")), -250);
        assert_eq!(value_of(-150).to_string(), "-1.50");
        assert_eq!(value_of(1).to_string(), "0.01");
        assert_eq!(tier_for(-1), "BRONZE");
        assert_eq!(tier_for(4999), "SILVER");
        assert_eq!(tier_for(i64::MAX), "GOLD");
    }

    #[test]
    fn one_point_is_earned_per_full_unit() {
        assert_eq!(earned_for(d("0")), 0);
        assert_eq!(earned_for(d("-10")), 0);
        assert_eq!(earned_for(d("0.99")), 0);
        assert_eq!(earned_for(d("1.00")), 1);
        assert_eq!(earned_for(d("99.99")), 99);
        assert_eq!(earned_for(d("120.5")), 120);
    }

    #[test]
    fn refunds_revoke_a_proportional_share_rounded_down() {
        assert_eq!(revocable_for(100, d("100.00"), d("50.00")), 50);
        assert_eq!(revocable_for(99, d("100.00"), d("50.00")), 49);
        assert_eq!(revocable_for(10, d("30.00"), d("10.00")), 3);
        assert_eq!(revocable_for(10, d("30.00"), d("30.00")), 10);
        assert_eq!(revocable_for(10, d("30.00"), d("45.00")), 10);
        assert_eq!(revocable_for(0, d("30.00"), d("10.00")), 0);
        assert_eq!(revocable_for(10, d("0"), d("10.00")), 0);
        assert_eq!(revocable_for(10, d("30.00"), d("0")), 0);
        assert_eq!(revocable_for(10, d("30.00"), d("0.01")), 0);
        assert_eq!(order_reference(7), "order:7");
    }

    #[test]
    fn redeemed_points_are_bounded() {
        let bind = |json: &str| bind_points(&json_headers(), json.as_bytes());
        assert_eq!(bind(r#"{"points":100}"#).unwrap(), 100);
        assert_eq!(bind(r#"{"points":100000000}"#).unwrap(), 100_000_000);
        // Multiples of 100 are checked by the handler, not here.
        assert_eq!(bind(r#"{"points":150}"#).unwrap(), 150);
        assert_eq!(
            errors(bind("{}")),
            [("points".to_owned(), "Points are required".to_owned())]
        );
        assert_eq!(
            errors(bind(r#"{"points":99}"#)),
            [(
                "points".to_owned(),
                "Points must be at least 100".to_owned()
            )]
        );
        assert_eq!(
            errors(bind(r#"{"points":100000001}"#)),
            [(
                "points".to_owned(),
                "Points cannot exceed 100000000".to_owned()
            )]
        );
        assert!(matches!(
            bind(r#"{"points":"many"}"#),
            Err(ApiError::Unreadable(..))
        ));
    }
}
