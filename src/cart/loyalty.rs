//! Loyalty points (`LoyaltyController`, `CartLoyaltyController`, `LoyaltyService`,
//! `LoyaltyPoints`): the account, its ledger and redeeming points in the cart. One point is
//! earned per full 1.00 of a paid order and 100 points are worth 1.00. Earning, restoring and
//! revoking points come with orders (slice 6).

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
use crate::catalog::{PageDto, local_date_time};
use crate::domain::DomainResult;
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
    fn points_and_money_convert_at_one_cent() {
        assert_eq!(value_of(1250).to_string(), "12.50");
        assert_eq!(value_of(0).to_string(), "0.00");
        assert_eq!(points_for("12.50".parse().unwrap()), 1250);
        assert_eq!(points_for("0.00".parse().unwrap()), 0);
        assert_eq!(tier_for(999), "BRONZE");
        assert_eq!(tier_for(1000), "SILVER");
        assert_eq!(tier_for(5000), "GOLD");
    }
}
