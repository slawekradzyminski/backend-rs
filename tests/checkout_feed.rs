//! Checkout, cancellation and the internal event feed end to end, in process, against a small
//! in-process stand-in for warehouse-service's stock ledger: the cart's lines reserved in one
//! call and confirmed with the new order's id (both with the backend's Bearer token and the
//! request's `X-Request-Id`), the reserved levels in the stock projection, the emptied cart, the
//! `order.created`, `order.cancelled` and `stock.restore-requested` events in commit order on
//! `GET /internal/v1/events` (fields, paging with `after`, the type filter, the service token),
//! and a reservation warehouse-service refuses with 409, which stores no order.

mod common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::Json;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Request, StatusCode};
use axum::routing::{post, put};
use common::{Reply, json_field, request, seeded_app, send, send_json};
use serde_json::{Value, json};

const BACKEND_TOKEN: &str = "backend-test-token";
const WAREHOUSE_TOKEN: &str = "warehouse-test-token";
const PAYMENT_TOKEN: &str = "payment-test-token";
const ADDRESS: &str = r#"{"street":"Main 1","city":"Warsaw","state":"Mazowieckie","zipCode":"00-001","country":"PL"}"#;

/// One reservation as the stand-in keeps it.
#[derive(Debug, Clone)]
struct Reservation {
    username: String,
    /// (productId, quantity) in the order of the request.
    lines: Vec<(i64, i64)>,
    state: &'static str,
    order_id: Option<i64>,
}

/// One call the stand-in received.
#[derive(Debug, Clone)]
struct Call {
    route: String,
    authorization: Option<String>,
    request_id: Option<String>,
}

#[derive(Debug, Default)]
struct Ledger {
    /// productId -> (quantity, ledger version)
    items: HashMap<i64, (i64, i64)>,
    reservations: HashMap<String, Reservation>,
    calls: Vec<Call>,
}

impl Ledger {
    fn record(&mut self, route: String, headers: &HeaderMap) {
        let header = |name: &str| {
            headers
                .get(name)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned)
        };
        self.calls.push(Call {
            route,
            authorization: header("authorization"),
            request_id: header("x-request-id"),
        });
    }
}

type Shared = Arc<Mutex<Ledger>>;

type Answer = (StatusCode, Json<Value>);

async fn create_item(
    State(ledger): State<Shared>,
    Path(id): Path<i64>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Answer {
    let mut ledger = ledger.lock().unwrap();
    ledger.record(format!("PUT /items/{id}"), &headers);
    let quantity = body["initialQuantity"].as_i64().unwrap();
    ledger.items.insert(id, (quantity, 1));
    (
        StatusCode::CREATED,
        Json(json!({"productId": id, "quantity": quantity, "ledgerVersion": 1})),
    )
}

/// All lines or nothing: 404 for an unknown product, 409 for the first short one.
async fn reserve(
    State(ledger): State<Shared>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Answer {
    let mut guard = ledger.lock().unwrap();
    let ledger = &mut *guard;
    ledger.record("POST /reservations".into(), &headers);
    let id = body["reservationId"].as_str().unwrap().to_owned();
    let lines: Vec<(i64, i64)> = body["lines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|line| {
            (
                line["productId"].as_i64().unwrap(),
                line["quantity"].as_i64().unwrap(),
            )
        })
        .collect();
    for (product_id, quantity) in &lines {
        match ledger.items.get(product_id) {
            None => {
                return (
                    StatusCode::NOT_FOUND,
                    Json(json!({"message": "Stock item not found", "productId": product_id})),
                );
            }
            Some((available, _)) if available < quantity => {
                return (
                    StatusCode::CONFLICT,
                    Json(json!({"message": "Not enough stock", "productId": product_id})),
                );
            }
            Some(_) => {}
        }
    }
    let mut reserved = Vec::new();
    for (product_id, quantity) in &lines {
        let item = ledger.items.get_mut(product_id).unwrap();
        item.0 -= quantity;
        item.1 += 1;
        reserved.push(
            json!({"productId": product_id, "quantityAfter": item.0, "ledgerVersion": item.1}),
        );
    }
    ledger.reservations.insert(
        id.clone(),
        Reservation {
            username: body["username"].as_str().unwrap().to_owned(),
            lines,
            state: "RESERVED",
            order_id: None,
        },
    );
    (
        StatusCode::CREATED,
        Json(json!({"reservationId": id, "status": "RESERVED", "lines": reserved})),
    )
}

async fn confirm(
    State(ledger): State<Shared>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Answer {
    let mut ledger = ledger.lock().unwrap();
    ledger.record(format!("POST /reservations/{id}/confirm"), &headers);
    let Some(reservation) = ledger.reservations.get_mut(&id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"message": "Reservation not found"})),
        );
    };
    reservation.state = "CONFIRMED";
    reservation.order_id = body["orderId"].as_i64();
    (
        StatusCode::OK,
        Json(json!({"reservationId": id, "status": "CONFIRMED"})),
    )
}

