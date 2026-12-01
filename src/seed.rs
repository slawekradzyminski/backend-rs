//! Start-up data, after Flyway, in the Java runner order:
//!
//! 1. `TrafficHistoryMasker`: masks stored traffic with the current rules once and brings
//!    `traffic_masking_state` to that rules version.
//! 2. `BootstrapAdmin` (`app.bootstrap-admin.enabled`): creates the configured administrator, or
//!    keeps an existing one with the same username, email and `ROLE_ADMIN`; any other account
//!    with that username or email stops the start.
//! 3. `BootstrapProducts` (`app.bootstrap-products.enabled`): the catalog into an empty
//!    `products` table, each with a pending `INITIAL_STOCK` stock command.
//! 4. `SetupData` (`app.seed-demo-data.enabled`), one transaction, idempotent per start: the five
//!    demo users (existing usernames kept, taken usernames or emails skipped), legacy image URLs
//!    normalised, the eight demo products into an empty catalog, demo orders and a cart into an
//!    empty order table, and the four demo coupons where their code is absent.
//!
//! The rows match what the Java image inserts, column for column.

use std::collections::HashMap;

use chrono::{Duration, NaiveDateTime, Utc};
use rust_decimal::Decimal;
use serde::Deserialize;
use sqlx::{PgConnection, PgPool, Row};

use crate::config::Config;
use crate::security::Role;
use crate::users::password;
use crate::users::store::{self, NewUser};

/// `bootstrap/products.json`, packaged like the Java classpath resource.
pub(crate) const PRODUCTS_JSON: &str = include_str!("../resources/products.json");

/// `SetupProducts.SEED_ACTOR`.
const SEED_ACTOR: &str = "system";

/// `ProductSeedDefinition`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProductSeed {
    pub name: String,
    pub description: String,
    pub price: Decimal,
    pub stock_quantity: i32,
    pub category: String,
    pub image_url: Option<String>,
}

/// `LocalDateTime.now()` (UTC in every image), at PostgreSQL's microsecond precision.
fn local_now() -> NaiveDateTime {
    let now = Utc::now().naive_utc();
    now - Duration::nanoseconds(i64::from(chrono::Timelike::nanosecond(&now) % 1000))
}

/// `ProductCatalogLoader.loadCatalog`.
pub(crate) fn load_catalog(location: &str) -> Result<Vec<ProductSeed>, String> {
    let text = if location == "classpath:bootstrap/products.json" {
        PRODUCTS_JSON.to_owned()
    } else {
        let path = location.strip_prefix("file:").unwrap_or(location);
        std::fs::read_to_string(path)
            .map_err(|error| format!("Failed to load bootstrap product catalog: {error}"))?
    };
    serde_json::from_str(&text)
        .map_err(|error| format!("Failed to load bootstrap product catalog: {error}"))
}

/// Runs the start-up data steps; an error stops the start.
pub async fn run(config: &Config, pool: &PgPool) -> Result<(), String> {
    let fail = |error: sqlx::Error| error.to_string();
    crate::traffic::mask_history(pool, &crate::traffic::sanitizer_for(&config.traffic))
        .await
        .map_err(fail)?;
    bootstrap_admin(config, pool).await?;
    bootstrap_products(config, pool).await?;
    if config.seed_demo_data {
        let mut tx = pool.begin().await.map_err(fail)?;
        setup_data(config, &mut tx).await?;
        tx.commit().await.map_err(fail)?;
    }
    Ok(())
}

