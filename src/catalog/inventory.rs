//! The administrators' inventory: reads from the `stock_quantity` projection, adjustments and
//! movement history through warehouse-service's ledger.

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::Response;
use chrono::NaiveDateTime;
use serde::Serialize;
use sqlx::Row;

use crate::AppState;
use crate::body;
use crate::domain::{DomainError, DomainResult};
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
        )
        .route(
            Method::GET,
            "/internal/v1/products",
            Access::ServiceToken,
            internal_products,
        )
        .route(
            Method::GET,
            "/internal/v1/inventory/export",
            Access::ServiceToken,
            export,
        )
        .route(
            Method::POST,
            "/internal/v1/inventory/levels",
            Access::ServiceToken,
            levels,
        );
}

/// `InternalProductDto`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct InternalProduct {
    id: i64,
    name: String,
    category: String,
    #[serde(serialize_with = "crate::money::number")]
    price: rust_decimal::Decimal,
    stock_quantity: i32,
}

/// `GET /internal/v1/products[?ids=]` (`InternalInventoryService.products`): the products by id,
/// all of them without ids.
async fn internal_products(
    State(state): State<AppState>,
    uri: Uri,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let ids = crate::orders::internal::parse_ids(&Query::of(&uri))?;
    let mut conn = state.pool.acquire().await?;
    let rows = if ids.is_empty() {
        sqlx::query("SELECT id, name, category, price, stock_quantity FROM products ORDER BY id")
            .fetch_all(&mut *conn)
            .await?
    } else {
        sqlx::query(
            "SELECT id, name, category, price, stock_quantity FROM products WHERE id = ANY($1) \
             ORDER BY id",
        )
        .bind(&ids)
        .fetch_all(&mut *conn)
        .await?
    };
    let products = rows
        .iter()
        .map(|row| {
            Ok(InternalProduct {
                id: row.try_get("id")?,
                name: row.try_get("name")?,
                category: row.try_get("category")?,
                price: crate::money::set_scale(row.try_get("price")?, 2),
                stock_quantity: row.try_get("stock_quantity")?,
            })
        })
        .collect::<Result<Vec<_>, sqlx::Error>>()?;
    json(&headers, &products)
}

/// `InventoryExportDto` / `InventoryExportItemDto`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Export {
    items: Vec<ExportItem>,
    next_after_product_id: Option<i64>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ExportItem {
    product_id: i64,
    quantity: i32,
}

/// `GET /internal/v1/inventory/export` (`InternalInventoryService.export`): warehouse-service's
/// one-time import of the projected stock, in id order.
async fn export(
    State(state): State<AppState>,
    uri: Uri,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let query = Query::of(&uri);
    let after = query.optional_long("afterProductId")?;
    let limit = query.int("limit", 500)?;
    if !(1..=500).contains(&limit) {
        return Err(DomainError::Invalid("limit must be between 1 and 500".into()).into());
    }
    if after.is_some_and(|after| after < 0) {
        return Err(DomainError::Invalid("afterProductId must not be negative".into()).into());
    }
    let rows =
        sqlx::query("SELECT id, stock_quantity FROM products WHERE id > $1 ORDER BY id LIMIT $2")
            .bind(after.unwrap_or(0))
            .bind(i64::from(limit))
            .fetch_all(&state.pool)
            .await?;
    let mut items = Vec::with_capacity(rows.len());
    for row in rows {
        items.push(ExportItem {
            product_id: row.try_get(0)?,
            quantity: row.try_get(1)?,
        });
    }
    let next_after_product_id = (items.len() == usize::try_from(limit).unwrap_or(0))
        .then(|| items.last().map(|item| item.product_id))
        .flatten();
    json(
        &headers,
        &Export {
            items,
            next_after_product_id,
        },
    )
}