async fn release(
    State(ledger): State<Shared>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Answer {
    let mut guard = ledger.lock().unwrap();
    let ledger = &mut *guard;
    ledger.record(format!("POST /reservations/{id}/release"), &headers);
    if let Some(reservation) = ledger.reservations.get_mut(&id)
        && reservation.state == "RESERVED"
    {
        for (product_id, quantity) in &reservation.lines {
            let item = ledger.items.get_mut(product_id).unwrap();
            item.0 += quantity;
            item.1 += 1;
        }
        reservation.state = "RELEASED";
    }
    (
        StatusCode::OK,
        Json(json!({"reservationId": id, "status": "RELEASED"})),
    )
}

async fn ledger() -> (String, Shared) {
    let ledger: Shared = Arc::default();
    let app = axum::Router::new()
        .route("/internal/v1/stock/items/{id}", put(create_item))
        .route("/internal/v1/stock/reservations", post(reserve))
        .route(
            "/internal/v1/stock/reservations/{id}/confirm",
            post(confirm),
        )
        .route(
            "/internal/v1/stock/reservations/{id}/release",
            post(release),
        )
        .with_state(Arc::clone(&ledger));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, ledger)
}

/// The application on a seeded database, its ledger calls going to `url`.
async fn app(url: &str) -> Option<axum::Router> {
    seeded_app(&[
        ("WAREHOUSE_URL", url),
        ("BACKEND_SERVICE_TOKEN", BACKEND_TOKEN),
        ("WAREHOUSE_SERVICE_TOKEN", WAREHOUSE_TOKEN),
        ("PAYMENT_SERVICE_TOKEN", PAYMENT_TOKEN),
    ])
    .await
}

async fn signin(app: &axum::Router, username: &str, password: &str) -> String {
    let signin = send_json(
        app,
        "POST",
        "/api/v1/users/signin",
        None,
        &json!({"username": username, "password": password}).to_string(),
    )
    .await;
    assert_eq!(signin.status, 200, "{}", signin.text());
    json_field(&signin, "token")
}

fn body(reply: &Reply) -> Value {
    serde_json::from_slice(&reply.body).unwrap()
}

/// A new product through the admin API (its `INITIAL_STOCK` reaches the ledger first).
async fn product(app: &axum::Router, admin: &str, name: &str, price: &str, stock: i64) -> i64 {
    let created = send_json(
        app,
        "POST",
        "/api/v1/products",
        Some(admin),
        &format!(
            r#"{{"name":"{name}","description":"A {name}","price":{price},"stockQuantity":{stock},"category":"Home"}}"#
        ),
    )
    .await;
    assert_eq!(created.status, 201, "{}", created.text());
    body(&created)["id"].as_i64().unwrap()
}

async fn add_to_cart(app: &axum::Router, token: &str, product_id: i64, quantity: i64) {
    let added = send_json(
        app,
        "POST",
        "/api/v1/cart/items",
        Some(token),
        &json!({"productId": product_id, "quantity": quantity}).to_string(),
    )
    .await;
    assert_eq!(added.status, 200, "{}", added.text());
}

async fn checkout(app: &axum::Router, token: &str, request_id: &str, traceparent: &str) -> Reply {
    let request = Request::builder()
        .method("POST")
        .uri("/api/v1/orders")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {token}"))
        .header("x-request-id", request_id)
        .header("traceparent", traceparent)
        .body(Body::from(ADDRESS))
        .unwrap();
    send(app, request).await
}

async fn stock_of(app: &axum::Router, token: &str, product_id: i64) -> i64 {
    let auth = format!("Bearer {token}");
    let got = request(
        app,
        "GET",
        &format!("/api/v1/products/{product_id}"),
        &[("authorization", &auth)],
    )
    .await;
    assert_eq!(got.status, 200, "{}", got.text());
    body(&got)["stockQuantity"].as_i64().unwrap()
}

