//! The catalog: products with their version as an `ETag` (`ProductController`,
//! `ProductService`), product search, CSV import and export, the administrators' inventory,
//! reviews and the wishlist. Stock lives in warehouse-service's ledger (`crate::stock`); the
//! `stock_quantity` column is its projection.
//!
//! Product writes follow Hibernate: a row is written only when a value differs (strings exactly,
//! prices with their scale, as `BigDecimal.equals` does), and then `version` and `updated_at`
//! move. Responses show the values as the request set them (`12.5` while the column stores
//! `12.50`), as Java's entity in memory does.

pub(crate) mod csv;
pub(crate) mod inventory;
pub(crate) mod reviews;
pub(crate) mod search;
pub(crate) mod url;
pub(crate) mod wishlist;

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use chrono::NaiveDateTime;
use serde::Serialize;
use sqlx::{PgConnection, Row};
use uuid::Uuid;

use crate::AppState;
use crate::body::{self, Object};
use crate::decimal::JavaDecimal;
use crate::domain::{DomainError, DomainResult};
use crate::error::{ApiError, ApiResult};
use crate::params;
use crate::routing::{Access, Routes};
use crate::stock::{self, Stock, ledger::LedgerError};
use crate::users::{json, json_status};
use crate::validation::Violations;

const BASE: &str = "/api/v1/products";

/// `LocalDateTime.now()` (UTC in every image) at PostgreSQL's microsecond precision.
#[must_use]
pub(crate) fn local_now() -> NaiveDateTime {
    let now = chrono::Utc::now().naive_utc();
    now - chrono::Duration::nanoseconds(i64::from(chrono::Timelike::nanosecond(&now) % 1000))
}

/// A `products` row (`ProductEntity`).
#[derive(Debug, Clone)]
pub(crate) struct Product {
    pub id: i64,
    pub name: String,
    pub description: String,
    pub price: JavaDecimal,
    pub stock_quantity: i32,
    pub version: i64,
    pub category: String,
    pub image_url: Option<String>,
    pub created_at: NaiveDateTime,
    pub updated_at: NaiveDateTime,
}

/// The columns [`Product::from_row`] reads.
pub(crate) const PRODUCT_COLUMNS: &str = "id, name, description, price::text AS price, \
     stock_quantity, version, category, image_url, created_at, updated_at";

impl Product {
    pub(crate) fn from_row(row: &sqlx::postgres::PgRow) -> Result<Self, sqlx::Error> {
        let price: String = row.try_get("price")?;
        Ok(Product {
            id: row.try_get("id")?,
            name: row.try_get("name")?,
            description: row.try_get("description")?,
            price: JavaDecimal::parse(&price)
                .ok_or_else(|| sqlx::Error::Decode(format!("price {price}").into()))?,
            stock_quantity: row.try_get("stock_quantity")?,
            version: row.try_get("version")?,
            category: row.try_get("category")?,
            image_url: row.try_get("image_url")?,
            created_at: row.try_get("created_at")?,
            updated_at: row.try_get("updated_at")?,
        })
    }
}

/// Serializes a `LocalDateTime` as Jackson does.
pub(crate) fn local_date_time<S: serde::Serializer>(
    value: &NaiveDateTime,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&crate::json::format_local_date_time(*value))
}

/// An optional `LocalDateTime`.
#[expect(
    clippy::ref_option,
    reason = "serde's `serialize_with` passes `&Option<T>`"
)]
pub(crate) fn optional_local_date_time<S: serde::Serializer>(
    value: &Option<NaiveDateTime>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match value {
        Some(value) => local_date_time(value, serializer),
        None => serializer.serialize_none(),
    }
}

/// `ProductDto`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProductDto {
    pub id: i64,
    pub name: String,
    pub description: String,
    pub price: JavaDecimal,
    pub stock_quantity: i32,
    pub category: String,
    pub image_url: Option<String>,
    #[serde(serialize_with = "local_date_time")]
    pub created_at: NaiveDateTime,
    #[serde(serialize_with = "local_date_time")]
    pub updated_at: NaiveDateTime,
}

impl From<&Product> for ProductDto {
    fn from(product: &Product) -> Self {
        ProductDto {
            id: product.id,
            name: product.name.clone(),
            description: product.description.clone(),
            price: product.price.clone(),
            stock_quantity: product.stock_quantity,
            category: product.category.clone(),
            image_url: product.image_url.clone(),
            created_at: product.created_at,
            updated_at: product.updated_at,
        }
    }
}

/// The fields of a product body, bound in document order (`ProductCreateDto`,
/// `ProductUpdateDto`).
#[derive(Debug, Clone, Default)]
pub(crate) struct ProductFields {
    pub name: Option<String>,
    pub description: Option<String>,
    pub price: Option<JavaDecimal>,
    pub stock_quantity: Option<i32>,
    pub category: Option<String>,
    pub image_url: Option<String>,
}

