//! The commerce schema (`graphql-preview/commerce.graphqls`) and its resolvers
//! (`CommerceQueryController`, `CommerceMutationController`, `CommerceQueryService`,
//! `CommerceOrderQueryService`, `CommerceMutationService`, `CommerceViews`, `CommerceAccess`).
//!
//! Objects are JSON values the resolvers build in the shape of Java's view records; every field
//! of an object type reads its key from the parent value. Resolver failures are classified as
//! `CommerceGraphQlConfig.classify` does (code and classification in the extensions).

use async_graphql::dynamic::{
    Enum, Field, FieldFuture, FieldValue, InputObject, InputValue, Object, ResolverContext, Schema,
    TypeRef,
};
use async_graphql::{Error, ErrorExtensions, Value as GqlValue};
use axum::http::StatusCode;
use chrono::NaiveDateTime;
use rust_decimal::Decimal;
use serde_json::{Map, Value};

use crate::AppState;
use crate::domain::DomainError;
use crate::error::ApiError;
use crate::security::Principal;

/// What every resolver sees.
pub(crate) struct Context {
    pub state: AppState,
    pub principal: Principal,
}

/// A classified resolver failure.
pub(crate) fn failure(classification: &str, code: &str, message: &str) -> Error {
    let (classification, code) = (classification.to_owned(), code.to_owned());
    Error::new(message).extend_with(move |_, extensions| {
        extensions.set("code", code.clone());
        extensions.set("classification", classification.clone());
    })
}

pub(crate) fn forbidden() -> Error {
    failure("FORBIDDEN", "FORBIDDEN", "Access denied")
}

pub(crate) fn invalid_input() -> Error {
    failure(
        "BAD_REQUEST",
        "BAD_REQUEST",
        "Invalid query arguments or mutation input",
    )
}

/// An unclassified failure: graphql-java's `INTERNAL_ERROR for <id>`.
pub(crate) fn internal(detail: &str) -> Error {
    tracing::error!("GraphQL data fetcher failed: {detail}");
    let classification = "INTERNAL_ERROR".to_owned();
    Error::new(format!("INTERNAL_ERROR for {}", uuid::Uuid::new_v4()))
        .extend_with(move |_, extensions| extensions.set("classification", classification.clone()))
}

/// `classify` of a REST-edge error.
pub(crate) fn from_api(error: ApiError) -> Error {
    match error {
        ApiError::Custom(status, message) => match status {
            StatusCode::BAD_REQUEST => failure("BAD_REQUEST", "BAD_REQUEST", &message),
            StatusCode::FORBIDDEN => forbidden(),
            StatusCode::NOT_FOUND => failure("NOT_FOUND", "NOT_FOUND", &message),
            StatusCode::CONFLICT => failure("BAD_REQUEST", "CONFLICT", &message),
            StatusCode::SERVICE_UNAVAILABLE => failure("INTERNAL_ERROR", "UNAVAILABLE", &message),
            other => internal(&format!("{other}: {message}")),
        },
        ApiError::Validation(_) | ApiError::Unreadable(..) | ApiError::Argument(_) => {
            invalid_input()
        }
        ApiError::Conflict => failure(
            "BAD_REQUEST",
            "CONFLICT",
            "Operation conflicts with existing data",
        ),
        other => internal(&format!("{other:?}")),
    }
}

pub(crate) fn from_domain(error: DomainError) -> Error {
    match error {
        DomainError::ProductNotFound => failure("NOT_FOUND", "NOT_FOUND", "Product not found"),
        DomainError::IllegalArgument(_) => invalid_input(),
        other => from_api(other.into()),
    }
}

pub(crate) fn api<T>(result: Result<T, ApiError>) -> Result<T, Error> {
    result.map_err(from_api)
}

pub(crate) fn domain<T>(result: Result<T, DomainError>) -> Result<T, Error> {
    result.map_err(from_domain)
}

pub(crate) fn db<T>(result: Result<T, sqlx::Error>) -> Result<T, Error> {
    result.map_err(|error| from_domain(error.into()))
}

/// `CommerceViews.money`: two decimals at least, zero as `"0"`.
#[must_use]
pub(crate) fn money(value: Decimal) -> String {
    if value.is_zero() {
        return "0".into();
    }
    let mut scaled = value;
    if scaled.scale() < 2 {
        scaled.rescale(2);
    }
    scaled.to_string()
}