/// One page of the feed with the warehouse's token.
async fn feed(app: &axum::Router, query: &str) -> Value {
    let reply = request(
        app,
        "GET",
        &format!("/internal/v1/events{query}"),
        &[("x-service-token", WAREHOUSE_TOKEN)],
    )
    .await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    body(&reply)
}

/// The cursor after every event already in the feed.
async fn feed_head(app: &axum::Router) -> i64 {
    let mut cursor = 0;
    for _ in 0..100 {
        let page = feed(app, &format!("?after={cursor}&limit=200")).await;
        cursor = page["nextCursor"].as_i64().unwrap();
        if page["hasMore"] == false {
            return cursor;
        }
    }
    panic!("the feed did not end");
}

fn events(page: &Value) -> &[Value] {
    page["events"].as_array().unwrap()
}

#[tokio::test]
async fn checkout_reserves_confirms_and_cancels_through_the_feed() {
    let (url, ledger) = ledger().await;
    let Some(app) = app(&url).await else {
        return;
    };
    let admin = signin(&app, "admin", "LocalDemoAdmin123!").await;
    let lamp = product(&app, &admin, "Lamp", "12.50", 5).await;
    let bulb = product(&app, &admin, "Bulb", "3.00", 10).await;
    assert!(lamp < bulb);
    assert_eq!(ledger.lock().unwrap().items[&lamp], (5, 1));
    let customer = signin(&app, "client3", "client3").await;
    let head = feed_head(&app).await;

    // An empty cart never reaches warehouse-service.
    let empty = send_json(&app, "POST", "/api/v1/orders", Some(&customer), ADDRESS).await;
    assert_eq!(empty.status, 400, "{}", empty.text());
    assert_eq!(body(&empty)["message"], "Cart is empty");
    assert!(ledger.lock().unwrap().reservations.is_empty());

    add_to_cart(&app, &customer, bulb, 3).await;
    add_to_cart(&app, &customer, lamp, 2).await;
    let request_id = "checkout-feed-0001";
    let trace_id = "4bf92f3577b34da6a3ce929d0e0e4736";
    let placed = checkout(
        &app,
        &customer,
        request_id,
        &format!("00-{trace_id}-00f067aa0ba902b7-01"),
    )
    .await;
    assert_eq!(placed.status, 201, "{}", placed.text());
    assert_eq!(placed.header("idempotent-replayed"), None);
    let order = body(&placed);
    let order_id = order["id"].as_i64().unwrap();
    assert_eq!(order["username"], "client3");
    assert_eq!(order["status"], "PENDING");
    assert_eq!(order["totalAmount"].to_string(), "34.00");
    assert_eq!(order["items"].as_array().unwrap().len(), 2);
    assert_eq!(order["shippingAddress"]["zipCode"], "00-001");

    // One reservation, lines in product id order, confirmed with the new order's id; both
    // calls carry the backend's token and the checkout's request id.
    let reservation_id = {
        let ledger = ledger.lock().unwrap();
        assert_eq!(ledger.reservations.len(), 1);
        let (id, reservation) = ledger.reservations.iter().next().unwrap();
        assert_eq!(reservation.username, "client3");
        assert_eq!(reservation.lines, [(lamp, 2), (bulb, 3)]);
        assert_eq!(reservation.state, "CONFIRMED");
        assert_eq!(reservation.order_id, Some(order_id));
        assert_eq!(ledger.items[&lamp], (3, 2));
        assert_eq!(ledger.items[&bulb], (7, 2));
        let routes: Vec<&str> = ledger.calls.iter().map(|c| c.route.as_str()).collect();
        assert_eq!(
            routes,
            [
                format!("PUT /items/{lamp}"),
                format!("PUT /items/{bulb}"),
                "POST /reservations".to_owned(),
                format!("POST /reservations/{id}/confirm"),
            ]
        );
        for call in &ledger.calls[2..] {
            assert_eq!(
                call.authorization.as_deref(),
                Some(format!("Bearer {BACKEND_TOKEN}").as_str())
            );
            assert_eq!(call.request_id.as_deref(), Some(request_id));
        }
        id.clone()
    };

    // The reserved levels are the projection; the cart is empty.
    assert_eq!(stock_of(&app, &customer, lamp).await, 3);
    assert_eq!(stock_of(&app, &customer, bulb).await, 7);
    let auth = format!("Bearer {customer}");
    let cart = request(&app, "GET", "/api/v1/cart", &[("authorization", &auth)]).await;
    assert_eq!(cart.status, 200, "{}", cart.text());
    assert_eq!(body(&cart)["items"], json!([]));
    assert_eq!(body(&cart)["totalItems"], 0);

    // warehouse-service's reaper finds the order by its reservation.
    let by_reservation = request(
        &app,
        "GET",
        &format!("/internal/v1/orders/by-reservation/{reservation_id}"),
        &[("x-service-token", WAREHOUSE_TOKEN)],
    )
    .await;
    assert_eq!(by_reservation.status, 200, "{}", by_reservation.text());
    assert_eq!(body(&by_reservation), json!({"orderId": order_id}));

    // The checkout's event, with the ten documented fields.
    let page = feed(&app, &format!("?after={head}")).await;
    assert_eq!(page["hasMore"], false);
    let created = events(&page);
    assert_eq!(created.len(), 1, "{page}");
    let created = &created[0];
    let fields: Vec<&str> = created
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        fields,
        [
            "sequence",
            "id",
            "type",
            "occurredAt",
            "orderId",
            "username",
            "data",
            "requestId",
            "traceId",
            "spanId"
        ]
    );
    let created_at = created["sequence"].as_i64().unwrap();
    assert!(created_at > head);
    assert_eq!(page["nextCursor"], created_at);
    assert!(uuid::Uuid::parse_str(created["id"].as_str().unwrap()).is_ok());
    assert_eq!(created["type"], "order.created");
    assert!(created["occurredAt"].as_str().unwrap().ends_with('Z'));
    assert_eq!(created["orderId"], order_id);
    assert_eq!(created["username"], "client3");
    assert_eq!(
        created["data"].to_string(),
        format!(r#"{{"orderId":{order_id},"status":"PENDING","totalAmount":34.00}}"#)
    );
    assert_eq!(created["requestId"], request_id);
    assert_eq!(created["traceId"], trace_id);
    assert_eq!(created["spanId"].as_str().unwrap().len(), 16);

    // The customer cancels: no ledger call; warehouse-service restores the stock from the
    // `stock.restore-requested` event.
    let calls_before = ledger.lock().unwrap().calls.len();
    let cancel_path = format!("/api/v1/orders/{order_id}/cancel");
    let cancelled = request(&app, "POST", &cancel_path, &[("authorization", &auth)]).await;
    assert_eq!(cancelled.status, 200, "{}", cancelled.text());
    assert_eq!(body(&cancelled)["status"], "CANCELLED");
    assert_eq!(ledger.lock().unwrap().calls.len(), calls_before);
    let again = request(&app, "POST", &cancel_path, &[("authorization", &auth)]).await;
    assert_eq!(again.status, 400, "{}", again.text());
    assert_eq!(
        body(&again)["message"],
        "Order cannot be cancelled in current status"
    );

    // Commit order, one page at a time.
    let first = feed(&app, &format!("?after={head}&limit=1")).await;
    assert_eq!(events(&first).len(), 1);
    assert_eq!(events(&first)[0]["type"], "order.created");
    assert_eq!(first["hasMore"], true);
    assert_eq!(first["nextCursor"], created_at);
    let rest = feed(&app, &format!("?after={created_at}&limit=2")).await;
    assert_eq!(rest["hasMore"], false);
    let [cancel_event, restore] = events(&rest) else {
        panic!("two events after the checkout: {rest}");
    };
    let cancelled_at = cancel_event["sequence"].as_i64().unwrap();
    let restored_at = restore["sequence"].as_i64().unwrap();
    assert!(created_at < cancelled_at && cancelled_at < restored_at);
    assert_eq!(rest["nextCursor"], restored_at);
    assert_eq!(cancel_event["type"], "order.cancelled");
    assert_eq!(cancel_event["orderId"], order_id);
    assert_eq!(
        cancel_event["data"].to_string(),
        format!(
            r#"{{"orderId":{order_id},"reason":"CUSTOMER","status":"CANCELLED","totalAmount":34.00}}"#
        )
    );
    assert_eq!(restore["type"], "stock.restore-requested");
    assert_eq!(restore["orderId"], order_id);
    assert_eq!(restore["username"], "client3");
    assert_eq!(
        restore["data"].to_string(),
        format!(
            r#"{{"actor":"client3","lines":[{{"productId":{lamp},"quantity":2}},{{"productId":{bulb},"quantity":3}}],"orderId":{order_id}}}"#
        )
    );

    // The type filter, and an empty page past the end that keeps the cursor.
    let restores = feed(
        &app,
        &format!("?after={head}&types=stock.restore-requested"),
    )
    .await;
    assert_eq!(events(&restores).len(), 1);
    assert_eq!(events(&restores)[0]["sequence"], restored_at);
    let end = feed(&app, &format!("?after={restored_at}")).await;
    assert_eq!(
        end,
        json!({"events": [], "nextCursor": restored_at, "hasMore": false})
    );
}

