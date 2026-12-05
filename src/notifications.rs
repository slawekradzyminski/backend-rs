//! Customer notifications.
//!
//! A business transaction asks for a customer email with [`request`]. With
//! `notifications.delivery=email` the email is rendered and queued after the commit, in its own
//! transaction ([`deliver`]); with `feed` a `notification.requested` feed event for the
//! notification-service is recorded inside the business transaction instead, so it exists if
//! and only if the change that caused it committed. A request with a `requestId` gets a feed
//! event id derived from it, so a repeated request records nothing new.

use std::collections::BTreeMap;

use serde_json::{Map, Value};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::AppState;
use crate::config::NotificationDelivery;
use crate::domain::{DomainError, DomainResult};
use crate::email::EmailDto;
use crate::events::{self, AfterCommit, Effects, Event, Kind};
use crate::users::store::{self, UserRow};

const DEFAULT_CURRENCY: &str = "USD";

/// `CustomerNotificationRequestedEvent`. Properties keep the order they were given in.
#[derive(Debug, Clone)]
#[expect(clippy::struct_field_names, reason = "the event's field names")]
pub(crate) struct Request {
    pub request_id: Option<Uuid>,
    pub username: String,
    pub template: &'static str,
    pub properties: Vec<(String, String)>,
}

impl Request {
    #[must_use]
    pub(crate) fn new(
        request_id: Option<Uuid>,
        username: &str,
        template: &'static str,
        properties: &[(&str, String)],
    ) -> Self {
        Request {
            request_id,
            username: username.to_owned(),
            template,
            properties: properties
                .iter()
                .map(|(k, v)| ((*k).to_owned(), v.clone()))
                .collect(),
        }
    }
}

fn property<'a>(properties: &'a [(String, String)], name: &str) -> Option<&'a str> {
    properties
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
}

fn feed_mode(state: &AppState) -> bool {
    matches!(
        state.config.notification_delivery,
        NotificationDelivery::Feed
    )
}

/// `CustomerEmailRenderer.REQUIRED_PROPERTIES`.
fn required(template: &str) -> Option<&'static [&'static str]> {
    Some(match template {
        "ORDER_SHIPPED" | "SHIPMENT_OUT_FOR_DELIVERY" | "SHIPMENT_DELIVERY_FAILED" => {
            &["orderId", "carrier", "trackingNumber"]
        }
        "ORDER_DELIVERED" => &["orderId"],
        "ORDER_CANCELLED" => &["orderId", "reason"],
        "RETURN_UPDATED" => &["returnId", "orderId", "status"],
        "BACK_IN_STOCK" => &["productId", "productName"],
        "PAYMENT_RECEIVED" => &["orderId", "amount"],
        "PAYMENT_FAILED" => &["orderId", "failureCode"],
        "LOYALTY_POINTS_EARNED" => &["points", "balance"],
        "GIFT_CARD_ISSUED" => &["code", "amount"],
        _ => return None,
    })
}

/// `String.isBlank`.
fn blank(value: Option<&str>) -> bool {
    value.is_none_or(crate::validation::is_blank)
}

/// `CustomerEmailRenderer.validate`.
pub(crate) fn validate(template: &str, properties: &[(String, String)]) -> DomainResult<()> {
    let Some(names) = required(template) else {
        return Err(DomainError::Invalid(format!(
            "No customer email template {template}"
        )));
    };
    for name in names {
        if blank(property(properties, name)) {
            return Err(DomainError::Invalid(format!(
                "properties.{name} is required for {template}"
            )));
        }
    }
    Ok(())
}

