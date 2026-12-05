//! Order status changes after checkout: the admin status change, cancellation by the customer, an
//! admin, the warehouse, reservation expiry or account erasure, the warehouse's fulfilment steps,
//! settling fully tendered orders and the reservation expiry job.
//!
//! Every change locks the order row, writes it with a new `updated_at` and publishes its event in
//! the same transaction; after-commit work runs once the caller committed.

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::Response;
use chrono::Utc;
use serde_json::{Map, Value};
use sqlx::PgConnection;

use crate::AppState;
use crate::body;
use crate::cart::coupons;
use crate::catalog::local_now;
use crate::domain::{DomainError, DomainResult};
use crate::error::{ApiError, ApiResult};
use crate::events::{self, Effects, Event, Kind};
use crate::money;
use crate::notifications::{self, Request};
use crate::params;
use crate::security::Principal;
use crate::users::caller;

use super::{Order, STATUSES};

/// `CancellationReason`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reason {
    Customer,
    Admin,
    ReservationExpired,
    Warehouse,
    AccountErasure,
}

impl Reason {
    fn name(self) -> &'static str {
        match self {
            Reason::Customer => "CUSTOMER",
            Reason::Admin => "ADMIN",
            Reason::ReservationExpired => "RESERVATION_EXPIRED",
            Reason::Warehouse => "WAREHOUSE",
            Reason::AccountErasure => "ACCOUNT_ERASURE",
        }
    }

    /// Whether the customer hears about the cancellation: not when their account is being
    /// erased, which must leave no new personal data behind.
    fn emailed(self) -> bool {
        self != Reason::AccountErasure
    }

    /// `actorFor`: the customer, except for expiry, which the system performs.
    fn actor_for(self, username: &str) -> String {
        if self == Reason::ReservationExpired {
            "system".to_owned()
        } else {
            username.to_owned()
        }
    }
}

/// `OrderStatus.canMoveTo`: forward only, DELIVERED and CANCELLED are terminal.
fn can_move(from: &str, to: &str) -> bool {
    // Bug mode B07.
    if crate::bugs::on(crate::bugs::Bug::B07) && from == "DELIVERED" && to == "SHIPPED" {
        return true;
    }
    match from {
        "PENDING" => to != "PENDING",
        "PAID" => matches!(to, "SHIPPED" | "DELIVERED" | "CANCELLED"),
        "SHIPPED" => to == "DELIVERED",
        _ => false,
    }
}

fn allows_customer_cancellation(state: &str) -> bool {
    matches!(state, "NONE" | "AWAITING_PICK")
}

fn allows_warehouse_cancellation(state: &str) -> bool {
    matches!(state, "AWAITING_PICK" | "PICKED")
}

fn blocks_manual_status_change(state: &str) -> bool {
    matches!(state, "AWAITING_PICK" | "PICKED" | "PACKED" | "SHIPPED")
}

/// `FulfilmentState.nextStep`.
fn next_step(state: &str) -> Option<&'static str> {
    match state {
        "NONE" => Some("AWAITING_PICK"),
        "AWAITING_PICK" => Some("PICKED"),
        "PICKED" => Some("PACKED"),
        "PACKED" => Some("SHIPPED"),
        "SHIPPED" => Some("DELIVERED"),
        _ => None,
    }
}

/// `FulfilmentState.impliedOrderStatus`.
fn implied_status(state: &str) -> Option<&'static str> {
    match state {
        "SHIPPED" => Some("SHIPPED"),
        "DELIVERED" => Some("DELIVERED"),
        _ => None,
    }
}

