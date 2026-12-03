//! Gift cards: issuing, disabling, the customers' balance check and applying a card to the cart.
//! Every balance change writes one `gift_card_transactions` row. Checkout spends cards ([`debit`]);
//! cancellations and refunds restore them ([`restore`]).

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::Response;
use chrono::NaiveDateTime;
use rand::RngExt;
use regex::Regex;
use rust_decimal::Decimal;
use serde::Serialize;
use sqlx::{PgConnection, Row};

use crate::AppState;
use crate::body;
use crate::catalog::{PageDto, local_date_time, local_now, optional_local_date_time};
use crate::decimal::ScaledDecimal;
use crate::domain::{DomainError, DomainResult};
use crate::error::{ApiError, ApiResult};
use crate::money;
use crate::params::{self, Query};
use crate::ratelimit::{Client, GIFT_CARD_ENDPOINT};
use crate::routing::{Access, Routes};
use crate::security::Principal;
use crate::users::{caller, json, json_status};
use crate::validation::{Violations, has_text, trim_controls};

const ADMIN_BASE: &str = "/api/v1/admin/gift-cards";
const LOOKUP_BASE: &str = "/api/v1/gift-cards";
const CART_PATH: &str = "/api/v1/cart/gift-card";
const ALPHABET: &[u8] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789";
const STATUSES: [&str; 4] = ["ACTIVE", "REDEEMED", "EXPIRED", "DISABLED"];
const CODE_ATTEMPTS: usize = 5;
const AMOUNT_RANGE: &str = "Gift card amount must be between 1.00 and 1000.00";

pub(crate) fn routes(routes: &mut Routes) {
    use Access::{Admin, Authenticated};
    let one = format!("{ADMIN_BASE}/{{code}}");
    routes
        .route(Method::POST, ADMIN_BASE, Admin, issue)
        .route(Method::GET, ADMIN_BASE, Admin, list)
        .route(Method::GET, &one, Admin, admin_get)
        .route(Method::POST, &format!("{one}/disable"), Admin, disable)
        .route(
            Method::GET,
            &format!("{LOOKUP_BASE}/{{code}}"),
            Authenticated,
            lookup,
        )
        .route(Method::PUT, CART_PATH, Authenticated, apply)
        .route(Method::DELETE, CART_PATH, Authenticated, remove);
}

/// A `gift_cards` row (`GiftCardEntity`).
#[derive(Debug, Clone)]
pub(crate) struct GiftCard {
    pub id: i64,
    pub code: String,
    pub initial_amount: Decimal,
    pub balance: Decimal,
    pub expires_at: Option<NaiveDateTime>,
    pub disabled_at: Option<NaiveDateTime>,
    pub recipient_username: Option<String>,
    pub note: Option<String>,
    pub created_by: String,
    pub created_at: NaiveDateTime,
    pub updated_at: NaiveDateTime,
}

const COLUMNS: &str = "id, code, initial_amount, balance, expires_at, disabled_at, \
     recipient_username, note, created_by, created_at, updated_at";

impl GiftCard {
    fn from_row(row: &sqlx::postgres::PgRow) -> Result<Self, sqlx::Error> {
        Ok(GiftCard {
            id: row.try_get("id")?,
            code: row.try_get("code")?,
            initial_amount: row.try_get("initial_amount")?,
            balance: row.try_get("balance")?,
            expires_at: row.try_get("expires_at")?,
            disabled_at: row.try_get("disabled_at")?,
            recipient_username: row.try_get("recipient_username")?,
            note: row.try_get("note")?,
            created_by: row.try_get("created_by")?,
            created_at: row.try_get("created_at")?,
            updated_at: row.try_get("updated_at")?,
        })
    }

    /// `GiftCardService.statusOf`: disabled, then expired, then empty, otherwise active.
    #[must_use]
    pub(crate) fn status(&self) -> &'static str {
        if self.disabled_at.is_some() {
            "DISABLED"
        } else if self
            .expires_at
            .is_some_and(|expires| local_now() >= expires)
        {
            "EXPIRED"
        } else if self.balance <= Decimal::ZERO {
            "REDEEMED"
        } else {
            "ACTIVE"
        }
    }

    /// `usableBalance`: what checkout may spend, zero unless the card is active.
    #[must_use]
    pub(crate) fn usable_balance(&self) -> Decimal {
        if self.status() == "ACTIVE" {
            self.balance
        } else {
            Decimal::ZERO
        }
    }

    /// `evaluate`: why the card cannot pay now.
    #[must_use]
    pub(crate) fn failure(&self) -> Option<DomainError> {
        match self.status() {
            "DISABLED" => Some(DomainError::Invalid("Gift card is disabled".into())),
            "EXPIRED" => Some(DomainError::Invalid("Gift card has expired".into())),
            "REDEEMED" => Some(DomainError::Conflict(
                "Gift card has no remaining balance".into(),
            )),
            _ => None,
        }
    }
}