/// `POST /internal/v1/inventory/levels` (`StockProjection.applyLevels`): warehouse-service's
/// level pushes, applied in product id order, oldest version first, in one transaction.
async fn levels(
    State(state): State<AppState>,
    headers: HeaderMap,
    bytes: Bytes,
) -> ApiResult<Response> {
    let object = body::read_object(&headers, &bytes)?;
    let mut levels: Option<Vec<Option<[Option<i64>; 3]>>> = None;
    for (key, value) in &object.fields {
        if key != "levels" {
            continue;
        }
        levels = match value {
            serde_json::Value::Null => None,
            serde_json::Value::Array(items) => {
                let mut parsed = Vec::with_capacity(items.len());
                for (index, item) in items.iter().enumerate() {
                    let mut level = [None; 3];
                    match item {
                        serde_json::Value::Null => {
                            parsed.push(None);
                            continue;
                        }
                        serde_json::Value::Object(fields) => {
                            for (slot, name) in ["productId", "quantity", "ledgerVersion"]
                                .iter()
                                .enumerate()
                            {
                                let path = format!("levels[{index}].{name}");
                                level[slot] = match fields.get(*name) {
                                    None | Some(serde_json::Value::Null) => None,
                                    Some(serde_json::Value::Number(number))
                                        if !number.to_string().contains(['.', 'e', 'E']) =>
                                    {
                                        Some(number.as_i64().ok_or_else(|| {
                                            body::mismatch(&path, "Must be a whole number")
                                        })?)
                                    }
                                    Some(_) => {
                                        return Err(body::mismatch(
                                            &path,
                                            "Must be a whole number",
                                        ));
                                    }
                                };
                            }
                        }
                        _ => {
                            return Err(body::mismatch(
                                &format!("levels[{index}]"),
                                "Invalid value",
                            ));
                        }
                    }
                    parsed.push(Some(level));
                }
                Some(parsed)
            }
            _ => return Err(body::mismatch("levels", "Must be an array")),
        };
    }
    let mut v = Violations::new();
    match &levels {
        None => v.add("levels", "NotNull", "must not be null"),
        Some(items) if items.len() > 1000 => {
            v.add("levels", "Size", "size must be between 0 and 1000");
        }
        Some(items) => {
            for (index, level) in items.iter().enumerate() {
                let Some([product_id, quantity, version]) = level else {
                    v.add(&format!("levels[{index}]"), "NotNull", "must not be null");
                    continue;
                };
                for (name, value, min) in [
                    ("productId", product_id, 1),
                    ("quantity", quantity, 0),
                    ("ledgerVersion", version, 1),
                ] {
                    let path = format!("levels[{index}].{name}");
                    match value {
                        None => v.add(&path, "NotNull", "must not be null"),
                        Some(value) if *value < min => v.add(
                            &path,
                            "Min",
                            &format!("must be greater than or equal to {min}"),
                        ),
                        Some(_) => {}
                    }
                }
            }
        }
    }
    v.finish()?;
    let mut ordered: Vec<(i64, i32, i64)> = levels
        .unwrap_or_default()
        .into_iter()
        .flatten()
        .map(|[p, q, l]| {
            (
                p.unwrap_or(0),
                q.and_then(|q| i32::try_from(q).ok()).unwrap_or(0),
                l.unwrap_or(0),
            )
        })
        .collect();
    let total = ordered.len();
    ordered.sort_by_key(|(product, _, version)| (*product, *version));
    let mut tx = state.pool.begin().await?;
    let mut applied = 0;
    let mut effects = crate::events::Effects::default();
    for (product, quantity, version) in ordered {
        if let Some(replenished) =
            crate::stock::apply_level(&mut tx, product, quantity, version).await?
        {
            applied += 1;
            if replenished {
                effects.push(crate::events::AfterCommit::StockReplenished(product));
            }
        }
    }
    tx.commit().await?;
    effects.run(&state).await;
    json(
        &headers,
        &serde_json::json!({ "applied": applied, "ignored": total - applied }),
    )
}

/// `InventoryItemDto`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct InventoryItem {
    pub(crate) product_id: i64,
    pub(crate) name: String,
    pub(crate) category: String,
    pub(crate) available_quantity: i32,
    pub(crate) stock_status: &'static str,
    #[serde(serialize_with = "optional_local_date_time")]
    pub(crate) last_changed_at: Option<NaiveDateTime>,
}

fn classify(quantity: i32, threshold: i32) -> &'static str {
    // Bug mode B02.
    if crate::bugs::on(crate::bugs::Bug::B02) && quantity != 0 && quantity == threshold {
        return "IN_STOCK";
    }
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

/// The `ProductSpecifications` of the inventory list, every value bound.
struct Filter {
    search: Option<String>,
    category: Option<String>,
    status: Option<String>,
    threshold: i32,
}

impl Filter {
    fn push(&self, query: &mut sqlx::QueryBuilder<sqlx::Postgres>) {
        query.push("TRUE");
        if let Some(search) = &self.search {
            query
                .push(" AND lower(name) LIKE ")
                .push_bind(search.clone());
        }
        if let Some(category) = &self.category {
            query
                .push(" AND lower(category) = ")
                .push_bind(category.clone());
        }
        match self.status.as_deref() {
            Some("OUT_OF_STOCK") => {
                query.push(" AND stock_quantity = 0");
            }
            Some("LOW_STOCK") => {
                query
                    .push(" AND stock_quantity BETWEEN 1 AND ")
                    .push_bind(self.threshold);
            }
            Some(_) => {
                query
                    .push(" AND stock_quantity > ")
                    .push_bind(self.threshold);
            }
            None => {}
        }
    }
}

