//! CSV export and import of products (`AdminCatalogController`, `ProductCsvService`,
//! `CsvCodec`). The import validates every row first and applies all or nothing: stock changes
//! of existing products are ledger adjustments made before the write transaction and reversed
//! when anything later fails.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use uuid::Uuid;

use crate::AppState;
use crate::decimal::JavaDecimal;
use crate::domain::DomainError;
use crate::error::{ApiError, ApiResult};
use crate::params::Query;
use crate::routing::{Access, Routes};
use crate::security::Principal;
use crate::stock;
use crate::users::{caller, json_status};

use super::{
    NewProduct, PRODUCT_COLUMNS, Product, ProductFields, adjust_stock, find_product,
    insert_product, lock_product, write_product,
};

const MAX_BYTES: usize = 1024 * 1024;
/// `spring.servlet.multipart.max-request-size`.
const MAX_UPLOAD: usize = 2 * 1024 * 1024;
const MAX_ROWS: i32 = 1000;
const COLUMNS: [&str; 7] = [
    "id",
    "name",
    "description",
    "price",
    "stockQuantity",
    "category",
    "imageUrl",
];
/// `REQUIRED`, sorted.
const REQUIRED: [&str; 5] = ["category", "description", "name", "price", "stockQuantity"];
const CSV_REASON: &str = "CSV import";
const CSV_ROLLBACK_REASON: &str = "CSV import rollback";

pub(crate) fn routes(routes: &mut Routes) {
    use Access::Admin;
    routes
        .route(Method::GET, "/api/v1/admin/products/export", Admin, export)
        .route(Method::POST, "/api/v1/admin/products/import", Admin, import);
}

/// `CsvCodec.quoteIfNeeded`.
fn quote_if_needed(value: &str) -> String {
    if value.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_owned()
    }
}

/// `CsvCodec.textCell`: formula prefixes neutralised with a single quote.
fn text_cell(value: Option<&str>) -> String {
    match value {
        None | Some("") => String::new(),
        Some(value) => {
            if value.starts_with(['=', '+', '-', '@', '\t', '\r']) {
                quote_if_needed(&format!("'{value}"))
            } else {
                quote_if_needed(value)
            }
        }
    }
}

/// `CsvCodec.parse`: RFC 4180 records; `Err` with the detail of a malformed file.
fn parse(content: &str) -> Result<Vec<Vec<String>>, String> {
    let text = content.strip_prefix('\u{FEFF}').unwrap_or(content);
    let chars: Vec<char> = text.chars().collect();
    let mut records = Vec::new();
    let mut record: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut in_quotes = false;
    let mut after_quote = false;
    let mut line = 1;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if in_quotes {
            if c == '"' {
                if chars.get(i + 1) == Some(&'"') {
                    field.push('"');
                    i += 1;
                } else {
                    in_quotes = false;
                    after_quote = true;
                }
            } else {
                if c == '\n' {
                    line += 1;
                }
                field.push(c);
            }
        } else if c == '"' {
            if !field.is_empty() || after_quote {
                return Err(format!("Unexpected quote on line {line}"));
            }
            in_quotes = true;
        } else if c == ',' {
            record.push(std::mem::take(&mut field));
            after_quote = false;
        } else if c == '\r' || c == '\n' {
            record.push(std::mem::take(&mut field));
            after_quote = false;
            records.push(std::mem::take(&mut record));
            if c == '\r' && chars.get(i + 1) == Some(&'\n') {
                i += 1;
            }
            line += 1;
        } else {
            if after_quote {
                return Err(format!(
                    "Unexpected character after closing quote on line {line}"
                ));
            }
            field.push(c);
        }
        i += 1;
    }
    if in_quotes {
        return Err(format!(
            "Unterminated quoted field starting before line {line}"
        ));
    }
    if !field.is_empty() || !record.is_empty() || after_quote {
        record.push(field);
        records.push(record);
    }
    Ok(records)
}

