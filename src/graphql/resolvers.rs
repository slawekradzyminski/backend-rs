//! The query and mutation resolvers (`CommerceQueryService`, `CommerceOrderQueryService`,
//! `CommerceMutationService`): access checks as `CommerceAccess` and `@PreAuthorize`, input
//! validation as `validated(...)`, and the services the REST endpoints use.

use async_graphql::dynamic::{FieldValue, ResolverContext};
use async_graphql::{Error, Value as GqlValue};
use serde_json::Value;

use crate::decimal::JavaDecimal;

use super::schema::{
    api, cart_view, ctx_of, db, domain, id_argument, int_argument, invalid_input,
    inventory_item_view, is_admin, movement_view, object, optional_enum, optional_string,
    order_view, owner, page_view, product_by_id, product_view, require_admin, username,
    validate_page,
};

type Resolved<'a> = Result<Option<FieldValue<'a>>, Error>;

#[expect(
    clippy::unnecessary_wraps,
    reason = "Every resolver returns `Resolved`"
)]
fn some(value: Value) -> Resolved<'static> {
    Ok(Some(object(value)))
}

/// A Java `int` argument (`Int` is 32-bit).
fn int32(ctx: &ResolverContext<'_>, name: &str) -> Result<i32, Error> {
    i32::try_from(int_argument(ctx, name)?).map_err(|_| invalid_input())
}

