//! The synchronous listeners of commerce events, run inside the publishing transaction so a failure
//! rolls the order change back too. Payment listeners run before tender listeners:
//!
//! * `order.created`: the gift card and points REDEEMED ledger rows, now that the order has an
//!   id.
//! * `order.cancelled`: the card refund of a captured payment, then the gift card and points
//!   restored and the earned points revoked.
//! * `refund.booked`: the refund split card first, then gift card and points, then the earned
//!   points revoked in proportion.

use rust_decimal::Decimal;
use sqlx::PgConnection;

use crate::cart::{gift_cards, loyalty};
use crate::domain::{DomainError, DomainResult};
use crate::events::{Effects, Event, Kind};
use crate::money;

use super::Order;
use super::payments;

pub(crate) async fn on_event(
    conn: &mut PgConnection,
    effects: &mut Effects,
    event: &Event,
) -> DomainResult<()> {
    let Some(order_id) = event.order_id else {
        return Ok(());
    };
    match event.kind {
        Kind::OrderCreated => {
            let order = order(conn, order_id).await?;
            if let (Some(code), Some(amount)) = (&order.gift_card_code, order.gift_card_amount) {
                gift_cards::record_redemption(conn, code, amount, order.id, &order.username)
                    .await?;
            }
            if order.points_redeemed.is_some() {
                loyalty::record_redemption(conn, &order).await?;
            }
        }
        Kind::OrderCancelled => {
            payments::refund_cancelled(conn, effects, event).await?;
            let order = order(conn, order_id).await?;
            if order.has_tenders() {
                restore_for_cancellation(conn, &order).await?;
            }
            loyalty::revoke_earned(
                conn,
                &order,
                &format!("cancel:order:{}", order.id),
                order.total_amount,
            )
            .await?;
        }
        Kind::RefundBooked => {
            let request_id = event
                .uuid("requestId")
                .ok_or_else(|| DomainError::Internal("refund.booked without a requestId".into()))?;
            payments::split_refund(conn, effects, event, request_id).await?;
            let order = order(conn, order_id).await?;
            loyalty::revoke_earned(
                conn,
                &order,
                &refund_reference(request_id),
                order.refunded_amount,
            )
            .await?;
        }
        _ => {}
    }
    Ok(())
}

async fn order(conn: &mut PgConnection, id: i64) -> DomainResult<Order> {
    super::find_with(conn, id, false, super::Items::Lazy)
        .await?
        .ok_or_else(|| DomainError::Internal(format!("order {id} of an event not found")))
}

/// `TenderRefundService.refundReference`.
pub(crate) fn refund_reference(request_id: uuid::Uuid) -> String {
    format!("refund:{request_id}")
}

/// What a cancellation gave back, as its listener recorded it under `cancel:order:{id}`.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct CancellationReturns {
    /// The card refund requested for a captured payment, with the payment's currency.
    pub card: Option<(Decimal, String)>,
    /// The amount put back on the order's gift card.
    pub gift_card: Option<Decimal>,
    /// The redeemed loyalty points put back.
    pub points: Option<i64>,
}

/// Reads what the `order.cancelled` listener refunded and restored for `order`.
pub(crate) async fn cancellation_returns(
    conn: &mut PgConnection,
    order: &Order,
) -> DomainResult<CancellationReturns> {
    let reference = format!("cancel:order:{}", order.id);
    let card: Option<(Decimal, String)> = sqlx::query_as(
        "SELECT r.amount, COALESCE((SELECT p.currency FROM order_payments p \
         WHERE p.payment_id = r.payment_id ORDER BY p.id LIMIT 1), 'USD') \
         FROM card_refund_requests r WHERE r.request_id = $1",
    )
    .bind(payments::cancellation_request_id(order.id))
    .fetch_optional(&mut *conn)
    .await?;
    let gift_card: Option<Decimal> = sqlx::query_scalar(
        "SELECT amount FROM gift_card_transactions \
         WHERE order_id = $1 AND type = 'RESTORED' AND reference = $2 LIMIT 1",
    )
    .bind(order.id)
    .bind(&reference)
    .fetch_optional(&mut *conn)
    .await?;
    let points: Option<i64> = sqlx::query_scalar(
        "SELECT points FROM loyalty_transactions \
         WHERE username = $1 AND type = 'RESTORED' AND reference = $2 LIMIT 1",
    )
    .bind(&order.username)
    .bind(&reference)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(CancellationReturns {
        card: card.filter(|(amount, _)| *amount > Decimal::ZERO),
        gift_card: gift_card.filter(|amount| *amount > Decimal::ZERO),
        points: points.filter(|points| *points > 0),
    })
}

/// `TenderRefundService.restoreForCancellation`: everything back, gift card first.
async fn restore_for_cancellation(conn: &mut PgConnection, order: &Order) -> DomainResult<()> {
    let paid = order.gift_card_amount.unwrap_or(Decimal::ZERO)
        + order.points_amount.unwrap_or(Decimal::ZERO);
    let reference = format!("cancel:order:{}", order.id);
    let remaining = money::set_scale(paid, 2);
    let gift_card = gift_cards::restore(conn, order, remaining, &reference).await?;
    let remaining = remaining - gift_card;
    loyalty::restore_redeemed(conn, order, loyalty::points_for(remaining), &reference).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refund_references_name_the_request() {
        assert_eq!(
            refund_reference(uuid::Uuid::nil()),
            "refund:00000000-0000-0000-0000-000000000000"
        );
    }
}