/// `Accept` allows `text/csv` (the mapping's `produces`).
fn accepts_csv(headers: &HeaderMap) -> bool {
    let mut any = false;
    for value in headers
        .get_all(header::ACCEPT)
        .iter()
        .filter_map(|value| value.to_str().ok())
    {
        for item in value.split(',') {
            let mut parts = item.split(';');
            let essence = parts.next().unwrap_or("").trim().to_ascii_lowercase();
            if essence.is_empty() {
                continue;
            }
            any = true;
            let quality = parts
                .filter_map(|p| p.trim().strip_prefix("q="))
                .find_map(|q| q.trim().parse::<f32>().ok())
                .unwrap_or(1.0);
            if quality > 0.0 && matches!(essence.as_str(), "text/csv" | "text/*" | "*/*") {
                return true;
            }
        }
    }
    !any
}

async fn export(State(state): State<AppState>, headers: HeaderMap) -> ApiResult<Response> {
    if !accepts_csv(&headers) {
        // Refused by the mapping's `produces` before a handler runs: not traffic-captured.
        let mut refused = crate::body::not_acceptable().into_response();
        refused.extensions_mut().insert(crate::traffic::Unmatched);
        return Ok(refused);
    }
    let mut conn = state.pool.acquire().await?;
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {PRODUCT_COLUMNS} FROM products ORDER BY id"
    )))
    .fetch_all(&mut *conn)
    .await?;
    let mut csv = format!("{}\r\n", COLUMNS.join(","));
    for row in &rows {
        let product = Product::from_row(row)?;
        let _ = write!(
            csv,
            "{},{},{},{},{},{},{}\r\n",
            product.id,
            text_cell(Some(&product.name)),
            text_cell(Some(&product.description)),
            quote_if_needed(&product.price.to_plain_string()),
            product.stock_quantity,
            text_cell(Some(&product.category)),
            text_cell(product.image_url.as_deref()),
        );
    }
    let filename = format!("products-{}.csv", chrono::Utc::now().format("%Y%m%d"));
    let mut response = (StatusCode::OK, csv).into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/csv;charset=UTF-8"),
    );
    if let Ok(value) = HeaderValue::from_str(&format!("attachment; filename=\"{filename}\"")) {
        headers.insert(header::CONTENT_DISPOSITION, value);
    }
    Ok(response)
}

/// The `file` part of a `multipart/form-data` body; `Err` with the response of a body that is
/// not one.
fn file_part(headers: &HeaderMap, body: &[u8]) -> ApiResult<Vec<u8>> {
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    let essence = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if essence != "multipart/form-data" {
        let shown = if essence.is_empty() {
            "application/octet-stream".to_owned()
        } else {
            essence
        };
        return Err(ApiError::Custom(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            format!("Content type {shown} is not supported"),
        ));
    }
    if body.len() > MAX_UPLOAD {
        return Err(DomainError::TooLarge("Uploaded file is too large".into()).into());
    }
    let boundary = content_type
        .split(';')
        .skip(1)
        .filter_map(|p| p.trim().split_once('='))
        .find(|(k, _)| k.trim().eq_ignore_ascii_case("boundary"))
        .map(|(_, v)| v.trim().trim_matches('"').to_owned())
        .ok_or(ApiError::BootError(StatusCode::BAD_REQUEST))?;
    let delimiter = format!("--{boundary}").into_bytes();
    let mut position =
        find(body, &delimiter, 0).ok_or(ApiError::BootError(StatusCode::BAD_REQUEST))?;
    loop {
        position += delimiter.len();
        if body[position..].starts_with(b"--") {
            break;
        }
        let headers_start = position + usize::from(body[position..].starts_with(b"\r\n")) * 2;
        let headers_end = find(body, b"\r\n\r\n", headers_start)
            .ok_or(ApiError::BootError(StatusCode::BAD_REQUEST))?;
        let part_headers = String::from_utf8_lossy(&body[headers_start..headers_end]).to_string();
        let content_start = headers_end + 4;
        let mut closing = b"\r\n".to_vec();
        closing.extend_from_slice(&delimiter);
        let content_end = find(body, &closing, content_start)
            .ok_or(ApiError::BootError(StatusCode::BAD_REQUEST))?;
        let is_file = part_headers.lines().any(|line| {
            let lower = line.to_ascii_lowercase();
            lower.starts_with("content-disposition:")
                && line.split(';').any(|p| {
                    let p = p.trim();
                    p == "name=\"file\"" || p == "name=file"
                })
        });
        if is_file {
            return Ok(body[content_start..content_end].to_vec());
        }
        position = content_end + 2;
    }
    // MissingServletRequestPartException: Spring's `/error` 400.
    Err(ApiError::BootError(StatusCode::BAD_REQUEST))
}