const NAME_LENGTH: &str = "Product name must be between 3 and 100 characters";
const DESCRIPTION_LENGTH: &str = "Description cannot exceed 1000 characters";
const PRICE_MIN: &str = "Price must be greater than 0";
const PRICE_DIGITS: &str = "Price must have at most 8 digits and 2 decimals";
const STOCK_MIN: &str = "Stock quantity cannot be negative";
const CATEGORY_LENGTH: &str = "Category must be at most 255 characters";
const IMAGE_URL: &str = "Image URL must be a valid URL or empty";
const IMAGE_URL_LENGTH: &str = "Image URL must be at most 255 characters";

impl ProductFields {
    pub(crate) fn bind(object: &Object) -> ApiResult<Self> {
        let mut fields = ProductFields::default();
        for (key, value) in &object.fields {
            match key.as_str() {
                "name" => fields.name = body::string(value, key)?,
                "description" => fields.description = body::string(value, key)?,
                "price" => fields.price = body::decimal(value, key)?,
                "stockQuantity" => fields.stock_quantity = body::integer(value, key)?,
                "category" => fields.category = body::string(value, key)?,
                "imageUrl" => fields.image_url = body::string(value, key)?,
                _ => {}
            }
        }
        Ok(fields)
    }

    /// The constraints shared by create and update on the price, stock and image.
    fn common(&self, v: &mut Violations) {
        if let Some(price) = &self.price {
            if price.compare(&JavaDecimal::parse("0.01").expect("a decimal"))
                == std::cmp::Ordering::Less
            {
                v.add("price", "DecimalMin", PRICE_MIN);
            }
            if !price.fits_digits(8, 2) {
                v.add("price", "Digits", PRICE_DIGITS);
            }
        }
        if self.stock_quantity.is_some_and(|stock| stock < 0) {
            v.add("stockQuantity", "Min", STOCK_MIN);
        }
        if let Some(url) = &self.image_url
            && !url::is_valid_http_url(url)
        {
            v.add("imageUrl", "HttpUrl", IMAGE_URL);
        }
        v.field("imageUrl", self.image_url.as_deref())
            .size_max(255, IMAGE_URL_LENGTH);
    }

    /// The constraints of `ProductCreateDto`, as a list of violations.
    pub(crate) fn create_violations(&self) -> Violations {
        let mut v = Violations::new();
        v.field("name", self.name.as_deref())
            .not_blank("Product name is required")
            .size_min(3, NAME_LENGTH)
            .size_max(100, NAME_LENGTH);
        v.field("description", self.description.as_deref())
            .not_blank("Product description is required")
            .size_max(1000, DESCRIPTION_LENGTH);
        if self.price.is_none() {
            v.add("price", "NotNull", "Price is required");
        }
        if self.stock_quantity.is_none() {
            v.add("stockQuantity", "NotNull", "Stock quantity is required");
        }
        v.field("category", self.category.as_deref())
            .not_blank("Category is required")
            .size_max(255, CATEGORY_LENGTH);
        self.common(&mut v);
        v
    }

    /// `@Valid ProductUpdateDto`.
    pub(crate) fn validate_update(&self) -> ApiResult<()> {
        let mut v = Violations::new();
        v.field("name", self.name.as_deref())
            .visible_text(false, "Product name is required")
            .size_min(3, NAME_LENGTH)
            .size_max(100, NAME_LENGTH);
        v.field("description", self.description.as_deref())
            .size_max(1000, DESCRIPTION_LENGTH);
        v.field("category", self.category.as_deref())
            .visible_text(true, "Category must not be blank")
            .size_max(255, CATEGORY_LENGTH);
        self.common(&mut v);
        v.finish()
    }
}

/// `@Size(min = 3, max = 100)` checks both bounds at once; the validation helpers check them
/// separately with the same message, which `byField` folds into one entry.
#[derive(Debug, Clone)]
pub(crate) struct NewProduct {
    pub name: String,
    pub description: String,
    pub price: JavaDecimal,
    pub stock_quantity: i32,
    pub category: String,
    /// `""` for no image (`ProductEntity.normalizeImageUrl`).
    pub image_url: String,
}

impl NewProduct {
    #[must_use]
    pub(crate) fn from_valid(fields: ProductFields) -> Self {
        NewProduct {
            name: fields.name.unwrap_or_default(),
            description: fields.description.unwrap_or_default(),
            price: fields.price.unwrap_or_else(|| JavaDecimal::from_i64(0)),
            stock_quantity: fields.stock_quantity.unwrap_or_default(),
            category: fields.category.unwrap_or_default(),
            image_url: fields.image_url.unwrap_or_default(),
        }
    }
}

/// Inserts a product as Hibernate does (the creation and update timestamps taken one after the
/// other); the entity as Java holds it after the insert.
pub(crate) async fn insert_product(
    conn: &mut PgConnection,
    product: &NewProduct,
) -> DomainResult<Product> {
    let created_at = local_now();
    let updated_at = local_now();
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO products (category, created_at, description, image_url, name, price, \
         stock_quantity, updated_at, version, stock_ledger_version) \
         VALUES ($1, $2, $3, $4, $5, $6::numeric, $7, $8, 0, 0) RETURNING id",
    )
    .bind(&product.category)
    .bind(created_at)
    .bind(&product.description)
    .bind(&product.image_url)
    .bind(&product.name)
    .bind(product.price.to_plain_string())
    .bind(product.stock_quantity)
    .bind(updated_at)
    .fetch_one(&mut *conn)
    .await?;
    Ok(Product {
        id,
        name: product.name.clone(),
        description: product.description.clone(),
        price: product.price.clone(),
        stock_quantity: product.stock_quantity,
        version: 0,
        category: product.category.clone(),
        image_url: Some(product.image_url.clone()),
        created_at,
        updated_at,
    })
}