#[tokio::test]
async fn a_reservation_warehouse_refuses_stores_no_order() {
    let (url, ledger) = ledger().await;
    let Some(app) = app(&url).await else {
        return;
    };
    let admin = signin(&app, "admin", "LocalDemoAdmin123!").await;
    let lamp = product(&app, &admin, "Lamp", "12.50", 5).await;
    let customer = signin(&app, "client3", "client3").await;
    let head = feed_head(&app).await;
    add_to_cart(&app, &customer, lamp, 4).await;
    // The projection still says 5; the ledger has only 2 left.
    ledger.lock().unwrap().items.insert(lamp, (2, 2));

    let refused = checkout(
        &app,
        &customer,
        "checkout-refused-0001",
        "00-4bf92f3577b34da6a3ce929d0e0e4737-00f067aa0ba902b7-01",
    )
    .await;
    assert_eq!(refused.status, 409, "{}", refused.text());
    assert_eq!(
        body(&refused)["message"],
        format!("Insufficient stock for product {lamp}")
    );

    // One refused reserve and nothing else: no reservation to confirm or release.
    {
        let ledger = ledger.lock().unwrap();
        assert!(ledger.reservations.is_empty());
        let routes: Vec<&str> = ledger.calls.iter().map(|c| c.route.as_str()).collect();
        assert_eq!(
            routes,
            [
                format!("PUT /items/{lamp}"),
                "POST /reservations".to_owned()
            ]
        );
    }
    let auth = format!("Bearer {customer}");
    let orders = request(&app, "GET", "/api/v1/orders", &[("authorization", &auth)]).await;
    assert_eq!(orders.status, 200, "{}", orders.text());
    assert_eq!(body(&orders)["totalElements"], 0);
    let cart = request(&app, "GET", "/api/v1/cart", &[("authorization", &auth)]).await;
    assert_eq!(body(&cart)["totalItems"], 4);
    assert_eq!(stock_of(&app, &customer, lamp).await, 5);
    let page = feed(&app, &format!("?after={head}")).await;
    assert_eq!(
        page,
        json!({"events": [], "nextCursor": head, "hasMore": false})
    );
}

