//! The internal payment API end to end, in process: payment-service's signed results on
//! `POST /internal/v1/orders/{id}/payment` (`X-Payment-Signature: t=<epochSeconds>,v1=<hex>`
//! over `t + "." + rawBody`, five minutes of tolerance) and the warehouse's refunds on
//! `POST /internal/v1/orders/{id}/refunds`. Orders are placed through the real checkout against a
//! small in-process stand-in for warehouse-service's stock ledger. Covered: the service-token
//! guard (401 for a missing, wrong or other caller's token, 404 for a disabled caller), the 401 of
//! an unsigned, wrongly signed, tampered or stale result, a capture moving a PENDING order to PAID,
//! a failed result leaving it PENDING, idempotent replays and request-id conflicts, and a refund
//! of a delivered order with its card refund request.

mod common;

use axum::Json;
use axum::body::Body;
use axum::http::Request;
use backend_rs::routes;
use common::{Reply, json_field, local_env, request, seeded_state, send, send_json};
use hmac::{Hmac, Mac};
use serde_json::{Value, json};
use sha2::Sha256;

const PAYMENT_TOKEN: &str = "test-payment-token";
const WAREHOUSE_TOKEN: &str = "test-warehouse-token";
const SECRET: &str = "test-payment-webhook-secret";