/// `findById`.
pub(crate) async fn find_product(
    conn: &mut PgConnection,
    id: i64,
) -> DomainResult<Option<Product>> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {PRODUCT_COLUMNS} FROM products WHERE id = $1"
    )))
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(row.map(|row| Product::from_row(&row)).transpose()?)
}

/// `findFirstByNameIgnoreCaseOrderByIdAsc`.
pub(crate) async fn find_product_by_name(
    pool: &sqlx::PgPool,
    name: &str,
) -> DomainResult<Option<Product>> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {PRODUCT_COLUMNS} FROM products WHERE lower(name) = lower($1) ORDER BY id ASC LIMIT 1"
    )))
    .bind(name)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|row| Product::from_row(&row)).transpose()?)
}

/// `findByIdForUpdate`.
pub(crate) async fn lock_product(
    conn: &mut PgConnection,
    id: i64,
) -> DomainResult<Option<Product>> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {PRODUCT_COLUMNS} FROM products WHERE id = $1 FOR NO KEY UPDATE"
    )))
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(row.map(|row| Product::from_row(&row)).transpose()?)
}

/// `existsById`.
pub(crate) async fn product_exists(conn: &mut PgConnection, id: i64) -> DomainResult<bool> {
    Ok(
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM products WHERE id = $1)")
            .bind(id)
            .fetch_one(&mut *conn)
            .await?,
    )
}

/// The changed fields of a product written as Hibernate flushes a dirty entity: every column,
/// the version incremented, `updated_at` now. Nothing is written when nothing differs.
pub(crate) async fn write_product(
    conn: &mut PgConnection,
    stored: &Product,
    product: &mut Product,
) -> DomainResult<()> {
    let dirty = stored.name != product.name
        || stored.description != product.description
        || stored.price != product.price
        || stored.category != product.category
        || stored.image_url != product.image_url;
    if !dirty {
        return Ok(());
    }
    product.updated_at = local_now();
    product.version = stored.version + 1;
    let updated = sqlx::query(
        "UPDATE products SET category = $2, description = $3, image_url = $4, name = $5, \
         price = $6::numeric, updated_at = $7, version = $8 WHERE id = $1 AND version = $9",
    )
    .bind(product.id)
    .bind(&product.category)
    .bind(&product.description)
    .bind(product.image_url.as_deref().unwrap_or(""))
    .bind(&product.name)
    .bind(product.price.to_plain_string())
    .bind(product.updated_at)
    .bind(product.version)
    .bind(stored.version)
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if updated == 0 {
        return Err(DomainError::ConcurrentModification);
    }
    Ok(())
}

/// Admin adjustment through warehouse-service (`InventoryService.adjust`), shared by the
/// inventory endpoint, product updates and CSV imports: the product must exist; the ledger's
/// level is applied to the projection. No transaction may be open.
pub(crate) async fn adjust_stock(
    state: &AppState,
    product_id: i64,
    delta: Option<i32>,
    reason: Option<String>,
    request_id: Option<Uuid>,
    actor: &str,
) -> DomainResult<stock::ledger::Movement> {
    let delta = match delta {
        Some(delta) if delta != 0 => delta,
        _ => {
            return Err(DomainError::Invalid(
                "Inventory delta must not be zero".into(),
            ));
        }
    };
    let Some(request_id) = request_id else {
        return Err(DomainError::Invalid(
            "Inventory requestId is required".into(),
        ));
    };
    {
        let mut conn = state.pool.acquire().await?;
        if !product_exists(&mut conn, product_id).await? {
            return Err(DomainError::NotFound("Product not found".into()));
        }
    }
    let movement = state
        .stock
        .ledger
        .adjust(&stock::ledger::AdjustStockRequest {
            product_id,
            delta,
            reason,
            request_id,
            actor: actor.to_owned(),
        })
        .await
        .map_err(|error| match error {
            LedgerError::Unavailable => DomainError::Unavailable(stock::ledger::UNAVAILABLE.into()),
            LedgerError::Rejected { status: 404, .. } => {
                DomainError::NotFound("Product not found".into())
            }
            LedgerError::Rejected { message, .. } => DomainError::Conflict(
                message
                    .unwrap_or_else(|| "Inventory adjustment conflicts with current state".into()),
            ),
        })?;
    if let (Some(version), Some(quantity)) =
        (movement.ledger_version, movement.movement.quantity_after)
    {
        let mut tx = state.pool.begin().await?;
        let replenished = stock::apply_level(&mut tx, product_id, quantity, version).await?;
        tx.commit().await?;
        if replenished == Some(true) {
            let mut effects = crate::events::Effects::default();
            effects.push(crate::events::AfterCommit::StockReplenished(product_id));
            effects.run(state).await;
        }
    }
    Ok(movement.movement)
}

