//! VAT (`VatRateController`, `AdminVatRateController`, `CartTaxPreviewController`,
//! `VatRateService`, `CountryResolver`, `VatCalculator`). Prices are VAT-inclusive: the VAT in
//! a gross amount is `gross * rate / (100 + rate)`, half-up to cents once, and the net amount
//! is the rest.

use std::collections::HashMap;
use std::sync::OnceLock;

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::Response;
use chrono::NaiveDateTime;
use rust_decimal::Decimal;
use serde::Serialize;
use sqlx::{PgConnection, Row};

use crate::AppState;
use crate::body;
use crate::catalog::{local_date_time, local_now};
use crate::decimal::JavaDecimal;
use crate::domain::DomainResult;
use crate::error::{ApiError, ApiResult};
use crate::money;
use crate::params::{self, Query};
use crate::routing::{Access, Routes};
use crate::security::Principal;
use crate::users::{caller, json, json_status};
use crate::validation::{Violations, java_trim};

const BASE: &str = "/api/v1/vat-rates";
const ADMIN_BASE: &str = "/api/v1/admin/vat-rates";
const RATE_RANGE: &str = "Rate must be between 0 and 50";

pub(crate) fn routes(routes: &mut Routes) {
    use Access::{Admin, Authenticated};
    routes
        .route(Method::GET, BASE, Authenticated, list)
        .route(
            Method::GET,
            &format!("{BASE}/{{country}}"),
            Authenticated,
            get,
        )
        .route(
            Method::PUT,
            &format!("{ADMIN_BASE}/{{countryCode}}"),
            Admin,
            upsert,
        )
        .route(
            Method::GET,
            "/api/v1/cart/tax-preview",
            Authenticated,
            preview,
        );
}

/// The names `CountryResolver` knows: alpha-2, alpha-3, English names and common variants.
const COUNTRIES: &[(&str, &[&str])] = &[
    (
        "AT",
        &["AUT", "Austria", "Österreich", "Osterreich", "Oesterreich"],
    ),
    (
        "BE",
        &["BEL", "Belgium", "Belgique", "België", "Belgie", "Belgien"],
    ),
    ("BG", &["BGR", "Bulgaria"]),
    ("HR", &["HRV", "Croatia", "Hrvatska"]),
    ("CY", &["CYP", "Cyprus"]),
    (
        "CZ",
        &["CZE", "Czechia", "Czech Republic", "Česko", "Cesko"],
    ),
    ("DK", &["DNK", "Denmark", "Danmark"]),
    ("EE", &["EST", "Estonia", "Eesti"]),
    ("FI", &["FIN", "Finland", "Suomi"]),
    ("FR", &["FRA", "France"]),
    ("DE", &["DEU", "Germany", "Deutschland"]),
    ("GR", &["GRC", "Greece", "Hellas"]),
    ("HU", &["HUN", "Hungary", "Magyarország", "Magyarorszag"]),
    (
        "IE",
        &["IRL", "Ireland", "Republic of Ireland", "Éire", "Eire"],
    ),
    ("IT", &["ITA", "Italy", "Italia"]),
    ("LV", &["LVA", "Latvia", "Latvija"]),
    ("LT", &["LTU", "Lithuania", "Lietuva"]),
    ("LU", &["LUX", "Luxembourg"]),
    ("MT", &["MLT", "Malta"]),
    (
        "NL",
        &[
            "NLD",
            "Netherlands",
            "The Netherlands",
            "Holland",
            "Nederland",
        ],
    ),
    ("PL", &["POL", "Poland", "Polska"]),
    ("PT", &["PRT", "Portugal"]),
    ("RO", &["ROU", "Romania", "România"]),
    ("SK", &["SVK", "Slovakia", "Slovak Republic", "Slovensko"]),
    ("SI", &["SVN", "Slovenia", "Slovenija"]),
    ("ES", &["ESP", "Spain", "España", "Espana"]),
    ("SE", &["SWE", "Sweden", "Sverige"]),
    (
        "GB",
        &[
            "GBR",
            "United Kingdom",
            "UK",
            "Great Britain",
            "Britain",
            "England",
            "Scotland",
            "Wales",
            "Northern Ireland",
            "United Kingdom of Great Britain and Northern Ireland",
        ],
    ),
    (
        "CH",
        &["CHE", "Switzerland", "Schweiz", "Suisse", "Svizzera"],
    ),
    ("NO", &["NOR", "Norway", "Norge"]),
    (
        "US",
        &[
            "USA",
            "United States",
            "United States of America",
            "America",
            "US of A",
        ],
    ),
    ("CA", &["CAN", "Canada"]),
];