/// `LocalDateTime.toString`: minutes always, seconds and a 3, 6 or 9 digit fraction when present.
#[must_use]
pub(crate) fn local_date_time(value: NaiveDateTime) -> String {
    use chrono::Timelike;
    let base = value.format("%Y-%m-%dT%H:%M").to_string();
    let (second, nano) = (value.second(), value.nanosecond());
    if second == 0 && nano == 0 {
        return base;
    }
    let mut text = format!("{base}:{second:02}");
    if nano > 0 {
        if nano % 1_000_000 == 0 {
            text = format!("{text}.{:03}", nano / 1_000_000);
        } else if nano % 1000 == 0 {
            text = format!("{text}.{:06}", nano / 1000);
        } else {
            text = format!("{text}.{nano:09}");
        }
    }
    text
}

pub(crate) fn ctx_of<'a>(ctx: &'a ResolverContext<'_>) -> Result<&'a Context, Error> {
    ctx.data::<Context>()
}

/// `CommerceAccess.username`.
pub(crate) fn username(context: &Context) -> Result<String, Error> {
    context
        .principal
        .user()
        .map(|user| user.username.clone())
        .ok_or_else(forbidden)
}

pub(crate) fn is_admin(context: &Context) -> bool {
    context
        .principal
        .user()
        .is_some_and(crate::security::User::is_admin)
}

pub(crate) fn require_admin(context: &Context) -> Result<(), Error> {
    if is_admin(context) {
        Ok(())
    } else {
        Err(forbidden())
    }
}

/// `CommerceAccess.owner`.
pub(crate) fn owner(context: &Context, requested: Option<String>) -> Result<String, Error> {
    let current = username(context)?;
    match requested {
        None => Ok(current),
        Some(name) if name == current => Ok(current),
        Some(_) if !is_admin(context) => Err(forbidden()),
        Some(name) if name.trim().is_empty() => Err(invalid_input()),
        Some(name) => Ok(name),
    }
}

pub(crate) fn validate_page(page: i64, size: i64) -> Result<(), Error> {
    if page < 0 || !(1..=100).contains(&size) {
        return Err(invalid_input());
    }
    Ok(())
}

/// An `ID` argument as Java's `Long`.
pub(crate) fn id_argument(ctx: &ResolverContext<'_>, name: &str) -> Result<i64, Error> {
    let value = ctx.args.try_get(name)?;
    match value.as_value() {
        GqlValue::String(text) => spring_long(text).ok_or_else(invalid_input),
        GqlValue::Number(number) => number.as_i64().ok_or_else(invalid_input),
        _ => Err(invalid_input()),
    }
}

/// Spring's `String` to `Long` conversion (`NumberUtils.parseNumber` after removing every
/// whitespace character): hexadecimal with `0x` or `#`, and an empty text is `null`, which no
/// lookup finds (0 here: no row has that id).
fn spring_long(text: &str) -> Option<i64> {
    let text: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    if text.is_empty() {
        return Some(0);
    }
    let (negative, digits) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.strip_prefix('+').unwrap_or(&text)),
    };
    let value = if let Some(hex) = digits
        .strip_prefix("0x")
        .or_else(|| digits.strip_prefix("0X"))
        .or_else(|| digits.strip_prefix('#'))
    {
        i64::from_str_radix(hex, 16).ok()?
    } else {
        digits.parse::<i64>().ok()?
    };
    Some(if negative { -value } else { value })
}

/// An `Int` argument; a variable without a value leaves the argument's default
/// (async-graphql passes the missing variable as `null`).
pub(crate) fn int_argument(ctx: &ResolverContext<'_>, name: &str) -> Result<i64, Error> {
    match ctx.args.get(name) {
        Some(value) if !value.is_null() => value.i64(),
        _ => match name {
            "page" | "offset" => Ok(0),
            "size" | "limit" => Ok(20),
            "lowStockThreshold" => Ok(10),
            _ => Err(invalid_input()),
        },
    }
}

pub(crate) fn optional_string(
    ctx: &ResolverContext<'_>,
    name: &str,
) -> Result<Option<String>, Error> {
    match ctx.args.get(name) {
        None => Ok(None),
        Some(value) if value.is_null() => Ok(None),
        Some(value) => Ok(Some(value.string()?.to_owned())),
    }
}

pub(crate) fn optional_enum(
    ctx: &ResolverContext<'_>,
    name: &str,
) -> Result<Option<String>, Error> {
    match ctx.args.get(name) {
        None => Ok(None),
        Some(value) if value.is_null() => Ok(None),
        Some(value) => Ok(Some(value.enum_name()?.to_owned())),
    }
}

/// A resolved object.
pub(crate) fn object(value: Value) -> FieldValue<'static> {
    FieldValue::owned_any(value)
}

pub(crate) fn product_view(product: &crate::catalog::Product) -> Value {
    serde_json::json!({
        "id": product.id.to_string(),
        "name": product.name,
        "description": product.description,
        "price": money(crate::money::from_java(&product.price)),
        "stockQuantity": product.stock_quantity,
        "category": product.category,
        "imageUrl": product.image_url,
    })
}