/// The routes in Spring's registration order (the `Allow` headers of the Java image:
/// `/api/v1/products` `POST,GET`, `/api/v1/products/1` `PUT,DELETE,GET`,
/// `/api/v1/products/search` `PUT,GET,DELETE`).
pub(crate) fn routes(routes: &mut Routes) {
    use Access::{Admin, Authenticated};
    let item = format!("{BASE}/{{id}}");
    routes
        .route(Method::POST, BASE, Admin, create_product)
        .route(Method::GET, BASE, Authenticated, list_products)
        .route(Method::PUT, &item, Admin, update_product)
        .route(
            Method::GET,
            &format!("{BASE}/search"),
            Authenticated,
            search::search,
        )
        .route(Method::DELETE, &item, Admin, delete_product)
        .route(Method::GET, &item, Authenticated, get_product);
    reviews::routes(routes);
    wishlist::routes(routes);
    inventory::routes(routes);
    csv::routes(routes);
}

async fn list_products(State(state): State<AppState>, headers: HeaderMap) -> ApiResult<Response> {
    let mut conn = state.pool.acquire().await?;
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {PRODUCT_COLUMNS} FROM products"
    )))
    .fetch_all(&mut *conn)
    .await?;
    let products = rows
        .iter()
        .map(|row| Product::from_row(row).map(|p| ProductDto::from(&p)))
        .collect::<Result<Vec<_>, _>>()?;
    json(&headers, &products)
}

fn etag(version: i64) -> HeaderValue {
    HeaderValue::from_str(&format!("\"{version}\"")).expect("a header value")
}

/// `EntityTags.versionOf`.
fn version_of(tag: &str) -> Option<i64> {
    let value = tag.strip_prefix("W/").unwrap_or(tag);
    let units: Vec<u16> = value.encode_utf16().collect();
    if units.len() < 3 || !value.starts_with('"') || !value.ends_with('"') {
        return None;
    }
    // Long.parseLong: an optional sign and ASCII digits.
    let inner = &value[1..value.len() - 1];
    let digits = inner.strip_prefix(['+', '-']).unwrap_or(inner);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    inner.strip_prefix('+').unwrap_or(inner).parse().ok()
}

/// The values of a header as Spring binds a `String` `@RequestHeader` (several joined with
/// commas); headers that are not ISO-8859-1 text are read byte for byte.
fn header_text(headers: &HeaderMap, name: header::HeaderName) -> Option<String> {
    let values: Vec<String> = headers
        .get_all(name)
        .iter()
        .map(|value| value.as_bytes().iter().map(|b| char::from(*b)).collect())
        .collect();
    if values.is_empty() {
        None
    } else {
        Some(values.join(","))
    }
}

/// `EntityTags.matches`: `If-None-Match` lists the version (weak allowed) or `*`.
fn entity_tags_match(header: Option<&str>, version: i64) -> bool {
    let Some(header) = header else {
        return false;
    };
    if crate::validation::java_is_blank(header) {
        return false;
    }
    header.split(',').any(|candidate| {
        let tag = crate::validation::java_trim(candidate);
        tag == "*" || version_of(tag) == Some(version)
    })
}

/// Spring's `ETag.parse` of one header value: the quoted tags and `*`.
fn spring_etags(source: &str) -> Vec<String> {
    let chars: Vec<char> = source.chars().collect();
    let mut tags = Vec::new();
    let mut i = 0;
    let mut in_quotes = false;
    let mut before_quotes = true;
    let mut start = 0;
    while i < chars.len() {
        let c = chars[i];
        if in_quotes {
            if c == '"' {
                let tag: String = chars[start..i].iter().collect();
                if !crate::validation::java_is_blank(&tag) {
                    tags.push(tag);
                }
                in_quotes = false;
                before_quotes = false;
            }
            i += 1;
            continue;
        }
        if crate::validation::java_is_whitespace(c) {
            i += 1;
            continue;
        }
        if c == ',' {
            before_quotes = true;
            i += 1;
            continue;
        }
        if before_quotes {
            if c == '*' {
                tags.push("*".to_owned());
                before_quotes = false;
                i += 1;
                continue;
            }
            if c == '"' {
                in_quotes = true;
                start = i + 1;
                i += 1;
                continue;
            }
            if c == 'W' && chars.len() > i + 2 && chars[i + 1] == '/' && chars[i + 2] == '"' {
                in_quotes = true;
                i += 3;
                start = i;
                continue;
            }
        }
        i += 1;
    }
    tags
}

/// `ServletWebRequest.checkNotModified` for a GET with this version's `ETag` (weak comparison).
fn spring_not_modified(headers: &HeaderMap, version: i64) -> bool {
    let current = version.to_string();
    headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .map(|value| {
            value
                .as_bytes()
                .iter()
                .map(|b| char::from(*b))
                .collect::<String>()
        })
        .any(|value| {
            spring_etags(&value)
                .iter()
                .any(|tag| tag == "*" || *tag == current)
        })
}