/// Writes the order's mutable columns with a new `updated_at` (`orderRepository.save`).
pub(crate) async fn save(conn: &mut PgConnection, order: &mut Order) -> DomainResult<()> {
    order.updated_at = local_now();
    sqlx::query(
        "UPDATE orders SET status = $2, inventory_state = $3, fulfilment_state = $4, \
         reservation_expires_at = $5, refunded_amount = $6, updated_at = $7 WHERE id = $1",
    )
    .bind(order.id)
    .bind(&order.status)
    .bind(&order.inventory_state)
    .bind(&order.fulfilment_state)
    .bind(order.reservation_expires_at)
    .bind(order.refunded_amount)
    .bind(order.updated_at)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// `OrderService.stockRestore`: `{orderId, actor, lines: [{productId, quantity}]}`, lines in
/// product id order.
fn stock_restore(order: &Order, actor: String) -> Map<String, Value> {
    let mut quantities = std::collections::BTreeMap::<i64, i32>::new();
    for item in &order.items {
        let total = quantities.entry(item.product_id).or_insert(0);
        *total = total.wrapping_add(item.quantity);
    }
    let lines: Vec<Value> = quantities
        .into_iter()
        .map(|(product_id, quantity)| {
            let mut line = Map::new();
            line.insert("productId".into(), Value::from(product_id));
            line.insert("quantity".into(), Value::from(quantity));
            Value::Object(line)
        })
        .collect();
    let mut data = Map::new();
    data.insert("orderId".into(), Value::from(order.id));
    data.insert("actor".into(), Value::String(actor));
    data.insert("lines".into(), Value::Array(lines));
    data
}

/// `releaseAndCancel`: releases the coupon, asks warehouse-service to put deducted stock back
/// (`stock.restore-requested`), cancels and publishes `order.cancelled` with the reason.
pub(crate) async fn release_and_cancel(
    conn: &mut PgConnection,
    effects: &mut Effects,
    order: &mut Order,
    reason: Reason,
) -> DomainResult<()> {
    coupons::release_redemption(conn, order.id).await?;
    let mut restore = None;
    if order.inventory_state == "DEDUCTED" {
        restore = Some(stock_restore(order, reason.actor_for(&order.username)));
        order.inventory_state = "RESTORED".into();
    }
    order.status = "CANCELLED".into();
    if order.fulfilment_state != "NONE" {
        order.fulfilment_state = "CANCELLED".into();
    }
    save(conn, order).await?;
    events::publish(
        conn,
        effects,
        Event::order(
            Kind::OrderCancelled,
            &order.facts(),
            [("reason", Value::String(reason.name().into()))],
        ),
    )
    .await?;
    if let Some(data) = restore {
        events::publish(
            conn,
            effects,
            Event::data(
                Kind::StockRestoreRequested,
                Some(&order.username),
                Some(order.id),
                data,
            ),
        )
        .await?;
    }
    Ok(())
}

/// [`release_and_cancel`] followed by the customer's `ORDER_CANCELLED` email, in the same
/// transaction (so in feed mode the request exists only if the cancellation committed).
pub(crate) async fn cancel_and_notify(
    state: &AppState,
    conn: &mut PgConnection,
    effects: &mut Effects,
    order: &mut Order,
    reason: Reason,
) -> DomainResult<()> {
    release_and_cancel(conn, effects, order, reason).await?;
    if reason.emailed() {
        notify_cancelled(state, conn, effects, order, reason).await?;
    }
    Ok(())
}

/// `ORDER_CANCELLED`: the order, the reason and what the cancellation listeners gave back (the
/// card refund, the gift card amount and the loyalty points restored). One per order.
async fn notify_cancelled(
    state: &AppState,
    conn: &mut PgConnection,
    effects: &mut Effects,
    order: &Order,
    reason: Reason,
) -> DomainResult<()> {
    let returned = super::listeners::cancellation_returns(conn, order).await?;
    let mut properties = vec![
        ("orderId", order.id.to_string()),
        ("reason", reason.name().to_owned()),
    ];
    if let Some((amount, currency)) = returned.card {
        properties.push(("refundAmount", money::set_scale(amount, 2).to_string()));
        properties.push(("currency", currency));
    }
    if let Some(amount) = returned.gift_card {
        properties.push(("giftCardAmount", money::set_scale(amount, 2).to_string()));
    }
    if let Some(points) = returned.points {
        properties.push(("pointsRestored", points.to_string()));
    }
    let request_id =
        crate::json::name_uuid_from_bytes(format!("order-cancelled:{}", order.id).as_bytes());
    notifications::request(
        state,
        conn,
        effects,
        Request::new(
            Some(request_id),
            &order.username,
            "ORDER_CANCELLED",
            &properties,
        ),
    )
    .await
}

/// `cancelLocked`: PENDING or PAID, not yet being packed.
async fn cancel_locked(
    state: &AppState,
    conn: &mut PgConnection,
    effects: &mut Effects,
    order: &mut Order,
    reason: Reason,
) -> DomainResult<()> {
    if order.status != "PENDING" && order.status != "PAID" {
        return Err(DomainError::Invalid(
            "Order cannot be cancelled in current status".into(),
        ));
    }
    if !allows_customer_cancellation(order.fulfilment()) {
        return Err(DomainError::Conflict(
            "Order is already being packed and cannot be cancelled".into(),
        ));
    }
    cancel_and_notify(state, conn, effects, order, reason).await
}

/// `updateOrderStatus` on a locked order.
pub(crate) async fn change_status(
    state: &AppState,
    conn: &mut PgConnection,
    effects: &mut Effects,
    order: &mut Order,
    status: &str,
) -> DomainResult<()> {
    if status == "CANCELLED" {
        return cancel_locked(state, conn, effects, order, Reason::Admin).await;
    }
    if blocks_manual_status_change(order.fulfilment()) {
        return Err(DomainError::Conflict(
            "Order is being fulfilled by the warehouse; use the warehouse endpoints".into(),
        ));
    }
    if order.status == status {
        return Ok(());
    }
    if !can_move(&order.status, status) {
        return Err(DomainError::Invalid(format!(
            "Cannot change order status from {} to {status}",
            order.status
        )));
    }
    status.clone_into(&mut order.status);
    save(conn, order).await?;
    if let Some(kind) = Kind::reaching(status) {
        events::publish(conn, effects, Event::order(kind, &order.facts(), [])).await?;
    }
    Ok(())
}

/// The root `OrderStatus` of `PUT /api/v1/orders/{id}/status`.
fn bind_status(headers: &HeaderMap, bytes: &[u8]) -> ApiResult<&'static str> {
    let value = body::read_root(headers, bytes)?;
    body::enumeration(&value, "", &STATUSES)
        .map_err(|_| {
            ApiError::Unreadable(
                "error".into(),
                format!("Request body must be one of: {}", STATUSES.join(", ")),
            )
        })?
        .ok_or_else(|| ApiError::Unreadable("error".into(), body::MISSING.into()))
}