fn find(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if from > haystack.len() {
        return None;
    }
    haystack[from..]
        .windows(needle.len())
        .position(|window| window == needle)
        .map(|at| at + from)
}

/// `ImportRowErrorDto`.
#[derive(Debug, Clone, Serialize)]
struct RowError {
    row: i32,
    field: String,
    message: String,
}

impl RowError {
    fn new(row: i32, field: &str, message: impl Into<String>) -> Self {
        RowError {
            row,
            field: field.to_owned(),
            message: message.into(),
        }
    }
}

/// `ImportReportDto`.
#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct Report {
    dry_run: bool,
    applied: bool,
    total_rows: i32,
    created: i32,
    updated: i32,
    unchanged: i32,
    errors: Vec<RowError>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    Create,
    Update,
    Unchanged,
}

#[derive(Debug, Clone)]
struct Planned {
    action: Action,
    product_id: Option<i64>,
    data: ProductFields,
    stock_delta: i32,
}

async fn import(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    uri: Uri,
    headers: HeaderMap,
    bytes: Bytes,
) -> ApiResult<Response> {
    let content = match file_part(&headers, &bytes) {
        Ok(content) => content,
        Err(error) => {
            let unsupported = matches!(
                &error,
                ApiError::Custom(status, _) if *status == StatusCode::UNSUPPORTED_MEDIA_TYPE
            );
            let mut refused = error.into_response();
            if unsupported {
                // The mapping's `consumes` refuses it before a handler runs: not captured.
                refused.extensions_mut().insert(crate::traffic::Unmatched);
            }
            return Ok(refused);
        }
    };
    let dry_run = Query::of(&uri).boolean("dryRun", false)?;
    let actor = caller(&principal)?.username.clone();
    let report = run_import(&state, &content, dry_run, &actor).await?;
    let status = if report.errors.is_empty() {
        StatusCode::OK
    } else {
        StatusCode::BAD_REQUEST
    };
    json_status(&headers, status, &report)
}

fn bad_request(message: impl Into<String>) -> ApiError {
    ApiError::Custom(StatusCode::BAD_REQUEST, message.into())
}