async fn get_product(
    State(state): State<AppState>,
    uri: Uri,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let id = params::long_segment(&uri, 4, "id")?;
    let mut conn = state.pool.acquire().await?;
    let product = find_product(&mut conn, id)
        .await?
        .ok_or(DomainError::ProductNotFound)?;
    drop(conn);
    let if_none_match = header_text(&headers, header::IF_NONE_MATCH);
    if entity_tags_match(if_none_match.as_deref(), product.version)
        || spring_not_modified(&headers, product.version)
    {
        let mut response = StatusCode::NOT_MODIFIED.into_response();
        response
            .headers_mut()
            .insert(header::ETAG, etag(product.version));
        return Ok(response);
    }
    let mut response = json(&headers, &ProductDto::from(&product))?;
    response
        .headers_mut()
        .insert(header::ETAG, etag(product.version));
    Ok(response)
}

async fn create_product(
    State(state): State<AppState>,
    headers: HeaderMap,
    bytes: Bytes,
) -> ApiResult<Response> {
    let object = body::read_object(&headers, &bytes)?;
    let fields = ProductFields::bind(&object)?;
    fields.create_violations().finish()?;
    let created = create(&state, NewProduct::from_valid(fields), "admin").await?;
    json_status(&headers, StatusCode::CREATED, &ProductDto::from(&created))
}

/// `ProductService.createProduct`: the product and its `INITIAL_STOCK` command in one
/// transaction, then the command sent before the response (a failure leaves it to the retry).
pub(crate) async fn create(
    state: &AppState,
    product: NewProduct,
    actor: &str,
) -> DomainResult<Product> {
    let mut tx = state.pool.begin().await?;
    let created = insert_product(&mut tx, &product).await?;
    let command =
        stock::record_initial_stock(&mut tx, created.id, created.stock_quantity, actor).await?;
    tx.commit().await?;
    state.stock.send_now(command).await;
    Ok(created)
}

async fn update_product(
    State(state): State<AppState>,
    uri: Uri,
    headers: HeaderMap,
    bytes: Bytes,
) -> ApiResult<Response> {
    let id = params::long_segment(&uri, 4, "id")?;
    let object = body::read_object(&headers, &bytes)?;
    let fields = ProductFields::bind(&object)?;
    fields.validate_update()?;
    let expected = parse_if_match(header_text(&headers, header::IF_MATCH).as_deref())?;
    let product = update(&state, id, fields, expected).await?;
    let mut response = json(&headers, &ProductDto::from(&product))?;
    response
        .headers_mut()
        .insert(header::ETAG, etag(product.version));
    Ok(response)
}

/// `EntityTags.parseVersion`: none for an absent, blank or `*` header.
fn parse_if_match(header: Option<&str>) -> ApiResult<Option<i64>> {
    let Some(header) = header else {
        return Ok(None);
    };
    let trimmed = crate::validation::java_trim(header);
    if crate::validation::java_is_blank(header) || trimmed == "*" {
        return Ok(None);
    }
    version_of(trimmed).map(Some).ok_or_else(|| {
        ApiError::custom(
            StatusCode::BAD_REQUEST,
            "If-Match must be a quoted product version such as \"3\"",
        )
    })
}

fn check_version(product: &Product, expected: Option<i64>) -> DomainResult<()> {
    match expected {
        Some(version) if version != product.version => Err(DomainError::PreconditionFailed(
            "Product was modified by someone else; reload it and try again".into(),
        )),
        _ => Ok(()),
    }
}

/// `ProductService.updateProduct`: a changed stock quantity is first an admin adjustment of the
/// ledger (after the product and version check), then the other fields are written.
pub(crate) async fn update(
    state: &AppState,
    id: i64,
    fields: ProductFields,
    expected: Option<i64>,
) -> DomainResult<Product> {
    if let Some(requested) = fields.stock_quantity {
        let current = {
            let mut tx = state.pool.begin().await?;
            let product = find_product(&mut tx, id)
                .await?
                .ok_or(DomainError::ProductNotFound)?;
            check_version(&product, expected)?;
            tx.commit().await?;
            product.stock_quantity
        };
        if requested != current {
            adjust_stock(
                state,
                id,
                requested.checked_sub(current),
                Some("Product update".into()),
                Some(Uuid::new_v4()),
                "admin",
            )
            .await?;
            return apply_update(state, id, &fields, None).await;
        }
    }
    apply_update(state, id, &fields, expected).await
}

async fn apply_update(
    state: &AppState,
    id: i64,
    fields: &ProductFields,
    expected: Option<i64>,
) -> DomainResult<Product> {
    let mut tx = state.pool.begin().await?;
    let stored = if expected.is_none() {
        find_product(&mut tx, id).await?
    } else {
        lock_product(&mut tx, id).await?
    }
    .ok_or(DomainError::ProductNotFound)?;
    check_version(&stored, expected)?;
    let mut product = stored.clone();
    if let Some(name) = &fields.name {
        product.name.clone_from(name);
    }
    if let Some(description) = &fields.description {
        product.description.clone_from(description);
    }
    if let Some(price) = &fields.price {
        product.price = price.clone();
    }
    // An empty category means "not provided" (the course sends "").
    if let Some(category) = fields.category.as_ref().filter(|c| !c.is_empty()) {
        product.category.clone_from(category);
    }
    if let Some(image_url) = &fields.image_url {
        product.image_url = Some(image_url.clone());
    }
    if product.image_url.is_none() {
        product.image_url = Some(String::new());
    }
    write_product(&mut tx, &stored, &mut product).await?;
    tx.commit().await?;
    Ok(product)
}