/// A new random code, `GC-XXXX-XXXX-XXXX` over [`ALPHABET`].
fn generate_code() -> String {
    let mut rng = rand::rng();
    let mut code = String::from("GC");
    for _ in 0..3 {
        code.push('-');
        for _ in 0..4 {
            code.push(char::from(ALPHABET[rng.random_range(0..ALPHABET.len())]));
        }
    }
    code
}

fn format_pattern() -> &'static Regex {
    static PATTERN: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    PATTERN.get_or_init(|| {
        let group = "[ABCDEFGHJKMNPQRSTUVWXYZ23456789]{4}";
        Regex::new(&format!("^GC-{group}-{group}-{group}$")).expect("a valid pattern")
    })
}

/// `wellFormed`: the trimmed, upper-cased code, or 400 when it does not look like a code.
fn well_formed(raw: &str) -> DomainResult<String> {
    let code = trim_controls(raw).to_uppercase();
    // Bug mode B12.
    let code = if crate::bugs::on(crate::bugs::Bug::B12) {
        trim_controls(raw).to_owned()
    } else {
        code
    };
    if format_pattern().is_match(&code) {
        Ok(code)
    } else {
        Err(DomainError::Invalid(
            "Gift card code must look like GC-XXXX-XXXX-XXXX".into(),
        ))
    }
}

fn not_found() -> DomainError {
    DomainError::NotFound("Gift card not found".into())
}

/// `findByCode`.
pub(crate) async fn find_by_code(
    conn: &mut PgConnection,
    code: &str,
) -> DomainResult<Option<GiftCard>> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM gift_cards WHERE code = $1"
    )))
    .bind(code)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(row.as_ref().map(GiftCard::from_row).transpose()?)
}

/// `findByCodeForUpdate`.
async fn lock_by_code(conn: &mut PgConnection, code: &str) -> DomainResult<Option<GiftCard>> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM gift_cards WHERE code = $1 FOR NO KEY UPDATE"
    )))
    .bind(code)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(row.as_ref().map(GiftCard::from_row).transpose()?)
}

const CHECKOUT_FAILURE: &str = "Applied gift card is no longer valid: ";

/// `GiftCardService.lockForCheckout`: the cart's card, locked and checked again (409).
pub(crate) async fn lock_for_checkout(
    conn: &mut PgConnection,
    code: &str,
) -> DomainResult<GiftCard> {
    let card = lock_by_code(conn, code)
        .await?
        .ok_or_else(|| DomainError::Conflict(format!("{CHECKOUT_FAILURE}Gift card not found")))?;
    if let Some(failure) = card.failure() {
        return Err(DomainError::Conflict(format!(
            "{CHECKOUT_FAILURE}{failure}"
        )));
    }
    Ok(card)
}