async fn run_import(
    state: &AppState,
    content: &[u8],
    dry_run: bool,
    actor: &str,
) -> ApiResult<Report> {
    if content.is_empty() {
        return Err(bad_request("CSV file is empty"));
    }
    if content.len() > MAX_BYTES {
        return Err(DomainError::TooLarge("CSV file must not exceed 1 MB".into()).into());
    }
    let text =
        std::str::from_utf8(content).map_err(|_| bad_request("CSV file must be UTF-8 encoded"))?;
    let records = parse(text).map_err(|detail| bad_request(format!("Malformed CSV: {detail}")))?;
    let mut report = Report {
        dry_run,
        ..Report::default()
    };
    let Some(header_record) = records.first() else {
        return Err(bad_request("CSV file is empty"));
    };
    let header = read_header(header_record, &mut report);
    if !report.errors.is_empty() {
        return Ok(report);
    }
    let plan = {
        let mut tx = state.pool.begin().await?;
        let plan = plan(&mut tx, &records, &header, &mut report).await?;
        tx.commit().await?;
        plan
    };
    report.errors.sort_by_key(|error| error.row);
    if !report.errors.is_empty() || dry_run {
        return Ok(report);
    }
    let mut adjusted: Vec<(i64, i32)> = Vec::new();
    let outcome = apply(state, &plan, actor, &mut adjusted).await;
    match outcome {
        Ok(commands) => {
            for command in commands {
                state.stock.send_now(command).await;
            }
            report.applied = true;
            Ok(report)
        }
        Err(error) => {
            for (product_id, delta) in adjusted.iter().rev() {
                if let Err(failure) = adjust_stock(
                    state,
                    *product_id,
                    Some(-delta),
                    Some(CSV_ROLLBACK_REASON.into()),
                    Some(Uuid::new_v4()),
                    actor,
                )
                .await
                {
                    tracing::error!(
                        "Could not reverse the CSV import adjustment of {delta} for product {product_id}: {failure}"
                    );
                }
            }
            Err(error)
        }
    }
}

/// The adjustments, then one transaction with the new and changed products; the ids of the new
/// products' `INITIAL_STOCK` commands.
async fn apply(
    state: &AppState,
    plan: &[Planned],
    actor: &str,
    adjusted: &mut Vec<(i64, i32)>,
) -> ApiResult<Vec<i64>> {
    for row in plan {
        if row.action == Action::Update && row.stock_delta != 0 {
            let product_id = row.product_id.unwrap_or_default();
            adjust_stock(
                state,
                product_id,
                Some(row.stock_delta),
                Some(CSV_REASON.into()),
                Some(Uuid::new_v4()),
                actor,
            )
            .await?;
            adjusted.push((product_id, row.stock_delta));
        }
    }
    let mut tx = state.pool.begin().await?;
    let mut commands = Vec::new();
    for row in plan {
        match row.action {
            Action::Create => {
                let product =
                    insert_product(&mut tx, &NewProduct::from_valid(row.data.clone())).await?;
                commands.push(
                    stock::record_initial_stock(&mut tx, product.id, product.stock_quantity, actor)
                        .await?,
                );
            }
            Action::Update => {
                let product_id = row.product_id.unwrap_or_default();
                let stored = lock_product(&mut tx, product_id).await?.ok_or_else(|| {
                    DomainError::Conflict(format!("Product not found: {product_id}"))
                })?;
                let mut product = stored.clone();
                let data = &row.data;
                product.name = data.name.clone().unwrap_or_default();
                product.description = data.description.clone().unwrap_or_default();
                if let Some(price) = &data.price {
                    product.price = price.clone();
                }
                product.category = data.category.clone().unwrap_or_default();
                product.image_url = Some(data.image_url.clone().unwrap_or_default());
                write_product(&mut tx, &stored, &mut product).await?;
            }
            Action::Unchanged => {}
        }
    }
    tx.commit().await?;
    Ok(commands)
}

fn read_header(record: &[String], report: &mut Report) -> HashMap<&'static str, usize> {
    let mut header = HashMap::new();
    for (index, name) in record.iter().enumerate() {
        let name = crate::validation::java_trim(name);
        match COLUMNS
            .iter()
            .find(|c| c.to_lowercase() == name.to_lowercase())
        {
            None => report
                .errors
                .push(RowError::new(1, "file", format!("Unknown column: {name}"))),
            Some(column) => {
                if header.contains_key(column) {
                    report.errors.push(RowError::new(
                        1,
                        "file",
                        format!("Duplicate column: {column}"),
                    ));
                } else {
                    header.insert(*column, index);
                }
            }
        }
    }
    for column in REQUIRED {
        if !header.contains_key(column) {
            report.errors.push(RowError::new(
                1,
                "file",
                format!("Missing required column: {column}"),
            ));
        }
    }
    header
}