/// A transaction holding the lock of one order, with its after-commit work.
struct Locked {
    tx: sqlx::Transaction<'static, sqlx::Postgres>,
    order: Order,
    effects: Effects,
}

impl Locked {
    /// Locks the order (404 `Order not found`).
    async fn begin(state: &AppState, id: i64) -> DomainResult<Self> {
        let mut tx = state.pool.begin().await?;
        let order = super::get(&mut tx, id, true).await?;
        Ok(Locked {
            tx,
            order,
            effects: Effects::default(),
        })
    }

    /// Commits, runs the after-commit work and returns the order as it was written.
    async fn commit(self, state: &AppState) -> DomainResult<Order> {
        self.tx.commit().await?;
        self.effects.run(state).await;
        Ok(self.order)
    }
}

/// `PUT /api/v1/orders/{id}/status` (admin).
pub(crate) async fn update_status(
    State(state): State<AppState>,
    uri: Uri,
    headers: HeaderMap,
    bytes: Bytes,
) -> ApiResult<Response> {
    let id = super::order_id(&uri)?;
    let status = bind_status(&headers, &bytes)?;
    let order = set_status(&state, id, status).await?;
    super::respond(&headers, StatusCode::OK, &order)
}

/// `OrderService.updateOrderStatus`.
pub(crate) async fn set_status(state: &AppState, id: i64, status: &str) -> DomainResult<Order> {
    let mut locked = Locked::begin(state, id).await?;
    change_status(
        state,
        &mut locked.tx,
        &mut locked.effects,
        &mut locked.order,
        status,
    )
    .await?;
    locked.commit(state).await
}

/// `POST /api/v1/orders/{id}/cancel`.
pub(crate) async fn cancel(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    uri: Uri,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let id = super::order_id(&uri)?;
    let user = caller(&principal)?;
    let admin = user.is_admin();
    let username = user.username.clone();
    let order = cancel_by(&state, id, &username, admin).await?;
    super::respond(&headers, StatusCode::OK, &order)
}

/// `OrderService.cancelOrder` for a caller (admins may cancel any order).
pub(crate) async fn cancel_by(
    state: &AppState,
    id: i64,
    username: &str,
    admin: bool,
) -> DomainResult<Order> {
    let mut locked = Locked::begin(state, id).await?;
    if !admin && locked.order.username != username {
        return Err(DomainError::Forbidden(
            "You cannot cancel someone else's order".into(),
        ));
    }
    let reason = if admin {
        Reason::Admin
    } else {
        Reason::Customer
    };
    cancel_locked(
        state,
        &mut locked.tx,
        &mut locked.effects,
        &mut locked.order,
        reason,
    )
    .await?;
    locked.commit(state).await
}