async fn set_balance(
    conn: &mut PgConnection,
    card: &mut GiftCard,
    balance: Decimal,
) -> DomainResult<()> {
    card.balance = balance;
    sqlx::query("UPDATE gift_cards SET balance = $2, updated_at = $3 WHERE id = $1")
        .bind(card.id)
        .bind(balance)
        .bind(local_now())
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// `GiftCardService.debit`: takes `amount` from a card locked for checkout.
pub(crate) async fn debit(
    conn: &mut PgConnection,
    card: &mut GiftCard,
    amount: Decimal,
) -> DomainResult<()> {
    if amount <= Decimal::ZERO || amount > card.balance {
        return Err(DomainError::IllegalArgument(format!(
            "Cannot debit {amount} from a balance of {}",
            card.balance
        )));
    }
    let balance = card.balance - amount;
    set_balance(conn, card, balance).await
}

/// `GiftCardService.orderReference`.
fn order_reference(order_id: i64) -> String {
    format!("order:{order_id}")
}

async fn record_for_order(
    conn: &mut PgConnection,
    card: &GiftCard,
    kind: &str,
    amount: Decimal,
    order_id: i64,
    reference: &str,
    actor: Option<&str>,
) -> DomainResult<()> {
    sqlx::query(
        "INSERT INTO gift_card_transactions (gift_card_id, type, amount, balance_after, order_id, \
         reference, actor, created_at) VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
    )
    .bind(card.id)
    .bind(kind)
    .bind(amount)
    .bind(card.balance)
    .bind(order_id)
    .bind(reference)
    .bind(actor)
    .bind(local_now())
    .execute(&mut *conn)
    .await?;
    Ok(())
}

async fn transaction_amount(
    conn: &mut PgConnection,
    card_id: i64,
    kind: &str,
    reference: &str,
) -> DomainResult<Option<Decimal>> {
    Ok(sqlx::query_scalar(
        "SELECT amount FROM gift_card_transactions \
         WHERE gift_card_id = $1 AND type = $2 AND reference = $3 LIMIT 1",
    )
    .bind(card_id)
    .bind(kind)
    .bind(reference)
    .fetch_optional(&mut *conn)
    .await?)
}

async fn sum_for_order(
    conn: &mut PgConnection,
    card_id: i64,
    order_id: i64,
    kind: &str,
) -> DomainResult<Decimal> {
    Ok(sqlx::query_scalar(
        "SELECT COALESCE(SUM(amount), 0) FROM gift_card_transactions \
         WHERE gift_card_id = $1 AND order_id = $2 AND type = $3",
    )
    .bind(card_id)
    .bind(order_id)
    .bind(kind)
    .fetch_one(&mut *conn)
    .await?)
}

/// `GiftCardService.recordRedemption`: the REDEEMED ledger row of a saved order, once.
pub(crate) async fn record_redemption(
    conn: &mut PgConnection,
    code: &str,
    amount: Decimal,
    order_id: i64,
    username: &str,
) -> DomainResult<()> {
    let card = find_by_code(conn, code)
        .await?
        .ok_or_else(|| DomainError::Internal(format!("gift card {code} vanished")))?;
    let reference = order_reference(order_id);
    if transaction_amount(conn, card.id, "REDEEMED", &reference)
        .await?
        .is_none()
    {
        record_for_order(
            conn,
            &card,
            "REDEEMED",
            -amount,
            order_id,
            &reference,
            Some(username),
        )
        .await?;
    }
    Ok(())
}

/// `GiftCardService.restore`: gives back up to `max_amount` of what the order paid with its
/// card, never more than was redeemed minus earlier restores; a repeated reference returns the
/// first amount without changing anything.
pub(crate) async fn restore(
    conn: &mut PgConnection,
    order: &crate::orders::Order,
    max_amount: Decimal,
    reference: &str,
) -> DomainResult<Decimal> {
    let (Some(code), Some(paid)) = (&order.gift_card_code, order.gift_card_amount) else {
        return Ok(money::zero_cents());
    };
    let Some(mut card) = lock_by_code(conn, code).await? else {
        return Ok(money::zero_cents());
    };
    if let Some(previous) = transaction_amount(conn, card.id, "RESTORED", reference).await? {
        return Ok(previous);
    }
    let restored_before = sum_for_order(conn, card.id, order.id, "RESTORED").await?;
    let amount = money::set_scale((paid - restored_before).min(max_amount), 2);
    if amount <= Decimal::ZERO {
        return Ok(money::zero_cents());
    }
    let balance = card.balance + amount;
    set_balance(conn, &mut card, balance).await?;
    record_for_order(conn, &card, "RESTORED", amount, order.id, reference, None).await?;
    Ok(amount)
}

/// `GiftCardService.restorable`: what the order paid with its card minus earlier restores.
pub(crate) async fn restorable(
    conn: &mut PgConnection,
    order: &crate::orders::Order,
) -> DomainResult<Decimal> {
    let (Some(code), Some(paid)) = (&order.gift_card_code, order.gift_card_amount) else {
        return Ok(money::zero_cents());
    };
    match find_by_code(conn, code).await? {
        Some(card) => {
            let restored = sum_for_order(conn, card.id, order.id, "RESTORED").await?;
            Ok((paid - restored).max(Decimal::ZERO))
        }
        None => Ok(money::zero_cents()),
    }
}

/// `find`: a card by customer input; 400 when malformed, 404 when unknown.
pub(crate) async fn find(conn: &mut PgConnection, raw: &str) -> DomainResult<GiftCard> {
    find_by_code(conn, &well_formed(raw)?)
        .await?
        .ok_or_else(not_found)
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct TransactionDto {
    #[serde(rename = "type")]
    kind: String,
    #[serde(serialize_with = "crate::money::number")]
    amount: Decimal,
    #[serde(serialize_with = "crate::money::number")]
    balance_after: Decimal,
    order_id: Option<i64>,
    actor: Option<String>,
    #[serde(serialize_with = "local_date_time")]
    created_at: NaiveDateTime,
}

/// `GiftCardDto`; the ledger only in single-card responses.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct GiftCardDto {
    code: String,
    #[serde(serialize_with = "crate::money::number")]
    initial_amount: Decimal,
    #[serde(serialize_with = "crate::money::number")]
    balance: Decimal,
    status: &'static str,
    #[serde(serialize_with = "optional_local_date_time")]
    expires_at: Option<NaiveDateTime>,
    recipient_username: Option<String>,
    note: Option<String>,
    created_by: String,
    #[serde(serialize_with = "local_date_time")]
    created_at: NaiveDateTime,
    #[serde(serialize_with = "local_date_time")]
    updated_at: NaiveDateTime,
    #[serde(skip_serializing_if = "Option::is_none")]
    transactions: Option<Vec<TransactionDto>>,
}

impl GiftCardDto {
    fn new(card: GiftCard, transactions: Option<Vec<TransactionDto>>) -> Self {
        GiftCardDto {
            status: card.status(),
            code: card.code,
            initial_amount: card.initial_amount,
            balance: card.balance,
            expires_at: card.expires_at,
            recipient_username: card.recipient_username,
            note: card.note,
            created_by: card.created_by,
            created_at: card.created_at,
            updated_at: card.updated_at,
            transactions,
        }
    }
}

/// `GiftCardBalanceDto`: what a customer holding the code may see.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct BalanceDto {
    code: String,
    #[serde(serialize_with = "crate::money::number")]
    balance: Decimal,
    status: &'static str,
    #[serde(serialize_with = "optional_local_date_time")]
    expires_at: Option<NaiveDateTime>,
}