/// `CustomerEmailRenderer.render`: subject and text, with `username` added to the properties.
pub(crate) fn render(
    user: &UserRow,
    template: &'static str,
    source: &[(String, String)],
) -> DomainResult<EmailDto> {
    validate(template, source)?;
    let mut properties: Vec<(String, String)> = source.to_vec();
    match properties.iter_mut().find(|(key, _)| key == "username") {
        Some(entry) => entry.1.clone_from(&user.username),
        None => properties.push(("username".into(), user.username.clone())),
    }
    let get = |name: &str| property(&properties, name).unwrap_or("").to_owned();
    let username = &user.username;
    let order_id = get("orderId");
    let currency = || {
        let currency = property(&properties, "currency");
        if blank(currency) {
            DEFAULT_CURRENCY.to_owned()
        } else {
            currency.unwrap_or_default().to_owned()
        }
    };
    let (subject, message) = match template {
        "ORDER_SHIPPED" => (
            format!("Order #{order_id} has shipped"),
            format!(
                "Hi {username},\n\nYour order #{order_id} is on its way with {}. Tracking number: {}.",
                get("carrier"),
                get("trackingNumber")
            ),
        ),
        "ORDER_DELIVERED" => (
            format!("Order #{order_id} was delivered"),
            format!(
                "Hi {username},\n\nYour order #{order_id} was delivered. You can now review the products and request a return within 30 days."
            ),
        ),
        "ORDER_CANCELLED" => {
            let because = cancellation_cause(&get("reason"));
            let mut returns = vec![if blank(property(&properties, "refundAmount")) {
                " Nothing was charged to your card; a card payment still being processed will be voided."
                    .to_owned()
            } else {
                format!(
                    " We are refunding {} {} to your card; it may take a few days to appear.",
                    get("refundAmount"),
                    currency()
                )
            }];
            if !blank(property(&properties, "giftCardAmount")) {
                returns.push(format!(
                    " {} {DEFAULT_CURRENCY} is back on your gift card.",
                    get("giftCardAmount")
                ));
            }
            if !blank(property(&properties, "pointsRestored")) {
                returns.push(format!(
                    " {} loyalty points are back in your account.",
                    get("pointsRestored")
                ));
            }
            let returns = returns.concat();
            (
                format!("Order #{order_id} was cancelled"),
                format!(
                    "Hi {username},\n\nYour order #{order_id} was cancelled{because}.{returns}"
                ),
            )
        }
        "RETURN_UPDATED" => {
            let return_id = get("returnId");
            let status = get("status");
            let refund = if blank(property(&properties, "refundAmount")) {
                String::new()
            } else {
                format!(" Refund: {}.", get("refundAmount"))
            };
            let note = if blank(property(&properties, "note")) {
                String::new()
            } else {
                format!(" Note: {}", get("note"))
            };
            (
                format!("Return #{return_id} is {status}"),
                format!(
                    "Hi {username},\n\nYour return #{return_id} for order #{order_id} is now {status}.{refund}{note}"
                ),
            )
        }
        "BACK_IN_STOCK" => {
            let name = get("productName");
            (
                format!("{name} is back in stock"),
                format!(
                    "Hi {username},\n\n{name} from your wishlist is available again. Order soon, stock is limited."
                ),
            )
        }
        "PAYMENT_RECEIVED" => (
            format!("Payment received for order #{order_id}"),
            format!(
                "Hi {username},\n\nWe received your payment of {} {} for order #{order_id}. We will let you know when it ships.",
                get("amount"),
                currency()
            ),
        ),
        "PAYMENT_FAILED" => {
            let reason = if blank(property(&properties, "failureMessage")) {
                get("failureCode")
            } else {
                get("failureMessage")
            };
            (
                format!("Payment for order #{order_id} failed"),
                format!(
                    "Hi {username},\n\nThe payment for order #{order_id} failed: {reason}. Your order is still waiting for payment, so you can try again with another card."
                ),
            )
        }
        "SHIPMENT_OUT_FOR_DELIVERY" => (
            format!("Order #{order_id} is out for delivery"),
            format!(
                "Hi {username},\n\nYour order #{order_id} is out for delivery with {} today. Tracking number: {}.",
                get("carrier"),
                get("trackingNumber")
            ),
        ),
        "SHIPMENT_DELIVERY_FAILED" => (
            format!("Delivery of order #{order_id} failed"),
            format!(
                "Hi {username},\n\n{} could not deliver your order #{order_id}. The courier will try again. Tracking number: {}.",
                get("carrier"),
                get("trackingNumber")
            ),
        ),
        "LOYALTY_POINTS_EARNED" => {
            let points = get("points");
            let for_order = if blank(property(&properties, "orderId")) {
                String::new()
            } else {
                format!(" for order #{order_id}")
            };
            (
                format!("You earned {points} loyalty points"),
                format!(
                    "Hi {username},\n\nYou earned {points} loyalty points{for_order}. Your balance is now {} points.",
                    get("balance")
                ),
            )
        }
        "GIFT_CARD_ISSUED" => (
            "Your gift card is ready".to_owned(),
            format!(
                "Hi {username},\n\nA gift card worth {} {} was issued to you. Code: {}. Enter it at checkout to use it.",
                get("amount"),
                currency(),
                get("code")
            ),
        ),
        _ => {
            return Err(DomainError::Invalid(format!(
                "No customer email template {template}"
            )));
        }
    };
    Ok(EmailDto {
        to: Some(user.email.clone()),
        subject: Some(subject),
        message: Some(message),
        template: Some(template.to_owned()),
        properties: properties.into_iter().map(|(k, v)| (k, Some(v))).collect(),
    })
}