async fn delete_product(State(state): State<AppState>, uri: Uri) -> ApiResult<Response> {
    let id = params::long_segment(&uri, 4, "id")?;
    if delete(&state.pool, &state.stock, id).await? {
        Ok(StatusCode::NO_CONTENT.into_response())
    } else {
        Ok(crate::error::empty(StatusCode::NOT_FOUND))
    }
}

/// `ProductService.deleteProduct`: the row locked, deleted (a reference from a cart or an order
/// is 409 `Product is referenced by existing data`) and a `DELETE` stock command recorded.
pub(crate) async fn delete(
    pool: &sqlx::PgPool,
    stock_service: &Arc<Stock>,
    id: i64,
) -> DomainResult<bool> {
    let mut tx = pool.begin().await?;
    if lock_product(&mut tx, id).await?.is_none() {
        return Ok(false);
    }
    let referenced = |error: DomainError| match error {
        DomainError::DataIntegrity => {
            DomainError::Conflict("Product is referenced by existing data".into())
        }
        other => other,
    };
    sqlx::query("DELETE FROM products WHERE id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(|error| referenced(error.into()))?;
    stock::record_delete(&mut tx, id)
        .await
        .map_err(referenced)?;
    tx.commit().await?;
    stock_service.dispatch_soon();
    Ok(true)
}

/// The `PageDto` of Spring Data's `Page`: `totalPages` is `ceil(total / size)`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PageDto<T: Serialize> {
    pub content: Vec<T>,
    pub page_number: i32,
    pub page_size: i32,
    pub total_elements: i64,
    pub total_pages: i32,
}