async fn record(
    conn: &mut PgConnection,
    card: &GiftCard,
    kind: &str,
    amount: Decimal,
    actor: &str,
) -> DomainResult<()> {
    sqlx::query(
        "INSERT INTO gift_card_transactions (gift_card_id, type, amount, balance_after, actor, \
         created_at) VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind(card.id)
    .bind(kind)
    .bind(amount)
    .bind(card.balance)
    .bind(actor)
    .bind(local_now())
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// `GiftCardCreateDto`, validated: amount, expiry, recipient and note.
struct IssueRequest {
    amount: Decimal,
    expires_at: Option<NaiveDateTime>,
    recipient: Option<String>,
    note: Option<String>,
}

fn bind_issue(headers: &HeaderMap, bytes: &[u8]) -> ApiResult<IssueRequest> {
    let object = body::read_object(headers, bytes)?;
    let (mut amount, mut expires_at, mut recipient, mut note) = (None, None, None, None);
    for (key, value) in &object.fields {
        match key.as_str() {
            "amount" => amount = body::decimal(value, key)?,
            "expiresAt" => expires_at = body::local_date_time(value, key)?,
            "recipientUsername" => recipient = body::string(value, key)?,
            "note" => note = body::string(value, key)?,
            _ => {}
        }
    }
    let mut v = Violations::new();
    match &amount {
        None => v.add("amount", "NotNull", "Gift card amount is required"),
        Some(value) => {
            let bound = |text| ScaledDecimal::parse(text).expect("a constant decimal");
            if value.compare(&bound("1.00")).is_lt() {
                v.add("amount", "DecimalMin", AMOUNT_RANGE);
            }
            if value.compare(&bound("1000.00")).is_gt() {
                v.add("amount", "DecimalMax", AMOUNT_RANGE);
            }
            if !value.fits_digits(4, 2) {
                v.add(
                    "amount",
                    "Digits",
                    "Gift card amount must have at most 2 decimals",
                );
            }
        }
    }
    v.field("recipientUsername", recipient.as_deref())
        .size_max(255, "Recipient username cannot exceed 255 characters");
    v.field("note", note.as_deref())
        .size_max(255, "Note cannot exceed 255 characters");
    v.finish()?;
    Ok(IssueRequest {
        amount: money::set_scale(amount.as_ref().map_or(Decimal::ZERO, money::from_scaled), 2),
        expires_at,
        recipient: recipient
            .filter(|name| has_text(name))
            .map(|name| trim_controls(&name).to_owned()),
        note: note
            .filter(|text| has_text(text))
            .map(|text| trim_controls(&text).to_owned()),
    })
}

async fn issue(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    bytes: Bytes,
) -> ApiResult<Response> {
    let request = bind_issue(&headers, &bytes)?;
    let admin = caller(&principal)?.username.clone();
    let now = local_now();
    if request.expires_at.is_some_and(|expires| expires <= now) {
        return Err(ApiError::custom(
            StatusCode::BAD_REQUEST,
            "expiresAt must be in the future",
        ));
    }
    let mut tx = state.pool.begin().await?;
    if let Some(recipient) = &request.recipient {
        let known: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM app_user WHERE username = $1)")
                .bind(recipient)
                .fetch_one(&mut *tx)
                .await?;
        if !known {
            return Err(ApiError::custom(
                StatusCode::NOT_FOUND,
                "Recipient user not found",
            ));
        }
    }
    let mut code = None;
    for _ in 0..CODE_ATTEMPTS {
        let candidate = generate_code();
        if find_by_code(&mut tx, &candidate).await?.is_none() {
            code = Some(candidate);
            break;
        }
    }
    let code = code.ok_or_else(|| {
        tracing::error!("Could not generate a unique gift card code");
        ApiError::Internal
    })?;
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "INSERT INTO gift_cards (code, initial_amount, balance, expires_at, recipient_username, \
         note, created_by, created_at, updated_at) \
         VALUES ($1, $2, $2, $3, $4, $5, $6, $7, $7) RETURNING {COLUMNS}"
    )))
    .bind(&code)
    .bind(request.amount)
    .bind(request.expires_at)
    .bind(&request.recipient)
    .bind(&request.note)
    .bind(&admin)
    .bind(now)
    .fetch_one(&mut *tx)
    .await?;
    let card = GiftCard::from_row(&row)?;
    record(&mut tx, &card, "ISSUED", request.amount, &admin).await?;
    let mut effects = crate::events::Effects::default();
    if let Some(recipient) = &request.recipient {
        let request_id =
            crate::json::name_uuid_from_bytes(format!("gift-card-issued:{}", card.code).as_bytes());
        crate::notifications::request(
            &state,
            &mut tx,
            &mut effects,
            crate::notifications::Request::new(
                Some(request_id),
                recipient,
                "GIFT_CARD_ISSUED",
                &[
                    ("code", card.code.clone()),
                    ("amount", request.amount.to_string()),
                ],
            ),
        )
        .await?;
    }
    tx.commit().await?;
    effects.run(&state).await;
    json_status(&headers, StatusCode::CREATED, &GiftCardDto::new(card, None))
}