async fn bootstrap_admin(config: &Config, pool: &PgPool) -> Result<(), String> {
    let admin = &config.bootstrap_admin;
    if !admin.enabled {
        return Ok(());
    }
    let required = |value: &str, name: &str| {
        if crate::validation::java_is_blank(value) {
            Err(format!(
                "app.bootstrap-admin.{name} must be configured when bootstrap admin is enabled"
            ))
        } else {
            Ok(())
        }
    };
    required(&admin.username, "username")?;
    required(&admin.email, "email")?;
    required(&admin.password, "password")?;
    if admin.password.encode_utf16().count() < 16 {
        return Err("app.bootstrap-admin.password must be at least 16 characters long".into());
    }
    let fail = |error: sqlx::Error| error.to_string();
    let mut conn = pool.acquire().await.map_err(fail)?;
    // findByUsernameOrEmail: the first match of either.
    let existing = sqlx::query(
        "SELECT id, username, email FROM app_user WHERE username = $1 OR email = $2 LIMIT 1",
    )
    .bind(&admin.username)
    .bind(&admin.email)
    .fetch_optional(&mut *conn)
    .await
    .map_err(fail)?;
    if let Some(row) = existing {
        let id: i32 = row.get("id");
        let username: String = row.get("username");
        let email: String = row.get("email");
        let roles = store::roles_of(&mut conn, id).await.map_err(fail)?;
        if username == admin.username && email == admin.email && roles.contains(&Role::Admin) {
            tracing::info!(
                "Bootstrap admin '{}' already exists, skipping creation",
                admin.username
            );
            return Ok(());
        }
        return Err(
            "Bootstrap admin configuration conflicts with an existing non-admin user".into(),
        );
    }
    let hash = password::hash(admin.password.expose().to_owned()).await?;
    let mut tx = pool.begin().await.map_err(fail)?;
    store::insert(
        &mut tx,
        &NewUser {
            username: &admin.username,
            email: &admin.email,
            password_hash: &hash,
            first_name: Some(&admin.first_name),
            last_name: Some(&admin.last_name),
            chat_system_prompt: None,
            tool_system_prompt: None,
            roles: &[Role::Admin],
        },
    )
    .await
    .map_err(fail)?;
    tx.commit().await.map_err(fail)?;
    tracing::info!("Created bootstrap admin '{}'", admin.username);
    Ok(())
}

/// Inserts a product as Hibernate does (creation and update timestamps taken one after the
/// other) and its pending `INITIAL_STOCK` command; returns the id.
async fn insert_product(
    conn: &mut PgConnection,
    product: &ProductSeed,
    image_url: &str,
) -> Result<i64, sqlx::Error> {
    let created = local_now();
    let updated = local_now();
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO products (category, created_at, description, image_url, name, price, \
         stock_quantity, updated_at, version, stock_ledger_version) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, 0, 0) RETURNING id",
    )
    .bind(&product.category)
    .bind(created)
    .bind(&product.description)
    .bind(image_url)
    .bind(&product.name)
    .bind(product.price)
    .bind(product.stock_quantity)
    .bind(updated)
    .fetch_one(&mut *conn)
    .await?;
    let now = crate::users::tokens::now();
    sqlx::query(
        "INSERT INTO stock_command_outbox (command, product_id, initial_quantity, actor, request_id, \
         status, attempts, next_attempt_at, last_error, correlation_request_id, traceparent, \
         created_at, processed_at) \
         VALUES ('INITIAL_STOCK', $1, $2, $3, $4, 'PENDING', 0, $5, NULL, NULL, NULL, $5, NULL)",
    )
    .bind(id)
    .bind(product.stock_quantity)
    .bind(SEED_ACTOR)
    .bind(uuid::Uuid::new_v4())
    .bind(now)
    .execute(&mut *conn)
    .await?;
    Ok(id)
}

async fn bootstrap_products(config: &Config, pool: &PgPool) -> Result<(), String> {
    if !config.bootstrap_products.enabled {
        return Ok(());
    }
    let fail = |error: sqlx::Error| error.to_string();
    let mut tx = pool.begin().await.map_err(fail)?;
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM products")
        .fetch_one(&mut *tx)
        .await
        .map_err(fail)?;
    if count > 0 {
        tracing::info!("Product catalog already contains data, skipping bootstrap");
        return Ok(());
    }
    let products = load_catalog(&config.bootstrap_products.catalog)?;
    if products.is_empty() {
        return Err("Bootstrap product catalog is empty".into());
    }
    for product in &products {
        // ProductEntity turns a missing image into "".
        let image = product.image_url.clone().unwrap_or_default();
        insert_product(&mut tx, product, &image)
            .await
            .map_err(fail)?;
    }
    tx.commit().await.map_err(fail)?;
    tracing::info!(
        "Bootstrapped {} products into an empty catalog",
        products.len()
    );
    Ok(())
}