/// Why an `ORDER_CANCELLED` order was cancelled, as the end of "Your order #1 was cancelled".
fn cancellation_cause(reason: &str) -> &'static str {
    match reason {
        "CUSTOMER" => " at your request",
        "ADMIN" => " by our team",
        "RESERVATION_EXPIRED" => " because it was not paid in time",
        "WAREHOUSE" => " because we could not fulfil it",
        _ => "",
    }
}

/// Publishes a [`Request`] in `conn`'s transaction: in feed mode the `notification.requested`
/// event is recorded now (`NotificationFeedRecorder`); otherwise the email goes out after commit.
pub(crate) async fn request(
    state: &AppState,
    conn: &mut PgConnection,
    effects: &mut Effects,
    request: Request,
) -> DomainResult<()> {
    if !feed_mode(state) {
        effects.push(AfterCommit::Notify(request));
        return Ok(());
    }
    let Some(user) = store::find_by_username(&mut *conn, &request.username).await? else {
        tracing::warn!(
            "No user {} for the {} notification; nothing recorded",
            request.username,
            request.template
        );
        return Ok(());
    };
    record(
        conn,
        effects,
        &user,
        request.template,
        &request.properties,
        request.request_id,
    )
    .await?;
    Ok(())
}

/// `NotificationFeedRecorder.eventIdFor`.
#[must_use]
fn event_id_for(request_id: Uuid) -> Uuid {
    crate::json::name_uuid_from_bytes(format!("notification.requested:{request_id}").as_bytes())
}

/// `NotificationFeedRecorder.recipientName`: "First Last", otherwise the username.
fn recipient_name(user: &UserRow) -> String {
    let first = user
        .first_name
        .as_deref()
        .map_or("", crate::validation::trim_controls);
    let last = user
        .last_name
        .as_deref()
        .map_or("", crate::validation::trim_controls);
    let name = format!("{first} {last}");
    let name = crate::validation::trim_controls(&name);
    if name.is_empty() {
        user.username.clone()
    } else {
        name.to_owned()
    }
}

/// `NotificationFeedRecorder.record`: one `notification.requested` event; false when one with
/// the same request id was already recorded.
pub(crate) async fn record(
    conn: &mut PgConnection,
    effects: &mut Effects,
    user: &UserRow,
    template: &'static str,
    properties: &[(String, String)],
    request_id: Option<Uuid>,
) -> DomainResult<bool> {
    validate(template, properties)?;
    let event_id = request_id.map_or_else(Uuid::new_v4, event_id_for);
    if request_id.is_some() && events::exists(conn, event_id).await? {
        return Ok(false);
    }
    let sorted: BTreeMap<&str, Value> = properties
        .iter()
        .map(|(k, v)| (k.as_str(), Value::String(v.clone())))
        .collect();
    let mut data = Map::new();
    data.insert(
        "requestId".into(),
        Value::String(request_id.unwrap_or(event_id).to_string()),
    );
    data.insert("template".into(), Value::String(template.to_owned()));
    data.insert("recipientEmail".into(), Value::String(user.email.clone()));
    data.insert("recipientName".into(), Value::String(recipient_name(user)));
    data.insert(
        "properties".into(),
        Value::Object(sorted.into_iter().map(|(k, v)| (k.to_owned(), v)).collect()),
    );
    let event = Event::with_id(
        event_id,
        Kind::NotificationRequested,
        Some(&user.username),
        None,
        data,
    );
    events::publish(conn, effects, event).await?;
    Ok(true)
}