/// `GiftCardExceptionHandler`: a query parameter that does not convert is an `ErrorDto`.
fn invalid_parameter(name: &str, value: &str) -> ApiError {
    ApiError::Custom(StatusCode::BAD_REQUEST, format!("Invalid {name} '{value}'"))
}

fn int_parameter(query: &Query, name: &str, default: i32) -> ApiResult<i32> {
    match query.values(name).first() {
        None | Some(&"") => Ok(default),
        Some(value) => params::parse_int(value).ok_or_else(|| invalid_parameter(name, value)),
    }
}

async fn list(State(state): State<AppState>, uri: Uri, headers: HeaderMap) -> ApiResult<Response> {
    let query = Query::of(&uri);
    let status = query
        .enumeration("status", &STATUSES)
        .map_err(|error| match error {
            ApiError::Argument(message) => ApiError::Custom(StatusCode::BAD_REQUEST, message),
            other => other,
        })?;
    let page = int_parameter(&query, "page", 0)?.max(0);
    let size = int_parameter(&query, "size", 20)?.clamp(1, 100);
    let filter = match status {
        None => "TRUE",
        Some("DISABLED") => "disabled_at IS NOT NULL",
        Some("EXPIRED") => "disabled_at IS NULL AND expires_at <= $1",
        Some("REDEEMED") => {
            "disabled_at IS NULL AND (expires_at IS NULL OR expires_at > $1) AND balance <= 0"
        }
        Some(_) => {
            "disabled_at IS NULL AND (expires_at IS NULL OR expires_at > $1) AND balance > 0"
        }
    };
    // `$1` is always bound so every filter shares one parameter list.
    // A filter from the fixed list above; the time and paging are bound.
    let filter = format!("({filter}) AND $1::timestamp IS NOT NULL");
    let now = local_now();
    let mut conn = state.pool.acquire().await?;
    let total: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT count(*) FROM gift_cards WHERE {filter}"
    )))
    .bind(now)
    .fetch_one(&mut *conn)
    .await?;
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM gift_cards WHERE {filter} ORDER BY id DESC LIMIT $2 OFFSET $3"
    )))
    .bind(now)
    .bind(i64::from(size))
    .bind(i64::from(page) * i64::from(size))
    .fetch_all(&mut *conn)
    .await?;
    let content = rows
        .iter()
        .map(|row| GiftCard::from_row(row).map(|card| GiftCardDto::new(card, None)))
        .collect::<Result<Vec<_>, _>>()?;
    json(&headers, &PageDto::new(content, page, size, total))
}