/// One demo account of `SetupUsers`.
struct DemoUser {
    username: &'static str,
    password: &'static str,
    email: &'static str,
    first_name: &'static str,
    last_name: &'static str,
    role: Role,
}

const DEMO_USERS: [DemoUser; 5] = [
    DemoUser {
        username: "admin",
        password: "LocalDemoAdmin123!",
        email: "awesome@testing.com",
        first_name: "Slawomir",
        last_name: "Radzyminski",
        role: Role::Admin,
    },
    DemoUser {
        username: "client",
        password: "client",
        email: "alice.smith@yahoo.com",
        first_name: "Alice",
        last_name: "Smith",
        role: Role::Client,
    },
    DemoUser {
        username: "client2",
        password: "client2",
        email: "bob.johnson@google.com",
        first_name: "Bob",
        last_name: "Johnson",
        role: Role::Client,
    },
    DemoUser {
        username: "client3",
        password: "client3",
        email: "charlie.brown@example.com",
        first_name: "Charlie",
        last_name: "Brown",
        role: Role::Client,
    },
    DemoUser {
        username: "warehouse",
        password: "warehouse",
        email: "warehouse@awesome-testing.test",
        first_name: "Wanda",
        last_name: "Picker",
        role: Role::Warehouse,
    },
];

/// A demo user's username (`None` when skipped).
async fn seed_user(conn: &mut PgConnection, demo: &DemoUser) -> Result<Option<String>, String> {
    let fail = |error: sqlx::Error| error.to_string();
    if store::find_by_username(conn, demo.username)
        .await
        .map_err(fail)?
        .is_some()
    {
        return Ok(Some(demo.username.to_owned()));
    }
    if store::username_taken(&mut *conn, demo.username)
        .await
        .map_err(fail)?
        || store::email_taken(&mut *conn, demo.email)
            .await
            .map_err(fail)?
    {
        tracing::warn!(
            "Skipping demo user '{}': its username or email belongs to another account",
            demo.username
        );
        return Ok(None);
    }
    let hash = password::hash(demo.password.to_owned()).await?;
    store::insert(
        conn,
        &NewUser {
            username: demo.username,
            email: demo.email,
            password_hash: &hash,
            first_name: Some(demo.first_name),
            last_name: Some(demo.last_name),
            chat_system_prompt: None,
            tool_system_prompt: None,
            roles: &[demo.role],
        },
    )
    .await
    .map_err(fail)?;
    Ok(Some(demo.username.to_owned()))
}

/// A product handle for the demo orders: id and price.
type Handle = (i64, Decimal);

async fn setup_data(config: &Config, conn: &mut PgConnection) -> Result<(), String> {
    let fail = |error: sqlx::Error| error.to_string();
    let mut users: Vec<Option<String>> = Vec::new();
    for demo in &DEMO_USERS {
        users.push(seed_user(conn, demo).await?);
    }
    // normalizeProductImageUrls
    sqlx::query(
        "UPDATE products SET image_url = CASE \
           WHEN image_url IS NULL THEN '' \
           WHEN image_url LIKE 'http://localhost:8082/images/%' THEN '/images/' || substr(image_url, 30) \
           WHEN image_url LIKE 'http://127.0.0.1:8082/images/%' THEN '/images/' || substr(image_url, 30) \
           ELSE image_url END, updated_at = $1, version = version + 1 \
         WHERE image_url IS NULL OR image_url LIKE 'http://localhost:8082/images/%' \
            OR image_url LIKE 'http://127.0.0.1:8082/images/%'",
    )
    .bind(local_now())
    .execute(&mut *conn)
    .await
    .map_err(fail)?;
    let mut handles: HashMap<String, Handle> = HashMap::new();
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM products")
        .fetch_one(&mut *conn)
        .await
        .map_err(fail)?;
    if count > 0 {
        let rows = sqlx::query("SELECT id, name, price FROM products")
            .fetch_all(&mut *conn)
            .await
            .map_err(fail)?;
        for row in rows {
            handles.insert(row.get("name"), (row.get("id"), row.get("price")));
        }
    } else {
        for product in load_catalog(&config.bootstrap_products.catalog)? {
            let image = match product.image_url.as_deref() {
                None => String::new(),
                Some(url) if url.starts_with("/images/") => url.to_owned(),
                Some(url) => format!("/images/{url}"),
            };
            let id = insert_product(conn, &product, &image).await.map_err(fail)?;
            handles.insert(product.name.clone(), (id, product.price));
        }
    }
    setup_orders(conn, &users, &handles).await.map_err(fail)?;
    setup_coupons(conn).await.map_err(fail)?;
    Ok(())
}