/// `expire`: cancels with `RESERVATION_EXPIRED` and publishes `order.reservation-expired`.
async fn expire(
    state: &AppState,
    conn: &mut PgConnection,
    effects: &mut Effects,
    order: &mut Order,
) -> DomainResult<()> {
    let expired_at = order.reservation_expires_at;
    cancel_and_notify(state, conn, effects, order, Reason::ReservationExpired).await?;
    let mut data = Map::new();
    data.insert("orderId".into(), Value::from(order.id));
    data.insert(
        "expiredAt".into(),
        expired_at.map_or(Value::Null, |at| Value::String(events::utc_millis(at))),
    );
    data.insert("totalAmount".into(), events::decimal(order.total_amount));
    events::publish(
        conn,
        effects,
        Event::data(
            Kind::OrderReservationExpired,
            Some(&order.username),
            Some(order.id),
            data,
        ),
    )
    .await
}

/// `POST /api/v1/admin/orders/{id}/expire-reservation`: ends the reservation now and expires it.
pub(crate) async fn expire_reservation(
    State(state): State<AppState>,
    uri: Uri,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let id = params::long_segment(&uri, 5, "id")?;
    let mut locked = Locked::begin(&state, id).await?;
    if locked.order.status != "PENDING" {
        return Err(DomainError::Conflict(format!(
            "Only PENDING orders hold a reservation; order is {}",
            locked.order.status
        ))
        .into());
    }
    locked.order.reservation_expires_at = Some(events::truncate_millis(Utc::now()));
    expire(
        &state,
        &mut locked.tx,
        &mut locked.effects,
        &mut locked.order,
    )
    .await?;
    let order = locked.commit(&state).await?;
    super::respond(&headers, StatusCode::OK, &order)
}

/// `applyFulfilmentState`: only the next forward step; repeating the current one is a no-op.
pub(crate) async fn apply_fulfilment(
    state: &AppState,
    id: i64,
    target: Option<&str>,
) -> DomainResult<Order> {
    let Some(target) = target.filter(|t| !matches!(*t, "NONE" | "CANCELLED")) else {
        return Err(DomainError::Invalid(
            "Fulfilment state must be one of AWAITING_PICK, PICKED, PACKED, SHIPPED, DELIVERED; \
             use warehouse-cancel to cancel"
                .into(),
        ));
    };
    let mut locked = Locked::begin(state, id).await?;
    let (conn, effects, order) = (&mut *locked.tx, &mut locked.effects, &mut locked.order);
    {
        let current = order.fulfilment().to_owned();
        if current == target {
            return locked.commit(state).await;
        }
        if next_step(&current) != Some(target) {
            return Err(DomainError::Conflict(format!(
                "Cannot change fulfilment state from {current} to {target}"
            )));
        }
        if target == "AWAITING_PICK" && order.status != "PAID" {
            return Err(DomainError::Conflict(format!(
                "Only PAID orders can be released to the warehouse; order is {}",
                order.status
            )));
        }
        target.clone_into(&mut order.fulfilment_state);
        let implied = implied_status(target);
        if let Some(status) = implied {
            status.clone_into(&mut order.status);
        }
        save(conn, order).await?;
        if let Some(kind) = implied.and_then(Kind::reaching) {
            events::publish(conn, effects, Event::order(kind, &order.facts(), [])).await?;
        }
    }
    locked.commit(state).await
}

/// `cancelForWarehouse`: PAID orders waiting for or finished picking.
pub(crate) async fn cancel_for_warehouse(state: &AppState, id: i64) -> DomainResult<Order> {
    let mut locked = Locked::begin(state, id).await?;
    let order = &locked.order;
    if order.status != "PAID" || !allows_warehouse_cancellation(order.fulfilment()) {
        return Err(DomainError::Conflict(format!(
            "Order cannot be cancelled by the warehouse in status {} with fulfilment state {}",
            order.status,
            order.fulfilment()
        )));
    }
    cancel_and_notify(
        state,
        &mut locked.tx,
        &mut locked.effects,
        &mut locked.order,
        Reason::Warehouse,
    )
    .await?;
    locked.commit(state).await
}

/// `cancelOpenOrdersForErasure`: every PENDING or PAID order of the user, locked in id order,
/// cancelled through the usual path (the warehouse state is not checked).
pub(crate) async fn cancel_open_for_erasure(
    conn: &mut PgConnection,
    effects: &mut Effects,
    username: &str,
) -> DomainResult<()> {
    let ids: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM orders WHERE username = $1 ORDER BY id FOR NO KEY UPDATE",
    )
    .bind(username)
    .fetch_all(&mut *conn)
    .await?;
    for id in ids {
        let mut order = super::get_with(conn, id, super::Items::Lazy).await?;
        if order.status == "PENDING" || order.status == "PAID" {
            release_and_cancel(conn, effects, &mut order, Reason::AccountErasure).await?;
        }
    }
    Ok(())
}

