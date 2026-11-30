//! Slice 4 end to end, in process, against a small in-process stand-in for warehouse-service's
//! stock ledger: product creation with its `INITIAL_STOCK` command sent before the response, the
//! version as `ETag` (304, If-Match 412), a stock change through the ledger, admin adjustments,
//! the empty-body 404 of a delete, search errors, and the wishlist's 201/200. The parity harness
//! (`scripts/parity/cases/30-catalog.json`) compares the same paths with the Java image.

mod common;

use std::sync::{Arc, Mutex};

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{post, put};
use common::{json_field, request, seeded_app, send, send_json};
use serde_json::{Value, json};

/// productId -> (quantity, ledger version)
type Items = Arc<Mutex<std::collections::HashMap<i64, (i64, i64)>>>;

async fn ledger() -> String {
    let items: Items = Arc::default();
    let app = axum::Router::new()
        .route(
            "/internal/v1/stock/items/{id}",
            put(
                |State(items): State<Items>, Path(id): Path<i64>, Json(body): Json<Value>| async move {
                    let quantity = body["initialQuantity"].as_i64().unwrap();
                    items.lock().unwrap().insert(id, (quantity, 1));
                    (
                        StatusCode::CREATED,
                        Json(json!({"productId": id, "quantity": quantity, "ledgerVersion": 1})),
                    )
                },
            ),
        )
        .route(
            "/internal/v1/stock/adjustments",
            post(|State(items): State<Items>, Json(body): Json<Value>| async move {
                let id = body["productId"].as_i64().unwrap();
                let mut items = items.lock().unwrap();
                let Some(item) = items.get_mut(&id) else {
                    return (StatusCode::NOT_FOUND, Json(json!({"message": "Product not found"})));
                };
                item.0 += body["delta"].as_i64().unwrap();
                item.1 += 1;
                (
                    StatusCode::CREATED,
                    Json(json!({"id": item.1, "productId": id, "orderId": null,
                        "type": "ADMIN_ADJUSTMENT", "delta": body["delta"], "quantityAfter": item.0,
                        "actor": body["actor"], "reason": body["reason"], "requestId": body["requestId"],
                        "createdAt": "2026-11-30T10:00:00.120", "ledgerVersion": item.1})),
                )
            }),
        )
        .with_state(items);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

async fn admin_token(app: &axum::Router) -> String {
    let signin = send_json(
        app,
        "POST",
        "/api/v1/users/signin",
        None,
        r#"{"username":"admin","password":"LocalDemoAdmin123!"}"#,
    )
    .await;
    json_field(&signin, "token")
}

fn body(reply: &common::Reply) -> Value {
    serde_json::from_slice(&reply.body).unwrap()
}

#[tokio::test]
async fn products_versions_stock_and_wishlist() {
    let url = ledger().await;
    let Some(app) = seeded_app(&[("WAREHOUSE_URL", &url)]).await else {
        return;
    };
    let token = admin_token(&app).await;
    let auth = format!("Bearer {token}");

    let created = send_json(
        &app,
        "POST",
        "/api/v1/products",
        Some(&token),
        r#"{"name":"Lamp","description":"A lamp","price":12.50,"stockQuantity":5,"category":"Home"}"#,
    )
    .await;
    assert_eq!(created.status, 201, "{}", created.text());
    let product = body(&created);
    let id = product["id"].as_i64().unwrap();
    assert_eq!(product["imageUrl"], "");
    assert_eq!(product["price"].as_f64(), Some(12.5));

    let path = format!("/api/v1/products/{id}");
    let got = request(&app, "GET", &path, &[("authorization", &auth)]).await;
    assert_eq!(got.header("etag"), Some("\"0\""));
    let not_modified = request(
        &app,
        "GET",
        &path,
        &[("authorization", &auth), ("if-none-match", "W/\"0\"")],
    )
    .await;
    assert_eq!(not_modified.status, 304);
    assert_eq!(not_modified.body.len(), 0);
    assert_eq!(not_modified.header("etag"), Some("\"0\""));
    assert_eq!(not_modified.header("cache-control"), None);

    // The scale counts as a change (BigDecimal.equals): the version moves.
    let update = |body: &'static str, if_match: Option<&'static str>| {
        let mut builder = axum::http::Request::builder()
            .method("PUT")
            .uri(&path)
            .header("content-type", "application/json")
            .header("authorization", &auth);
        if let Some(tag) = if_match {
            builder = builder.header("if-match", tag);
        }
        builder.body(axum::body::Body::from(body)).unwrap()
    };
    let put = send(&app, update(r#"{"price":12.5}"#, Some("\"0\""))).await;
    assert_eq!(put.status, 200, "{}", put.text());
    assert_eq!(put.header("etag"), Some("\"1\""));
    let same = send(&app, update(r#"{"price":12.50}"#, None)).await;
    assert_eq!(same.header("etag"), Some("\"1\""));
    let stale = send(&app, update(r#"{"name":"Stale"}"#, Some("\"0\""))).await;
    assert_eq!(stale.status, 412);
    let bad = send(&app, update(r#"{"name":"Bad tag"}"#, Some("1"))).await;
    assert_eq!(bad.status, 400);

    // A stock change is a ledger adjustment, applied to the projection.
    let stock = send(&app, update(r#"{"stockQuantity":9}"#, None)).await;
    assert_eq!(stock.status, 200, "{}", stock.text());
    assert_eq!(body(&stock)["stockQuantity"], 9);
    assert_eq!(stock.header("etag"), Some("\"2\""));
    let adjust = send_json(
        &app,
        "POST",
        &format!("/api/v1/admin/inventory/{id}/adjustments"),
        Some(&token),
        r#"{"delta":-4,"reason":"Recount","requestId":"6f1c3f0e-1111-4222-8333-444455556666"}"#,
    )
    .await;
    assert_eq!(adjust.status, 201, "{}", adjust.text());
    assert_eq!(body(&adjust)["quantityAfter"], 5);
    assert_eq!(body(&adjust)["createdAt"], "2026-11-30T10:00:00.12");
    let item = request(
        &app,
        "GET",
        &format!("/api/v1/admin/inventory/{id}"),
        &[("authorization", &auth)],
    )
    .await;
    assert_eq!(body(&item)["stockStatus"], "LOW_STOCK");
    let threshold = request(
        &app,
        "GET",
        "/api/v1/admin/inventory?lowStockThreshold=0",
        &[("authorization", &auth)],
    )
    .await;
    assert_eq!(threshold.status, 400);
    assert_eq!(
        body(&threshold),
        json!({"error": "lowStockThreshold must be at least 1"})
    );

    let search = request(
        &app,
        "GET",
        "/api/v1/products/search?minPrice=x&size=0",
        &[("authorization", &auth)],
    )
    .await;
    assert_eq!(
        body(&search),
        json!({"minPrice": "must be a number", "size": "must be between 1 and 100"})
    );

    let wish = format!("/api/v1/wishlist/{id}");
    let added = request(&app, "PUT", &wish, &[("authorization", &auth)]).await;
    assert_eq!(added.status, 201, "{}", added.text());
    let again = send_json(
        &app,
        "PUT",
        &wish,
        Some(&token),
        r#"{"notifyWhenAvailable":1}"#,
    )
    .await;
    assert_eq!(again.status, 200);
    assert_eq!(body(&again)["notifyWhenAvailable"], true);
    let unknown = request(
        &app,
        "PUT",
        "/api/v1/wishlist/999999",
        &[("authorization", &auth)],
    )
    .await;
    assert_eq!(unknown.status, 404);
    assert_eq!(body(&unknown)["error"], "Not Found");

    let deleted = request(&app, "DELETE", &path, &[("authorization", &auth)]).await;
    assert_eq!(deleted.status, 204);
    let missing = request(&app, "DELETE", &path, &[("authorization", &auth)]).await;
    assert_eq!(missing.status, 404);
    assert_eq!(missing.body.len(), 0);
    assert_eq!(missing.header("content-type"), None);
}