/// `CountryResolver.normalise`: lower case, no dots, runs of whitespace, `_` and `-` as one space.
fn normalise(value: &str) -> String {
    let lower = value.replace('.', "").to_lowercase();
    let mut out = String::new();
    let mut gap = false;
    for c in lower.chars() {
        if c.is_whitespace() || c == '_' || c == '-' {
            gap = true;
        } else {
            if gap && !out.is_empty() {
                out.push(' ');
            }
            gap = false;
            out.push(c);
        }
    }
    out
}

fn aliases() -> &'static HashMap<String, &'static str> {
    static ALIASES: OnceLock<HashMap<String, &'static str>> = OnceLock::new();
    ALIASES.get_or_init(|| {
        let mut map = HashMap::new();
        for (code, names) in COUNTRIES {
            map.insert(normalise(code), *code);
            for name in *names {
                map.insert(normalise(name), *code);
            }
        }
        map
    })
}

/// `CountryResolver.toIsoCode`: the alpha-2 code of a country code or name; any other two
/// letters are taken as a code.
#[must_use]
pub(crate) fn to_iso_code(country: &str) -> Option<String> {
    let key = normalise(country);
    if let Some(code) = aliases().get(&key) {
        return Some((*code).to_owned());
    }
    (key.len() == 2 && key.bytes().all(|b| b.is_ascii_lowercase())).then(|| key.to_uppercase())
}

/// A `vat_rates` row as `VatRateDto`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct VatRate {
    pub country_code: String,
    pub country_name: String,
    #[serde(serialize_with = "crate::money::number")]
    pub rate: Decimal,
    #[serde(serialize_with = "local_date_time")]
    pub updated_at: NaiveDateTime,
}

const COLUMNS: &str = "country_code, country_name, rate, updated_at";

impl VatRate {
    fn from_row(row: &sqlx::postgres::PgRow) -> Result<Self, sqlx::Error> {
        Ok(VatRate {
            country_code: row.try_get("country_code")?,
            country_name: row.try_get("country_name")?,
            rate: row.try_get("rate")?,
            updated_at: row.try_get("updated_at")?,
        })
    }
}

/// `VatRateService.rateFor`: the rate of a free-text country, if it is known and has one.
pub(crate) async fn rate_for(
    conn: &mut PgConnection,
    country: &str,
) -> DomainResult<Option<VatRate>> {
    let Some(code) = to_iso_code(country) else {
        return Ok(None);
    };
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM vat_rates WHERE country_code = $1"
    )))
    .bind(code)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(row.as_ref().map(VatRate::from_row).transpose()?)
}

fn rate_not_found(country: &str) -> ApiError {
    ApiError::Custom(
        StatusCode::NOT_FOUND,
        format!("VAT rate not found for country: {country}"),
    )
}

/// `VatCalculator.taxIn`.
#[must_use]
pub(crate) fn tax_in(gross: Decimal, rate: Decimal) -> Decimal {
    if gross <= Decimal::ZERO || rate <= Decimal::ZERO {
        return money::zero_cents();
    }
    money::divide(gross * rate, Decimal::ONE_HUNDRED + rate, 2)
}

/// `TaxPreviewDto` (`VatCalculator.breakdown`).
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct TaxPreview {
    country: String,
    #[serde(serialize_with = "crate::money::number")]
    rate: Decimal,
    #[serde(serialize_with = "crate::money::number")]
    tax_amount: Decimal,
    #[serde(serialize_with = "crate::money::number")]
    net_amount: Decimal,
    #[serde(serialize_with = "crate::money::number")]
    total_amount: Decimal,
}

/// `VatCalculator.breakdown`: the rate, the tax contained in `gross` and the net amount.
#[must_use]
pub(crate) fn vat_breakdown(gross: Decimal, rate: Decimal) -> (Decimal, Decimal, Decimal) {
    let gross = money::set_scale(gross, 2);
    let rate = money::set_scale(rate, 2);
    let tax = tax_in(gross, rate);
    (rate, tax, gross - tax)
}

fn breakdown(country: String, gross: Decimal, rate: Decimal) -> TaxPreview {
    let gross = money::set_scale(gross, 2);
    let rate = money::set_scale(rate, 2);
    let tax = tax_in(gross, rate);
    TaxPreview {
        country,
        rate,
        tax_amount: tax,
        net_amount: gross - tax,
        total_amount: gross,
    }
}

