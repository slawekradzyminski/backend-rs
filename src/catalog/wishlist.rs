//! The wishlist: at most 50 products per user, each with an optional back-in-stock
//! notification. An unknown product is the `/error` 404.

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use chrono::NaiveDateTime;
use serde::Serialize;
use sqlx::{PgConnection, Row};

use crate::AppState;
use crate::body;
use crate::decimal::ScaledDecimal;
use crate::domain::DomainError;
use crate::error::{ApiError, ApiResult};
use crate::params;
use crate::routing::{Access, Routes};
use crate::security::Principal;
use crate::users::{caller, json, json_status};

use super::{local_date_time, local_now, optional_local_date_time, product_exists};

const BASE: &str = "/api/v1/wishlist";
const MAX_ITEMS: i64 = 50;

pub(crate) fn routes(routes: &mut Routes) {
    use Access::Authenticated;
    let item = format!("{BASE}/{{productId}}");
    routes
        .route(Method::GET, BASE, Authenticated, list)
        .route(Method::DELETE, &item, Authenticated, remove)
        .route(Method::PUT, &item, Authenticated, upsert);
}

/// `WishlistItemDto`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct WishlistItem {
    product_id: i64,
    product_name: String,
    price: ScaledDecimal,
    image_url: Option<String>,
    stock_quantity: i32,
    stock_status: &'static str,
    notify_when_available: bool,
    #[serde(serialize_with = "optional_local_date_time")]
    last_notified_at: Option<NaiveDateTime>,
    #[serde(serialize_with = "local_date_time")]
    added_at: NaiveDateTime,
}

const ITEM_SQL: &str = "SELECT w.id, p.id AS product_id, p.name, p.price::text AS price, \
     p.image_url, p.stock_quantity, w.notify_when_available, w.last_notified_at, w.created_at \
     FROM wishlist_items w JOIN products p ON p.id = w.product_id";

fn item_of(row: &sqlx::postgres::PgRow) -> Result<WishlistItem, sqlx::Error> {
    let price: String = row.try_get("price")?;
    let stock_quantity: i32 = row.try_get("stock_quantity")?;
    Ok(WishlistItem {
        product_id: row.try_get("product_id")?,
        product_name: row.try_get("name")?,
        price: ScaledDecimal::parse(&price)
            .ok_or_else(|| sqlx::Error::Decode(format!("price {price}").into()))?,
        image_url: row.try_get("image_url")?,
        stock_quantity,
        stock_status: if stock_quantity == 0 {
            "OUT_OF_STOCK"
        } else {
            "IN_STOCK"
        },
        notify_when_available: row.try_get("notify_when_available")?,
        last_notified_at: row.try_get("last_notified_at")?,
        added_at: row.try_get("created_at")?,
    })
}

async fn find(
    conn: &mut PgConnection,
    username: &str,
    product_id: i64,
) -> Result<Option<sqlx::postgres::PgRow>, sqlx::Error> {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "{ITEM_SQL} WHERE w.username = $1 AND w.product_id = $2"
    )))
    .bind(username)
    .bind(product_id)
    .fetch_optional(&mut *conn)
    .await
}

async fn list(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let username = caller(&principal)?.username.clone();
    let mut conn = state.pool.acquire().await?;
    // Bug mode B14.
    let sql = if crate::bugs::on(crate::bugs::Bug::B14) {
        format!("{ITEM_SQL} WHERE w.username = $1 ORDER BY w.created_at ASC, w.id ASC")
    } else {
        format!("{ITEM_SQL} WHERE w.username = $1 ORDER BY w.created_at DESC, w.id DESC")
    };
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(&username)
        .fetch_all(&mut *conn)
        .await?;
    let items = rows.iter().map(item_of).collect::<Result<Vec<_>, _>>()?;
    json(&headers, &items)
}

async fn upsert(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    uri: Uri,
    headers: HeaderMap,
    bytes: Bytes,
) -> ApiResult<Response> {
    let product_id = params::long_segment(&uri, 4, "productId")?;
    // `@RequestBody(required = false)`: no body (or `null`) is no request.
    let object = match body::read_object(&headers, &bytes) {
        Ok(object) => Some(object),
        Err(ApiError::Unreadable(key, message)) if key == "error" && message == body::MISSING => {
            None
        }
        Err(error) => return Err(error),
    };
    let mut notify = None;
    if let Some(object) = &object {
        for (key, value) in &object.fields {
            if key == "notifyWhenAvailable" {
                notify = body::boolean(value, key)?;
            }
        }
    }
    let notify = notify == Some(true);
    let username = caller(&principal)?.username.clone();
    let mut tx = state.pool.begin().await?;
    if !product_exists(&mut tx, product_id).await? {
        return Err(ApiError::BootError(StatusCode::NOT_FOUND));
    }
    let created = if let Some(row) = find(&mut tx, &username, product_id).await? {
        let id: i64 = row.try_get("id")?;
        sqlx::query("UPDATE wishlist_items SET notify_when_available = $2 WHERE id = $1")
            .bind(id)
            .bind(notify)
            .execute(&mut *tx)
            .await?;
        false
    } else {
        let count: i64 =
            sqlx::query_scalar("SELECT count(id) FROM wishlist_items WHERE username = $1")
                .bind(&username)
                .fetch_one(&mut *tx)
                .await?;
        if count >= MAX_ITEMS {
            return Err(DomainError::Conflict(format!(
                "Wishlist cannot contain more than {MAX_ITEMS} products"
            ))
            .into());
        }
        sqlx::query(
            "INSERT INTO wishlist_items (created_at, last_notified_at, notify_when_available, \
             product_id, username) VALUES ($1, NULL, $2, $3, $4)",
        )
        .bind(local_now())
        .bind(notify)
        .bind(product_id)
        .bind(&username)
        .execute(&mut *tx)
        .await
        .map_err(DomainError::from)?;
        true
    };
    let row = find(&mut tx, &username, product_id)
        .await?
        .ok_or(ApiError::Internal)?;
    let item = item_of(&row)?;
    tx.commit().await?;
    let status = if created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    json_status(&headers, status, &item)
}

async fn remove(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    uri: Uri,
) -> ApiResult<Response> {
    let product_id = params::long_segment(&uri, 4, "productId")?;
    let username = caller(&principal)?.username.clone();
    let deleted = sqlx::query("DELETE FROM wishlist_items WHERE username = $1 AND product_id = $2")
        .bind(&username)
        .bind(product_id)
        .execute(&state.pool)
        .await?
        .rows_affected();
    if deleted == 0 {
        return Err(DomainError::NotFound("Product is not on the wishlist".into()).into());
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}
