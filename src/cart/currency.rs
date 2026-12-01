//! Display currencies with fixed demo rates (`CurrencyController`, `AdminCurrencyController`,
//! `CurrencyService`, `CurrencyConverter`). Prices and orders stay in USD; `rateToUsd` is the
//! USD value of one unit.

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::Response;
use chrono::NaiveDateTime;
use rust_decimal::Decimal;
use serde::Serialize;
use sqlx::Row;

use crate::AppState;
use crate::body;
use crate::catalog::{local_date_time, local_now};
use crate::decimal::JavaDecimal;
use crate::error::{ApiError, ApiResult};
use crate::money;
use crate::params::{self, Query};
use crate::routing::{Access, Routes};
use crate::users::{json, json_status};
use crate::validation::{Violations, java_is_blank, java_trim};

const BASE: &str = "/api/v1/currencies";
const BASE_CURRENCY: &str = "USD";
const MAX_AMOUNT: &str = "99999999.99";
const RATE_SCALE: u32 = 6;

pub(crate) fn routes(routes: &mut Routes) {
    use Access::{Admin, Authenticated};
    routes
        .route(Method::GET, BASE, Authenticated, list)
        .route(
            Method::GET,
            &format!("{BASE}/convert"),
            Authenticated,
            convert,
        )
        .route(
            Method::PUT,
            "/api/v1/admin/currencies/{code}",
            Admin,
            upsert,
        );
}

/// A `currency_rates` row as `CurrencyDto`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Currency {
    code: String,
    name: String,
    symbol: String,
    #[serde(serialize_with = "crate::money::number")]
    rate_to_usd: Decimal,
    #[serde(serialize_with = "local_date_time")]
    updated_at: NaiveDateTime,
}

const COLUMNS: &str = "code, name, symbol, rate_to_usd, updated_at";

impl Currency {
    fn from_row(row: &sqlx::postgres::PgRow) -> Result<Self, sqlx::Error> {
        Ok(Currency {
            code: row.try_get("code")?,
            name: row.try_get("name")?,
            symbol: row.try_get("symbol")?,
            rate_to_usd: row.try_get("rate_to_usd")?,
            updated_at: row.try_get("updated_at")?,
        })
    }
}

fn bad_request(message: String) -> ApiError {
    ApiError::Custom(StatusCode::BAD_REQUEST, message)
}

/// `CurrencyService.normaliseCode`: a trimmed three-letter code, upper-cased.
fn normalise_code(code: Option<&str>, name: &str) -> ApiResult<String> {
    let code = code.unwrap_or("");
    if java_is_blank(code) {
        return Err(bad_request(format!("{name} is required")));
    }
    let trimmed = java_trim(code);
    if trimmed.len() == 3 && trimmed.bytes().all(|b| b.is_ascii_alphabetic()) {
        Ok(trimmed.to_ascii_uppercase())
    } else {
        Err(bad_request(format!(
            "{name} must be a 3-letter ISO 4217 code"
        )))
    }
}

/// `CurrencyService.parseAmount`: 0 or more, at most two decimals, at most [`MAX_AMOUNT`].
fn parse_amount(amount: Option<&str>) -> ApiResult<Decimal> {
    let amount = amount.unwrap_or("");
    if java_is_blank(amount) {
        return Err(bad_request("amount is required".into()));
    }
    let trimmed = java_trim(amount);
    let digits = |text: &str| {
        let (whole, fraction) = text
            .split_once('.')
            .map_or((text, None), |(w, f)| (w, Some(f)));
        !whole.is_empty()
            && whole.bytes().all(|b| b.is_ascii_digit())
            && fraction.is_none_or(|f| !f.is_empty() && f.bytes().all(|b| b.is_ascii_digit()))
    };
    if trimmed.strip_prefix('-').is_some_and(digits) {
        return Err(bad_request("amount must not be negative".into()));
    }
    let unsigned = trimmed.strip_prefix('+').unwrap_or(trimmed);
    if !digits(unsigned) {
        return Err(bad_request("amount must be a number".into()));
    }
    let value = JavaDecimal::parse(unsigned)
        .ok_or_else(|| bad_request("amount must be a number".into()))?;
    let fraction = unsigned
        .split_once('.')
        .map_or("", |(_, f)| f)
        .trim_end_matches('0');
    if fraction.len() > 2 {
        return Err(bad_request("amount must have at most 2 decimals".into()));
    }
    let max = JavaDecimal::parse(MAX_AMOUNT).expect("a constant decimal");
    if value.compare(&max).is_gt() {
        return Err(bad_request(format!("amount must not exceed {MAX_AMOUNT}")));
    }
    Ok(money::set_scale(money::from_java(&value), 2))
}