/// `CommerceNotificationListener.onCustomerNotificationRequested` (email mode, after commit, in
/// a new transaction): renders the email and queues it.
pub(crate) async fn deliver(state: &AppState, request: Request) {
    let result: DomainResult<()> = async {
        let mut tx = state.pool.begin().await?;
        let Some(user) = store::find_by_username(&mut tx, &request.username).await? else {
            return Ok(());
        };
        let email = render(&user, request.template, &request.properties)?;
        let queued = send(state, &mut tx, &user, &email, request.request_id).await;
        tx.commit().await?;
        if let Some((id, email)) = queued {
            state
                .emails
                .schedule(id, email, state.config.artemis.email_destination.clone());
        }
        Ok(())
    }
    .await;
    if let Err(error) = result {
        tracing::error!(
            "Could not queue {} email for {}: {error}",
            request.template,
            request.username
        );
    }
}

/// `EmailService.sendEmail` with a request id: the email event in `conn`'s transaction; the
/// caller schedules the send after commit. Failures are logged (`send`'s catch).
async fn send(
    state: &AppState,
    conn: &mut PgConnection,
    user: &UserRow,
    email: &EmailDto,
    request_id: Option<Uuid>,
) -> Option<(Option<i32>, EmailDto)> {
    // A savepoint, so a duplicate request id does not abort the surrounding transaction.
    let outcome: DomainResult<Option<i32>> = async {
        let mut savepoint = sqlx::Acquire::begin(&mut *conn).await?;
        let id = state
            .emails
            .record_queued(
                &mut savepoint,
                user.id,
                email,
                &state.config.artemis.email_destination,
                request_id,
            )
            .await?;
        savepoint.commit().await?;
        Ok(id)
    }
    .await;
    match outcome {
        Ok(Some(id)) => Some((Some(id), email.clone())),
        Ok(None) => {
            tracing::info!(
                "Not sending {} email: user {} was deleted",
                email.template.as_deref().unwrap_or("null"),
                user.username
            );
            None
        }
        Err(error) => {
            tracing::error!(
                "Could not queue {} email for {}: {error}",
                email.template.as_deref().unwrap_or("null"),
                user.username
            );
            None
        }
    }
}

