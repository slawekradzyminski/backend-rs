//! Customer notifications (`CustomerNotificationRequestedEvent`, `CustomerEmailRenderer`,
//! `NotificationFeedRecorder`, `CommerceNotificationListener`).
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
#[expect(
    clippy::struct_field_names,
    reason = "the Java record's component names"
)]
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
    value.is_none_or(|text| text.chars().all(char::is_whitespace))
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
        .map_or("", crate::validation::java_trim);
    let last = user
        .last_name
        .as_deref()
        .map_or("", crate::validation::java_trim);
    let name = format!("{first} {last}");
    let name = crate::validation::java_trim(&name);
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
    fn renders_the_java_texts() {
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
}