async fn list(State(state): State<AppState>, headers: HeaderMap) -> ApiResult<Response> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM vat_rates ORDER BY country_code"
    )))
    .fetch_all(&state.pool)
    .await?;
    let rates = rows
        .iter()
        .map(VatRate::from_row)
        .collect::<Result<Vec<_>, _>>()?;
    json(&headers, &rates)
}

async fn get(State(state): State<AppState>, uri: Uri, headers: HeaderMap) -> ApiResult<Response> {
    let country = params::segment(&uri, 4);
    let mut conn = state.pool.acquire().await?;
    let rate = rate_for(&mut conn, &country)
        .await?
        .ok_or_else(|| rate_not_found(&country))?;
    json(&headers, &rate)
}

/// `VatRateRequestDto`, validated: the trimmed name and the rate.
fn bind_rate(headers: &HeaderMap, bytes: &[u8]) -> ApiResult<(String, Decimal)> {
    let object = body::read_object(headers, bytes)?;
    let (mut name, mut rate) = (None, None);
    for (key, value) in &object.fields {
        match key.as_str() {
            "countryName" => name = body::string(value, key)?,
            "rate" => rate = body::decimal(value, key)?,
            _ => {}
        }
    }
    let mut v = Violations::new();
    v.field("countryName", name.as_deref())
        .not_blank("Country name is required")
        .size_max(64, "Country name cannot exceed 64 characters");
    match &rate {
        None => v.add("rate", "NotNull", "Rate is required"),
        Some(value) => {
            if value.signum() < 0 {
                v.add("rate", "DecimalMin", RATE_RANGE);
            }
            if value
                .compare(&JavaDecimal::parse("50.00").expect("a constant decimal"))
                .is_gt()
            {
                v.add("rate", "DecimalMax", RATE_RANGE);
            }
            if !value.fits_digits(2, 2) {
                v.add("rate", "Digits", "Rate must have at most 2 decimals");
            }
        }
    }
    v.finish()?;
    Ok((
        java_trim(&name.unwrap_or_default()).to_owned(),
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
    let (name, rate) = bind_rate(&headers, &bytes)?;
    if !(path_code.len() == 2 && path_code.bytes().all(|b| b.is_ascii_alphabetic())) {
        return Err(ApiError::custom(
            StatusCode::BAD_REQUEST,
            "Country code must be an ISO 3166-1 alpha-2 code",
        ));
    }
    let code = to_iso_code(&path_code).unwrap_or_else(|| path_code.to_uppercase());
    let mut tx = state.pool.begin().await?;
    let existed: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM vat_rates WHERE country_code = $1)")
            .bind(&code)
            .fetch_one(&mut *tx)
            .await?;
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "INSERT INTO vat_rates (country_code, country_name, rate, updated_at) \
         VALUES ($1, $2, $3, $4) ON CONFLICT (country_code) DO UPDATE SET \
         country_name = EXCLUDED.country_name, rate = EXCLUDED.rate, \
         updated_at = EXCLUDED.updated_at RETURNING {COLUMNS}"
    )))
    .bind(&code)
    .bind(&name)
    .bind(money::set_scale(rate, 2))
    .bind(local_now())
    .fetch_one(&mut *tx)
    .await?;
    let saved = VatRate::from_row(&row)?;
    tx.commit().await?;
    let status = if existed {
        StatusCode::OK
    } else {
        StatusCode::CREATED
    };
    json_status(&headers, status, &saved)
}