/// A stand-in for warehouse-service's stock ledger: every call succeeds with an empty object,
/// so a reservation reports no levels and confirm and release are no-ops.
async fn ledger() -> String {
    let app = axum::Router::new().fallback(|| async { Json(json!({})) });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

/// A seeded application with known service tokens and webhook secret, and a pool on its database.
async fn stack() -> Option<(axum::Router, sqlx::PgPool)> {
    stack_with(&[]).await
}

async fn stack_with(extra: &[(&str, &str)]) -> Option<(axum::Router, sqlx::PgPool)> {
    let url = ledger().await;
    let mut env = vec![
        ("WAREHOUSE_URL", url.as_str()),
        ("PAYMENT_SERVICE_TOKEN", PAYMENT_TOKEN),
        ("WAREHOUSE_SERVICE_TOKEN", WAREHOUSE_TOKEN),
        ("PAYMENT_WEBHOOK_SECRET", SECRET),
    ];
    env.extend_from_slice(extra);
    let (state, pool) = seeded_state(&env).await?;
    Some((routes::router(&state), pool))
}

/// An application whose database is unreachable: enough for everything decided before a query.
fn unreachable_app(extra: &[(&str, &str)]) -> axum::Router {
    // Port 20999 is in the project's range and nothing listens there.
    let mut vars = local_env("jdbc:postgresql://127.0.0.1:20999/none", extra);
    vars.insert(
        "SPRING_DATASOURCE_HIKARI_CONNECTION_TIMEOUT".into(),
        "300".into(),
    );
    common::app(vars)
}

/// `t=<t>,v1=<hex HMAC-SHA256 of "t.body">`, as payment-service signs.
fn sign(secret: &str, t: i64, body: &str) -> String {
    let mut mac = <Hmac<Sha256> as hmac::KeyInit>::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(format!("{t}.{body}").as_bytes());
    let hex: String = mac
        .finalize()
        .into_bytes()
        .iter()
        .fold(String::new(), |mut out, b| {
            use std::fmt::Write;
            let _ = write!(out, "{b:02x}");
            out
        });
    format!("t={t},v1={hex}")
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// A payment result post with an optional service token and signature header.
async fn post_payment(
    app: &axum::Router,
    order_id: i64,
    body: &str,
    token: Option<&str>,
    signature: Option<&str>,
) -> Reply {
    let mut builder = Request::builder()
        .method("POST")
        .uri(format!("/internal/v1/orders/{order_id}/payment"))
        .header("content-type", "application/json");
    if let Some(token) = token {
        builder = builder.header("x-service-token", token);
    }
    if let Some(signature) = signature {
        builder = builder.header("x-payment-signature", signature);
    }
    send(app, builder.body(Body::from(body.to_owned())).unwrap()).await
}

/// A payment result signed now with the configured secret.
async fn signed_payment(app: &axum::Router, order_id: i64, body: &str) -> Reply {
    let signature = sign(SECRET, now(), body);
    post_payment(app, order_id, body, Some(PAYMENT_TOKEN), Some(&signature)).await
}

/// A request with a JSON body and the given service token.
async fn internal_json(
    app: &axum::Router,
    method: &str,
    path: &str,
    token: &str,
    body: &str,
) -> Reply {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json")
        .header("x-service-token", token)
        .body(Body::from(body.to_owned()))
        .unwrap();
    send(app, request).await
}

fn body(reply: &Reply) -> Value {
    serde_json::from_slice(&reply.body).unwrap()
}

/// The order as payment-service reads it.
async fn internal_order(app: &axum::Router, order_id: i64) -> Value {
    let reply = request(
        app,
        "GET",
        &format!("/internal/v1/orders/{order_id}"),
        &[("x-service-token", PAYMENT_TOKEN)],
    )
    .await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    body(&reply)
}

/// A PENDING order of `client` placed through the cart and checkout: its id and the amount due
/// as the raw JSON number text.
async fn pending_order(app: &axum::Router, pool: &sqlx::PgPool) -> (i64, String) {
    let signin = send_json(
        app,
        "POST",
        "/api/v1/users/signin",
        None,
        r#"{"username":"client","password":"client"}"#,
    )
    .await;
    assert_eq!(signin.status, 200, "{}", signin.text());
    let token = json_field(&signin, "token");
    let product: i64 = sqlx::query_scalar(
        "SELECT id FROM products WHERE stock_quantity > 0 AND price > 0 ORDER BY id LIMIT 1",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    let added = send_json(
        app,
        "POST",
        "/api/v1/cart/items",
        Some(&token),
        &json!({"productId": product, "quantity": 1}).to_string(),
    )
    .await;
    assert!((200..300).contains(&added.status), "{}", added.text());
    let placed = send_json(
        app,
        "POST",
        "/api/v1/orders",
        Some(&token),
        r#"{"street":"Main 1","city":"Town","state":"State","zipCode":"12345","country":"US"}"#,
    )
    .await;
    assert_eq!(placed.status, 201, "{}", placed.text());
    let order = body(&placed);
    assert_eq!(order["status"], "PENDING");
    let id = order["id"].as_i64().unwrap();
    let due = internal_order(app, id).await["amountDue"].to_string();
    assert!(due.parse::<f64>().unwrap() > 0.0, "amount due {due}");
    (id, due)
}

fn result(request_id: &str, payment_id: &str, status: &str, amount: &str) -> String {
    format!(
        r#"{{"requestId":"{request_id}","paymentId":"{payment_id}","status":"{status}","amount":{amount},"currency":"USD"}}"#
    )
}

/// The order's `order_payments` as `(status, failure_code)`, oldest first.
async fn payments(pool: &sqlx::PgPool, order_id: i64) -> Vec<(String, Option<String>)> {
    sqlx::query_as(
        "SELECT status, failure_code FROM order_payments WHERE order_id = $1 ORDER BY id",
    )
    .bind(order_id)
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn event_types(pool: &sqlx::PgPool, order_id: i64) -> Vec<String> {
    sqlx::query_scalar("SELECT type FROM domain_events WHERE order_id = $1 ORDER BY sequence")
        .bind(order_id)
        .fetch_all(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn the_service_token_guard_and_the_signature_come_before_the_database() {
    let app = unreachable_app(&[
        ("PAYMENT_SERVICE_TOKEN", PAYMENT_TOKEN),
        ("WAREHOUSE_SERVICE_TOKEN", WAREHOUSE_TOKEN),
        ("PAYMENT_WEBHOOK_SECRET", SECRET),
    ]);
    let payload = result(
        "6f1c7a1e-0000-4000-8000-000000000001",
        "6f1c7a1e-0000-4000-8000-000000000002",
        "CAPTURED",
        "10.00",
    );
    let signature = sign(SECRET, now(), &payload);

    // Missing, wrong and another caller's token: 401 from the filter, before the signature.
    for token in [None, Some("nope"), Some(WAREHOUSE_TOKEN)] {
        let reply = post_payment(&app, 1, &payload, token, Some(&signature)).await;
        assert_eq!(reply.status, 401, "{token:?}: {}", reply.text());
        assert_eq!(json_field(&reply, "message"), "Invalid service token");
    }
    // Refunds are a warehouse path: the payment token is refused there.
    let refund = internal_json(
        &app,
        "POST",
        "/internal/v1/orders/1/refunds",
        PAYMENT_TOKEN,
        "{}",
    )
    .await;
    assert_eq!(refund.status, 401);
    assert_eq!(json_field(&refund, "message"), "Invalid service token");

    // Past the guard, a bad signature is refused without reading the order.
    let unsigned = post_payment(&app, 1, &payload, Some(PAYMENT_TOKEN), None).await;
    assert_eq!(unsigned.status, 401);
    assert_eq!(
        json_field(&unsigned, "message"),
        "Invalid payment signature"
    );

    // A disabled caller: the path answers 404 `Not found`.
    let disabled = unreachable_app(&[("PAYMENT_SERVICE_TOKEN", "")]);
    let reply = post_payment(&disabled, 1, &payload, Some("anything"), Some(&signature)).await;
    assert_eq!(reply.status, 404, "{}", reply.text());
    assert_eq!(json_field(&reply, "message"), "Not found");

    // A blank webhook secret rejects every result, even one signed with the blank secret.
    let no_secret = unreachable_app(&[
        ("PAYMENT_SERVICE_TOKEN", PAYMENT_TOKEN),
        ("PAYMENT_WEBHOOK_SECRET", ""),
    ]);
    let blank = sign("", now(), &payload);
    let reply = post_payment(&no_secret, 1, &payload, Some(PAYMENT_TOKEN), Some(&blank)).await;
    assert_eq!(reply.status, 401);
    assert_eq!(json_field(&reply, "message"), "Invalid payment signature");
}

#[tokio::test]
async fn a_signed_capture_pays_the_pending_order_once() {
    let Some((app, pool)) = stack().await else {
        return;
    };
    let (id, due) = pending_order(&app, &pool).await;
    let request_id = "6f1c7a1e-0000-4000-8000-0000000000a1";
    let payment_id = "6f1c7a1e-0000-4000-8000-0000000000b1";
    let payload = result(request_id, payment_id, "CAPTURED", &due);

    // Refused signatures: none, another secret, a tampered body, stale and future timestamps.
    let refused = [
        None,
        Some(sign("another-secret", now(), &payload)),
        Some(sign(SECRET, now(), &payload.replace("USD", "EUR"))),
        Some(sign(SECRET, now() - 400, &payload)),
        Some(sign(SECRET, now() + 400, &payload)),
        Some(format!("t={},v1=zz", now())),
        Some("v1=00".to_owned()),
    ];
    for signature in &refused {
        let reply = post_payment(
            &app,
            id,
            &payload,
            Some(PAYMENT_TOKEN),
            signature.as_deref(),
        )
        .await;
        assert_eq!(reply.status, 401, "{signature:?}: {}", reply.text());
        assert_eq!(json_field(&reply, "message"), "Invalid payment signature");
    }
    assert_eq!(internal_order(&app, id).await["status"], "PENDING");

    // Within the tolerance: two minutes old is accepted.
    let signature = sign(SECRET, now() - 120, &payload);
    let paid = post_payment(&app, id, &payload, Some(PAYMENT_TOKEN), Some(&signature)).await;
    assert_eq!(paid.status, 200, "{}", paid.text());
    assert_eq!(body(&paid), json!({"orderId": id, "orderStatus": "PAID"}));
    let order = internal_order(&app, id).await;
    assert_eq!(order["status"], "PAID");
    assert_eq!(order["fulfilmentState"], "NONE");
    assert_eq!(
        payments(&pool, id).await,
        vec![("CAPTURED".to_owned(), None)]
    );
    assert!(
        event_types(&pool, id)
            .await
            .contains(&"order.paid".to_owned())
    );

    // The same result again (signed afresh): the same answer, nothing recorded twice.
    let replay = signed_payment(&app, id, &payload).await;
    assert_eq!(replay.status, 200, "{}", replay.text());
    assert_eq!(body(&replay), json!({"orderId": id, "orderStatus": "PAID"}));
    let paid_events = event_types(&pool, id)
        .await
        .iter()
        .filter(|kind| *kind == "order.paid")
        .count();
    assert_eq!(paid_events, 1);
    let notifications: i64 =
        sqlx::query_scalar("SELECT count(*) FROM payment_notifications WHERE order_id = $1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(notifications, 1);

    // The request id with another payment: 409.
    let other_payment = result(
        request_id,
        "6f1c7a1e-0000-4000-8000-0000000000b2",
        "CAPTURED",
        &due,
    );
    let conflict = signed_payment(&app, id, &other_payment).await;
    assert_eq!(conflict.status, 409);
    assert_eq!(
        json_field(&conflict, "message"),
        "requestId already used with a different payment result"
    );
    // A second capture under a new request id: the order is no longer payable.
    let second = result(
        "6f1c7a1e-0000-4000-8000-0000000000a2",
        "6f1c7a1e-0000-4000-8000-0000000000b2",
        "CAPTURED",
        &due,
    );
    let again = signed_payment(&app, id, &second).await;
    assert_eq!(again.status, 409);
    assert_eq!(json_field(&again, "message"), "Order is not payable");
    assert_eq!(internal_order(&app, id).await["status"], "PAID");

    // An unknown order: 404 after the signature.
    let missing = signed_payment(
        &app,
        999_999,
        &result(
            "6f1c7a1e-0000-4000-8000-0000000000a3",
            "6f1c7a1e-0000-4000-8000-0000000000b3",
            "CAPTURED",
            "1.00",
        ),
    )
    .await;
    assert_eq!(missing.status, 404, "{}", missing.text());
}

#[tokio::test]
async fn results_that_do_not_bind_or_match_are_refused() {
    let Some((app, pool)) = stack().await else {
        return;
    };
    let (id, due) = pending_order(&app, &pool).await;

    let malformed = signed_payment(&app, id, "[]").await;
    assert_eq!(malformed.status, 400);
    assert_eq!(
        body(&malformed),
        json!({"body": "Malformed payment result"})
    );

    let incomplete = signed_payment(&app, id, r#"{"amount":-1,"currency":"usd"}"#).await;
    assert_eq!(incomplete.status, 400);
    let errors = body(&incomplete);
    for field in ["requestId", "paymentId", "status", "amount", "currency"] {
        assert!(errors.get(field).is_some(), "{field}: {errors}");
    }

    let payload = result(
        "6f1c7a1e-0000-4000-8000-0000000000c1",
        "6f1c7a1e-0000-4000-8000-0000000000d1",
        "CAPTURED",
        &due,
    );
    let wrong_type = Request::builder()
        .method("POST")
        .uri(format!("/internal/v1/orders/{id}/payment"))
        .header("content-type", "text/plain")
        .header("x-service-token", PAYMENT_TOKEN)
        .header("x-payment-signature", sign(SECRET, now(), &payload))
        .body(Body::from(payload))
        .unwrap();
    assert_eq!(send(&app, wrong_type).await.status, 415);

    // A captured amount that is not the amount due: 422, the order stays PENDING.
    let short = result(
        "6f1c7a1e-0000-4000-8000-0000000000c2",
        "6f1c7a1e-0000-4000-8000-0000000000d2",
        "CAPTURED",
        "0.01",
    );
    let mismatch = signed_payment(&app, id, &short).await;
    assert_eq!(mismatch.status, 422, "{}", mismatch.text());
    assert!(
        json_field(&mismatch, "message").starts_with("Payment amount 0.01 does not match"),
        "{}",
        mismatch.text()
    );
    assert_eq!(internal_order(&app, id).await["status"], "PENDING");
}

#[tokio::test]
async fn a_failed_result_leaves_the_order_pending_for_a_retry() {
    let Some((app, pool)) = stack().await else {
        return;
    };
    let (id, due) = pending_order(&app, &pool).await;

    let no_code = result(
        "6f1c7a1e-0000-4000-8000-0000000000e1",
        "6f1c7a1e-0000-4000-8000-0000000000f1",
        "FAILED",
        &due,
    );
    let refused = signed_payment(&app, id, &no_code).await;
    assert_eq!(refused.status, 400);
    assert_eq!(
        json_field(&refused, "message"),
        "failureCode is required for FAILED payments"
    );

    let failed = format!(
        r#"{{"requestId":"6f1c7a1e-0000-4000-8000-0000000000e2","paymentId":"6f1c7a1e-0000-4000-8000-0000000000f2","status":"FAILED","amount":{due},"failureCode":"card_declined"}}"#
    );
    let declined = signed_payment(&app, id, &failed).await;
    assert_eq!(declined.status, 200, "{}", declined.text());
    assert_eq!(
        body(&declined),
        json!({"orderId": id, "orderStatus": "PENDING"})
    );
    assert_eq!(internal_order(&app, id).await["status"], "PENDING");
    assert_eq!(
        payments(&pool, id).await,
        vec![("FAILED".to_owned(), Some("card_declined".to_owned()))]
    );

    // The same failure again: the same answer, one payment row, one `payment.failed`.
    let replay = signed_payment(&app, id, &failed).await;
    assert_eq!(replay.status, 200);
    assert_eq!(
        body(&replay),
        json!({"orderId": id, "orderStatus": "PENDING"})
    );
    assert_eq!(payments(&pool, id).await.len(), 1);
    let failures = event_types(&pool, id)
        .await
        .iter()
        .filter(|kind| *kind == "payment.failed")
        .count();
    assert_eq!(failures, 1);

    // A later successful attempt with a new payment pays the order.
    let captured = result(
        "6f1c7a1e-0000-4000-8000-0000000000e3",
        "6f1c7a1e-0000-4000-8000-0000000000f3",
        "CAPTURED",
        &due,
    );
    let paid = signed_payment(&app, id, &captured).await;
    assert_eq!(paid.status, 200, "{}", paid.text());
    assert_eq!(body(&paid)["orderStatus"], "PAID");
    assert_eq!(payments(&pool, id).await.len(), 2);
}

#[tokio::test]
async fn a_delivered_order_is_refunded_to_the_card_once() {
    let Some((app, pool)) = stack().await else {
        return;
    };
    let (id, due) = pending_order(&app, &pool).await;
    let refunds = format!("/internal/v1/orders/{id}/refunds");
    let refund = |request_id: &str, amount: &str| {
        format!(r#"{{"requestId":"{request_id}","amount":{amount},"reference":"RMA-1"}}"#)
    };
    let first = refund("6f1c7a1e-0000-4000-8000-000000000101", "1.00");

    // A PENDING order cannot be refunded.
    let early = internal_json(&app, "POST", &refunds, WAREHOUSE_TOKEN, &first).await;
    assert_eq!(early.status, 409);
    assert_eq!(
        json_field(&early, "message"),
        "Only delivered orders can be refunded; order is PENDING"
    );

    let captured = result(
        "6f1c7a1e-0000-4000-8000-000000000111",
        "6f1c7a1e-0000-4000-8000-000000000112",
        "CAPTURED",
        &due,
    );
    assert_eq!(signed_payment(&app, id, &captured).await.status, 200);
    for state in ["AWAITING_PICK", "PICKED", "PACKED", "SHIPPED", "DELIVERED"] {
        let moved = internal_json(
            &app,
            "PUT",
            &format!("/internal/v1/orders/{id}/fulfilment"),
            WAREHOUSE_TOKEN,
            &json!({ "state": state }).to_string(),
        )
        .await;
        assert_eq!(moved.status, 200, "{state}: {}", moved.text());
    }
    assert_eq!(internal_order(&app, id).await["status"], "DELIVERED");

    // A refund larger than the order: 409.
    let too_much = refund("6f1c7a1e-0000-4000-8000-000000000102", "999999.00");
    let over = internal_json(&app, "POST", &refunds, WAREHOUSE_TOKEN, &too_much).await;
    assert_eq!(over.status, 409);
    assert!(json_field(&over, "message").starts_with("Refund of "));

    let booked = internal_json(&app, "POST", &refunds, WAREHOUSE_TOKEN, &first).await;
    assert_eq!(booked.status, 200, "{}", booked.text());
    assert_eq!(body(&booked)["refundedAmount"].as_f64(), Some(1.0));
    assert_eq!(body(&booked)["status"], "DELIVERED");
    // The card is refunded first: one request for the amount, against the captured payment.
    let card: Vec<(String, String)> = sqlx::query_as(
        "SELECT amount::text, payment_id::text FROM card_refund_requests WHERE order_id = $1",
    )
    .bind(id)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        card,
        vec![(
            "1.00".to_owned(),
            "6f1c7a1e-0000-4000-8000-000000000112".to_owned()
        )]
    );
    assert!(
        event_types(&pool, id)
            .await
            .contains(&"card-refund.requested".to_owned())
    );

    // A replay returns the order unchanged; the request id with another amount is a conflict.
    let replay = internal_json(&app, "POST", &refunds, WAREHOUSE_TOKEN, &first).await;
    assert_eq!(replay.status, 200);
    assert_eq!(body(&replay)["refundedAmount"].as_f64(), Some(1.0));
    let changed = refund("6f1c7a1e-0000-4000-8000-000000000101", "2.00");
    let conflict = internal_json(&app, "POST", &refunds, WAREHOUSE_TOKEN, &changed).await;
    assert_eq!(conflict.status, 409);
    assert_eq!(
        json_field(&conflict, "message"),
        "requestId already used with a different refund"
    );
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM card_refund_requests WHERE order_id = $1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(count, 1);
}

/// The `ORDER_CANCELLED` email requests of an order, as `notification.requested` payloads.
async fn cancellation_emails(pool: &sqlx::PgPool, order_id: i64) -> Vec<Value> {
    let payloads: Vec<String> = sqlx::query_scalar(
        "SELECT payload FROM domain_events WHERE type = 'notification.requested' \
         AND payload::jsonb->>'template' = 'ORDER_CANCELLED' \
         AND payload::jsonb->'properties'->>'orderId' = $1 ORDER BY sequence",
    )
    .bind(order_id.to_string())
    .fetch_all(pool)
    .await
    .unwrap();
    payloads
        .iter()
        .map(|payload| serde_json::from_str(payload).unwrap())
        .collect()
}

#[tokio::test]
async fn cancelling_a_paid_order_emails_the_card_refund_once() {
    // Feed delivery, as deployed: the request is a `notification.requested` event.
    let Some((app, pool)) = stack_with(&[("NOTIFICATIONS_DELIVERY", "feed")]).await else {
        return;
    };
    let (id, due) = pending_order(&app, &pool).await;
    let captured = result(
        "6f1c7a1e-0000-4000-8000-000000000211",
        "6f1c7a1e-0000-4000-8000-000000000212",
        "CAPTURED",
        &due,
    );
    assert_eq!(signed_payment(&app, id, &captured).await.status, 200);
    let signin = send_json(
        &app,
        "POST",
        "/api/v1/users/signin",
        None,
        r#"{"username":"client","password":"client"}"#,
    )
    .await;
    let token = json_field(&signin, "token");
    let cancel = format!("/api/v1/orders/{id}/cancel");
    let auth = format!("Bearer {token}");
    let cancelled = request(&app, "POST", &cancel, &[("authorization", &auth)]).await;
    assert_eq!(cancelled.status, 200, "{}", cancelled.text());

    let emails = cancellation_emails(&pool, id).await;
    let [email] = emails.as_slice() else {
        panic!("one ORDER_CANCELLED request: {emails:?}");
    };
    let due = format!("{:.2}", due.parse::<f64>().unwrap());
    assert_eq!(
        email["properties"],
        json!({"orderId": id.to_string(), "reason": "CUSTOMER", "refundAmount": due, "currency": "USD"})
    );
    assert_eq!(email["template"], "ORDER_CANCELLED");
    assert!(
        event_types(&pool, id)
            .await
            .contains(&"card-refund.requested".to_owned())
    );

    // A second cancel is refused and asks for nothing more.
    let again = request(&app, "POST", &cancel, &[("authorization", &auth)]).await;
    assert_eq!(again.status, 400, "{}", again.text());
    assert_eq!(cancellation_emails(&pool, id).await.len(), 1);
}

#[tokio::test]
async fn with_email_delivery_a_cancellation_is_recorded_as_an_order_cancelled_email() {
    let Some((app, pool)) = stack().await else {
        return;
    };
    let (id, _) = pending_order(&app, &pool).await;
    let signin = send_json(
        &app,
        "POST",
        "/api/v1/users/signin",
        None,
        r#"{"username":"client","password":"client"}"#,
    )
    .await;
    let auth = format!("Bearer {}", json_field(&signin, "token"));
    let cancel = format!("/api/v1/orders/{id}/cancel");
    let cancelled = request(&app, "POST", &cancel, &[("authorization", &auth)]).await;
    assert_eq!(cancelled.status, 200, "{}", cancelled.text());

    // The email is rendered and recorded after the commit; the V30 constraint accepts it.
    let subject = format!("Order #{id} was cancelled");
    let mut recorded = Vec::new();
    for _ in 0..50 {
        recorded = sqlx::query_scalar::<_, String>(
            "SELECT type FROM email_event WHERE type = 'ORDER_CANCELLED' AND payload LIKE '%' || $1 || '%'",
        )
        .bind(&subject)
        .fetch_all(&pool)
        .await
        .unwrap();
        if !recorded.is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(recorded, vec!["ORDER_CANCELLED".to_owned()]);
    assert!(
        cancellation_emails(&pool, id).await.is_empty(),
        "no feed event in email mode"
    );
}