async fn find(state: &AppState, code: Option<&str>, parameter: &str) -> ApiResult<Currency> {
    let code = normalise_code(code, parameter)?;
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM currency_rates WHERE code = $1"
    )))
    .bind(&code)
    .fetch_optional(&state.pool)
    .await?;
    match row {
        Some(row) => Ok(Currency::from_row(&row)?),
        None => Err(ApiError::Custom(
            StatusCode::NOT_FOUND,
            format!("Currency not found: {code}"),
        )),
    }
}

async fn list(State(state): State<AppState>, headers: HeaderMap) -> ApiResult<Response> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM currency_rates ORDER BY code"
    )))
    .fetch_all(&state.pool)
    .await?;
    let currencies = rows
        .iter()
        .map(Currency::from_row)
        .collect::<Result<Vec<_>, _>>()?;
    json(&headers, &currencies)
}

/// `CurrencyConversionDto`.
#[derive(Debug, Serialize)]
struct Conversion {
    #[serde(serialize_with = "crate::money::number")]
    amount: Decimal,
    from: String,
    to: String,
    #[serde(serialize_with = "crate::money::number")]
    converted: Decimal,
    #[serde(serialize_with = "crate::money::number")]
    rate: Decimal,
}

async fn convert(
    State(state): State<AppState>,
    uri: Uri,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let query = Query::of(&uri);
    let amount = parse_amount(query.string("amount").as_deref())?;
    let from = query.string("from");
    let source = find(
        &state,
        Some(from.as_deref().unwrap_or(BASE_CURRENCY)),
        "from",
    )
    .await?;
    let target = find(&state, query.string("to").as_deref(), "to").await?;
    json(
        &headers,
        &Conversion {
            amount,
            converted: money::divide(amount * source.rate_to_usd, target.rate_to_usd, 2),
            rate: money::divide(source.rate_to_usd, target.rate_to_usd, RATE_SCALE),
            from: source.code,
            to: target.code,
        },
    )
}

/// `CurrencyRequestDto`, validated: trimmed name and symbol, and the rate.
fn bind_currency(headers: &HeaderMap, bytes: &[u8]) -> ApiResult<(String, String, Decimal)> {
    let object = body::read_object(headers, bytes)?;
    let (mut name, mut symbol, mut rate) = (None, None, None);
    for (key, value) in &object.fields {
        match key.as_str() {
            "name" => name = body::string(value, key)?,
            "symbol" => symbol = body::string(value, key)?,
            "rateToUsd" => rate = body::decimal(value, key)?,
            _ => {}
        }
    }
    let mut v = Violations::new();
    v.field("name", name.as_deref())
        .not_blank("Currency name is required")
        .size_max(64, "Currency name cannot exceed 64 characters");
    v.field("symbol", symbol.as_deref())
        .not_blank("Currency symbol is required")
        .size_max(8, "Currency symbol cannot exceed 8 characters");
    match &rate {
        None => v.add("rateToUsd", "NotNull", "Rate to USD is required"),
        Some(value) => {
            if value.signum() <= 0 {
                v.add(
                    "rateToUsd",
                    "DecimalMin",
                    "Rate to USD must be greater than 0",
                );
            }
            if !value.fits_digits(6, 6) {
                v.add(
                    "rateToUsd",
                    "Digits",
                    "Rate to USD must have at most 6 digits and 6 decimals",
                );
            }
        }
    }
    v.finish()?;
    Ok((
        java_trim(&name.unwrap_or_default()).to_owned(),
        java_trim(&symbol.unwrap_or_default()).to_owned(),
        rate.as_ref().map_or(Decimal::ZERO, money::from_java),
    ))
}