/// `InventoryService.list`: a page of products as inventory items, by id.
pub(crate) async fn list_items(
    state: &AppState,
    page: i32,
    size: i32,
    search: Option<&str>,
    category: Option<&str>,
    status: Option<&str>,
    threshold: i32,
) -> DomainResult<(Vec<InventoryItem>, i64)> {
    validate_threshold(threshold)?;
    let page = page.max(0);
    let size = size.clamp(1, 100);
    let filter = Filter {
        search: search
            .filter(|s| !crate::validation::is_blank(s))
            .map(|s| format!("%{}%", s.to_lowercase())),
        category: category
            .filter(|c| !crate::validation::is_blank(c))
            .map(str::to_lowercase),
        status: status.map(str::to_owned),
        threshold,
    };
    let offset = i64::from(page) * i64::from(size);
    let mut conn = state.pool.begin().await?;
    let mut select = sqlx::QueryBuilder::<sqlx::Postgres>::new(format!(
        "SELECT {PRODUCT_COLUMNS} FROM products WHERE "
    ));
    filter.push(&mut select);
    select
        .push(" ORDER BY id ASC LIMIT ")
        .push_bind(i64::from(size))
        .push(" OFFSET ")
        .push_bind(offset);
    let rows = select.build().fetch_all(&mut *conn).await?;
    let mut count =
        sqlx::QueryBuilder::<sqlx::Postgres>::new("SELECT count(id) FROM products WHERE ");
    filter.push(&mut count);
    let count = count.build();
    let total: i64 = count.fetch_one(&mut *conn).await?.try_get(0)?;
    conn.commit().await?;
    let content = rows
        .iter()
        .map(|row| Product::from_row(row).map(|p| item_of(&p, threshold)))
        .collect::<Result<Vec<_>, _>>()?;
    Ok((content, total))
}

async fn list(State(state): State<AppState>, uri: Uri, headers: HeaderMap) -> ApiResult<Response> {
    let query = Query::of(&uri);
    let page = query.int("page", 0)?;
    let size = query.int("size", 20)?;
    let search = query.string("search");
    let category = query.string("category");
    let status = query.enumeration("status", &STATUSES)?;
    let threshold = query.int("lowStockThreshold", 5)?;
    let (content, total) = list_items(
        &state,
        page,
        size,
        search.as_deref(),
        category.as_deref(),
        status,
        threshold,
    )
    .await?;
    json(
        &headers,
        &PageDto::new(content, page.max(0), size.clamp(1, 100), total),
    )
}

/// `InventoryService.get`.
pub(crate) async fn get_item(
    state: &AppState,
    id: i64,
    threshold: i32,
) -> DomainResult<InventoryItem> {
    validate_threshold(threshold)?;
    let mut conn = state.pool.acquire().await?;
    let product = find_product(&mut conn, id)
        .await?
        .ok_or_else(|| DomainError::NotFound("Product not found".into()))?;
    Ok(item_of(&product, threshold))
}

async fn item(State(state): State<AppState>, uri: Uri, headers: HeaderMap) -> ApiResult<Response> {
    let id = params::long_segment(&uri, 5, "productId")?;
    let threshold = Query::of(&uri).int("lowStockThreshold", 5)?;
    json(&headers, &get_item(&state, id, threshold).await?)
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
    json_status(&headers, StatusCode::CREATED, &movement)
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
    match movement_page(&state, id, page, size).await {
        Ok((content, total)) => json(&headers, &PageDto::new(content, page, size, total)),
        // `CustomException(rejection.getMessage())`: a rejection without a message is
        // `{"message": null}`.
        Err(MovementError::RejectedWithoutMessage) => Ok(crate::error::response(
            StatusCode::CONFLICT,
            &serde_json::json!({ "message": null }),
        )),
        Err(MovementError::Domain(error)) => Err(error.into()),
    }
}

/// Why a movement page could not be read.
pub(crate) enum MovementError {
    Domain(DomainError),
    /// The ledger refused without a message.
    RejectedWithoutMessage,
}

impl From<DomainError> for MovementError {
    fn from(error: DomainError) -> Self {
        MovementError::Domain(error)
    }
}

impl From<sqlx::Error> for MovementError {
    fn from(error: sqlx::Error) -> Self {
        MovementError::Domain(error.into())
    }
}