/// `CommerceNotificationListener.onStockReplenished` (after commit, new transaction): every
/// watcher of the product with `notifyWhenAvailable` gets a back-in-stock email (or feed event)
/// and its `last_notified_at` set.
pub(crate) async fn back_in_stock(state: &AppState, product_id: i64) {
    let result: DomainResult<()> = async {
        let mut tx = state.pool.begin().await?;
        let product: Option<(i64, String)> =
            sqlx::query_as("SELECT id, name FROM products WHERE id = $1")
                .bind(product_id)
                .fetch_optional(&mut *tx)
                .await?;
        let Some((id, name)) = product else {
            return Ok(());
        };
        let watchers: Vec<(i64, String)> = sqlx::query_as(
            "SELECT id, username FROM wishlist_items \
             WHERE product_id = $1 AND notify_when_available = true",
        )
        .bind(id)
        .fetch_all(&mut *tx)
        .await?;
        let now = crate::catalog::local_now();
        let mut effects = Effects::default();
        let mut queued = Vec::new();
        let properties = vec![
            ("productId".to_owned(), id.to_string()),
            ("productName".to_owned(), name.clone()),
        ];
        for (watcher, username) in &watchers {
            if let Some(user) = store::find_by_username(&mut tx, username).await? {
                if feed_mode(state) {
                    record(
                        &mut tx,
                        &mut effects,
                        &user,
                        "BACK_IN_STOCK",
                        &properties,
                        None,
                    )
                    .await?;
                } else {
                    let email = render(&user, "BACK_IN_STOCK", &properties)?;
                    if let Some(sent) = send(state, &mut tx, &user, &email, None).await {
                        queued.push(sent);
                    }
                }
            }
            sqlx::query("UPDATE wishlist_items SET last_notified_at = $2 WHERE id = $1")
                .bind(watcher)
                .bind(now)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        for (id, email) in queued {
            state
                .emails
                .schedule(id, email, state.config.artemis.email_destination.clone());
        }
        effects.run(state).await;
        Ok(())
    }
    .await;
    if let Err(error) = result {
        tracing::error!(
            "Could not send the back-in-stock notifications of product {product_id}: {error}"
        );
    }
}

/// Whether an email with this request id was recorded (`EmailEventService.isRecorded`).
pub(crate) async fn email_recorded(
    conn: &mut PgConnection,
    request_id: Uuid,
) -> DomainResult<bool> {
    Ok(
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM email_event WHERE request_id = $1)")
            .bind(request_id)
            .fetch_one(&mut *conn)
            .await?,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user() -> UserRow {
        UserRow {
            id: 1,
            username: "client".into(),
            email: "c@example.com".into(),
            password: None,
            first_name: Some(" Ann ".into()),
            last_name: None,
            chat_system_prompt: None,
            tool_system_prompt: None,
            token_version: 0,
            roles: vec![],
        }
    }

    #[test]
    fn renders_the_templates() {
        let email = render(
            &user(),
            "PAYMENT_RECEIVED",
            &[
                ("orderId".into(), "7".into()),
                ("amount".into(), "10.00".into()),
            ],
        )
        .unwrap();
        assert_eq!(
            email.subject.as_deref(),
            Some("Payment received for order #7")
        );
        assert_eq!(
            email.message.as_deref(),
            Some(
                "Hi client,\n\nWe received your payment of 10.00 USD for order #7. We will let you know when it ships."
            )
        );
        assert_eq!(email.properties.last().unwrap().0, "username");
        assert_eq!(recipient_name(&user()), "Ann");
        assert_eq!(
            validate("ORDER_SHIPPED", &[("orderId".into(), "1".into())]).unwrap_err(),
            DomainError::Invalid("properties.carrier is required for ORDER_SHIPPED".into())
        );
        assert_eq!(
            validate("GENERIC", &[]).unwrap_err(),
            DomainError::Invalid("No customer email template GENERIC".into())
        );
    }

    fn props(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    fn texts(template: &'static str, pairs: &[(&str, &str)]) -> (String, String) {
        let email = render(&user(), template, &props(pairs)).unwrap();
        (email.subject.unwrap(), email.message.unwrap())
    }

    #[test]
    fn every_template_requires_its_properties() {
        let full = props(&[
            ("orderId", "1"),
            ("carrier", "DHL"),
            ("trackingNumber", "T"),
            ("returnId", "2"),
            ("status", "APPROVED"),
            ("productId", "3"),
            ("productName", "Mug"),
            ("amount", "5.00"),
            ("failureCode", "DECLINED"),
            ("points", "10"),
            ("balance", "20"),
            ("code", "GC-1"),
            ("reason", "CUSTOMER"),
        ]);
        for template in [
            "ORDER_SHIPPED",
            "ORDER_DELIVERED",
            "RETURN_UPDATED",
            "BACK_IN_STOCK",
            "PAYMENT_RECEIVED",
            "PAYMENT_FAILED",
            "SHIPMENT_OUT_FOR_DELIVERY",
            "SHIPMENT_DELIVERY_FAILED",
            "LOYALTY_POINTS_EARNED",
            "GIFT_CARD_ISSUED",
            "ORDER_CANCELLED",
        ] {
            assert!(validate(template, &full).is_ok(), "{template}");
            for name in required(template).unwrap() {
                let without: Vec<(String, String)> =
                    full.iter().filter(|(k, _)| k != name).cloned().collect();
                assert_eq!(
                    validate(template, &without).unwrap_err(),
                    DomainError::Invalid(format!("properties.{name} is required for {template}")),
                );
                let blanked: Vec<(String, String)> = full
                    .iter()
                    .map(|(k, v)| (k.clone(), if k == name { " \t".into() } else { v.clone() }))
                    .collect();
                assert!(validate(template, &blanked).is_err(), "{template} {name}");
            }
        }
        assert!(validate("order_shipped", &full).is_err());
    }

    #[test]
    fn the_first_missing_property_is_reported() {
        assert_eq!(
            validate("RETURN_UPDATED", &[]).unwrap_err(),
            DomainError::Invalid("properties.returnId is required for RETURN_UPDATED".into())
        );
    }

    #[test]
    fn shipping_texts_name_carrier_and_tracking() {
        let shipping = [
            ("orderId", "9"),
            ("carrier", "UPS"),
            ("trackingNumber", "1Z"),
        ];
        assert_eq!(
            texts("ORDER_SHIPPED", &shipping),
            (
                "Order #9 has shipped".into(),
                "Hi client,\n\nYour order #9 is on its way with UPS. Tracking number: 1Z.".into()
            )
        );
        assert_eq!(
            texts("SHIPMENT_OUT_FOR_DELIVERY", &shipping).0,
            "Order #9 is out for delivery"
        );
        assert_eq!(
            texts("SHIPMENT_DELIVERY_FAILED", &shipping).1,
            "Hi client,\n\nUPS could not deliver your order #9. The courier will try again. Tracking number: 1Z."
        );
        assert_eq!(
            texts("ORDER_DELIVERED", &[("orderId", "9")]).0,
            "Order #9 was delivered"
        );
    }

    #[test]
    fn optional_parts_appear_only_with_text() {
        let base = [("returnId", "4"), ("orderId", "9"), ("status", "REFUNDED")];
        assert_eq!(
            texts("RETURN_UPDATED", &base),
            (
                "Return #4 is REFUNDED".into(),
                "Hi client,\n\nYour return #4 for order #9 is now REFUNDED.".into()
            )
        );
        let mut extra = base.to_vec();
        extra.extend([("refundAmount", "12.00"), ("note", "Thanks")]);
        assert_eq!(
            texts("RETURN_UPDATED", &extra).1,
            "Hi client,\n\nYour return #4 for order #9 is now REFUNDED. Refund: 12.00. Note: Thanks"
        );
        let mut blank_extra = base.to_vec();
        blank_extra.extend([("refundAmount", " "), ("note", "")]);
        assert_eq!(
            texts("RETURN_UPDATED", &blank_extra),
            texts("RETURN_UPDATED", &base)
        );
        assert_eq!(
            texts(
                "LOYALTY_POINTS_EARNED",
                &[("points", "5"), ("balance", "15")]
            )
            .1,
            "Hi client,\n\nYou earned 5 loyalty points. Your balance is now 15 points."
        );
        assert_eq!(
            texts(
                "LOYALTY_POINTS_EARNED",
                &[("points", "5"), ("balance", "15"), ("orderId", "3")]
            )
            .1,
            "Hi client,\n\nYou earned 5 loyalty points for order #3. Your balance is now 15 points."
        );
    }

    #[test]
    fn cancellation_texts_name_the_cause_and_what_goes_back() {
        assert_eq!(
            texts(
                "ORDER_CANCELLED",
                &[("orderId", "8"), ("reason", "CUSTOMER")]
            ),
            (
                "Order #8 was cancelled".into(),
                "Hi client,\n\nYour order #8 was cancelled at your request. Nothing was charged to your card; a card payment still being processed will be voided.".into()
            )
        );
        assert_eq!(
            texts(
                "ORDER_CANCELLED",
                &[
                    ("orderId", "8"),
                    ("reason", "ADMIN"),
                    ("refundAmount", "30.00"),
                    ("currency", "EUR"),
                    ("giftCardAmount", "10.00"),
                    ("pointsRestored", "500"),
                ]
            )
            .1,
            "Hi client,\n\nYour order #8 was cancelled by our team. We are refunding 30.00 EUR to your card; it may take a few days to appear. 10.00 USD is back on your gift card. 500 loyalty points are back in your account."
        );
        let cause = |reason| texts("ORDER_CANCELLED", &[("orderId", "8"), ("reason", reason)]).1;
        assert!(
            cause("RESERVATION_EXPIRED").contains("cancelled because it was not paid in time.")
        );
        assert!(cause("WAREHOUSE").contains("cancelled because we could not fulfil it."));
        assert!(cause("OTHER").contains("order #8 was cancelled. Nothing"));
        assert!(
            texts(
                "ORDER_CANCELLED",
                &[
                    ("orderId", "8"),
                    ("reason", "ADMIN"),
                    ("refundAmount", "5.00")
                ]
            )
            .1
            .contains("refunding 5.00 USD to your card")
        );
    }

    #[test]
    fn payment_failures_prefer_the_message_over_the_code() {
        assert_eq!(
            texts(
                "PAYMENT_FAILED",
                &[("orderId", "1"), ("failureCode", "DECLINED")]
            )
            .1,
            "Hi client,\n\nThe payment for order #1 failed: DECLINED. Your order is still waiting for payment, so you can try again with another card."
        );
        assert!(
            texts(
                "PAYMENT_FAILED",
                &[
                    ("orderId", "1"),
                    ("failureCode", "X"),
                    ("failureMessage", "Card expired")
                ]
            )
            .1
            .contains("failed: Card expired.")
        );
    }

    #[test]
    fn currencies_default_to_usd() {
        assert!(
            texts("GIFT_CARD_ISSUED", &[("code", "GC"), ("amount", "50.00")])
                .1
                .contains("worth 50.00 USD was issued")
        );
        assert!(
            texts(
                "GIFT_CARD_ISSUED",
                &[("code", "GC"), ("amount", "50.00"), ("currency", "EUR")]
            )
            .1
            .contains("worth 50.00 EUR was issued")
        );
        assert!(
            texts(
                "PAYMENT_RECEIVED",
                &[("orderId", "1"), ("amount", "1"), ("currency", " ")]
            )
            .1
            .contains("1 USD")
        );
        assert_eq!(
            texts(
                "BACK_IN_STOCK",
                &[("productId", "1"), ("productName", "Mug")]
            )
            .0,
            "Mug is back in stock"
        );
    }

    #[test]
    fn the_username_property_is_overwritten_in_place() {
        let email = render(
            &user(),
            "ORDER_DELIVERED",
            &props(&[("username", "mallory"), ("orderId", "1")]),
        )
        .unwrap();
        assert_eq!(
            email.properties,
            vec![
                ("username".to_owned(), Some("client".to_owned())),
                ("orderId".to_owned(), Some("1".to_owned())),
            ]
        );
        assert_eq!(email.to.as_deref(), Some("c@example.com"));
        assert_eq!(email.template.as_deref(), Some("ORDER_DELIVERED"));
    }

    #[test]
    fn recipient_names_join_trimmed_parts() {
        let mut row = user();
        row.first_name = None;
        assert_eq!(recipient_name(&row), "client");
        row.last_name = Some(" Smith ".into());
        assert_eq!(recipient_name(&row), "Smith");
        row.first_name = Some("Ann".into());
        assert_eq!(recipient_name(&row), "Ann Smith");
        row.first_name = Some("  ".into());
        row.last_name = Some("\t".into());
        assert_eq!(recipient_name(&row), "client");
    }

    #[test]
    fn event_ids_are_stable_per_request() {
        let request = Uuid::parse_str("123e4567-e89b-12d3-a456-426614174000").unwrap();
        assert_eq!(event_id_for(request), event_id_for(request));
        assert_ne!(event_id_for(request), event_id_for(Uuid::nil()));
        assert_eq!(event_id_for(request).get_version_num(), 3);
        let built = Request::new(
            Some(request),
            "u",
            "ORDER_DELIVERED",
            &[("orderId", "1".into())],
        );
        assert_eq!(built.properties, props(&[("orderId", "1")]));
    }

    #[test]
    fn a_no_break_space_is_not_blank() {
        assert!(validate("ORDER_DELIVERED", &props(&[("orderId", "\u{00A0}")])).is_ok());
    }
}