impl<T: Serialize> PageDto<T> {
    #[must_use]
    pub(crate) fn new(content: Vec<T>, page: i32, size: i32, total: i64) -> Self {
        let total_pages = if size == 0 {
            1
        } else {
            i32::try_from((total + i64::from(size) - 1) / i64::from(size)).unwrap_or(i32::MAX)
        };
        PageDto {
            content,
            page_number: page,
            page_size: size,
            total_elements: total,
            total_pages,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entity_tags_follow_the_controller_and_spring() {
        assert!(entity_tags_match(Some("\"3\""), 3));
        assert!(entity_tags_match(Some("W/\"3\""), 3));
        assert!(entity_tags_match(Some("\"1\", \"3\""), 3));
        assert!(entity_tags_match(Some("*"), 3));
        assert!(entity_tags_match(Some("\"03\""), 3));
        assert!(entity_tags_match(Some("\"+3\""), 3));
        assert!(!entity_tags_match(Some("3"), 3));
        assert!(!entity_tags_match(Some(" "), 3));
        assert_eq!(spring_etags("xx\"3\"y, W/\"4\",*"), ["3", "4", "*"]);
        assert_eq!(parse_if_match(Some(" * ")).unwrap(), None);
        assert_eq!(parse_if_match(Some("W/\"7\"")).unwrap(), Some(7));
        assert!(parse_if_match(Some("7")).is_err());
        assert_eq!(parse_if_match(None).unwrap(), None);
    }

    #[test]
    fn product_constraints_match_the_dtos() {
        let fields = ProductFields {
            name: Some("ab".into()),
            description: Some(String::new()),
            price: JavaDecimal::parse("0"),
            stock_quantity: Some(-1),
            category: Some(String::new()),
            image_url: Some("invalid-url".into()),
        };
        let Err(ApiError::Validation(errors)) = fields.create_violations().finish() else {
            panic!()
        };
        let mut keys: Vec<&str> = errors.iter().map(|(k, _)| k.as_str()).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "category",
                "description",
                "imageUrl",
                "name",
                "price",
                "stockQuantity"
            ]
        );
        let Err(ApiError::Validation(errors)) = fields.validate_update() else {
            panic!()
        };
        let mut keys: Vec<&str> = errors.iter().map(|(k, _)| k.as_str()).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["imageUrl", "name", "price", "stockQuantity"]);
        assert_eq!(PageDto::<i32>::new(vec![], 0, 20, 41).total_pages, 3);
    }
    fn fields_with(edit: impl FnOnce(&mut ProductFields)) -> ProductFields {
        let mut fields = ProductFields {
            name: Some("Laptop".into()),
            description: Some("A fast laptop".into()),
            price: JavaDecimal::parse("999.99"),
            stock_quantity: Some(5),
            category: Some("Electronics".into()),
            image_url: None,
        };
        edit(&mut fields);
        fields
    }

    fn create_errors(fields: &ProductFields) -> Vec<(String, String)> {
        match fields.create_violations().finish() {
            Ok(()) => Vec::new(),
            Err(ApiError::Validation(errors)) => errors,
            Err(other) => panic!("{other:?}"),
        }
    }

    fn update_errors(fields: &ProductFields) -> Vec<(String, String)> {
        match fields.validate_update() {
            Ok(()) => Vec::new(),
            Err(ApiError::Validation(errors)) => errors,
            Err(other) => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_complete_product_is_valid() {
        assert_eq!(create_errors(&fields_with(|_| {})), Vec::new());
        assert_eq!(update_errors(&ProductFields::default()), Vec::new());
        let product = NewProduct::from_valid(fields_with(|f| f.image_url = None));
        assert_eq!(product.image_url, "");
        assert_eq!(product.price.to_string(), "999.99");
        let empty = NewProduct::from_valid(ProductFields::default());
        assert_eq!(empty.price.to_string(), "0");
        assert_eq!(empty.stock_quantity, 0);
    }

    #[test]
    fn creation_requires_every_field() {
        let errors = create_errors(&ProductFields::default());
        assert_eq!(
            errors,
            [
                ("category".to_owned(), "Category is required".to_owned()),
                ("price".to_owned(), "Price is required".to_owned()),
                (
                    "description".to_owned(),
                    "Product description is required".to_owned()
                ),
                ("name".to_owned(), "Product name is required".to_owned()),
                (
                    "stockQuantity".to_owned(),
                    "Stock quantity is required".to_owned()
                ),
            ]
        );
    }

    #[test]
    fn name_length_is_one_message_for_both_bounds() {
        for name in ["ab".to_owned(), "n".repeat(101)] {
            assert_eq!(
                create_errors(&fields_with(|f| f.name = Some(name.clone()))),
                [("name".to_owned(), NAME_LENGTH.to_owned())]
            );
        }
        assert_eq!(
            create_errors(&fields_with(|f| f.name = Some("abc".into()))),
            Vec::new()
        );
        assert_eq!(
            create_errors(&fields_with(|f| f.name = Some("n".repeat(100)))),
            Vec::new()
        );
        // Three UTF-16 units: one emoji and a letter.
        assert_eq!(
            create_errors(&fields_with(|f| f.name = Some("😀a".into()))),
            Vec::new()
        );
    }

    #[test]
    fn prices_need_a_cent_and_at_most_eight_digits() {
        let price =
            |text: &str| create_errors(&fields_with(|f| f.price = JavaDecimal::parse(text)));
        assert_eq!(price("0.01"), Vec::new());
        assert_eq!(price("99999999.99"), Vec::new());
        assert_eq!(price("0.001"), [("price".to_owned(), PRICE_MIN.to_owned())]);
        assert_eq!(
            price("100000000"),
            [("price".to_owned(), PRICE_DIGITS.to_owned())]
        );
        assert_eq!(price("-5"), [("price".to_owned(), PRICE_MIN.to_owned())]);
        assert_eq!(
            price("1.000"),
            [("price".to_owned(), PRICE_DIGITS.to_owned())]
        );
    }

    #[test]
    fn image_urls_are_http_and_short() {
        let image = |url: String| create_errors(&fields_with(|f| f.image_url = Some(url)));
        assert_eq!(image(String::new()), Vec::new());
        assert_eq!(image("https://example.com/a.png".into()), Vec::new());
        assert_eq!(
            image("ftp://example.com/a.png".into()),
            [("imageUrl".to_owned(), IMAGE_URL.to_owned())]
        );
        let long = format!("https://example.com/{}", "a".repeat(240));
        assert_eq!(
            image(long),
            [("imageUrl".to_owned(), IMAGE_URL_LENGTH.to_owned())]
        );
    }

    #[test]
    fn updates_reject_invisible_names_but_allow_empty_categories() {
        assert_eq!(
            update_errors(&ProductFields {
                name: Some("\u{200B}\u{200B}\u{200B}".into()),
                ..ProductFields::default()
            }),
            [("name".to_owned(), "Product name is required".to_owned())]
        );
        assert_eq!(
            update_errors(&ProductFields {
                category: Some(String::new()),
                ..ProductFields::default()
            }),
            Vec::new()
        );
        assert_eq!(
            update_errors(&ProductFields {
                category: Some("   ".into()),
                ..ProductFields::default()
            }),
            [(
                "category".to_owned(),
                "Category must not be blank".to_owned()
            )]
        );
        assert_eq!(
            update_errors(&ProductFields {
                description: Some("d".repeat(1001)),
                ..ProductFields::default()
            }),
            [("description".to_owned(), DESCRIPTION_LENGTH.to_owned())]
        );
    }

    #[test]
    fn bodies_bind_by_field_name() {
        let object = |json: &str| {
            let mut headers = HeaderMap::new();
            headers.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            );
            body::read_object(&headers, json.as_bytes()).unwrap()
        };
        let fields = ProductFields::bind(&object(
            r#"{"name":"X","price":"12.50","stockQuantity":3,"category":null,"extra":1}"#,
        ))
        .unwrap();
        assert_eq!(fields.name.as_deref(), Some("X"));
        assert_eq!(fields.price.unwrap().to_string(), "12.50");
        assert_eq!(fields.stock_quantity, Some(3));
        assert_eq!(fields.category, None);
        assert!(ProductFields::bind(&object(r#"{"stockQuantity":"many"}"#)).is_err());
        assert!(ProductFields::bind(&object(r#"{"name":[]}"#)).is_err());
    }

    #[test]
    fn versions_are_quoted_longs() {
        assert_eq!(version_of("\"0\""), Some(0));
        assert_eq!(version_of("\"-1\""), Some(-1));
        assert_eq!(version_of("W/\"9223372036854775807\""), Some(i64::MAX));
        assert_eq!(version_of("\"9223372036854775808\""), None);
        assert_eq!(version_of("\"\""), None);
        assert_eq!(version_of("\"+\""), None);
        assert_eq!(version_of("\"1"), None);
        assert_eq!(version_of("w/\"1\""), None);
        assert_eq!(version_of("\"1 \""), None);
        assert_eq!(etag(42), "\"42\"");
    }

    #[test]
    fn if_none_match_lists_are_split_and_trimmed() {
        assert!(!entity_tags_match(None, 1));
        assert!(entity_tags_match(Some("\"2\",\t\"1\""), 1));
        assert!(!entity_tags_match(Some("\"2\", \"3\""), 1));
        assert!(entity_tags_match(Some("\"x\", *"), 1));
        assert!(!entity_tags_match(Some(""), 1));
    }

    #[test]
    fn spring_etag_parsing_skips_garbage() {
        assert_eq!(spring_etags(""), Vec::<String>::new());
        assert_eq!(spring_etags("\"\", \" \""), Vec::<String>::new());
        assert_eq!(spring_etags("\"a\"\"b\""), ["a"]);
        assert_eq!(spring_etags("W/\"7\",W/\"8\""), ["7", "8"]);
        assert_eq!(spring_etags("\"unterminated"), Vec::<String>::new());
        assert_eq!(spring_etags("* , \"1\""), ["*", "1"]);
    }

    #[test]
    fn not_modified_checks_every_if_none_match_header() {
        let mut headers = HeaderMap::new();
        assert!(!spring_not_modified(&headers, 3));
        headers.append(header::IF_NONE_MATCH, HeaderValue::from_static("\"1\""));
        assert!(!spring_not_modified(&headers, 3));
        headers.append(header::IF_NONE_MATCH, HeaderValue::from_static("W/\"3\""));
        assert!(spring_not_modified(&headers, 3));
        assert_eq!(
            header_text(&headers, header::IF_NONE_MATCH).as_deref(),
            Some("\"1\",W/\"3\"")
        );
        assert_eq!(header_text(&headers, header::IF_MATCH), None);
        let mut latin = HeaderMap::new();
        latin.insert(
            header::IF_MATCH,
            HeaderValue::from_bytes(b"\"\xe9\"").unwrap(),
        );
        assert_eq!(
            header_text(&latin, header::IF_MATCH).as_deref(),
            Some("\"é\"")
        );
    }

    #[test]
    fn if_match_errors_and_version_checks() {
        assert_eq!(parse_if_match(Some("")).unwrap(), None);
        assert_eq!(parse_if_match(Some(" \"5\" ")).unwrap(), Some(5));
        assert_eq!(
            parse_if_match(Some("\"five\"")),
            Err(ApiError::custom(
                StatusCode::BAD_REQUEST,
                "If-Match must be a quoted product version such as \"3\""
            ))
        );
        let at = chrono::NaiveDate::from_ymd_opt(2024, 1, 1)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap();
        let product = Product {
            id: 1,
            name: "n".into(),
            description: "d".into(),
            price: JavaDecimal::from_i64(1),
            stock_quantity: 0,
            version: 4,
            category: "c".into(),
            image_url: None,
            created_at: at,
            updated_at: at,
        };
        assert_eq!(check_version(&product, None), Ok(()));
        assert_eq!(check_version(&product, Some(4)), Ok(()));
        assert_eq!(
            check_version(&product, Some(3)),
            Err(DomainError::PreconditionFailed(
                "Product was modified by someone else; reload it and try again".into()
            ))
        );
        let dto = ProductDto::from(&product);
        assert_eq!(
            crate::json::to_string(&dto),
            r#"{"id":1,"name":"n","description":"d","price":1,"stockQuantity":0,"category":"c","imageUrl":null,"createdAt":"2024-01-01T00:00:00","updatedAt":"2024-01-01T00:00:00"}"#
        );
    }

    #[test]
    fn pages_round_up_and_tolerate_a_zero_size() {
        assert_eq!(PageDto::<i32>::new(vec![], 0, 20, 0).total_pages, 0);
        assert_eq!(PageDto::<i32>::new(vec![], 0, 20, 40).total_pages, 2);
        assert_eq!(PageDto::<i32>::new(vec![], 0, 0, 40).total_pages, 1);
        assert_eq!(
            PageDto::<i32>::new(vec![], 0, 1, i64::MAX / 2).total_pages,
            i32::MAX
        );
        assert_eq!(
            crate::json::to_string(&PageDto::new(vec![1, 2], 1, 2, 5)),
            r#"{"content":[1,2],"pageNumber":1,"pageSize":2,"totalElements":5,"totalPages":3}"#
        );
    }

    #[test]
    fn local_now_has_microsecond_precision() {
        let now = local_now();
        assert_eq!(chrono::Timelike::nanosecond(&now) % 1000, 0);
    }
}