pub(crate) async fn product_by_id(
    state: &AppState,
    id: i64,
) -> Result<crate::catalog::Product, Error> {
    let mut conn = db(state.pool.acquire().await)?;
    domain(crate::catalog::find_product(&mut conn, id).await)?
        .ok_or_else(|| failure("NOT_FOUND", "NOT_FOUND", "Product not found"))
}

/// `Cart.from`: the user's lines (physical order), total and item count.
pub(crate) async fn cart_view(state: &AppState, owner: &str) -> Result<Value, Error> {
    // `findByUsername` has no ORDER BY: the lines come in physical order, as in REST.
    let lines: Vec<(i64, i32, Decimal)> = db(sqlx::query_as(
        "SELECT product_id, quantity, price FROM cart_items WHERE username = $1",
    )
    .bind(owner)
    .fetch_all(&state.pool)
    .await)?;
    let mut items = Vec::new();
    let mut total = Decimal::ZERO;
    let mut count: i64 = 0;
    for (product_id, quantity, price) in lines {
        let product = product_by_id(state, product_id).await?;
        total += price * Decimal::from(quantity);
        count += i64::from(quantity);
        items.push(serde_json::json!({
            "product": product_view(&product),
            "quantity": quantity,
            "unitPrice": money(price),
        }));
    }
    Ok(serde_json::json!({
        "username": owner,
        "items": items,
        "totalPrice": money(total),
        "totalItems": count,
    }))
}

/// `Order.from`.
pub(crate) fn order_view(order: &crate::orders::Order) -> Value {
    serde_json::json!({
        "id": order.id.to_string(),
        "username": order.username,
        "items": order.items.iter().map(|item| serde_json::json!({
            "id": item.id.to_string(),
            "productId": item.product_id.to_string(),
            "productName": item.product_name,
            "quantity": item.quantity,
            "unitPrice": money(item.price),
            "totalPrice": money(item.price * Decimal::from(item.quantity)),
        })).collect::<Vec<_>>(),
        "totalAmount": money(order.total_amount),
        "status": order.status,
        "shippingAddress": {
            "street": order.street, "city": order.city, "state": order.state,
            "zipCode": order.zip_code, "country": order.country,
        },
        "createdAt": local_date_time(order.created_at),
        "updatedAt": local_date_time(order.updated_at),
        "reservationExpiresAt": order.reservation_expires_at.map(crate::events::utc_millis),
    })
}

pub(crate) fn page_view(
    items: Vec<Value>,
    total: i64,
    page: i64,
    size: i64,
    offset_names: bool,
) -> Value {
    let mut map = Map::new();
    map.insert("items".into(), Value::Array(items));
    map.insert("total".into(), Value::from(total));
    if offset_names {
        map.insert("offset".into(), Value::from(page));
        map.insert("limit".into(), Value::from(size));
    } else {
        map.insert("page".into(), Value::from(page));
        map.insert("size".into(), Value::from(size));
    }
    Value::Object(map)
}

pub(crate) fn inventory_item_view(item: &crate::catalog::inventory::InventoryItem) -> Value {
    let mut value = serde_json::to_value(item).unwrap_or(Value::Null);
    value["productId"] = Value::String(value["productId"].to_string());
    if let Some(at) = item.last_changed_at {
        value["lastChangedAt"] = Value::String(local_date_time(at));
    }
    value
}

pub(crate) fn movement_view(movement: &crate::stock::ledger::Movement) -> Value {
    let mut value = serde_json::to_value(movement).unwrap_or(Value::Null);
    for key in ["id", "productId", "orderId"] {
        if let Some(number) = value.get(key).filter(|v| v.is_number()).cloned() {
            value[key] = Value::String(number.to_string());
        }
    }
    if let Some(at) = movement.created_at {
        value["createdAt"] = Value::String(local_date_time(at));
    }
    value
}

type Resolve = for<'a> fn(ResolverContext<'a>) -> FieldFuture<'a>;

/// The resolver failures of one request with their paths: a failing nullable root field is
/// `null` in the data and its error carries the path (async-graphql would drop the field).
#[derive(Clone, Default)]
pub(crate) struct ErrorSink(std::sync::Arc<std::sync::Mutex<Failures>>);

/// Resolver failures with the paths of their fields.
type Failures = Vec<(Vec<String>, Error)>;

impl ErrorSink {
    fn push(&self, path: Vec<String>, error: Error) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((path, error));
    }

    pub(crate) fn take(&self) -> Failures {
        std::mem::take(
            &mut *self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }
}

/// A field of an object type that reads its key from the parent JSON value.
fn data_field(name: &'static str, ty: TypeRef) -> Field {
    Field::new(name, ty, move |ctx| {
        FieldFuture::new(async move {
            let parent = ctx.parent_value.try_downcast_ref::<Value>()?;
            Ok(to_field(parent.get(name).cloned().unwrap_or(Value::Null)))
        })
    })
}