/// `TenderSettlementService.settleIfFullyTendered` (after the checkout committed, in its own
/// transaction): PENDING orders the gift card and points cover completely become PAID.
pub(crate) async fn settle_if_fully_tendered(state: &AppState, id: i64) -> DomainResult<bool> {
    let mut tx = state.pool.begin().await?;
    let Some(mut order) = super::find(&mut tx, id, true).await? else {
        return Ok(false);
    };
    if order.status != "PENDING" || !order.has_tenders() || !order.amount_due().is_zero() {
        return Ok(false);
    }
    let mut effects = Effects::default();
    change_status(state, &mut tx, &mut effects, &mut order, "PAID").await?;
    tx.commit().await?;
    effects.run(state).await;
    Ok(true)
}

const EXPIRY_BATCH_SIZE: i64 = 50;

/// `ReservationExpiryJob.expireDue`: up to 50 due orders, earliest first, each in its own
/// transaction under `FOR NO KEY UPDATE SKIP LOCKED`.
pub(crate) async fn expire_due(state: &AppState) -> DomainResult<usize> {
    let due: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM orders WHERE status = 'PENDING' AND reservation_expires_at <= $1 \
         ORDER BY reservation_expires_at ASC, id ASC LIMIT $2",
    )
    .bind(Utc::now())
    .bind(EXPIRY_BATCH_SIZE)
    .fetch_all(&state.pool)
    .await?;
    let mut expired = 0;
    for id in due {
        match expire_if_due(state, id).await {
            Ok(true) => expired += 1,
            Ok(false) => {}
            Err(error) => tracing::warn!(
                "Could not expire the reservation of order {id}; retrying on the next run: {error}"
            ),
        }
    }
    if expired > 0 {
        tracing::info!("Expired the stock reservation of {expired} order(s)");
    }
    Ok(expired)
}

/// `expireIfDue`: true when this call expired the order.
async fn expire_if_due(state: &AppState, id: i64) -> DomainResult<bool> {
    let mut tx = state.pool.begin().await?;
    let locked: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM orders WHERE id = $1 AND status = 'PENDING' \
         AND reservation_expires_at <= $2 FOR NO KEY UPDATE SKIP LOCKED",
    )
    .bind(id)
    .bind(Utc::now())
    .fetch_optional(&mut *tx)
    .await?;
    if locked.is_none() {
        return Ok(false);
    }
    let mut order = super::get_with(&mut tx, id, super::Items::Lazy).await?;
    let mut effects = Effects::default();
    expire(state, &mut tx, &mut effects, &mut order).await?;
    tx.commit().await?;
    effects.run(state).await;
    Ok(true)
}