fn code_of(uri: &Uri) -> String {
    params::segment(uri, 5)
}

async fn admin_get(
    State(state): State<AppState>,
    uri: Uri,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let mut conn = state.pool.acquire().await?;
    let card = find(&mut conn, &code_of(&uri)).await?;
    let rows = sqlx::query(
        "SELECT type, amount, balance_after, order_id, actor, created_at \
         FROM gift_card_transactions WHERE gift_card_id = $1 ORDER BY id",
    )
    .bind(card.id)
    .fetch_all(&mut *conn)
    .await?;
    let transactions = rows
        .iter()
        .map(|row| {
            Ok(TransactionDto {
                kind: row.try_get("type")?,
                amount: row.try_get("amount")?,
                balance_after: row.try_get("balance_after")?,
                order_id: row.try_get("order_id")?,
                actor: row.try_get("actor")?,
                created_at: row.try_get("created_at")?,
            })
        })
        .collect::<Result<Vec<_>, sqlx::Error>>()?;
    json(&headers, &GiftCardDto::new(card, Some(transactions)))
}

async fn disable(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    uri: Uri,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let admin = caller(&principal)?.username.clone();
    let code = well_formed(&code_of(&uri))?;
    let mut tx = state.pool.begin().await?;
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM gift_cards WHERE code = $1 FOR NO KEY UPDATE"
    )))
    .bind(&code)
    .fetch_optional(&mut *tx)
    .await?;
    let card = GiftCard::from_row(&row.ok_or_else(not_found)?)?;
    if card.disabled_at.is_some() {
        return Err(ApiError::custom(
            StatusCode::CONFLICT,
            "Gift card is already disabled",
        ));
    }
    let now = local_now();
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE gift_cards SET disabled_at = $1, updated_at = $1 WHERE id = $2 RETURNING {COLUMNS}"
    )))
    .bind(now)
    .bind(card.id)
    .fetch_one(&mut *tx)
    .await?;
    let card = GiftCard::from_row(&row)?;
    record(&mut tx, &card, "DISABLED", money::zero_cents(), &admin).await?;
    tx.commit().await?;
    json(&headers, &GiftCardDto::new(card, None))
}

async fn lookup(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Extension(client): Extension<Client>,
    uri: Uri,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let username = caller(&principal)?.username.clone();
    state.rate_limiter.check_user_or_ip(
        &client,
        Some(&username),
        GIFT_CARD_ENDPOINT,
        "gift-card-user",
    )?;
    let mut conn = state.pool.acquire().await?;
    let card = find(&mut conn, &params::segment(&uri, 4)).await?;
    json(
        &headers,
        &BalanceDto {
            status: card.status(),
            code: card.code,
            balance: card.balance,
            expires_at: card.expires_at,
        },
    )
}

/// `ApplyGiftCardDto`.
fn bind_code(headers: &HeaderMap, bytes: &[u8]) -> ApiResult<String> {
    let object = body::read_object(headers, bytes)?;
    let mut code = None;
    for (key, value) in &object.fields {
        if key == "code" {
            code = body::string(value, key)?;
        }
    }
    let mut v = Violations::new();
    v.field("code", code.as_deref())
        .not_blank("Gift card code is required")
        .size_max(32, "Gift card code must be 1-32 characters");
    v.finish()?;
    Ok(code.unwrap_or_default())
}

