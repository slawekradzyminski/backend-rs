//! The gift card and loyalty points applied to a cart (`CartTenderService`, `TenderSplit`,
//! `TenderCartSummaryContributor`, the `cart_tenders` table). Like a coupon they are checked
//! when applied, shown in the cart summary and checked again at checkout.

use rust_decimal::Decimal;
use sqlx::PgConnection;

use crate::catalog::local_now;
use crate::domain::DomainResult;
use crate::money;

use super::CartDto;
use super::gift_cards;
use super::loyalty;

/// A non-empty `cart_tenders` row: the gift card code and the requested points.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Selection {
    pub gift_card_code: Option<String>,
    pub points: Option<i64>,
}

/// `CartTenderService.selection`.
pub(crate) async fn selection(
    conn: &mut PgConnection,
    username: &str,
) -> DomainResult<Option<Selection>> {
    let row: Option<(Option<String>, Option<i64>)> =
        sqlx::query_as("SELECT gift_card_code, points FROM cart_tenders WHERE username = $1")
            .bind(username)
            .fetch_optional(&mut *conn)
            .await?;
    Ok(row
        .filter(|(code, points)| code.is_some() || points.is_some())
        .map(|(gift_card_code, points)| Selection {
            gift_card_code,
            points,
        }))
}

/// Sets the gift card (`Some`) or the points of the user's selection, creating the row.
pub(crate) async fn set_gift_card(
    conn: &mut PgConnection,
    username: &str,
    code: &str,
) -> DomainResult<()> {
    sqlx::query(
        "INSERT INTO cart_tenders (username, gift_card_code, updated_at) VALUES ($1, $2, $3) \
         ON CONFLICT (username) DO UPDATE SET gift_card_code = EXCLUDED.gift_card_code, \
         updated_at = EXCLUDED.updated_at",
    )
    .bind(username)
    .bind(code)
    .bind(local_now())
    .execute(&mut *conn)
    .await?;
    Ok(())
}

pub(crate) async fn set_points(
    conn: &mut PgConnection,
    username: &str,
    points: i64,
) -> DomainResult<()> {
    sqlx::query(
        "INSERT INTO cart_tenders (username, points, updated_at) VALUES ($1, $2, $3) \
         ON CONFLICT (username) DO UPDATE SET points = EXCLUDED.points, \
         updated_at = EXCLUDED.updated_at",
    )
    .bind(username)
    .bind(points)
    .bind(local_now())
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Clears one part of the selection; the row goes when nothing is left (`saveOrDelete`).
/// `column` is one of the callers' constant column names.
pub(crate) async fn clear_part(
    conn: &mut PgConnection,
    username: &str,
    column: &str,
) -> DomainResult<()> {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE cart_tenders SET {column} = NULL, updated_at = $2 WHERE username = $1"
    )))
    .bind(username)
    .bind(local_now())
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "DELETE FROM cart_tenders WHERE username = $1 AND gift_card_code IS NULL AND points IS NULL",
    )
    .bind(username)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// `TenderSplit`: how a total divides between the gift card, points and what is left to pay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Split {
    pub gift_card_amount: Option<Decimal>,
    pub points_redeemed: Option<i64>,
    pub points_amount: Option<Decimal>,
    pub amount_due: Decimal,
}

/// `TenderSplit.split`: the gift card pays first, then points; no part makes the amount due
/// negative. `gift_card_balance` is `None` without a gift card (zero when it cannot pay).
#[must_use]
pub(crate) fn split(
    total: Decimal,
    gift_card_balance: Option<Decimal>,
    points: Option<i64>,
) -> Split {
    let mut remaining = money::set_scale(total.max(Decimal::ZERO), 2);
    let gift_card_amount = gift_card_balance.map(|balance| {
        let amount = money::set_scale(balance.max(Decimal::ZERO).min(remaining), 2);
        remaining -= amount;
        amount
    });
    let (points_redeemed, points_amount) = match points {
        Some(points) => {
            let redeemed = points.max(0).min(loyalty::points_for(remaining));
            let amount = loyalty::value_of(redeemed);
            remaining -= amount;
            (Some(redeemed), Some(amount))
        }
        None => (None, None),
    };
    Split {
        gift_card_amount,
        points_redeemed,
        points_amount,
        amount_due: remaining,
    }
}

/// `TenderCartSummaryContributor`: the gift card and points in the cart summary. Without
/// either the cart is left as it is.
pub(crate) async fn contribute(
    conn: &mut PgConnection,
    username: &str,
    total: Decimal,
    cart: &mut CartDto,
) -> DomainResult<()> {
    let Some(selection) = selection(conn, username).await? else {
        return Ok(());
    };
    let balance = match &selection.gift_card_code {
        None => None,
        Some(code) => Some(
            gift_cards::find_by_code(conn, code)
                .await?
                .map_or(Decimal::ZERO, |card| card.usable_balance()),
        ),
    };
    let split = split(total, balance, selection.points);
    cart.gift_card_code = selection.gift_card_code;
    cart.gift_card_amount = split.gift_card_amount;
    cart.points_redeemed = split.points_redeemed;
    cart.points_amount = split.points_amount;
    cart.amount_due = Some(split.amount_due);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(text: &str) -> Decimal {
        text.parse().unwrap()
    }

    #[test]
    fn the_gift_card_pays_before_points() {
        let s = split(d("30.00"), Some(d("25.00")), Some(1000));
        assert_eq!(s.gift_card_amount, Some(d("25.00")));
        assert_eq!(s.points_redeemed, Some(500));
        assert_eq!(s.points_amount.unwrap().to_string(), "5.00");
        assert_eq!(s.amount_due.to_string(), "0.00");
        let s = split(d("30"), None, Some(100));
        assert_eq!(s.gift_card_amount, None);
        assert_eq!(s.amount_due.to_string(), "29.00");
        let s = split(d("10.00"), Some(d("0")), None);
        assert_eq!(s.gift_card_amount.unwrap().to_string(), "0.00");
        assert_eq!(s.amount_due.to_string(), "10.00");
    }
    #[test]
    fn points_cover_only_what_the_gift_card_left() {
        let s = split(d("10.00"), Some(d("4.00")), Some(100_000));
        assert_eq!(s.gift_card_amount, Some(d("4.00")));
        assert_eq!(s.points_redeemed, Some(600));
        assert_eq!(s.points_amount, Some(d("6.00")));
        assert_eq!(s.amount_due.to_string(), "0.00");
    }

    #[test]
    fn negative_inputs_are_clamped() {
        let s = split(d("-5"), Some(d("-1")), Some(-100));
        assert_eq!(s.gift_card_amount.unwrap().to_string(), "0.00");
        assert_eq!(s.points_redeemed, Some(0));
        assert_eq!(s.points_amount.unwrap().to_string(), "0.00");
        assert_eq!(s.amount_due.to_string(), "0.00");
    }

    #[test]
    fn totals_are_rounded_to_cents_first() {
        let s = split(d("10.005"), None, None);
        assert_eq!(
            s,
            Split {
                gift_card_amount: None,
                points_redeemed: None,
                points_amount: None,
                amount_due: d("10.01"),
            }
        );
        let s = split(d("10.00"), Some(d("100")), Some(500));
        assert_eq!(s.gift_card_amount.unwrap().to_string(), "10.00");
        assert_eq!(s.points_redeemed, Some(0));
        assert_eq!(s.amount_due.to_string(), "0.00");
        let s = split(d("1.00"), None, Some(50));
        assert_eq!(s.points_redeemed, Some(50));
        assert_eq!(s.amount_due.to_string(), "0.50");
    }
}