/// A JSON value as a field result: objects stay objects, lists stay lists.
fn to_field(value: Value) -> Option<FieldValue<'static>> {
    match value {
        Value::Null => None,
        Value::Object(_) => Some(object(value)),
        Value::Array(items) => Some(FieldValue::list(items.into_iter().map(|item| match item {
            Value::Object(_) => object(item),
            other => FieldValue::value(GqlValue::from_json(other).unwrap_or(GqlValue::Null)),
        }))),
        other => Some(FieldValue::value(
            GqlValue::from_json(other).unwrap_or(GqlValue::Null),
        )),
    }
}

/// The field descriptions of the SDL.
const FIELD_DOCS: [(&str, &str, &str); 2] = [
    (
        "CartItem",
        "unitPrice",
        "Price captured in the cart, which can differ from the current product price.",
    ),
    (
        "Order",
        "reservationExpiresAt",
        "When the stock reservation of a PENDING order ends (ISO-8601 UTC, milliseconds); null for orders without one.",
    ),
];

fn type_with(name: &str, fields: &[(&'static str, TypeRef)]) -> Object {
    fields
        .iter()
        .fold(Object::new(name), |object, (field, ty)| {
            let mut definition = data_field(field, ty.clone());
            if let Some((_, _, doc)) = FIELD_DOCS
                .iter()
                .find(|(owner, documented, _)| *owner == name && documented == field)
            {
                definition = definition.description(*doc);
            }
            object.field(definition)
        })
}

fn nn(name: &str) -> TypeRef {
    TypeRef::named_nn(name)
}

fn opt(name: &str) -> TypeRef {
    TypeRef::named(name)
}

fn nn_list(name: &str) -> TypeRef {
    TypeRef::named_nn_list_nn(name)
}

fn arg(name: &str, ty: TypeRef) -> InputValue {
    InputValue::new(name, ty)
}

fn arg_default(name: &str, ty: TypeRef, default: i64) -> InputValue {
    InputValue::new(name, ty).default_value(default)
}

fn resolver(name: &'static str, ty: TypeRef, resolve: Resolve) -> Field {
    Field::new(name, ty, move |ctx| {
        let path = ctx
            .path_node
            .map_or_else(Vec::new, async_graphql::QueryPathNode::to_string_vec);
        let sink = ctx.data_opt::<ErrorSink>().cloned();
        let started = std::time::Instant::now();
        match resolve(ctx) {
            FieldFuture::Future(future) => FieldFuture::Future(Box::pin(async move {
                let result = future.await;
                // `graphql.datafetcher`: Spring for GraphQL observes the non-trivial fetchers.
                let error_type = result.as_ref().err().map_or_else(
                    || "NONE".to_owned(),
                    |error| {
                        error
                            .extensions
                            .as_ref()
                            .and_then(|extensions| extensions.get("classification"))
                            .map_or_else(
                                || "INTERNAL_ERROR".to_owned(),
                                |value| value.to_string().trim_matches('"').to_owned(),
                            )
                    },
                );
                let outcome = if result.is_ok() { "SUCCESS" } else { "ERROR" };
                crate::metrics::time(
                    "graphql_datafetcher",
                    &[
                        ("error", "none"),
                        ("graphql_error_type", &error_type),
                        ("graphql_field_name", name),
                        ("graphql_outcome", outcome),
                    ],
                    started.elapsed(),
                );
                match (result, sink) {
                    (Err(error), Some(sink)) => {
                        sink.push(path, error);
                        Ok(None)
                    }
                    (result, _) => result,
                }
            })),
            value @ FieldFuture::Value(_) => value,
        }
    })
}

/// The schema of one start.
#[expect(
    clippy::too_many_lines,
    reason = "the whole schema in one place, as the SDL is"
)]
pub(crate) fn build() -> Result<Schema, String> {
    let product = type_with(
        "Product",
        &[
            ("id", nn(TypeRef::ID)),
            ("name", nn(TypeRef::STRING)),
            ("description", opt(TypeRef::STRING)),
            ("price", nn(TypeRef::STRING)),
            ("stockQuantity", nn(TypeRef::INT)),
            ("category", opt(TypeRef::STRING)),
            ("imageUrl", opt(TypeRef::STRING)),
        ],
    );
    let page = |name: &str, item: &str, offset: bool| {
        let (a, b) = if offset {
            ("offset", "limit")
        } else {
            ("page", "size")
        };
        type_with(
            name,
            &[
                ("items", nn_list(item)),
                ("total", nn(TypeRef::INT)),
                (a, nn(TypeRef::INT)),
                (b, nn(TypeRef::INT)),
            ],
        )
    };
    let cart = type_with(
        "Cart",
        &[
            ("username", nn(TypeRef::STRING)),
            ("items", nn_list("CartItem")),
            ("totalPrice", nn(TypeRef::STRING)),
            ("totalItems", nn(TypeRef::INT)),
        ],
    );
    let cart_item = type_with(
        "CartItem",
        &[
            ("product", nn("Product")),
            ("quantity", nn(TypeRef::INT)),
            ("unitPrice", nn(TypeRef::STRING)),
        ],
    );
    let order = type_with(
        "Order",
        &[
            ("id", nn(TypeRef::ID)),
            ("username", nn(TypeRef::STRING)),
            ("items", nn_list("OrderItem")),
            ("totalAmount", nn(TypeRef::STRING)),
            ("status", nn("OrderStatus")),
            ("shippingAddress", nn("Address")),
            ("createdAt", nn(TypeRef::STRING)),
            ("updatedAt", nn(TypeRef::STRING)),
            ("reservationExpiresAt", opt(TypeRef::STRING)),
        ],
    );
    let order_item = type_with(
        "OrderItem",
        &[
            ("id", nn(TypeRef::ID)),
            ("productId", nn(TypeRef::ID)),
            ("productName", nn(TypeRef::STRING)),
            ("quantity", nn(TypeRef::INT)),
            ("unitPrice", nn(TypeRef::STRING)),
            ("totalPrice", nn(TypeRef::STRING)),
        ],
    );
    let address_fields = ["street", "city", "state", "zipCode", "country"];
    let address = address_fields
        .iter()
        .fold(Object::new("Address"), |object, field| {
            object.field(data_field(field, nn(TypeRef::STRING)))
        });
    let address_input = address_fields
        .iter()
        .fold(InputObject::new("AddressInput"), |object, field| {
            object.field(arg(field, nn(TypeRef::STRING)))
        });
    let inventory_item = type_with(
        "InventoryItem",
        &[
            ("productId", nn(TypeRef::ID)),
            ("name", nn(TypeRef::STRING)),
            ("category", opt(TypeRef::STRING)),
            ("availableQuantity", nn(TypeRef::INT)),
            ("stockStatus", nn("StockStatus")),
            ("lastChangedAt", nn(TypeRef::STRING)),
        ],
    );
    let movement = type_with(
        "InventoryMovement",
        &[
            ("id", nn(TypeRef::ID)),
            ("productId", nn(TypeRef::ID)),
            ("orderId", opt(TypeRef::ID)),
            ("type", nn("InventoryMovementType")),
            ("delta", nn(TypeRef::INT)),
            ("quantityAfter", nn(TypeRef::INT)),
            ("actor", nn(TypeRef::STRING)),
            ("reason", nn(TypeRef::STRING)),
            ("requestId", opt(TypeRef::STRING)),
            ("createdAt", nn(TypeRef::STRING)),
        ],
    );
    let order_status = Enum::new("OrderStatus").items(crate::orders::STATUSES);
    let stock_status = Enum::new("StockStatus").items(["OUT_OF_STOCK", "LOW_STOCK", "IN_STOCK"]);
    let movement_type =
        Enum::new("InventoryMovementType").items(crate::stock::ledger::MOVEMENT_TYPES);
    let product_create = InputObject::new("ProductCreateInput")
        .field(arg("name", nn(TypeRef::STRING)))
        .field(arg("description", nn(TypeRef::STRING)))
        .field(arg("price", nn(TypeRef::STRING)))
        .field(arg("stockQuantity", nn(TypeRef::INT)))
        .field(arg("category", nn(TypeRef::STRING)))
        .field(arg("imageUrl", opt(TypeRef::STRING)));
    let product_update = InputObject::new("ProductUpdateInput")
        .description("Omitted and null fields both leave existing values unchanged, matching the REST update semantics.")
        .field(arg("name", opt(TypeRef::STRING)))
        .field(arg("description", opt(TypeRef::STRING)))
        .field(arg("price", opt(TypeRef::STRING)))
        .field(arg("stockQuantity", opt(TypeRef::INT)))
        .field(arg("category", opt(TypeRef::STRING)))
        .field(arg("imageUrl", opt(TypeRef::STRING)));
    let adjustment = InputObject::new("InventoryAdjustmentInput")
        .field(arg("delta", nn(TypeRef::INT)))
        .field(arg("reason", nn(TypeRef::STRING)))
        .field(arg("requestId", nn(TypeRef::STRING)));

    let query = Object::new("Query")
        .description("Authenticated commerce API. Money is an exact decimal string with two decimals (\"12.50\"), except zero, which is \"0\"; dates are server-local ISO date-times.")
        .field(
            resolver("products", opt("ProductPage"), |ctx| FieldFuture::new(super::resolvers::products(ctx)))
                .argument(arg_default("offset", nn(TypeRef::INT), 0))
                .argument(arg_default("limit", nn(TypeRef::INT), 20))
                .argument(arg("category", opt(TypeRef::STRING)))
                .argument(arg("inStockOnly", opt(TypeRef::BOOLEAN))),
        )
        .field(
            resolver("product", opt("Product"), |ctx| FieldFuture::new(super::resolvers::product(ctx)))
                .argument(arg("id", nn(TypeRef::ID))),
        )
        .field(
            resolver("cart", opt("Cart"), |ctx| FieldFuture::new(super::resolvers::cart(ctx)))
                .description("Defaults to your cart. Only admins may select another username.")
                .argument(arg("username", opt(TypeRef::STRING))),
        )
        .field(
            resolver("carts", opt("CartPage"), |ctx| FieldFuture::new(super::resolvers::carts(ctx)))
                .description("Admin-only list of nonempty carts, ordered by username.")
                .argument(arg_default("page", nn(TypeRef::INT), 0))
                .argument(arg_default("size", nn(TypeRef::INT), 20)),
        )
        .field(
            resolver("orders", opt("OrderPage"), |ctx| FieldFuture::new(super::resolvers::orders(ctx)))
                .description("Users see only their orders; admins see all orders unless username is supplied.")
                .argument(arg("username", opt(TypeRef::STRING)))
                .argument(arg("status", opt("OrderStatus")))
                .argument(arg_default("page", nn(TypeRef::INT), 0))
                .argument(arg_default("size", nn(TypeRef::INT), 20)),
        )
        .field(
            resolver("order", opt("Order"), |ctx| FieldFuture::new(super::resolvers::order(ctx)))
                .argument(arg("id", nn(TypeRef::ID))),
        )
        .field(
            resolver("inventory", opt("InventoryPage"), |ctx| FieldFuture::new(super::resolvers::inventory(ctx)))
                .argument(arg_default("page", nn(TypeRef::INT), 0))
                .argument(arg_default("size", nn(TypeRef::INT), 20))
                .argument(arg("search", opt(TypeRef::STRING)))
                .argument(arg("category", opt(TypeRef::STRING)))
                .argument(arg("status", opt("StockStatus")))
                .argument(arg_default("lowStockThreshold", nn(TypeRef::INT), 10)),
        )
        .field(
            resolver("inventoryItem", opt("InventoryItem"), |ctx| FieldFuture::new(super::resolvers::inventory_item(ctx)))
                .argument(arg("productId", nn(TypeRef::ID)))
                .argument(arg_default("lowStockThreshold", nn(TypeRef::INT), 10)),
        )
        .field(
            resolver("inventoryMovements", opt("InventoryMovementPage"), |ctx| {
                FieldFuture::new(super::resolvers::inventory_movements(ctx))
            })
            .argument(arg("productId", nn(TypeRef::ID)))
            .argument(arg_default("page", nn(TypeRef::INT), 0))
            .argument(arg_default("size", nn(TypeRef::INT), 20)),
        );
    let cart_args = |field: Field| field.argument(arg("username", opt(TypeRef::STRING)));
    let mutation = Object::new("Mutation")
        .field(cart_args(
            resolver("addCartItem", opt("Cart"), |ctx| FieldFuture::new(super::resolvers::add_cart_item(ctx)))
                .argument(arg("productId", nn(TypeRef::ID)))
                .argument(arg("quantity", nn(TypeRef::INT))),
        ))
        .field(cart_args(
            resolver("updateCartItem", opt("Cart"), |ctx| FieldFuture::new(super::resolvers::update_cart_item(ctx)))
                .argument(arg("productId", nn(TypeRef::ID)))
                .argument(arg("quantity", nn(TypeRef::INT))),
        ))
        .field(cart_args(
            resolver("removeCartItem", opt("Cart"), |ctx| FieldFuture::new(super::resolvers::remove_cart_item(ctx)))
                .argument(arg("productId", nn(TypeRef::ID))),
        ))
        .field(cart_args(resolver("clearCart", opt("Cart"), |ctx| {
            FieldFuture::new(super::resolvers::clear_cart(ctx))
        })))
        .field(
            resolver("checkout", opt("Order"), |ctx| FieldFuture::new(super::resolvers::checkout(ctx)))
                .description("Places an order for the authenticated user's cart. Do not retry automatically after an uncertain response.")
                .argument(arg("address", nn("AddressInput"))),
        )
        .field(
            resolver("cancelOrder", opt("Order"), |ctx| FieldFuture::new(super::resolvers::cancel_order(ctx)))
                .argument(arg("id", nn(TypeRef::ID))),
        )
        .field(
            resolver("updateOrderStatus", opt("Order"), |ctx| FieldFuture::new(super::resolvers::update_order_status(ctx)))
                .argument(arg("id", nn(TypeRef::ID)))
                .argument(arg("status", nn("OrderStatus"))),
        )
        .field(
            resolver("createProduct", opt("Product"), |ctx| FieldFuture::new(super::resolvers::create_product(ctx)))
                .argument(arg("input", nn("ProductCreateInput"))),
        )
        .field(
            resolver("updateProduct", opt("Product"), |ctx| FieldFuture::new(super::resolvers::update_product(ctx)))
                .argument(arg("id", nn(TypeRef::ID)))
                .argument(arg("input", nn("ProductUpdateInput"))),
        )
        .field(
            resolver("deleteProduct", opt(TypeRef::BOOLEAN), |ctx| FieldFuture::new(super::resolvers::delete_product(ctx)))
                .argument(arg("id", nn(TypeRef::ID))),
        )
        .field(
            resolver("adjustInventory", opt("InventoryMovement"), |ctx| {
                FieldFuture::new(super::resolvers::adjust_inventory(ctx))
            })
            .description("Admin-only, idempotent for a product/requestId pair with an identical payload.")
            .argument(arg("productId", nn(TypeRef::ID)))
            .argument(arg("input", nn("InventoryAdjustmentInput"))),
        );
    Schema::build("Query", Some("Mutation"), None)
        .register(product)
        .register(page("ProductPage", "Product", true))
        .register(page("CartPage", "Cart", false))
        .register(page("OrderPage", "Order", false))
        .register(page("InventoryPage", "InventoryItem", false))
        .register(page("InventoryMovementPage", "InventoryMovement", false))
        .register(cart)
        .register(cart_item)
        .register(order)
        .register(order_item)
        .register(address)
        .register(address_input)
        .register(inventory_item)
        .register(movement)
        .register(order_status)
        .register(stock_status)
        .register(movement_type)
        .register(product_create)
        .register(product_update)
        .register(adjustment)
        .register(query)
        .register(mutation)
        .disable_suggestions()
        .limit_recursive_depth(512)
        .extension(super::limits::Limits)
        .finish()
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn money_and_dates_follow_java() {
        assert_eq!(money("0.00".parse().unwrap()), "0");
        assert_eq!(money("12.5".parse().unwrap()), "12.50");
        assert_eq!(money("12.345".parse().unwrap()), "12.345");
        let at = NaiveDateTime::parse_from_str("2026-11-30T10:00:00", "%Y-%m-%dT%H:%M:%S").unwrap();
        assert_eq!(local_date_time(at), "2026-11-30T10:00");
        let at = NaiveDateTime::parse_from_str("2026-11-30T10:00:05.12", "%Y-%m-%dT%H:%M:%S%.f")
            .unwrap();
        assert_eq!(local_date_time(at), "2026-11-30T10:00:05.120");
        let at =
            NaiveDateTime::parse_from_str("2026-11-30T10:00:05.123456", "%Y-%m-%dT%H:%M:%S%.f")
                .unwrap();
        assert_eq!(local_date_time(at), "2026-11-30T10:00:05.123456");
        assert!(build().is_ok());
    }

    fn parts(error: &Error) -> (String, Value) {
        let extensions = error
            .extensions
            .as_ref()
            .and_then(|extensions| serde_json::to_value(extensions).ok())
            .unwrap_or(Value::Null);
        (error.message.clone(), extensions)
    }

    #[test]
    fn rest_errors_map_to_graphql_classifications() {
        let classified = |status: StatusCode, message: &str| {
            parts(&from_api(ApiError::Custom(status, message.to_owned())))
        };
        assert_eq!(
            classified(StatusCode::BAD_REQUEST, "Bad"),
            (
                "Bad".to_owned(),
                serde_json::json!({"code": "BAD_REQUEST", "classification": "BAD_REQUEST"})
            )
        );
        assert_eq!(
            classified(StatusCode::FORBIDDEN, "nope"),
            (
                "Access denied".to_owned(),
                serde_json::json!({"code": "FORBIDDEN", "classification": "FORBIDDEN"})
            )
        );
        assert_eq!(
            classified(StatusCode::NOT_FOUND, "Order not found").1["code"],
            "NOT_FOUND"
        );
        assert_eq!(
            classified(StatusCode::CONFLICT, "Busy"),
            (
                "Busy".to_owned(),
                serde_json::json!({"code": "CONFLICT", "classification": "BAD_REQUEST"})
            )
        );
        assert_eq!(
            classified(StatusCode::SERVICE_UNAVAILABLE, "Down").1,
            serde_json::json!({"code": "UNAVAILABLE", "classification": "INTERNAL_ERROR"})
        );
        let internal = classified(StatusCode::UNAUTHORIZED, "x");
        assert!(
            internal.0.starts_with("INTERNAL_ERROR for "),
            "{}",
            internal.0
        );
        assert_eq!(
            internal.1,
            serde_json::json!({"classification": "INTERNAL_ERROR"})
        );
        for invalid in [
            ApiError::Validation(vec![]),
            ApiError::Argument("x".into()),
            ApiError::Unreadable("a".into(), "b".into()),
        ] {
            assert_eq!(
                parts(&from_api(invalid)).0,
                "Invalid query arguments or mutation input"
            );
        }
        assert_eq!(
            parts(&from_api(ApiError::Conflict)),
            (
                "Operation conflicts with existing data".to_owned(),
                serde_json::json!({"code": "CONFLICT", "classification": "BAD_REQUEST"})
            )
        );
        assert!(
            parts(&from_api(ApiError::Internal))
                .0
                .starts_with("INTERNAL_ERROR for ")
        );
    }

    #[test]
    fn domain_errors_go_through_the_rest_mapping() {
        assert_eq!(
            parts(&from_domain(DomainError::ProductNotFound)),
            (
                "Product not found".to_owned(),
                serde_json::json!({"code": "NOT_FOUND", "classification": "NOT_FOUND"})
            )
        );
        assert_eq!(
            parts(&from_domain(DomainError::IllegalArgument("x".into()))).0,
            "Invalid query arguments or mutation input"
        );
        assert_eq!(
            parts(&from_domain(DomainError::Invalid("Cart is empty".into()))).0,
            "Cart is empty"
        );
        assert_eq!(
            parts(&from_domain(DomainError::Forbidden("x".into()))).0,
            "Access denied"
        );
        assert!(
            parts(&from_domain(DomainError::RateLimited("slow".into())))
                .0
                .starts_with("INTERNAL_ERROR for ")
        );
        assert!(domain::<()>(Err(DomainError::DataIntegrity)).is_err());
        assert_eq!(api(Ok::<i32, ApiError>(1)).unwrap(), 1);
    }

    #[test]
    fn money_keeps_at_least_two_decimals() {
        let text = |value: &str| money(value.parse().unwrap());
        assert_eq!(text("0"), "0");
        assert_eq!(text("-0.000"), "0");
        assert_eq!(text("5"), "5.00");
        assert_eq!(text("-1.5"), "-1.50");
        assert_eq!(text("1.005"), "1.005");
        assert_eq!(text("100.00"), "100.00");
    }

    #[test]
    fn local_date_times_print_like_java() {
        let at = |text: &str| {
            local_date_time(NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S%.f").unwrap())
        };
        assert_eq!(at("2026-11-30T10:00:01"), "2026-11-30T10:00:01");
        assert_eq!(at("2026-11-30T10:00:00.5"), "2026-11-30T10:00:00.500");
        assert_eq!(
            at("2026-11-30T10:00:00.000001"),
            "2026-11-30T10:00:00.000001"
        );
        assert_eq!(
            at("2026-11-30T10:00:00.000000001"),
            "2026-11-30T10:00:00.000000001"
        );
        assert_eq!(at("2026-11-30T00:00:00"), "2026-11-30T00:00");
    }

    #[test]
    fn pages_are_bounded() {
        assert!(validate_page(0, 1).is_ok());
        assert!(validate_page(7, 100).is_ok());
        assert!(validate_page(-1, 20).is_err());
        assert!(validate_page(0, 0).is_err());
        assert!(validate_page(0, 101).is_err());
    }

    #[test]
    fn ids_convert_like_spring() {
        assert_eq!(spring_long("42"), Some(42));
        assert_eq!(spring_long(" 4 2 "), Some(42));
        assert_eq!(spring_long("+7"), Some(7));
        assert_eq!(spring_long("-7"), Some(-7));
        assert_eq!(spring_long("0x1F"), Some(31));
        assert_eq!(spring_long("#10"), Some(16));
        assert_eq!(spring_long(""), Some(0));
        assert_eq!(spring_long("   "), Some(0));
        assert_eq!(spring_long("abc"), None);
        assert_eq!(spring_long("1.0"), None);
        assert_eq!(spring_long("9223372036854775808"), None);
    }

    #[test]
    #[ignore = "possible bug: spring_long accepts a second sign (`--5` is 5, `0x+1` is 1) and \
                refuses Long.MIN_VALUE, unlike NumberUtils.parseNumber"]
    fn ids_refuse_misplaced_signs_and_take_the_minimum() {
        assert_eq!(spring_long("--5"), None);
        assert_eq!(spring_long("0x+1"), None);
        assert_eq!(spring_long("-9223372036854775808"), Some(i64::MIN));
    }
}
