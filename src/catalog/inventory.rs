//! The administrators' inventory (`AdminInventoryController`, `InventoryService`): reads from the
//! `stock_quantity` projection, adjustments and movement history through warehouse-service's
//! ledger.

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::Response;
use chrono::NaiveDateTime;
use serde::Serialize;
use sqlx::Row;

use crate::AppState;
use crate::body;
use crate::domain::DomainError;
use crate::error::ApiResult;
use crate::params::{self, Query};
use crate::routing::{Access, Routes};
use crate::security::Principal;
use crate::stock::ledger::{LedgerError, Movement};
use crate::users::{caller, json, json_status};
use crate::validation::Violations;

use super::{
    PRODUCT_COLUMNS, PageDto, Product, adjust_stock, find_product, optional_local_date_time,
};

const BASE: &str = "/api/v1/admin/inventory";
const STATUSES: [&str; 3] = ["IN_STOCK", "LOW_STOCK", "OUT_OF_STOCK"];

pub(crate) fn routes(routes: &mut Routes) {
    use Access::Admin;
    routes
        .route(Method::GET, BASE, Admin, list)
        .route(Method::GET, &format!("{BASE}/{{productId}}"), Admin, item)
        .route(
            Method::POST,
            &format!("{BASE}/{{productId}}/adjustments"),
            Admin,
            adjust,
        )
        .route(
            Method::GET,
            &format!("{BASE}/{{productId}}/movements"),
            Admin,
            movements,
        );
}

/// `InventoryItemDto`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct InventoryItem {
    product_id: i64,
    name: String,
    category: String,
    available_quantity: i32,
    stock_status: &'static str,
    #[serde(serialize_with = "optional_local_date_time")]
    last_changed_at: Option<NaiveDateTime>,
}

fn classify(quantity: i32, threshold: i32) -> &'static str {
    if quantity == 0 {
        "OUT_OF_STOCK"
    } else if quantity <= threshold {
        "LOW_STOCK"
    } else {
        "IN_STOCK"
    }
}

fn item_of(product: &Product, threshold: i32) -> InventoryItem {
    InventoryItem {
        product_id: product.id,
        name: product.name.clone(),
        category: product.category.clone(),
        available_quantity: product.stock_quantity,
        stock_status: classify(product.stock_quantity, threshold),
        last_changed_at: Some(product.updated_at),
    }
}

fn validate_threshold(threshold: i32) -> Result<(), DomainError> {
    if threshold < 1 {
        return Err(DomainError::IllegalArgument(
            "lowStockThreshold must be at least 1".into(),
        ));
    }
    Ok(())
}

async fn list(State(state): State<AppState>, uri: Uri, headers: HeaderMap) -> ApiResult<Response> {
    let query = Query::of(&uri);
    let page = query.int("page", 0)?;
    let size = query.int("size", 20)?;
    let search = query.string("search");
    let category = query.string("category");
    let status = query.enumeration("status", &STATUSES)?;
    let threshold = query.int("lowStockThreshold", 5)?;
    validate_threshold(threshold)?;
    let page = page.max(0);
    let size = size.clamp(1, 100);
    let mut predicates = Vec::new();
    let mut binds: Vec<String> = Vec::new();
    if let Some(search) = search
        .as_deref()
        .filter(|s| !crate::validation::java_is_blank(s))
    {
        binds.push(format!("%{}%", search.to_lowercase()));
        predicates.push(format!("lower(name) LIKE ${}", binds.len()));
    }
    if let Some(category) = category
        .as_deref()
        .filter(|c| !crate::validation::java_is_blank(c))
    {
        binds.push(category.to_lowercase());
        predicates.push(format!("lower(category) = ${}", binds.len()));
    }
    match status {
        Some("OUT_OF_STOCK") => predicates.push("stock_quantity = 0".into()),
        Some("LOW_STOCK") => {
            predicates.push(format!("stock_quantity BETWEEN 1 AND {threshold}"));
        }
        Some(_) => predicates.push(format!("stock_quantity > {threshold}")),
        None => {}
    }
    let filter = if predicates.is_empty() {
        "TRUE".to_owned()
    } else {
        predicates.join(" AND ")
    };
    let offset = i64::from(page) * i64::from(size);
    let mut conn = state.pool.begin().await?;
    let sql = format!(
        "SELECT {PRODUCT_COLUMNS} FROM products WHERE {filter} ORDER BY id ASC LIMIT {size} OFFSET {offset}"
    );
    let mut select = sqlx::query(&sql);
    for bind in &binds {
        select = select.bind(bind);
    }
    let rows = select.fetch_all(&mut *conn).await?;
    let count_sql = format!("SELECT count(id) FROM products WHERE {filter}");
    let mut count = sqlx::query(&count_sql);
    for bind in &binds {
        count = count.bind(bind);
    }
    let total: i64 = count.fetch_one(&mut *conn).await?.try_get(0)?;
    conn.commit().await?;
    let content = rows
        .iter()
        .map(|row| Product::from_row(row).map(|p| item_of(&p, threshold)))
        .collect::<Result<Vec<_>, _>>()?;
    json(&state, &headers, &PageDto::new(content, page, size, total))
}