async fn upsert(
    State(state): State<AppState>,
    uri: Uri,
    headers: HeaderMap,
    bytes: Bytes,
) -> ApiResult<Response> {
    let path_code = params::segment(&uri, 5);
    let (name, symbol, rate) = bind_currency(&headers, &bytes)?;
    let code = normalise_code(Some(&path_code), "Currency code")?;
    let rate = money::set_scale(rate, RATE_SCALE);
    if code == BASE_CURRENCY && rate != Decimal::ONE {
        return Err(bad_request(
            "USD is the base currency; its rate to USD must be 1".into(),
        ));
    }
    let mut tx = state.pool.begin().await?;
    let existed: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM currency_rates WHERE code = $1)")
            .bind(&code)
            .fetch_one(&mut *tx)
            .await?;
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "INSERT INTO currency_rates (code, name, symbol, rate_to_usd, updated_at) \
         VALUES ($1, $2, $3, $4, $5) ON CONFLICT (code) DO UPDATE SET name = EXCLUDED.name, \
         symbol = EXCLUDED.symbol, rate_to_usd = EXCLUDED.rate_to_usd, \
         updated_at = EXCLUDED.updated_at RETURNING {COLUMNS}"
    )))
    .bind(&code)
    .bind(&name)
    .bind(&symbol)
    .bind(rate)
    .bind(local_now())
    .fetch_one(&mut *tx)
    .await?;
    let saved = Currency::from_row(&row)?;
    tx.commit().await?;
    let status = if existed {
        StatusCode::OK
    } else {
        StatusCode::CREATED
    };
    json_status(&headers, status, &saved)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn amount(text: &str) -> Result<String, String> {
        parse_amount(Some(text))
            .map(|d| d.to_string())
            .map_err(|e| format!("{e:?}"))
    }

    #[test]
    fn amounts_parse_like_the_currency_service() {
        assert_eq!(amount("100").unwrap(), "100.00");
        assert_eq!(amount(" +5.000 ").unwrap(), "5.00");
        assert_eq!(amount("0").unwrap(), "0.00");
        assert!(amount("-1").unwrap_err().contains("must not be negative"));
        assert!(amount("abc").unwrap_err().contains("must be a number"));
        assert!(amount("1e3").unwrap_err().contains("must be a number"));
        assert!(amount("1.005").unwrap_err().contains("at most 2 decimals"));
        assert!(amount("100000000").unwrap_err().contains("must not exceed"));
        assert!(parse_amount(None).is_err());
    }

    #[test]
    fn codes_are_three_letters() {
        assert_eq!(normalise_code(Some(" eur "), "to").unwrap(), "EUR");
        assert!(normalise_code(Some("EU"), "to").is_err());
        assert!(normalise_code(None, "to").is_err());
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

    #[test]
    fn amount_formats_and_limits() {
        assert_eq!(amount("1.500").unwrap(), "1.50");
        assert_eq!(amount("99999999.99").unwrap(), "99999999.99");
        assert_eq!(amount("007").unwrap(), "7.00");
        assert!(
            amount("99999999.991")
                .unwrap_err()
                .contains("at most 2 decimals")
        );
        assert!(
            amount("100000000.00")
                .unwrap_err()
                .contains("must not exceed 99999999.99")
        );
        assert!(amount("-0").unwrap_err().contains("must not be negative"));
        assert!(amount("-0.5").unwrap_err().contains("must not be negative"));
        for bad in [".5", "5.", "+-1", "-abc", "1,5", "\u{2003}5", "١"] {
            assert!(
                amount(bad).unwrap_err().contains("must be a number"),
                "{bad}"
            );
        }
        for blank in ["", "   ", "\u{2003}"] {
            assert!(
                amount(blank).unwrap_err().contains("amount is required"),
                "{blank:?}"
            );
        }
    }

    #[test]
    fn code_errors_name_the_parameter() {
        assert_eq!(
            normalise_code(Some(" "), "from"),
            Err(ApiError::Custom(
                StatusCode::BAD_REQUEST,
                "from is required".into()
            ))
        );
        assert_eq!(
            normalise_code(Some("EURO"), "Currency code"),
            Err(ApiError::Custom(
                StatusCode::BAD_REQUEST,
                "Currency code must be a 3-letter ISO 4217 code".into()
            ))
        );
        assert!(normalise_code(Some("E1R"), "to").is_err());
        assert!(normalise_code(Some("ŁÓD"), "to").is_err());
        assert_eq!(normalise_code(Some("\tgbp\n"), "to").unwrap(), "GBP");
    }

    #[test]
    fn currency_bodies_are_trimmed_and_validated() {
        let bind = |json: &str| bind_currency(&json_headers(), json.as_bytes());
        let (name, symbol, rate) =
            bind(r#"{"name":" Euro ","symbol":" € ","rateToUsd":1.08}"#).unwrap();
        assert_eq!((name.as_str(), symbol.as_str()), ("Euro", "€"));
        assert_eq!(rate.to_string(), "1.08");
        assert_eq!(
            errors(bind("{}")),
            [
                ("name".to_owned(), "Currency name is required".to_owned()),
                (
                    "symbol".to_owned(),
                    "Currency symbol is required".to_owned()
                ),
                ("rateToUsd".to_owned(), "Rate to USD is required".to_owned()),
            ]
        );
        assert_eq!(
            errors(bind(r#"{"name":"E","symbol":"€","rateToUsd":0}"#)),
            [(
                "rateToUsd".to_owned(),
                "Rate to USD must be greater than 0".to_owned()
            )]
        );
        for rate in ["1234567", "0.0000001"] {
            assert_eq!(
                errors(bind(&format!(
                    r#"{{"name":"E","symbol":"€","rateToUsd":{rate}}}"#
                ))),
                [(
                    "rateToUsd".to_owned(),
                    "Rate to USD must have at most 6 digits and 6 decimals".to_owned()
                )]
            );
        }
        assert_eq!(
            fields(&errors(bind(&format!(
                r#"{{"name":"{}","symbol":"123456789","rateToUsd":1}}"#,
                "n".repeat(65)
            )))),
            ["name", "symbol"]
        );
    }
}