/// `InventoryService.movements`: a page of the product's ledger movements, newest first.
pub(crate) async fn movement_page(
    state: &AppState,
    id: i64,
    page: i32,
    size: i32,
) -> Result<(Vec<Movement>, i64), MovementError> {
    {
        let mut conn = state.pool.acquire().await?;
        if !super::product_exists(&mut conn, id).await? {
            return Err(DomainError::NotFound("Product not found".into()).into());
        }
    }
    match state.stock.ledger.movements(id, page, size).await {
        Ok(found) => Ok((found.content, found.total)),
        // The stock item does not exist yet (its initial stock is still in the outbox).
        Err(error) if error.is_not_found() => Ok((Vec::new(), 0)),
        Err(LedgerError::Rejected {
            message: Some(message),
            ..
        }) => Err(DomainError::Conflict(message).into()),
        Err(LedgerError::Rejected { message: None, .. }) => {
            Err(MovementError::RejectedWithoutMessage)
        }
        Err(LedgerError::Unavailable) => {
            Err(DomainError::Unavailable(crate::stock::ledger::UNAVAILABLE.into()).into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bug_mode_b02_moves_the_low_stock_boundary() {
        assert_eq!(classify(5, 5), "LOW_STOCK");
        crate::bugs::with_mode(true, || {
            assert_eq!(classify(5, 5), "IN_STOCK");
            assert_eq!(classify(4, 5), "LOW_STOCK");
            assert_eq!(classify(0, 0), "OUT_OF_STOCK");
        });
    }

    #[test]
    fn stock_status_uses_the_threshold() {
        assert_eq!(classify(0, 5), "OUT_OF_STOCK");
        assert_eq!(classify(5, 5), "LOW_STOCK");
        assert_eq!(classify(6, 5), "IN_STOCK");
    }
    #[test]
    fn statuses_at_the_boundaries() {
        assert_eq!(classify(1, 1), "LOW_STOCK");
        assert_eq!(classify(2, 1), "IN_STOCK");
        assert_eq!(classify(0, 0), "OUT_OF_STOCK");
        assert_eq!(classify(1, 0), "IN_STOCK");
        assert_eq!(classify(i32::MAX, i32::MAX), "LOW_STOCK");
    }

    #[test]
    fn items_carry_the_product_and_its_status() {
        let at = chrono::NaiveDate::from_ymd_opt(2024, 5, 6)
            .unwrap()
            .and_hms_opt(7, 8, 9)
            .unwrap();
        let product = Product {
            id: 3,
            name: "Mug".into(),
            description: "d".into(),
            price: crate::decimal::ScaledDecimal::from_i64(5),
            stock_quantity: 4,
            version: 0,
            category: "Home".into(),
            image_url: None,
            created_at: at,
            updated_at: at,
        };
        let item = item_of(&product, 5);
        assert_eq!(item.stock_status, "LOW_STOCK");
        assert_eq!(
            crate::json::to_string(&item),
            r#"{"productId":3,"name":"Mug","category":"Home","availableQuantity":4,"stockStatus":"LOW_STOCK","lastChangedAt":"2024-05-06T07:08:09"}"#
        );
    }

    #[test]
    fn thresholds_start_at_one() {
        assert_eq!(validate_threshold(1), Ok(()));
        assert_eq!(
            validate_threshold(0),
            Err(DomainError::IllegalArgument(
                "lowStockThreshold must be at least 1".into()
            ))
        );
        assert!(validate_threshold(i32::MIN).is_err());
    }

    fn sql(filter: &Filter) -> String {
        let mut query = sqlx::QueryBuilder::<sqlx::Postgres>::new("");
        filter.push(&mut query);
        query.sql().as_str().to_owned()
    }

    #[test]
    fn filters_bind_every_value() {
        let filter = |status: Option<&str>| Filter {
            search: Some("%mug%".into()),
            category: Some("home".into()),
            status: status.map(str::to_owned),
            threshold: 5,
        };
        assert_eq!(
            sql(&filter(None)),
            "TRUE AND lower(name) LIKE $1 AND lower(category) = $2"
        );
        assert!(sql(&filter(Some("OUT_OF_STOCK"))).ends_with(" AND stock_quantity = 0"));
        assert!(sql(&filter(Some("LOW_STOCK"))).ends_with(" AND stock_quantity BETWEEN 1 AND $3"));
        assert!(sql(&filter(Some("IN_STOCK"))).ends_with(" AND stock_quantity > $3"));
        let none = Filter {
            search: None,
            category: None,
            status: None,
            threshold: 1,
        };
        assert_eq!(sql(&none), "TRUE");
    }

    #[test]
    fn movement_errors_wrap_domain_errors() {
        let MovementError::Domain(error) = MovementError::from(DomainError::NotFound("x".into()))
        else {
            panic!()
        };
        assert_eq!(error, DomainError::NotFound("x".into()));
        assert!(matches!(
            MovementError::from(sqlx::Error::RowNotFound),
            MovementError::Domain(DomainError::Internal(_))
        ));
    }
}