async fn setup_orders(
    conn: &mut PgConnection,
    users: &[Option<String>],
    products: &HashMap<String, Handle>,
) -> Result<(), sqlx::Error> {
    let orders: i64 = sqlx::query_scalar("SELECT count(*) FROM orders")
        .fetch_one(&mut *conn)
        .await?;
    if orders > 0 {
        return Ok(());
    }
    let (admin, client, client2) = (&users[0], &users[1], &users[2]);
    let product = |name: &str| products.get(name).copied();
    let iphone = product("iPhone 13 Pro");
    let macbook = product("MacBook Pro 14");
    let ps5 = product("PlayStation 5");
    let watch = product("Apple Watch Series 7");
    let headphones = product("Sony WH-1000XM4");
    let plan: [(&Option<String>, Option<Handle>, i32, &str); 6] = [
        (client, iphone, 1, "DELIVERED"),
        (client, macbook, 1, "SHIPPED"),
        (client, ps5, 1, "PENDING"),
        (client2, iphone, 1, "PAID"),
        (admin, iphone, 2, "PENDING"),
        (admin, ps5, 1, "SHIPPED"),
    ];
    for (user, product, quantity, status) in plan {
        let (Some(user), Some((product_id, price))) = (user, product) else {
            tracing::warn!(
                "Skipping a demo order or cart row: its demo user or product no longer exists"
            );
            continue;
        };
        let total = price * Decimal::from(quantity);
        let created = local_now();
        let updated = local_now();
        let order_id: i64 = sqlx::query_scalar(
            "INSERT INTO orders (created_at, city, country, state, street, zip_code, status, \
             total_amount, updated_at, username, inventory_state, subtotal_amount, \
             discount_amount, fulfilment_state, refunded_amount) \
             VALUES ($1, 'New York', 'USA', 'NY', '123 Main St', '10001', $2, $3, $4, $5, \
             'LEGACY_UNTRACKED', $3, 0.00, 'NONE', 0.00) RETURNING id",
        )
        .bind(created)
        .bind(status)
        .bind(total)
        .bind(updated)
        .bind(user)
        .fetch_one(&mut *conn)
        .await?;
        sqlx::query(
            "INSERT INTO order_items (price, quantity, order_id, product_id) VALUES ($1, $2, $3, $4)",
        )
        .bind(price)
        .bind(quantity)
        .bind(order_id)
        .bind(product_id)
        .execute(&mut *conn)
        .await?;
    }
    for (product, quantity) in [(watch, 1), (headphones, 2)] {
        let (Some(user), Some((product_id, price))) = (client2, product) else {
            tracing::warn!(
                "Skipping a demo order or cart row: its demo user or product no longer exists"
            );
            continue;
        };
        sqlx::query(
            "INSERT INTO cart_items (price, quantity, username, version, product_id) \
             VALUES ($1, $2, $3, 0, $4)",
        )
        .bind(price)
        .bind(quantity)
        .bind(user)
        .bind(product_id)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

/// A demo coupon: code, description, type, value, minimum order, validity, maximum redemptions.
type Coupon<'a> = (
    &'a str,
    &'a str,
    &'a str,
    &'a str,
    Option<&'a str>,
    Option<NaiveDateTime>,
    Option<NaiveDateTime>,
    Option<i32>,
);

async fn setup_coupons(conn: &mut PgConnection) -> Result<(), sqlx::Error> {
    let now = local_now();
    let days = Duration::days;
    let coupons: [Coupon; 4] = [
        (
            "WELCOME10",
            "10% off orders from 50.00",
            "PERCENTAGE",
            "10",
            Some("50.00"),
            None,
            None,
            None,
        ),
        (
            "SAVE50",
            "50.00 off orders from 300.00",
            "FIXED_AMOUNT",
            "50",
            Some("300.00"),
            None,
            None,
            Some(100),
        ),
        (
            "EXPIRED20",
            "Expired campaign",
            "PERCENTAGE",
            "20",
            None,
            Some(now - days(30)),
            Some(now - days(1)),
            None,
        ),
        (
            "SPRING25",
            "Starts in a week",
            "PERCENTAGE",
            "25",
            None,
            Some(now + days(7)),
            Some(now + days(37)),
            None,
        ),
    ];
    for (code, description, kind, value, min_order, valid_from, valid_until, max_redemptions) in
        coupons
    {
        let exists: bool = sqlx::query_scalar("SELECT count(*) > 0 FROM coupons WHERE code = $1")
            .bind(code)
            .fetch_one(&mut *conn)
            .await?;
        if exists {
            continue;
        }
        let value: Decimal = value.parse().unwrap_or_default();
        let min_order: Option<Decimal> = min_order.and_then(|m| m.parse().ok());
        let created = local_now();
        let updated = local_now();
        sqlx::query(
            "INSERT INTO coupons (code, description, type, discount_value, min_order_amount, \
             valid_from, valid_until, max_redemptions, per_user_limit, redemption_count, active, \
             version, created_at, updated_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, 1, 0, true, 0, $9, $10)",
        )
        .bind(code)
        .bind(description)
        .bind(kind)
        .bind(value)
        .bind(min_order)
        .bind(valid_from)
        .bind(valid_until)
        .bind(max_redemptions)
        .bind(created)
        .bind(updated)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_packaged_catalog_has_the_eight_demo_products() {
        let catalog = load_catalog("classpath:bootstrap/products.json").unwrap();
        assert_eq!(catalog.len(), 8);
        assert_eq!(catalog[0].name, "iPhone 13 Pro");
        assert_eq!(catalog[0].price.to_string(), "999.99");
        assert_eq!(catalog[7].image_url.as_deref(), Some("/images/sony.png"));
    }

    fn temp_file(name: &str, content: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("backend-rs-{}-{name}", std::process::id()));
        std::fs::write(&path, content).unwrap();
        path
    }

    #[test]
    fn catalogs_load_from_files() {
        let path = temp_file(
            "catalog.json",
            r#"[{"name":"Mug","description":"A mug","price":5.50,"stockQuantity":3,"category":"Home","extra":1}]"#,
        );
        let catalog = load_catalog(&format!("file:{}", path.display())).unwrap();
        assert_eq!(catalog.len(), 1);
        assert_eq!(catalog[0].price.to_string(), "5.50");
        assert_eq!(catalog[0].image_url, None);
        assert_eq!(load_catalog(path.to_str().unwrap()).unwrap().len(), 1);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn unreadable_catalogs_stop_the_start() {
        let missing = load_catalog("file:/nonexistent/backend-rs/products.json").unwrap_err();
        assert!(
            missing.starts_with("Failed to load bootstrap product catalog: "),
            "{missing}"
        );
        let path = temp_file("bad.json", r#"[{"name":"Mug"}]"#);
        let malformed = load_catalog(path.to_str().unwrap()).unwrap_err();
        assert!(
            malformed.starts_with("Failed to load bootstrap product catalog: "),
            "{malformed}"
        );
        std::fs::remove_file(&path).unwrap();
        // Any other classpath location is read as a file path.
        assert!(load_catalog("classpath:bootstrap/other.json").is_err());
    }

    #[test]
    fn the_packaged_catalog_passes_product_validation() {
        for product in load_catalog("classpath:bootstrap/products.json").unwrap() {
            let fields = crate::catalog::ProductFields {
                name: Some(product.name.clone()),
                description: Some(product.description.clone()),
                price: crate::decimal::JavaDecimal::parse(&product.price.to_string()),
                stock_quantity: Some(product.stock_quantity),
                category: Some(product.category.clone()),
                image_url: None,
            };
            assert!(
                fields.create_violations().finish().is_ok(),
                "{}",
                product.name
            );
        }
        assert_eq!(chrono::Timelike::nanosecond(&local_now()) % 1000, 0);
    }
}
