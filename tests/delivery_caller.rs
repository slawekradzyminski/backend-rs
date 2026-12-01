//! The internal API seen by delivery-service's token: the JWK set, the event feed and order
//! details, and nothing else.

mod common;

use common::{request, seeded_app};

#[tokio::test]
async fn the_delivery_token_reads_keys_events_and_orders_only() {
    let Some(app) = seeded_app(&[("DELIVERY_SERVICE_TOKEN", "local-delivery-token")]).await else {
        return;
    };
    let delivery = [("x-service-token", "local-delivery-token")];
    for path in [
        "/internal/v1/jwks.json",
        "/internal/v1/events",
        "/internal/v1/orders/999999",
    ] {
        let reply = request(&app, "GET", path, &delivery).await;
        // Past the service-token filter: not its 401, and not its 404 for a disabled caller.
        assert_ne!(reply.status, 401, "{path}: {}", reply.text());
        assert!(
            !reply.text().contains("\"Not found\""),
            "{path}: {}",
            reply.text()
        );
    }
    assert_eq!(
        request(&app, "GET", "/internal/v1/jwks.json", &delivery)
            .await
            .status,
        200
    );
    assert_eq!(
        request(&app, "GET", "/internal/v1/events", &delivery)
            .await
            .status,
        200
    );
    // Only GET is mapped on the order path; every other internal endpoint refuses the token.
    let write = request(&app, "PUT", "/internal/v1/orders/1/fulfilment", &delivery).await;
    assert_eq!(write.status, 401);
    let payment = request(&app, "POST", "/internal/v1/orders/1/payment", &delivery).await;
    assert_eq!(payment.status, 401);
    let inventory = request(&app, "GET", "/internal/v1/inventory/levels", &delivery).await;
    assert_eq!(inventory.status, 401);
    let delete = request(&app, "DELETE", "/internal/v1/orders/1", &delivery).await;
    assert_eq!(delete.status, 405);
}