async fn item(State(state): State<AppState>, uri: Uri, headers: HeaderMap) -> ApiResult<Response> {
    let id = params::long_segment(&uri, 5, "productId")?;
    let threshold = Query::of(&uri).int("lowStockThreshold", 5)?;
    validate_threshold(threshold)?;
    let mut conn = state.pool.acquire().await?;
    let product = find_product(&mut conn, id)
        .await?
        .ok_or_else(|| DomainError::NotFound("Product not found".into()))?;
    json(&state, &headers, &item_of(&product, threshold))
}

async fn adjust(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    uri: Uri,
    headers: HeaderMap,
    bytes: Bytes,
) -> ApiResult<Response> {
    let id = params::long_segment(&uri, 5, "productId")?;
    let object = body::read_object(&headers, &bytes)?;
    let (mut delta, mut reason, mut request_id) = (None, None, None);
    for (key, value) in &object.fields {
        match key.as_str() {
            "delta" => delta = body::integer(value, key)?,
            "reason" => reason = body::string(value, key)?,
            "requestId" => request_id = body::uuid(value, key)?,
            _ => {}
        }
    }
    let mut v = Violations::new();
    if delta.is_none() {
        v.add("delta", "NotNull", "must not be null");
    }
    v.field("reason", reason.as_deref())
        .not_blank("must not be blank")
        .size_max(500, "size must be between 0 and 500");
    if request_id.is_none() {
        v.add("requestId", "NotNull", "must not be null");
    }
    if delta.is_none_or(|d| d == 0) {
        v.add("deltaNonZero", "AssertTrue", "delta must not be zero");
    }
    v.finish()?;
    let actor = caller(&principal)?.username.clone();
    let movement = adjust_stock(&state, id, delta, reason, request_id, &actor).await?;
    json_status(&state, &headers, StatusCode::CREATED, &movement)
}

async fn movements(
    State(state): State<AppState>,
    uri: Uri,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let id = params::long_segment(&uri, 5, "productId")?;
    let query = Query::of(&uri);
    let page = query.int("page", 0)?.max(0);
    let size = query.int("size", 20)?.clamp(1, 100);
    {
        let mut conn = state.pool.acquire().await?;
        if !super::product_exists(&mut conn, id).await? {
            return Err(DomainError::NotFound("Product not found".into()).into());
        }
    }
    let page_dto: PageDto<Movement> = match state.stock.ledger.movements(id, page, size).await {
        Ok(found) => PageDto::new(found.content, page, size, found.total),
        // The stock item does not exist yet (its initial stock is still in the outbox).
        Err(error) if error.is_not_found() => PageDto::new(Vec::new(), page, size, 0),
        Err(LedgerError::Rejected { message, .. }) => {
            return Err(DomainError::Conflict(message.unwrap_or_default()).into());
        }
        Err(LedgerError::Unavailable) => {
            return Err(DomainError::Unavailable(crate::stock::ledger::UNAVAILABLE.into()).into());
        }
    };
    json(&state, &headers, &page_dto)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stock_status_uses_the_threshold() {
        assert_eq!(classify(0, 5), "OUT_OF_STOCK");
        assert_eq!(classify(5, 5), "LOW_STOCK");
        assert_eq!(classify(6, 5), "IN_STOCK");
    }
}