fn value<'a>(
    record: &'a [String],
    header: &HashMap<&'static str, usize>,
    column: &str,
) -> Option<&'a str> {
    header
        .get(column)
        .and_then(|index| record.get(*index))
        .map(String::as_str)
}

async fn plan(
    conn: &mut sqlx::PgConnection,
    records: &[Vec<String>],
    header: &HashMap<&'static str, usize>,
    report: &mut Report,
) -> ApiResult<Vec<Planned>> {
    let mut plan = Vec::new();
    let mut seen: HashSet<i64> = HashSet::new();
    for (index, record) in records.iter().enumerate().skip(1) {
        if record
            .iter()
            .all(|cell| crate::validation::java_is_blank(cell))
        {
            continue;
        }
        let line = i32::try_from(index + 1).unwrap_or(i32::MAX);
        report.total_rows += 1;
        if report.total_rows > MAX_ROWS {
            return Err(bad_request(format!(
                "CSV import supports at most {MAX_ROWS} rows"
            )));
        }
        if let Some(row) =
            plan_row(conn, line, record, header, &mut seen, &mut report.errors).await?
        {
            plan.push(row);
        }
    }
    for row in &plan {
        match row.action {
            Action::Create => report.created += 1,
            Action::Update => report.updated += 1,
            Action::Unchanged => report.unchanged += 1,
        }
    }
    Ok(plan)
}

async fn plan_row(
    conn: &mut sqlx::PgConnection,
    line: i32,
    record: &[String],
    header: &HashMap<&'static str, usize>,
    seen: &mut HashSet<i64>,
    errors: &mut Vec<RowError>,
) -> ApiResult<Option<Planned>> {
    let before = errors.len();
    if record.len() != header.len() {
        errors.push(RowError::new(
            line,
            "file",
            format!(
                "Expected {} values but found {}",
                header.len(),
                record.len()
            ),
        ));
        return Ok(None);
    }
    let text = |column: &str| value(record, header, column).map(str::to_owned);
    let mut data = ProductFields {
        name: text("name"),
        description: text("description"),
        price: None,
        stock_quantity: None,
        category: text("category"),
        image_url: text("imageUrl").filter(|url| !crate::validation::java_is_blank(url)),
    };
    if let Some(price) =
        value(record, header, "price").filter(|p| !crate::validation::java_is_blank(p))
    {
        match JavaDecimal::parse(crate::validation::java_trim(price)) {
            Some(parsed) => data.price = Some(parsed),
            None => errors.push(RowError::new(line, "price", "Price must be a number")),
        }
    }
    if let Some(stock) =
        value(record, header, "stockQuantity").filter(|s| !crate::validation::java_is_blank(s))
    {
        match parse_java_int(crate::validation::java_trim(stock)) {
            Some(parsed) => data.stock_quantity = Some(parsed),
            None => errors.push(RowError::new(
                line,
                "stockQuantity",
                "Stock quantity must be a whole number",
            )),
        }
    }
    let parse_failures: HashSet<String> =
        errors[before..].iter().map(|e| e.field.clone()).collect();
    for violation in data.create_violations().into_list() {
        if !parse_failures.contains(&violation.field) {
            errors.push(RowError::new(line, &violation.field, violation.message));
        }
    }
    let mut existing: Option<Product> = None;
    if let Some(raw) =
        value(record, header, "id").filter(|id| !crate::validation::java_is_blank(id))
    {
        match parse_java_long(crate::validation::java_trim(raw)) {
            Some(id) => {
                if !seen.insert(id) {
                    errors.push(RowError::new(
                        line,
                        "id",
                        format!("Duplicate id in file: {id}"),
                    ));
                }
                existing = find_product(conn, id).await?;
                if existing.is_none() {
                    errors.push(RowError::new(
                        line,
                        "id",
                        format!("Product not found: {id}"),
                    ));
                }
            }
            None => errors.push(RowError::new(line, "id", "Id must be a whole number")),
        }
    }
    if errors.len() > before {
        return Ok(None);
    }
    let Some(product) = existing else {
        return Ok(Some(Planned {
            action: Action::Create,
            product_id: None,
            data,
            stock_delta: 0,
        }));
    };
    let requested = data.stock_quantity.unwrap_or_default();
    let same = Some(&product.name) == data.name.as_ref()
        && Some(&product.description) == data.description.as_ref()
        && data
            .price
            .as_ref()
            .is_some_and(|p| product.price.compare(p) == std::cmp::Ordering::Equal)
        && product.stock_quantity == requested
        && Some(&product.category) == data.category.as_ref()
        && product
            .image_url
            .clone()
            .filter(|url| !crate::validation::java_is_blank(url))
            == data.image_url;
    Ok(Some(Planned {
        action: if same {
            Action::Unchanged
        } else {
            Action::Update
        },
        product_id: Some(product.id),
        data,
        stock_delta: requested.wrapping_sub(product.stock_quantity),
    }))
}