/// `products(offset, limit, category, inStockOnly)`: `ProductSpecifications.catalog`, by id.
pub(crate) async fn products(ctx: ResolverContext<'_>) -> Resolved<'_> {
    let context = ctx_of(&ctx)?;
    username(context)?;
    let offset = int_argument(&ctx, "offset")?;
    let limit = int_argument(&ctx, "limit")?;
    validate_page(offset, limit)?;
    let category = optional_string(&ctx, "category")?
        .filter(|category| !java_blank(category))
        .map(|category| category.to_lowercase());
    let in_stock = match ctx.args.get("inStockOnly") {
        Some(value) if !value.is_null() => value.boolean()?,
        _ => false,
    };
    // Fixed SQL; the category, limit and offset are bound.
    let filter = format!(
        "WHERE ($1::text IS NULL OR lower(category) = $1){}",
        if in_stock {
            " AND stock_quantity > 0"
        } else {
            ""
        }
    );
    let pool = &context.state.pool;
    let count_sql = format!("SELECT count(*) FROM products {filter}");
    let total: i64 = db(sqlx::query_scalar(sqlx::AssertSqlSafe(count_sql.as_str()))
        .bind(&category)
        .fetch_one(pool)
        .await)?;
    let sql = format!(
        "SELECT {} FROM products {filter} ORDER BY id ASC LIMIT $2 OFFSET $3",
        crate::catalog::PRODUCT_COLUMNS
    );
    let rows = db(sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
        .bind(&category)
        .bind(limit)
        .bind(offset)
        .fetch_all(pool)
        .await)?;
    let items = db(rows
        .iter()
        .map(|row| crate::catalog::Product::from_row(row).map(|product| product_view(&product)))
        .collect::<Result<Vec<_>, _>>())?;
    some(page_view(items, total, offset, limit, true))
}

/// `String.isBlank`.
fn java_blank(text: &str) -> bool {
    text.chars().all(char::is_whitespace)
}

pub(crate) async fn product(ctx: ResolverContext<'_>) -> Resolved<'_> {
    let context = ctx_of(&ctx)?;
    username(context)?;
    let id = id_argument(&ctx, "id")?;
    some(product_view(&product_by_id(&context.state, id).await?))
}

pub(crate) async fn cart(ctx: ResolverContext<'_>) -> Resolved<'_> {
    let context = ctx_of(&ctx)?;
    let owner = owner(context, optional_string(&ctx, "username")?)?;
    some(cart_view(&context.state, &owner).await?)
}

/// `carts(page, size)`: admin only; the owners of nonempty carts by username.
pub(crate) async fn carts(ctx: ResolverContext<'_>) -> Resolved<'_> {
    let context = ctx_of(&ctx)?;
    require_admin(context)?;
    let page = int_argument(&ctx, "page")?;
    let size = int_argument(&ctx, "size")?;
    validate_page(page, size)?;
    let pool = &context.state.pool;
    let owners: Vec<String> = db(sqlx::query_scalar(
        "SELECT DISTINCT username FROM cart_items ORDER BY username LIMIT $1 OFFSET $2",
    )
    .bind(size)
    .bind(page * size)
    .fetch_all(pool)
    .await)?;
    let total: i64 = db(
        sqlx::query_scalar("SELECT count(DISTINCT username) FROM cart_items")
            .fetch_one(pool)
            .await,
    )?;
    let mut items = Vec::with_capacity(owners.len());
    for owner in owners {
        items.push(cart_view(&context.state, &owner).await?);
    }
    some(page_view(items, total, page, size, false))
}

/// `orders(username, status, page, size)`: by id; admins see every order unless a username
/// is given.
pub(crate) async fn orders(ctx: ResolverContext<'_>) -> Resolved<'_> {
    let context = ctx_of(&ctx)?;
    username(context)?;
    let page = int_argument(&ctx, "page")?;
    let size = int_argument(&ctx, "size")?;
    validate_page(page, size)?;
    let requested = optional_string(&ctx, "username")?;
    let owner = if is_admin(context) && requested.is_none() {
        None
    } else {
        Some(owner(context, requested)?)
    };
    let status = optional_enum(&ctx, "status")?;
    let pool = &context.state.pool;
    let filter = "WHERE ($1::text IS NULL OR username = $1) AND ($2::text IS NULL OR status = $2)";
    let count_sql = format!("SELECT count(*) FROM orders {filter}");
    let total: i64 = db(sqlx::query_scalar(sqlx::AssertSqlSafe(count_sql.as_str()))
        .bind(&owner)
        .bind(&status)
        .fetch_one(pool)
        .await)?;
    let ids_sql = format!("SELECT id FROM orders {filter} ORDER BY id ASC LIMIT $3 OFFSET $4");
    let ids: Vec<i64> = db(sqlx::query_scalar(sqlx::AssertSqlSafe(ids_sql.as_str()))
        .bind(&owner)
        .bind(&status)
        .bind(size)
        .bind(page * size)
        .fetch_all(pool)
        .await)?;
    let mut conn = db(pool.acquire().await)?;
    let orders = domain(crate::orders::find_all(&mut conn, &ids).await)?;
    let items = orders.iter().map(order_view).collect();
    some(page_view(items, total, page, size, false))
}

/// `order(id)`: admins read any order by id, customers their own through the fetch join.
pub(crate) async fn order(ctx: ResolverContext<'_>) -> Resolved<'_> {
    let context = ctx_of(&ctx)?;
    let user = username(context)?;
    let id = id_argument(&ctx, "id")?;
    let admin = is_admin(context);
    let how = if admin {
        crate::orders::Items::Lazy
    } else {
        crate::orders::Items::FetchJoin
    };
    let mut conn = db(context.state.pool.acquire().await)?;
    let found = domain(crate::orders::find_with(&mut conn, id, false, how).await)?
        .filter(|order| admin || order.username == user);
    match found {
        Some(order) => some(order_view(&order)),
        None => domain(Err(crate::orders::not_found())),
    }
}

pub(crate) async fn inventory(ctx: ResolverContext<'_>) -> Resolved<'_> {
    let context = ctx_of(&ctx)?;
    require_admin(context)?;
    let page = int_argument(&ctx, "page")?;
    let size = int_argument(&ctx, "size")?;
    validate_page(page, size)?;
    let threshold = int32(&ctx, "lowStockThreshold")?;
    let search = optional_string(&ctx, "search")?;
    let category = optional_string(&ctx, "category")?;
    let status = optional_enum(&ctx, "status")?;
    let (rows, total) = domain(
        crate::catalog::inventory::list_items(
            &context.state,
            int32(&ctx, "page")?,
            int32(&ctx, "size")?,
            search.as_deref(),
            category.as_deref(),
            status.as_deref(),
            threshold,
        )
        .await,
    )?;
    let items = rows.iter().map(inventory_item_view).collect();
    some(page_view(items, total, page, size, false))
}

pub(crate) async fn inventory_item(ctx: ResolverContext<'_>) -> Resolved<'_> {
    let context = ctx_of(&ctx)?;
    require_admin(context)?;
    let id = id_argument(&ctx, "productId")?;
    let threshold = int32(&ctx, "lowStockThreshold")?;
    let item = domain(crate::catalog::inventory::get_item(&context.state, id, threshold).await)?;
    some(inventory_item_view(&item))
}

pub(crate) async fn inventory_movements(ctx: ResolverContext<'_>) -> Resolved<'_> {
    let context = ctx_of(&ctx)?;
    require_admin(context)?;
    let id = id_argument(&ctx, "productId")?;
    let page = int_argument(&ctx, "page")?;
    let size = int_argument(&ctx, "size")?;
    validate_page(page, size)?;
    let found = crate::catalog::inventory::movement_page(
        &context.state,
        id,
        int32(&ctx, "page")?,
        int32(&ctx, "size")?,
    )
    .await;
    let (rows, total) = match found {
        Ok(found) => found,
        Err(crate::catalog::inventory::MovementError::Domain(error)) => {
            return domain(Err(error));
        }
        // A `CustomException` with a null message and an unmapped status.
        Err(crate::catalog::inventory::MovementError::RejectedWithoutMessage) => {
            return Err(super::schema::internal("ledger refused without a message"));
        }
    };
    let items = rows.iter().map(movement_view).collect();
    some(page_view(items, total, page, size, false))
}

fn cart_owner(ctx: &ResolverContext<'_>) -> Result<String, Error> {
    owner(ctx_of(ctx)?, optional_string(ctx, "username")?)
}

pub(crate) async fn add_cart_item(ctx: ResolverContext<'_>) -> Resolved<'_> {
    let context = ctx_of(&ctx)?;
    let owner = cart_owner(&ctx)?;
    let product_id = id_argument(&ctx, "productId")?;
    let quantity = int32(&ctx, "quantity")?;
    if quantity < 1 {
        return Err(invalid_input());
    }
    api(crate::cart::add_item(&context.state, &owner, product_id, quantity).await)?;
    some(cart_view(&context.state, &owner).await?)
}

pub(crate) async fn update_cart_item(ctx: ResolverContext<'_>) -> Resolved<'_> {
    let context = ctx_of(&ctx)?;
    let owner = cart_owner(&ctx)?;
    let product_id = id_argument(&ctx, "productId")?;
    let quantity = int32(&ctx, "quantity")?;
    if quantity < 0 {
        return Err(invalid_input());
    }
    api(crate::cart::update_item(&context.state, &owner, product_id, quantity).await)?;
    some(cart_view(&context.state, &owner).await?)
}

pub(crate) async fn remove_cart_item(ctx: ResolverContext<'_>) -> Resolved<'_> {
    let context = ctx_of(&ctx)?;
    let owner = cart_owner(&ctx)?;
    let product_id = id_argument(&ctx, "productId")?;
    api(crate::cart::remove_line(&context.state, &owner, product_id).await)?;
    some(cart_view(&context.state, &owner).await?)
}

pub(crate) async fn clear_cart(ctx: ResolverContext<'_>) -> Resolved<'_> {
    let context = ctx_of(&ctx)?;
    let owner = cart_owner(&ctx)?;
    api(crate::cart::clear_cart(&context.state, &owner).await)?;
    some(cart_view(&context.state, &owner).await?)
}

/// A field of an input object argument (`None` when absent or null).
fn input_field(
    ctx: &ResolverContext<'_>,
    input: &str,
    field: &str,
) -> Result<Option<GqlValue>, Error> {
    let object = ctx.args.try_get(input)?.object()?;
    Ok(object
        .get(field)
        .filter(|value| !value.is_null())
        .map(|value| value.as_value().clone()))
}

fn input_string(
    ctx: &ResolverContext<'_>,
    input: &str,
    field: &str,
) -> Result<Option<String>, Error> {
    match input_field(ctx, input, field)? {
        None => Ok(None),
        Some(GqlValue::String(text)) => Ok(Some(text)),
        Some(_) => Err(invalid_input()),
    }
}

fn input_int(ctx: &ResolverContext<'_>, input: &str, field: &str) -> Result<Option<i32>, Error> {
    match input_field(ctx, input, field)? {
        None => Ok(None),
        Some(GqlValue::Number(number)) => number
            .as_i64()
            .and_then(|value| i32::try_from(value).ok())
            .map(Some)
            .ok_or_else(invalid_input),
        Some(_) => Err(invalid_input()),
    }
}

/// Spring's string conversions remove every whitespace character first.
fn without_whitespace(text: &str) -> String {
    text.chars().filter(|c| !c.is_whitespace()).collect()
}

pub(crate) async fn checkout(ctx: ResolverContext<'_>) -> Resolved<'_> {
    let context = ctx_of(&ctx)?;
    let user = username(context)?;
    let address = crate::orders::checkout::Address {
        street: input_string(&ctx, "address", "street")?,
        city: input_string(&ctx, "address", "city")?,
        state: input_string(&ctx, "address", "state")?,
        zip_code: input_string(&ctx, "address", "zipCode")?,
        country: input_string(&ctx, "address", "country")?,
    };
    if crate::orders::checkout::validate_address(&address).is_err() {
        return Err(invalid_input());
    }
    let (order, _) =
        domain(crate::orders::checkout::create_order(&context.state, &user, &address, None).await)?;
    some(order_view(&order))
}

pub(crate) async fn cancel_order(ctx: ResolverContext<'_>) -> Resolved<'_> {
    let context = ctx_of(&ctx)?;
    let user = username(context)?;
    let id = id_argument(&ctx, "id")?;
    let order = domain(
        crate::orders::lifecycle::cancel_by(&context.state, id, &user, is_admin(context)).await,
    )?;
    some(order_view(&order))
}

pub(crate) async fn update_order_status(ctx: ResolverContext<'_>) -> Resolved<'_> {
    let context = ctx_of(&ctx)?;
    require_admin(context)?;
    let id = id_argument(&ctx, "id")?;
    let status = ctx.args.try_get("status")?.enum_name()?.to_owned();
    let order = domain(crate::orders::lifecycle::set_status(&context.state, id, &status).await)?;
    some(order_view(&order))
}

/// The product input as `ProductCreateDto` / `ProductUpdateDto` binds it (an unparseable
/// price is a binding failure).
fn product_fields(ctx: &ResolverContext<'_>) -> Result<crate::catalog::ProductFields, Error> {
    let price = input_string(ctx, "input", "price")?
        .map(|text| JavaDecimal::parse(&without_whitespace(&text)).ok_or_else(invalid_input))
        .transpose()?;
    Ok(crate::catalog::ProductFields {
        name: input_string(ctx, "input", "name")?,
        description: input_string(ctx, "input", "description")?,
        price,
        stock_quantity: input_int(ctx, "input", "stockQuantity")?,
        category: input_string(ctx, "input", "category")?,
        image_url: input_string(ctx, "input", "imageUrl")?,
    })
}

pub(crate) async fn create_product(ctx: ResolverContext<'_>) -> Resolved<'_> {
    let context = ctx_of(&ctx)?;
    require_admin(context)?;
    let fields = product_fields(&ctx)?;
    if fields.create_violations().finish().is_err() {
        return Err(invalid_input());
    }
    let created = domain(
        crate::catalog::create(
            &context.state,
            crate::catalog::NewProduct::from_valid(fields),
            "admin",
        )
        .await,
    )?;
    some(product_view(&created))
}

pub(crate) async fn update_product(ctx: ResolverContext<'_>) -> Resolved<'_> {
    let context = ctx_of(&ctx)?;
    require_admin(context)?;
    let id = id_argument(&ctx, "id")?;
    let fields = product_fields(&ctx)?;
    if fields.validate_update().is_err() {
        return Err(invalid_input());
    }
    let updated = domain(crate::catalog::update(&context.state, id, fields, None).await)?;
    some(product_view(&updated))
}

pub(crate) async fn delete_product(ctx: ResolverContext<'_>) -> Resolved<'_> {
    let context = ctx_of(&ctx)?;
    require_admin(context)?;
    let id = id_argument(&ctx, "id")?;
    let deleted =
        domain(crate::catalog::delete(&context.state.pool, &context.state.stock, id).await)?;
    Ok(Some(FieldValue::value(GqlValue::Boolean(deleted))))
}

/// `UUID.fromString` after Spring removes the whitespace: five dash-separated hex groups.
fn java_uuid(text: &str) -> Option<uuid::Uuid> {
    let text = without_whitespace(text);
    let parts: Vec<&str> = text.split('-').collect();
    if text.len() > 36 || parts.len() != 5 {
        return None;
    }
    let mut values = [0u64; 5];
    for (value, part) in values.iter_mut().zip(&parts) {
        if part.is_empty() || part.len() > 16 {
            return None;
        }
        *value = u64::from_str_radix(part, 16).ok()?;
    }
    let most =
        ((values[0] & 0xffff_ffff) << 32) | ((values[1] & 0xffff) << 16) | (values[2] & 0xffff);
    let least = ((values[3] & 0xffff) << 48) | (values[4] & 0xffff_ffff_ffff);
    Some(uuid::Uuid::from_u64_pair(most, least))
}

pub(crate) async fn adjust_inventory(ctx: ResolverContext<'_>) -> Resolved<'_> {
    let context = ctx_of(&ctx)?;
    require_admin(context)?;
    let id = id_argument(&ctx, "productId")?;
    let delta = input_int(&ctx, "input", "delta")?;
    let reason = input_string(&ctx, "input", "reason")?;
    let request_id = match input_string(&ctx, "input", "requestId")? {
        Some(text) => Some(java_uuid(&text).ok_or_else(invalid_input)?),
        None => None,
    };
    // `@NotNull delta`, `@AssertTrue isDeltaNonZero`, `@NotBlank @Size(max = 500) reason`,
    // `@NotNull requestId`.
    let reason_valid = reason
        .as_deref()
        .is_some_and(|reason| !java_blank(reason) && reason.encode_utf16().count() <= 500);
    if delta.is_none_or(|delta| delta == 0) || !reason_valid || request_id.is_none() {
        return Err(invalid_input());
    }
    let actor = username(context)?;
    let movement = domain(
        crate::catalog::adjust_stock(&context.state, id, delta, reason, request_id, &actor).await,
    )?;
    some(movement_view(&movement))
}

#[cfg(test)]
mod tests {
    use super::java_uuid;

    #[test]
    fn uuids_parse_like_java() {
        assert_eq!(
            java_uuid("123e4567-e89b-12d3-a456-426614174000").map(|u| u.to_string()),
            Some("123e4567-e89b-12d3-a456-426614174000".into())
        );
        assert_eq!(
            java_uuid("1-2-3-4-5").map(|u| u.to_string()),
            Some("00000001-0002-0003-0004-000000000005".into())
        );
        assert!(java_uuid("123e4567e89b12d3a456426614174000").is_none());
        assert!(java_uuid("{123e4567-e89b-12d3-a456-426614174000}").is_none());
    }

    #[test]
    fn uuids_take_whitespace_and_short_groups_but_not_long_ones() {
        assert_eq!(
            java_uuid(" 123e4567-e89b-12d3-a456-426614174000\n").map(|u| u.to_string()),
            Some("123e4567-e89b-12d3-a456-426614174000".into())
        );
        assert!(java_uuid("1-2-3-4").is_none());
        assert!(java_uuid("1-2-3-4-5-6").is_none());
        assert!(java_uuid("1--3-4-5").is_none());
        assert!(java_uuid("g-2-3-4-5").is_none());
        assert!(java_uuid(&format!("{}-2-3-4-5", "1".repeat(32))).is_none());
        assert!(java_uuid("").is_none());
    }

    #[test]
    fn blanks_and_whitespace_follow_their_java_helpers() {
        assert!(super::java_blank(""));
        assert!(super::java_blank(" \t\n"));
        assert!(!super::java_blank(" x "));
        assert_eq!(super::without_whitespace(" a b\tc\n"), "abc");
    }
}
