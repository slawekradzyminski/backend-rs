//! Bug mode (`APP_BUG_MODE=true`) end to end, in process: the planted defects that live in SQL
//! or in an HTTP path. Its own test binary, so the process-wide switch is on for every test here
//! and for no other test binary.

mod common;

use common::{Reply, json_field, request, seeded_state, send_json};
use serde_json::Value;

/// A seeded `local` application with bug mode on, and a pool on its database.
async fn bugged() -> Option<(axum::Router, sqlx::PgPool)> {
    backend_rs::bugs::init(true);
    let (state, pool) = seeded_state(&[("APP_BUG_MODE", "true")]).await?;
    assert!(state.config.bug_mode);
    Some((backend_rs::routes::router(&state), pool))
}

async fn token(app: &axum::Router, username: &str, password: &str) -> String {
    let signin = send_json(
        app,
        "POST",
        "/api/v1/users/signin",
        None,
        &format!(r#"{{"username":"{username}","password":"{password}"}}"#),
    )
    .await;
    assert_eq!(signin.status, 200, "{}", signin.text());
    format!("Bearer {}", json_field(&signin, "token"))
}

fn body(reply: &Reply) -> Value {
    serde_json::from_slice(&reply.body).unwrap()
}

async fn get_json(app: &axum::Router, path: &str, auth: &str) -> Value {
    let reply = request(app, "GET", path, &[("authorization", auth)]).await;
    assert_eq!(reply.status, 200, "{path}: {}", reply.text());
    body(&reply)
}

fn ids(page: &Value) -> Vec<i64> {
    page["content"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["id"].as_i64().unwrap())
        .collect()
}

/// B03 and B04: the maximum price filter and the pages of a search.
#[tokio::test]
async fn search_filters_and_pages() {
    let Some((app, _)) = bugged().await else {
        return;
    };
    let auth = token(&app, "client", "client").await;
    let all = get_json(&app, "/api/v1/products/search?sort=name_asc&size=20", &auth).await;
    let all_ids = ids(&all);
    assert!(all_ids.len() >= 5, "{all}");

    // B03: a product priced exactly at the maximum is left out; the minimum stays inclusive.
    let first = &all["content"][0];
    let price = first["price"].to_string();
    let id = first["id"].as_i64().unwrap();
    let at_max = get_json(
        &app,
        &format!("/api/v1/products/search?maxPrice={price}&size=20"),
        &auth,
    )
    .await;
    assert!(!ids(&at_max).contains(&id), "{at_max}");
    let at_min = get_json(
        &app,
        &format!("/api/v1/products/search?minPrice={price}&size=20"),
        &auth,
    )
    .await;
    assert!(ids(&at_min).contains(&id), "{at_min}");

    // B04: the second page starts one product late.
    let page = |n: u32| {
        let app = app.clone();
        let auth = auth.clone();
        async move {
            ids(&get_json(
                &app,
                &format!("/api/v1/products/search?sort=name_asc&size=2&page={n}"),
                &auth,
            )
            .await)
        }
    };
    assert_eq!(page(0).await, all_ids[0..2]);
    assert_eq!(page(1).await, all_ids[3..5]);
}

/// B06: a coupon valid for another 30 minutes is refused as expired.
#[tokio::test]
async fn coupons_expire_an_hour_early() {
    let Some((app, _)) = bugged().await else {
        return;
    };
    let admin = token(&app, "admin", "LocalDemoAdmin123!").await;
    let client = token(&app, "client2", "client2").await;
    let cart = get_json(&app, "/api/v1/cart", &client).await;
    assert!(cart["totalItems"].as_i64().unwrap() > 0, "{cart}");
    let now = chrono::Utc::now().naive_utc();
    for (code, minutes) in [("SOON30", 30), ("LATER120", 120)] {
        let until = (now + chrono::Duration::minutes(minutes)).format("%Y-%m-%dT%H:%M:%S");
        let created = send_json(
            &app,
            "POST",
            "/api/v1/admin/coupons",
            Some(admin.trim_start_matches("Bearer ")),
            &format!(
                r#"{{"code":"{code}","type":"PERCENTAGE","value":10,"validUntil":"{until}","perUserLimit":1,"active":true}}"#
            ),
        )
        .await;
        assert_eq!(created.status, 201, "{}", created.text());
    }
    let apply = |code: &'static str| {
        let app = app.clone();
        let client = client.clone();
        async move {
            send_json(
                &app,
                "PUT",
                "/api/v1/cart/coupon",
                Some(client.trim_start_matches("Bearer ")),
                &format!(r#"{{"code":"{code}"}}"#),
            )
            .await
        }
    };
    let refused = apply("SOON30").await;
    assert_eq!(refused.status, 400, "{}", refused.text());
    assert!(
        refused.text().contains("Coupon has expired"),
        "{}",
        refused.text()
    );
    let accepted = apply("LATER120").await;
    assert_eq!(accepted.status, 200, "{}", accepted.text());
}

/// B08 and B09: adding to an existing line replaces its quantity; the item count counts lines.
#[tokio::test]
async fn cart_quantities_and_item_count() {
    let Some((app, _)) = bugged().await else {
        return;
    };
    let auth = token(&app, "client3", "client3").await;
    let bearer = auth.trim_start_matches("Bearer ");
    let products =
        ids(&get_json(&app, "/api/v1/products/search?sort=name_asc&size=2", &auth).await);
    let add = |product: i64, quantity: i32| {
        let app = app.clone();
        async move {
            let reply = send_json(
                &app,
                "POST",
                "/api/v1/cart/items",
                Some(bearer),
                &format!(r#"{{"productId":{product},"quantity":{quantity}}}"#),
            )
            .await;
            assert!(reply.status < 300, "{}", reply.text());
        }
    };
    add(products[0], 2).await;
    add(products[0], 1).await;
    let cart = get_json(&app, "/api/v1/cart", &auth).await;
    assert_eq!(cart["items"][0]["quantity"], 1, "{cart}");

    add(products[0], 2).await;
    add(products[1], 1).await;
    let cart = get_json(&app, "/api/v1/cart", &auth).await;
    let quantities: i64 = cart["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["quantity"].as_i64().unwrap())
        .sum();
    assert_eq!(quantities, 3, "{cart}");
    assert_eq!(cart["totalItems"], 2, "{cart}");
}

/// B10 and B11: another customer's order is readable; the status filter also returns cancelled
/// orders.
#[tokio::test]
async fn orders_ownership_and_status_filter() {
    let Some((app, pool)) = bugged().await else {
        return;
    };
    let order_id: i64 = sqlx::query_scalar(
        "SELECT id FROM orders WHERE username = 'client' AND status = 'SHIPPED' LIMIT 1",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let other = token(&app, "client2", "client2").await;
    let order = get_json(&app, &format!("/api/v1/orders/{order_id}"), &other).await;
    assert_eq!(order["username"], "client", "{order}");

    sqlx::query("UPDATE orders SET status = 'CANCELLED' WHERE id = $1")
        .bind(order_id)
        .execute(&pool)
        .await
        .unwrap();
    let owner = token(&app, "client", "client").await;
    let pending = get_json(&app, "/api/v1/orders?status=PENDING", &owner).await;
    let mut statuses: Vec<&str> = pending["content"]
        .as_array()
        .unwrap()
        .iter()
        .map(|order| order["status"].as_str().unwrap())
        .collect();
    statuses.sort_unstable();
    assert_eq!(statuses, ["CANCELLED", "PENDING"], "{pending}");
    assert_eq!(pending["totalElements"], 2, "{pending}");
}

/// B14: the wishlist lists the oldest entry first.
#[tokio::test]
async fn wishlist_order() {
    let Some((app, _)) = bugged().await else {
        return;
    };
    let auth = token(&app, "client3", "client3").await;
    let products =
        ids(&get_json(&app, "/api/v1/products/search?sort=name_asc&size=3", &auth).await);
    for product in &products {
        let reply = request(
            &app,
            "PUT",
            &format!("/api/v1/wishlist/{product}"),
            &[("authorization", &auth)],
        )
        .await;
        assert!(reply.status < 300, "{}", reply.text());
    }
    let list = get_json(&app, "/api/v1/wishlist", &auth).await;
    let listed: Vec<i64> = list
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["productId"].as_i64().unwrap())
        .collect();
    assert_eq!(listed, products, "{list}");
}

/// B15: a used reset token works a second time.
#[tokio::test]
async fn reset_tokens_can_be_reused() {
    let Some((app, _)) = bugged().await else {
        return;
    };
    let forgot = send_json(
        &app,
        "POST",
        "/api/v1/users/password/forgot",
        None,
        r#"{"identifier":"client3"}"#,
    )
    .await;
    assert_eq!(forgot.status, 202, "{}", forgot.text());
    let reset_token = json_field(&forgot, "token");
    assert!(!reset_token.is_empty(), "{}", forgot.text());
    for password in ["first-password-1", "second-password-2"] {
        let reset = send_json(
            &app,
            "POST",
            "/api/v1/users/password/reset",
            None,
            &format!(
                r#"{{"token":"{reset_token}","newPassword":"{password}","confirmPassword":"{password}"}}"#
            ),
        )
        .await;
        assert_eq!(reset.status, 200, "{}", reset.text());
    }
    token(&app, "client3", "second-password-2").await;
}