/// `Integer.parseInt`.
fn parse_java_int(text: &str) -> Option<i32> {
    let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.strip_prefix('+').unwrap_or(text).parse().ok()
}

/// `Long.parseLong`.
fn parse_java_long(text: &str) -> Option<i64> {
    let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.strip_prefix('+').unwrap_or(text).parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csv_parses_and_escapes_like_the_codec() {
        assert_eq!(
            parse("\u{FEFF}a,\"b,\"\"c\"\"\"\r\n1,\"x\ny\"\n").unwrap(),
            vec![vec!["a", "b,\"c\""], vec!["1", "x\ny"]]
        );
        assert_eq!(parse("a,b").unwrap(), vec![vec!["a", "b"]]);
        assert_eq!(parse("a,\"\"").unwrap(), vec![vec!["a", ""]]);
        assert_eq!(parse("a\"b").unwrap_err(), "Unexpected quote on line 1");
        assert_eq!(
            parse("x\n\"a\"b").unwrap_err(),
            "Unexpected character after closing quote on line 2"
        );
        assert_eq!(
            parse("\"a\n\nb").unwrap_err(),
            "Unterminated quoted field starting before line 3"
        );
        assert_eq!(text_cell(Some("=SUM(A1)")), "'=SUM(A1)");
        assert_eq!(text_cell(Some("-1,5")), "\"'-1,5\"");
        assert_eq!(text_cell(Some("")), "");
    }

    #[test]
    fn multipart_bodies_yield_the_file_part() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("multipart/form-data; boundary=XyZ"),
        );
        let body = b"--XyZ\r\nContent-Disposition: form-data; name=\"other\"\r\n\r\nv\r\n--XyZ\r\nContent-Disposition: form-data; name=\"file\"; filename=\"p.csv\"\r\nContent-Type: text/csv\r\n\r\nname,price\r\nx,1\r\n--XyZ--\r\n";
        assert_eq!(file_part(&headers, body).unwrap(), b"name,price\r\nx,1");
        let missing =
            b"--XyZ\r\nContent-Disposition: form-data; name=\"other\"\r\n\r\nv\r\n--XyZ--\r\n";
        assert_eq!(
            file_part(&headers, missing).unwrap_err(),
            ApiError::BootError(StatusCode::BAD_REQUEST)
        );
    }
    fn accept(values: &[&'static str]) -> bool {
        let mut headers = HeaderMap::new();
        for value in values {
            headers.append(header::ACCEPT, HeaderValue::from_static(value));
        }
        accepts_csv(&headers)
    }

    fn multipart(content_type: &'static str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
        headers
    }

    #[test]
    fn records_split_on_every_line_ending() {
        assert_eq!(
            parse("a\rb\r\nc\nd").unwrap(),
            vec![vec!["a"], vec!["b"], vec!["c"], vec!["d"]]
        );
        assert_eq!(parse("").unwrap(), Vec::<Vec<String>>::new());
        assert_eq!(parse("\u{FEFF}").unwrap(), Vec::<Vec<String>>::new());
        // A trailing line break ends the last record; an empty line is a record of one cell.
        assert_eq!(
            parse("a\n\nb\n").unwrap(),
            vec![vec!["a"], vec![""], vec!["b"]]
        );
        assert_eq!(parse("a,").unwrap(), vec![vec!["a", ""]]);
        assert_eq!(parse(",").unwrap(), vec![vec!["", ""]]);
        assert_eq!(parse("\"\"").unwrap(), vec![vec![""]]);
        assert_eq!(parse("żółw,😀").unwrap(), vec![vec!["żółw", "😀"]]);
        assert_eq!(parse("\"a\r\nb\"").unwrap(), vec![vec!["a\r\nb"]]);
    }

    #[test]
    fn malformed_files_name_the_line() {
        assert_eq!(
            parse("a\nb\nc\"").unwrap_err(),
            "Unexpected quote on line 3"
        );
        assert_eq!(
            parse("\"a\"\"").unwrap_err(),
            "Unterminated quoted field starting before line 1"
        );
        assert_eq!(
            parse("\"a\" ,b").unwrap_err(),
            "Unexpected character after closing quote on line 1"
        );
        assert_eq!(
            parse("\"a\"\"b\"x").unwrap_err(),
            "Unexpected character after closing quote on line 1"
        );
    }

    #[test]
    fn cells_are_quoted_and_formulas_neutralised() {
        assert_eq!(quote_if_needed("plain"), "plain");
        assert_eq!(quote_if_needed("a\"b"), "\"a\"\"b\"");
        assert_eq!(quote_if_needed("a\rb"), "\"a\rb\"");
        assert_eq!(quote_if_needed(""), "");
        assert_eq!(text_cell(None), "");
        assert_eq!(text_cell(Some("+48 123")), "'+48 123");
        assert_eq!(text_cell(Some("@cmd")), "'@cmd");
        assert_eq!(text_cell(Some("\tx")), "'\tx");
        assert_eq!(text_cell(Some("\rx")), "\"'\rx\"");
        assert_eq!(text_cell(Some("a=b")), "a=b");
        assert_eq!(text_cell(Some("say \"hi\"")), "\"say \"\"hi\"\"\"");
        // A quoted cell parses back to the original text.
        let quoted = text_cell(Some("x, \"y\"\nz"));
        assert_eq!(parse(&quoted).unwrap(), vec![vec!["x, \"y\"\nz"]]);
    }

    #[test]
    fn csv_is_acceptable_unless_the_caller_rules_it_out() {
        assert!(accept(&[]));
        assert!(accept(&["text/csv"]));
        assert!(accept(&["TEXT/*"]));
        assert!(accept(&["application/json, */*;q=0.1"]));
        assert!(accept(&[" , "]));
        assert!(!accept(&["application/json"]));
        assert!(!accept(&["text/csv;q=0"]));
        assert!(!accept(&["text/plain", "application/xml"]));
        assert!(accept(&["application/json", "text/csv"]));
    }

    #[test]
    fn only_multipart_bodies_with_a_boundary_are_read() {
        assert_eq!(
            file_part(&HeaderMap::new(), b"x").unwrap_err(),
            ApiError::Custom(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "Content type application/octet-stream is not supported".into()
            )
        );
        assert_eq!(
            file_part(&multipart("Text/CSV; charset=UTF-8"), b"x").unwrap_err(),
            ApiError::Custom(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "Content type text/csv is not supported".into()
            )
        );
        assert_eq!(
            file_part(&multipart("multipart/form-data"), b"x").unwrap_err(),
            ApiError::BootError(StatusCode::BAD_REQUEST)
        );
        assert_eq!(
            file_part(
                &multipart("multipart/form-data; boundary=b"),
                b"no delimiter"
            )
            .unwrap_err(),
            ApiError::BootError(StatusCode::BAD_REQUEST)
        );
        assert_eq!(
            file_part(
                &multipart("multipart/form-data; boundary=b"),
                b"--b\r\nunterminated"
            )
            .unwrap_err(),
            ApiError::BootError(StatusCode::BAD_REQUEST)
        );
        let too_large = vec![b'x'; MAX_UPLOAD + 1];
        assert_eq!(
            file_part(&multipart("multipart/form-data; boundary=b"), &too_large).unwrap_err(),
            ApiError::Custom(
                StatusCode::PAYLOAD_TOO_LARGE,
                "Uploaded file is too large".into()
            )
        );
    }

    #[test]
    fn quoted_boundaries_and_unquoted_names_are_understood() {
        let headers = multipart("MULTIPART/FORM-DATA; BOUNDARY=\"a b\"");
        let body = b"--a b\r\ncontent-disposition: form-data; name=file\r\n\r\n\r\n--a b--";
        assert_eq!(file_part(&headers, body).unwrap(), b"");
        let body = b"preamble\r\n--a b\r\nContent-Disposition: form-data; name=\"file\"\r\n\r\nid\r\n--a b--";
        assert_eq!(file_part(&headers, body).unwrap(), b"id");
    }

    #[test]
    fn byte_search_starts_at_the_offset() {
        assert_eq!(find(b"abcabc", b"abc", 0), Some(0));
        assert_eq!(find(b"abcabc", b"abc", 1), Some(3));
        assert_eq!(find(b"abc", b"abc", 1), None);
        assert_eq!(find(b"abc", b"x", 3), None);
        assert_eq!(find(b"abc", b"x", 4), None);
    }

    #[test]
    fn headers_match_columns_case_insensitively() {
        let record = |names: &[&str]| names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>();
        let mut report = Report::default();
        let header = read_header(
            &record(&[
                " NAME ",
                "description",
                "Price",
                "stockquantity",
                "category",
                "id",
            ]),
            &mut report,
        );
        assert_eq!(report.errors.len(), 0, "{:?}", report.errors);
        assert_eq!(header["name"], 0);
        assert_eq!(header["stockQuantity"], 3);
        assert_eq!(header["id"], 5);

        let mut report = Report::default();
        read_header(&record(&["name", "name", "colour"]), &mut report);
        let messages: Vec<&str> = report.errors.iter().map(|e| e.message.as_str()).collect();
        assert_eq!(
            messages,
            [
                "Duplicate column: name",
                "Unknown column: colour",
                "Missing required column: category",
                "Missing required column: description",
                "Missing required column: price",
                "Missing required column: stockQuantity",
            ]
        );
        assert!(
            report
                .errors
                .iter()
                .all(|e| e.row == 1 && e.field == "file")
        );
    }

    #[test]
    fn values_come_from_the_mapped_column() {
        let header: HashMap<&'static str, usize> = [("name", 1), ("price", 5)].into();
        let record = vec!["a".to_owned(), "b".to_owned()];
        assert_eq!(value(&record, &header, "name"), Some("b"));
        assert_eq!(value(&record, &header, "price"), None);
        assert_eq!(value(&record, &header, "category"), None);
    }

    #[test]
    fn integers_parse_like_java() {
        assert_eq!(parse_java_int("+7"), Some(7));
        assert_eq!(parse_java_int("-7"), Some(-7));
        assert_eq!(parse_java_int("2147483647"), Some(i32::MAX));
        assert_eq!(parse_java_int("2147483648"), None);
        assert_eq!(parse_java_int("-2147483648"), Some(i32::MIN));
        for bad in ["", "+", "-", " 1", "1.0", "1e3", "+-1", "١"] {
            assert_eq!(parse_java_int(bad), None, "{bad}");
            assert_eq!(parse_java_long(bad), None, "{bad}");
        }
        assert_eq!(parse_java_long("9223372036854775807"), Some(i64::MAX));
        assert_eq!(parse_java_long("9223372036854775808"), None);
        assert_eq!(parse_java_long("007"), Some(7));
    }
}