/// The scheduled expiry (`orders.reservation.expiry-job.*`).
pub(crate) fn start_expiry_job(state: &AppState) {
    let config = &state.config.reservation;
    if !config.expiry_job_enabled {
        return;
    }
    let (initial, interval) = (config.expiry_job_initial_delay, config.expiry_job_interval);
    let state = state.clone();
    tokio::spawn(async move {
        tokio::time::sleep(initial).await;
        loop {
            if let Err(error) = expire_due(&state).await {
                tracing::warn!("Reservation expiry run failed: {error}");
            }
            tokio::time::sleep(interval).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bug_mode_b07_allows_delivered_back_to_shipped() {
        assert!(!can_move("DELIVERED", "SHIPPED"));
        crate::bugs::with_mode(true, || {
            assert!(can_move("DELIVERED", "SHIPPED"));
            assert!(!can_move("DELIVERED", "PAID"));
            assert!(!can_move("SHIPPED", "PAID"));
            assert!(!can_move("CANCELLED", "SHIPPED"));
        });
    }

    #[test]
    fn statuses_only_move_forward() {
        assert!(can_move("PENDING", "DELIVERED"));
        assert!(!can_move("PENDING", "PENDING"));
        assert!(can_move("PAID", "CANCELLED"));
        assert!(!can_move("SHIPPED", "PAID"));
        assert!(!can_move("CANCELLED", "PAID"));
        assert_eq!(next_step("PACKED"), Some("SHIPPED"));
        assert_eq!(next_step("DELIVERED"), None);
        assert_eq!(Reason::ReservationExpired.actor_for("u"), "system");
    }
    use crate::orders::tests::order;

    #[test]
    fn the_status_matrix() {
        let allowed: Vec<(&str, &str)> = STATUSES
            .iter()
            .flat_map(|from| STATUSES.iter().map(move |to| (*from, *to)))
            .filter(|(from, to)| can_move(from, to))
            .collect();
        assert_eq!(
            allowed,
            [
                ("PENDING", "PAID"),
                ("PENDING", "SHIPPED"),
                ("PENDING", "DELIVERED"),
                ("PENDING", "CANCELLED"),
                ("PAID", "SHIPPED"),
                ("PAID", "DELIVERED"),
                ("PAID", "CANCELLED"),
                ("SHIPPED", "DELIVERED"),
            ]
        );
        assert!(!can_move("UNKNOWN", "PAID"));
    }

    #[test]
    fn fulfilment_states_gate_cancellations_and_manual_changes() {
        let states = [
            "NONE",
            "AWAITING_PICK",
            "PICKED",
            "PACKED",
            "SHIPPED",
            "DELIVERED",
        ];
        let pick = |check: fn(&str) -> bool| -> Vec<&str> {
            states
                .iter()
                .copied()
                .filter(|state| check(state))
                .collect()
        };
        assert_eq!(
            pick(allows_customer_cancellation),
            ["NONE", "AWAITING_PICK"]
        );
        assert_eq!(
            pick(allows_warehouse_cancellation),
            ["AWAITING_PICK", "PICKED"]
        );
        assert_eq!(
            pick(blocks_manual_status_change),
            ["AWAITING_PICK", "PICKED", "PACKED", "SHIPPED"]
        );
    }

    #[test]
    fn fulfilment_moves_one_step_at_a_time() {
        let mut state = "NONE";
        let mut path = vec![state];
        while let Some(next) = next_step(state) {
            state = next;
            path.push(state);
        }
        assert_eq!(
            path,
            [
                "NONE",
                "AWAITING_PICK",
                "PICKED",
                "PACKED",
                "SHIPPED",
                "DELIVERED"
            ]
        );
        assert_eq!(next_step("CANCELLED"), None);
        assert_eq!(implied_status("SHIPPED"), Some("SHIPPED"));
        assert_eq!(implied_status("DELIVERED"), Some("DELIVERED"));
        assert_eq!(implied_status("PACKED"), None);
    }

    #[test]
    fn reasons_and_actors() {
        let names: Vec<&str> = [
            Reason::Customer,
            Reason::Admin,
            Reason::ReservationExpired,
            Reason::Warehouse,
            Reason::AccountErasure,
        ]
        .into_iter()
        .map(Reason::name)
        .collect();
        assert_eq!(
            names,
            [
                "CUSTOMER",
                "ADMIN",
                "RESERVATION_EXPIRED",
                "WAREHOUSE",
                "ACCOUNT_ERASURE"
            ]
        );
        assert_eq!(Reason::Admin.actor_for("boss"), "boss");
        assert_eq!(Reason::Warehouse.actor_for("w"), "w");
    }

    #[test]
    fn stock_restores_merge_lines_by_product() {
        let mut order = order();
        let mut extra = order.items[0].clone();
        extra.quantity = 5;
        order.items.push(extra);
        let data = stock_restore(&order, "client".into());
        assert_eq!(
            serde_json::Value::Object(data).to_string(),
            r#"{"orderId":10,"actor":"client","lines":[{"productId":3,"quantity":1},{"productId":7,"quantity":7}]}"#
        );
    }

    #[test]
    fn status_bodies_are_a_bare_enum_value() {
        let bind = |json: &str| {
            let mut headers = HeaderMap::new();
            headers.insert(
                axum::http::header::CONTENT_TYPE,
                axum::http::HeaderValue::from_static("application/json"),
            );
            bind_status(&headers, json.as_bytes())
        };
        assert_eq!(bind(r#""SHIPPED""#).unwrap(), "SHIPPED");
        assert_eq!(bind("1").unwrap(), "PAID");
        assert_eq!(
            bind(r#""shipped""#),
            Err(ApiError::Unreadable(
                "error".into(),
                "Request body must be one of: PENDING, PAID, SHIPPED, DELIVERED, CANCELLED".into()
            ))
        );
        assert_eq!(
            bind("null"),
            Err(ApiError::Unreadable("error".into(), body::MISSING.into()))
        );
    }
}