async fn apply(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Extension(client): Extension<Client>,
    headers: HeaderMap,
    bytes: Bytes,
) -> ApiResult<Response> {
    let raw_code = bind_code(&headers, &bytes)?;
    let username = caller(&principal)?.username.clone();
    state.rate_limiter.check_user_or_ip(
        &client,
        Some(&username),
        GIFT_CARD_ENDPOINT,
        "gift-card-user",
    )?;
    let mut tx = state.pool.begin().await?;
    if super::is_empty(&mut tx, &username).await? {
        return Err(ApiError::custom(StatusCode::BAD_REQUEST, "Cart is empty"));
    }
    let card = find(&mut tx, &raw_code).await?;
    if let Some(failure) = card.failure() {
        return Err(failure.into());
    }
    super::tenders::set_gift_card(&mut tx, &username, &card.code).await?;
    tx.commit().await?;
    super::respond(&state, &headers, &username).await
}

async fn remove(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let username = caller(&principal)?.username.clone();
    let mut tx = state.pool.begin().await?;
    super::tenders::clear_part(&mut tx, &username, "gift_card_code").await?;
    tx.commit().await?;
    super::respond(&state, &headers, &username).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bug_mode_b12_keeps_the_code_case() {
        assert_eq!(
            well_formed("gc-7kq2-m9xd-4hpa").unwrap(),
            "GC-7KQ2-M9XD-4HPA"
        );
        crate::bugs::with_mode(true, || {
            assert!(well_formed("gc-7kq2-m9xd-4hpa").is_err());
            assert_eq!(
                well_formed(" GC-7KQ2-M9XD-4HPA ").unwrap(),
                "GC-7KQ2-M9XD-4HPA"
            );
        });
    }

    #[test]
    fn generated_codes_are_well_formed() {
        for _ in 0..50 {
            let code = generate_code();
            assert_eq!(well_formed(&code).unwrap(), code);
        }
        assert_eq!(
            well_formed(" gc-7kq2-m9xd-4hpa ").unwrap(),
            "GC-7KQ2-M9XD-4HPA"
        );
        assert!(well_formed("GC-0000-0000-0000").is_err());
        assert!(well_formed("").is_err());
    }
    fn json_headers() -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("application/json"),
        );
        headers
    }

    /// The validation map of a rejected body.
    fn errors<T>(result: ApiResult<T>) -> Vec<(String, String)> {
        match result {
            Err(ApiError::Validation(errors)) => errors,
            Err(other) => panic!("expected a validation error, got {other:?}"),
            Ok(_) => panic!("expected a validation error, the body was accepted"),
        }
    }

    fn fields(errors: &[(String, String)]) -> Vec<&str> {
        errors.iter().map(|(field, _)| field.as_str()).collect()
    }

    fn at(year: i32) -> NaiveDateTime {
        chrono::NaiveDate::from_ymd_opt(year, 1, 1)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap()
    }

    fn card(balance: &str) -> GiftCard {
        GiftCard {
            id: 1,
            code: "GC-AAAA-BBBB-CCCC".into(),
            initial_amount: "50.00".parse().unwrap(),
            balance: balance.parse().unwrap(),
            expires_at: None,
            disabled_at: None,
            recipient_username: None,
            note: None,
            created_by: "admin".into(),
            created_at: at(2020),
            updated_at: at(2020),
        }
    }

    #[test]
    fn status_checks_disabled_then_expired_then_balance() {
        assert_eq!(card("10.00").status(), "ACTIVE");
        assert_eq!(card("0.00").status(), "REDEEMED");
        assert_eq!(card("-1").status(), "REDEEMED");
        let mut expired = card("0.00");
        expired.expires_at = Some(at(2000));
        assert_eq!(expired.status(), "EXPIRED");
        expired.disabled_at = Some(at(2000));
        assert_eq!(expired.status(), "DISABLED");
        let mut future = card("5.00");
        future.expires_at = Some(at(2999));
        assert_eq!(future.status(), "ACTIVE");
    }

    #[test]
    fn only_active_cards_can_pay() {
        assert_eq!(card("12.34").usable_balance().to_string(), "12.34");
        assert_eq!(card("12.34").failure(), None);
        assert_eq!(card("0").usable_balance(), Decimal::ZERO);
        assert_eq!(
            card("0").failure(),
            Some(DomainError::Conflict(
                "Gift card has no remaining balance".into()
            ))
        );
        let mut disabled = card("12.34");
        disabled.disabled_at = Some(at(2020));
        assert_eq!(disabled.usable_balance(), Decimal::ZERO);
        assert_eq!(
            disabled.failure(),
            Some(DomainError::Invalid("Gift card is disabled".into()))
        );
        let mut expired = card("12.34");
        expired.expires_at = Some(at(2000));
        assert_eq!(
            expired.failure(),
            Some(DomainError::Invalid("Gift card has expired".into()))
        );
    }

    #[test]
    fn codes_use_the_unambiguous_alphabet() {
        for bad in [
            "GC-AAAA-BBBB-CCC",
            "GC-AAAA-BBBB-CCCCC",
            "GC-OOOO-BBBB-CCCC",
            "GC-IIII-BBBB-CCCC",
            "GC-1111-BBBB-CCCC",
            "GCAAAABBBBCCCC",
            "XX-AAAA-BBBB-CCCC",
            "GC-AAAA-BBBB-CCCC-DDDD",
        ] {
            assert_eq!(
                well_formed(bad),
                Err(DomainError::Invalid(
                    "Gift card code must look like GC-XXXX-XXXX-XXXX".into()
                )),
                "{bad}"
            );
        }
        assert!(well_formed("\tgc-zzzz-9999-2345\n").is_ok());
        let code = generate_code();
        assert_eq!(code.len(), 17);
        assert!(
            code.bytes()
                .filter(|b| *b != b'-')
                .skip(2)
                .all(|b| ALPHABET.contains(&b))
        );
        assert_eq!(order_reference(42), "order:42");
        assert_eq!(
            not_found(),
            DomainError::NotFound("Gift card not found".into())
        );
    }

    #[test]
    fn issue_requests_bound_the_amount() {
        let bind = |json: &str| bind_issue(&json_headers(), json.as_bytes());
        let request = bind(r#"{"amount":"25","recipientUsername":"  bob ","note":"   "}"#)
            .unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(request.amount.to_string(), "25.00");
        assert_eq!(request.recipient.as_deref(), Some("bob"));
        assert_eq!(request.note, None);
        assert!(request.expires_at.is_none());
        for ok in ["1.00", "1000", "999.99"] {
            assert!(bind(&format!(r#"{{"amount":{ok}}}"#)).is_ok(), "{ok}");
        }
        assert_eq!(
            errors(bind("{}")),
            [(
                "amount".to_owned(),
                "Gift card amount is required".to_owned()
            )]
        );
        for out_of_range in ["0.99", "1000.01", "-5"] {
            assert_eq!(
                errors(bind(&format!(r#"{{"amount":{out_of_range}}}"#))),
                [("amount".to_owned(), AMOUNT_RANGE.to_owned())],
                "{out_of_range}"
            );
        }
        assert_eq!(
            errors(bind(r#"{"amount":10.001}"#)),
            [(
                "amount".to_owned(),
                "Gift card amount must have at most 2 decimals".to_owned()
            )]
        );
        assert_eq!(
            fields(&errors(bind(&format!(
                r#"{{"amount":5,"recipientUsername":"{0}","note":"{0}"}}"#,
                "x".repeat(256)
            )))),
            ["note", "recipientUsername"]
        );
    }

    #[test]
    fn apply_bodies_need_a_code_of_at_most_32_characters() {
        let bind = |json: &str| bind_code(&json_headers(), json.as_bytes());
        assert_eq!(bind(r#"{"code":"gc-x"}"#).unwrap(), "gc-x");
        assert_eq!(fields(&errors(bind(r#"{"code":null}"#))), ["code"]);
        assert_eq!(
            errors(bind(&format!(r#"{{"code":"{}"}}"#, "c".repeat(33)))),
            [(
                "code".to_owned(),
                "Gift card code must be 1-32 characters".to_owned()
            )]
        );
    }

    #[test]
    fn paging_parameters_are_error_dtos() {
        let query = |q: &str| Query::of(&format!("/x?{q}").parse::<Uri>().unwrap());
        assert_eq!(int_parameter(&query(""), "page", 7).unwrap(), 7);
        assert_eq!(int_parameter(&query("page="), "page", 7).unwrap(), 7);
        assert_eq!(int_parameter(&query("page=3"), "page", 7).unwrap(), 3);
        assert_eq!(
            int_parameter(&query("size=big"), "size", 20),
            Err(ApiError::Custom(
                StatusCode::BAD_REQUEST,
                "Invalid size 'big'".into()
            ))
        );
        assert_eq!(
            code_of(
                &"/api/v1/admin/gift-cards/GC-AAAA-BBBB-CCCC"
                    .parse()
                    .unwrap()
            ),
            "GC-AAAA-BBBB-CCCC"
        );
    }
}