#[tokio::test]
async fn the_event_feed_needs_a_service_token_and_valid_parameters() {
    let (url, _ledger) = ledger().await;
    let Some(app) = app(&url).await else {
        return;
    };
    let admin = signin(&app, "admin", "LocalDemoAdmin123!").await;
    let bearer = format!("Bearer {admin}");
    for headers in [
        vec![],
        vec![("x-service-token", "wrong-token")],
        vec![("x-service-token", BACKEND_TOKEN)],
        vec![("authorization", bearer.as_str())],
    ] {
        let refused = request(&app, "GET", "/internal/v1/events", &headers).await;
        assert_eq!(refused.status, 401, "{headers:?}");
        assert_eq!(
            body(&refused),
            json!({"message": "Invalid service token"}),
            "{headers:?}"
        );
    }
    let payment = request(
        &app,
        "GET",
        "/internal/v1/events",
        &[("x-service-token", PAYMENT_TOKEN)],
    )
    .await;
    assert_eq!(payment.status, 200, "{}", payment.text());
    let page = body(&payment);
    let fields: Vec<&str> = page
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(fields, ["events", "nextCursor", "hasMore"]);

    for (query, message) in [
        ("?after=-1", "after must be a non-negative integer"),
        ("?after=x", "after must be a non-negative integer"),
        ("?limit=0", "limit must be between 1 and 200"),
        ("?limit=201", "limit must be between 1 and 200"),
        ("?types=order.bogus", "Unknown event type 'order.bogus'"),
    ] {
        let bad = request(
            &app,
            "GET",
            &format!("/internal/v1/events{query}"),
            &[("x-service-token", WAREHOUSE_TOKEN)],
        )
        .await;
        assert_eq!(bad.status, 400, "{query}: {}", bad.text());
        assert_eq!(body(&bad)["message"], message, "{query}");
    }
}