async fn preview(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    uri: Uri,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let username = caller(&principal)?.username.clone();
    let country = Query::of(&uri).string("country").unwrap_or_default();
    if crate::validation::java_is_blank(&country) {
        return Err(ApiError::custom(
            StatusCode::BAD_REQUEST,
            "country is required",
        ));
    }
    let mut conn = state.pool.acquire().await?;
    let rate = rate_for(&mut conn, &country)
        .await?
        .ok_or_else(|| rate_not_found(&country))?;
    let cart = super::summary(&mut conn, &username).await?;
    let total = cart.total_after_discount.unwrap_or(cart.total_price);
    json(&headers, &breakdown(rate.country_code, total, rate.rate))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(text: &str) -> Decimal {
        text.parse().unwrap()
    }

    #[test]
    fn countries_resolve_from_codes_and_names() {
        assert_eq!(to_iso_code("pl").as_deref(), Some("PL"));
        assert_eq!(to_iso_code(" Polska ").as_deref(), Some("PL"));
        assert_eq!(to_iso_code("U.K.").as_deref(), Some("GB"));
        assert_eq!(
            to_iso_code("united-states_of   america").as_deref(),
            Some("US")
        );
        assert_eq!(to_iso_code("Österreich").as_deref(), Some("AT"));
        assert_eq!(to_iso_code("zz").as_deref(), Some("ZZ"));
        assert_eq!(to_iso_code("Atlantis"), None);
        assert_eq!(to_iso_code(""), None);
    }

    #[test]
    fn vat_is_contained_in_the_gross_amount() {
        let preview = breakdown("PL".into(), d("99.99"), d("23"));
        assert_eq!(preview.rate.to_string(), "23.00");
        assert_eq!(preview.tax_amount.to_string(), "18.70");
        assert_eq!(preview.net_amount.to_string(), "81.29");
        assert_eq!(preview.total_amount.to_string(), "99.99");
        assert_eq!(tax_in(d("10.00"), d("0")).to_string(), "0.00");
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

    #[test]
    fn names_are_normalised_before_lookup() {
        assert_eq!(normalise("  Great__Britain--"), "great britain");
        assert_eq!(normalise("U.S.A."), "usa");
        assert_eq!(normalise("ÅLAND"), "åland");
        assert_eq!(normalise(""), "");
        assert_eq!(to_iso_code("DE").as_deref(), Some("DE"));
        assert_eq!(to_iso_code("p l"), None);
        assert_eq!(to_iso_code("p1"), None);
        assert_eq!(to_iso_code("żż"), None);
        assert_eq!(to_iso_code("abc"), None);
    }

    #[test]
    fn tax_is_extracted_from_gross_amounts() {
        assert_eq!(tax_in(d("123.00"), d("23")).to_string(), "23.00");
        assert_eq!(tax_in(d("0.01"), d("23")).to_string(), "0.00");
        assert_eq!(tax_in(d("-5"), d("23")).to_string(), "0.00");
        assert_eq!(tax_in(d("10"), d("-1")).to_string(), "0.00");
        let (rate, tax, net) = vat_breakdown(d("100"), d("8.5"));
        assert_eq!(rate.to_string(), "8.50");
        assert_eq!(tax.to_string(), "7.83");
        assert_eq!(net.to_string(), "92.17");
        let (rate, tax, net) = vat_breakdown(d("19.995"), d("0"));
        assert_eq!(
            (rate.to_string(), tax.to_string(), net.to_string()),
            ("0.00".into(), "0.00".into(), "20.00".into())
        );
    }

    #[test]
    fn previews_serialise_as_numbers() {
        let preview = breakdown("PL".into(), d("10"), d("23"));
        assert_eq!(
            crate::json::to_string(&preview),
            r#"{"country":"PL","rate":23.00,"taxAmount":1.87,"netAmount":8.13,"totalAmount":10.00}"#
        );
    }

    #[test]
    fn rate_bodies_are_bounded_to_fifty_percent() {
        let bind = |json: &str| bind_rate(&json_headers(), json.as_bytes());
        let (name, rate) = bind(r#"{"countryName":" Poland ","rate":23}"#).unwrap();
        assert_eq!((name.as_str(), rate.to_string().as_str()), ("Poland", "23"));
        assert!(bind(r#"{"countryName":"X","rate":0}"#).is_ok());
        assert!(bind(r#"{"countryName":"X","rate":50.00}"#).is_ok());
        assert_eq!(
            errors(bind(r#"{"countryName":"X","rate":50.01}"#)),
            [("rate".to_owned(), RATE_RANGE.to_owned())]
        );
        assert_eq!(
            errors(bind(r#"{"countryName":"X","rate":-0.01}"#)),
            [("rate".to_owned(), RATE_RANGE.to_owned())]
        );
        assert_eq!(
            errors(bind(r#"{"countryName":"X","rate":1.234}"#)),
            [(
                "rate".to_owned(),
                "Rate must have at most 2 decimals".to_owned()
            )]
        );
        assert_eq!(
            errors(bind("{}")),
            [
                (
                    "countryName".to_owned(),
                    "Country name is required".to_owned()
                ),
                ("rate".to_owned(), "Rate is required".to_owned()),
            ]
        );
        assert_eq!(
            rate_not_found("XX"),
            ApiError::Custom(
                StatusCode::NOT_FOUND,
                "VAT rate not found for country: XX".into()
            )
        );
    }
}
