//! Product reviews (`ProductReviewController`, `AdminReviewController`, `ReviewService`):
//! customers who received a product review it once; reviews wait for moderation. An unknown
//! product is Spring's `/error` 404 here (`ProductNotFoundException` has no advice on these
//! controllers).

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use chrono::NaiveDateTime;
use serde::Serialize;
use serde_json::{Map, Value};
use sqlx::{PgConnection, Row};

use crate::AppState;
use crate::body;
use crate::decimal::JavaDecimal;
use crate::domain::{DomainError, DomainResult};
use crate::error::{ApiError, ApiResult};
use crate::params::{self, Query};
use crate::routing::{Access, Routes};
use crate::security::Principal;
use crate::users::{caller, json, json_status};
use crate::validation::Violations;

use super::{local_date_time, local_now, product_exists};

const NOT_ELIGIBLE: &str = "Only customers who received this product can review it";
const ALREADY_REVIEWED: &str = "You have already reviewed this product";
const REVIEW_NOT_FOUND: &str = "Review not found";
const TITLE_LENGTH: &str = "Title must be between 3 and 120 characters";
const BODY_LENGTH: &str = "Review text must be between 10 and 2000 characters";
const STATUSES: [&str; 3] = ["PENDING", "APPROVED", "REJECTED"];
const DECISIONS: [&str; 2] = ["APPROVED", "REJECTED"];

pub(crate) fn routes(routes: &mut Routes) {
    use Access::{Admin, Authenticated};
    let base = "/api/v1/products/{productId}/reviews";
    let mine = format!("{base}/mine");
    routes
        .route(Method::GET, base, Authenticated, list)
        .route(Method::POST, base, Authenticated, create)
        .route(
            Method::GET,
            &format!("{base}/summary"),
            Authenticated,
            summary,
        )
        .route(Method::DELETE, &mine, Authenticated, delete_mine)
        .route(Method::PUT, &mine, Authenticated, update_mine)
        .route(Method::GET, &mine, Authenticated, get_mine)
        .route(
            Method::GET,
            "/api/v1/admin/reviews",
            Admin,
            moderation_queue,
        )
        .route(
            Method::PUT,
            "/api/v1/admin/reviews/{id}/moderation",
            Admin,
            moderate,
        );
}

/// `ProductNotFoundException` without an advice: the `/error` 404.
fn missing_product(error: DomainError) -> ApiError {
    match error {
        DomainError::ProductNotFound => ApiError::BootError(StatusCode::NOT_FOUND),
        other => other.into(),
    }
}

async fn require_product(conn: &mut PgConnection, id: i64) -> DomainResult<()> {
    if product_exists(conn, id).await? {
        Ok(())
    } else {
        Err(DomainError::ProductNotFound)
    }
}

/// `ReviewDto`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ReviewDto {
    id: i64,
    product_id: i64,
    product_name: String,
    username: String,
    rating: i32,
    title: String,
    body: String,
    status: String,
    moderation_note: Option<String>,
    #[serde(serialize_with = "local_date_time")]
    created_at: NaiveDateTime,
    #[serde(serialize_with = "local_date_time")]
    updated_at: NaiveDateTime,
}

#[derive(Debug, Clone)]
struct Review {
    id: i64,
    product_id: i64,
    product_name: String,
    username: String,
    rating: i32,
    title: String,
    body: String,
    status: String,
    moderation_note: Option<String>,
    moderated_by: Option<String>,
    created_at: NaiveDateTime,
    updated_at: NaiveDateTime,
}

const REVIEW_COLUMNS: &str = "r.id, r.product_id, p.name AS product_name, r.username, r.rating, \
     r.title, r.body, r.status, r.moderation_note, r.moderated_by, r.created_at, r.updated_at";

impl Review {
    fn from_row(row: &sqlx::postgres::PgRow) -> Result<Self, sqlx::Error> {
        Ok(Review {
            id: row.try_get("id")?,
            product_id: row.try_get("product_id")?,
            product_name: row.try_get("product_name")?,
            username: row.try_get("username")?,
            rating: row.try_get("rating")?,
            title: row.try_get("title")?,
            body: row.try_get("body")?,
            status: row.try_get("status")?,
            moderation_note: row.try_get("moderation_note")?,
            moderated_by: row.try_get("moderated_by")?,
            created_at: row.try_get("created_at")?,
            updated_at: row.try_get("updated_at")?,
        })
    }

    fn dto(&self, include_moderation: bool) -> ReviewDto {
        ReviewDto {
            id: self.id,
            product_id: self.product_id,
            product_name: self.product_name.clone(),
            username: self.username.clone(),
            rating: self.rating,
            title: self.title.clone(),
            body: self.body.clone(),
            status: self.status.clone(),
            moderation_note: if include_moderation {
                self.moderation_note.clone()
            } else {
                None
            },
            created_at: self.created_at,
            updated_at: self.updated_at,
        }
    }
}

async fn find_mine(
    conn: &mut PgConnection,
    product_id: i64,
    username: &str,
) -> DomainResult<Option<Review>> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {REVIEW_COLUMNS} FROM product_reviews r JOIN products p ON p.id = r.product_id \
         WHERE r.product_id = $1 AND r.username = $2"
    )))
    .bind(product_id)
    .bind(username)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(row.map(|row| Review::from_row(&row)).transpose()?)
}

/// `OrderRepository.existsOrderedProductWithStatus(DELIVERED)`.
async fn has_received(
    conn: &mut PgConnection,
    username: &str,
    product_id: i64,
) -> DomainResult<bool> {
    Ok(sqlx::query_scalar(
        "SELECT count(i.id) > 0 FROM order_items i JOIN orders o ON o.id = i.order_id \
         WHERE o.username = $1 AND i.product_id = $2 AND o.status = 'DELIVERED'",
    )
    .bind(username)
    .bind(product_id)
    .fetch_one(&mut *conn)
    .await?)
}

/// `ReviewRequestDto`: rating, trimmed title and body.
fn bind_request(headers: &HeaderMap, bytes: &[u8]) -> ApiResult<(i32, String, String)> {
    let object = body::read_object(headers, bytes)?;
    let (mut rating, mut title, mut text) = (None, None, None);
    for (key, value) in &object.fields {
        match key.as_str() {
            "rating" => rating = body::integer(value, key)?,
            "title" => title = body::string(value, key)?,
            "body" => text = body::string(value, key)?,
            _ => {}
        }
    }
    let mut v = Violations::new();
    match rating {
        None => v.add("rating", "NotNull", "Rating is required"),
        Some(r) if r < 1 => v.add("rating", "Min", "Rating must be between 1 and 5"),
        Some(r) if r > 5 => v.add("rating", "Max", "Rating must be between 1 and 5"),
        Some(_) => {}
    }
    v.field("title", title.as_deref())
        .not_blank("Title is required")
        .size_max(120, TITLE_LENGTH)
        .min_length_unless_blank(3, TITLE_LENGTH);
    v.field("body", text.as_deref())
        .not_blank("Review text is required")
        .size_max(2000, BODY_LENGTH)
        .min_length_unless_blank(10, BODY_LENGTH);
    v.finish()?;
    Ok((
        rating.unwrap_or_default(),
        crate::validation::java_trim(&title.unwrap_or_default()).to_owned(),
        crate::validation::java_trim(&text.unwrap_or_default()).to_owned(),
    ))
}

fn product_id(uri: &Uri) -> ApiResult<i64> {
    params::long_segment(uri, 4, "productId")
}

async fn list(State(state): State<AppState>, uri: Uri, headers: HeaderMap) -> ApiResult<Response> {
    let id = product_id(&uri)?;
    let query = Query::of(&uri);
    let page = query.int("page", 0)?.max(0);
    let size = query.int("size", 10)?.clamp(1, 50);
    let mut conn = state.pool.begin().await?;
    require_product(&mut conn, id)
        .await
        .map_err(missing_product)?;
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {REVIEW_COLUMNS} FROM product_reviews r JOIN products p ON p.id = r.product_id \
         WHERE r.product_id = $1 AND r.status = 'APPROVED' \
         ORDER BY r.created_at DESC, r.id DESC LIMIT $2 OFFSET $3"
    )))
    .bind(id)
    .bind(i64::from(size))
    .bind(i64::from(page) * i64::from(size))
    .fetch_all(&mut *conn)
    .await?;
    let total: i64 = sqlx::query_scalar(
        "SELECT count(id) FROM product_reviews WHERE product_id = $1 AND status = 'APPROVED'",
    )
    .bind(id)
    .fetch_one(&mut *conn)
    .await?;
    conn.commit().await?;
    let content = rows
        .iter()
        .map(|row| Review::from_row(row).map(|r| r.dto(false)))
        .collect::<Result<Vec<_>, _>>()?;
    json(&headers, &super::PageDto::new(content, page, size, total))
}

/// `ReviewSummaryDto`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Summary {
    product_id: i64,
    average_rating: Option<JavaDecimal>,
    review_count: i64,
    distribution: Map<String, Value>,
}

async fn summary(
    State(state): State<AppState>,
    uri: Uri,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let id = product_id(&uri)?;
    let mut conn = state.pool.begin().await?;
    require_product(&mut conn, id)
        .await
        .map_err(missing_product)?;
    let rows = sqlx::query(
        "SELECT rating, count(id) FROM product_reviews WHERE product_id = $1 \
         AND status = 'APPROVED' GROUP BY rating",
    )
    .bind(id)
    .fetch_all(&mut *conn)
    .await?;
    conn.commit().await?;
    let mut counts = [0_i64; 5];
    for row in rows {
        let rating: i32 = row.try_get(0)?;
        let count: i64 = row.try_get(1)?;
        if let Some(slot) = usize::try_from(rating - 1)
            .ok()
            .and_then(|i| counts.get_mut(i))
        {
            *slot = count;
        }
    }
    let total: i64 = counts.iter().sum();
    let weighted: i64 = counts
        .iter()
        .zip(1_i64..)
        .map(|(count, rating)| count * rating)
        .sum();
    let mut distribution = Map::new();
    for (rating, count) in (1..=5).zip(counts) {
        distribution.insert(rating.to_string(), Value::from(count));
    }
    let body = Summary {
        product_id: id,
        average_rating: (total > 0).then(|| JavaDecimal::divide_half_up(weighted, total, 1)),
        review_count: total,
        distribution,
    };
    json(&headers, &body)
}

/// `MyReviewDto`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Mine {
    can_review: bool,
    reason: Option<&'static str>,
    review: Option<ReviewDto>,
}

async fn get_mine(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    uri: Uri,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let id = product_id(&uri)?;
    let username = caller(&principal)?.username.clone();
    let mut conn = state.pool.begin().await?;
    require_product(&mut conn, id)
        .await
        .map_err(missing_product)?;
    let body = if let Some(review) = find_mine(&mut conn, id, &username).await? {
        Mine {
            can_review: false,
            reason: Some(ALREADY_REVIEWED),
            review: Some(review.dto(true)),
        }
    } else {
        let eligible = has_received(&mut conn, &username, id).await?;
        Mine {
            can_review: eligible,
            reason: (!eligible).then_some(NOT_ELIGIBLE),
            review: None,
        }
    };
    conn.commit().await?;
    json(&headers, &body)
}

async fn create(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    uri: Uri,
    headers: HeaderMap,
    bytes: Bytes,
) -> ApiResult<Response> {
    let id = product_id(&uri)?;
    let (rating, title, text) = bind_request(&headers, &bytes)?;
    let username = caller(&principal)?.username.clone();
    let mut tx = state.pool.begin().await?;
    require_product(&mut tx, id)
        .await
        .map_err(missing_product)?;
    if !has_received(&mut tx, &username, id).await? {
        return Err(DomainError::Forbidden(NOT_ELIGIBLE.into()).into());
    }
    if find_mine(&mut tx, id, &username).await?.is_some() {
        return Err(DomainError::Conflict(ALREADY_REVIEWED.into()).into());
    }
    let created_at = local_now();
    let updated_at = local_now();
    let review_id: i64 = sqlx::query_scalar(
        "INSERT INTO product_reviews (body, created_at, moderated_by, moderation_note, \
         product_id, rating, status, title, updated_at, username) \
         VALUES ($1, $2, NULL, NULL, $3, $4, 'PENDING', $5, $6, $7) RETURNING id",
    )
    .bind(&text)
    .bind(created_at)
    .bind(id)
    .bind(rating)
    .bind(&title)
    .bind(updated_at)
    .bind(&username)
    .fetch_one(&mut *tx)
    .await
    .map_err(DomainError::from)?;
    let review = find_mine(&mut tx, id, &username)
        .await?
        .filter(|review| review.id == review_id)
        .ok_or(ApiError::Internal)?;
    tx.commit().await?;
    json_status(&headers, StatusCode::CREATED, &review.dto(true))
}

/// Writes a review as Hibernate flushes it: only when a value changed, then `updated_at` moves.
async fn write_review(
    conn: &mut PgConnection,
    stored: &Review,
    review: &mut Review,
) -> DomainResult<()> {
    let dirty = stored.rating != review.rating
        || stored.title != review.title
        || stored.body != review.body
        || stored.status != review.status
        || stored.moderation_note != review.moderation_note
        || stored.moderated_by != review.moderated_by;
    if !dirty {
        return Ok(());
    }
    review.updated_at = local_now();
    sqlx::query(
        "UPDATE product_reviews SET body = $2, moderated_by = $3, moderation_note = $4, \
         rating = $5, status = $6, title = $7, updated_at = $8 WHERE id = $1",
    )
    .bind(review.id)
    .bind(&review.body)
    .bind(&review.moderated_by)
    .bind(&review.moderation_note)
    .bind(review.rating)
    .bind(&review.status)
    .bind(&review.title)
    .bind(review.updated_at)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

async fn update_mine(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    uri: Uri,
    headers: HeaderMap,
    bytes: Bytes,
) -> ApiResult<Response> {
    let id = product_id(&uri)?;
    let (rating, title, text) = bind_request(&headers, &bytes)?;
    let username = caller(&principal)?.username.clone();
    let mut tx = state.pool.begin().await?;
    require_product(&mut tx, id)
        .await
        .map_err(missing_product)?;
    let stored = find_mine(&mut tx, id, &username)
        .await?
        .ok_or_else(|| DomainError::NotFound(REVIEW_NOT_FOUND.into()))?;
    let mut review = stored.clone();
    review.rating = rating;
    review.title = title;
    review.body = text;
    review.status = "PENDING".into();
    review.moderation_note = None;
    review.moderated_by = None;
    write_review(&mut tx, &stored, &mut review).await?;
    tx.commit().await?;
    json(&headers, &review.dto(true))
}

async fn delete_mine(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    uri: Uri,
) -> ApiResult<Response> {
    let id = product_id(&uri)?;
    let username = caller(&principal)?.username.clone();
    let mut tx = state.pool.begin().await?;
    require_product(&mut tx, id)
        .await
        .map_err(missing_product)?;
    let review = find_mine(&mut tx, id, &username)
        .await?
        .ok_or_else(|| DomainError::NotFound(REVIEW_NOT_FOUND.into()))?;
    sqlx::query("DELETE FROM product_reviews WHERE id = $1")
        .bind(review.id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn moderation_queue(
    State(state): State<AppState>,
    uri: Uri,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let query = Query::of(&uri);
    let status = query.enumeration("status", &STATUSES)?;
    let page = query.int("page", 0)?.max(0);
    let size = query.int("size", 20)?.clamp(1, 100);
    let filter = "($1::text IS NULL OR r.status = $1)";
    let mut conn = state.pool.begin().await?;
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {REVIEW_COLUMNS} FROM product_reviews r JOIN products p ON p.id = r.product_id \
         WHERE {filter} ORDER BY r.created_at ASC, r.id ASC LIMIT $2 OFFSET $3"
    )))
    .bind(status)
    .bind(i64::from(size))
    .bind(i64::from(page) * i64::from(size))
    .fetch_all(&mut *conn)
    .await?;
    let total: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT count(r.id) FROM product_reviews r WHERE {filter}"
    )))
    .bind(status)
    .fetch_one(&mut *conn)
    .await?;
    conn.commit().await?;
    let content = rows
        .iter()
        .map(|row| Review::from_row(row).map(|r| r.dto(true)))
        .collect::<Result<Vec<_>, _>>()?;
    json(&headers, &super::PageDto::new(content, page, size, total))
}

async fn moderate(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    uri: Uri,
    headers: HeaderMap,
    bytes: Bytes,
) -> ApiResult<Response> {
    let id = params::long_segment(&uri, 5, "id")?;
    let object = body::read_object(&headers, &bytes)?;
    let (mut decision, mut note) = (None, None);
    for (key, value) in &object.fields {
        match key.as_str() {
            "decision" => decision = body::enumeration(value, key, &DECISIONS)?,
            "note" => note = body::string(value, key)?,
            _ => {}
        }
    }
    let mut v = Violations::new();
    if decision.is_none() {
        v.add("decision", "NotNull", "Decision is required");
    }
    v.field("note", note.as_deref())
        .size_max(500, "Note cannot exceed 500 characters");
    v.finish()?;
    let moderator = caller(&principal)?.username.clone();
    let mut tx = state.pool.begin().await?;
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {REVIEW_COLUMNS} FROM product_reviews r JOIN products p ON p.id = r.product_id \
         WHERE r.id = $1"
    )))
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let stored = row
        .map(|row| Review::from_row(&row))
        .transpose()?
        .ok_or_else(|| DomainError::NotFound(REVIEW_NOT_FOUND.into()))?;
    let note = note
        .filter(|n| !crate::validation::java_is_blank(n))
        .map(|n| crate::validation::java_trim(&n).to_owned());
    if decision == Some("REJECTED") && note.is_none() {
        return Err(
            DomainError::Invalid("A note is required when rejecting a review".into()).into(),
        );
    }
    let mut review = stored.clone();
    review.status = decision.unwrap_or("APPROVED").to_owned();
    review.moderation_note = note;
    review.moderated_by = Some(moderator);
    write_review(&mut tx, &stored, &mut review).await?;
    tx.commit().await?;
    json(&headers, &review.dto(true))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn json_headers() -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("application/json"),
        );
        headers
    }

    fn bind(json: &str) -> ApiResult<(i32, String, String)> {
        bind_request(&json_headers(), json.as_bytes())
    }

    fn errors(json: &str) -> Vec<(String, String)> {
        match bind(json) {
            Err(ApiError::Validation(errors)) => errors,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn reviews_are_trimmed() {
        assert_eq!(
            bind(r#"{"rating":5,"title":"  Great ","body":" Works really well \n"}"#).unwrap(),
            (5, "Great".to_owned(), "Works really well".to_owned())
        );
    }

    #[test]
    fn ratings_are_one_to_five() {
        for rating in ["0", "6", "-1"] {
            assert_eq!(
                errors(&format!(
                    r#"{{"rating":{rating},"title":"Nice","body":"Long enough text"}}"#
                )),
                [(
                    "rating".to_owned(),
                    "Rating must be between 1 and 5".to_owned()
                )]
            );
        }
        assert_eq!(
            errors(r#"{"title":"Nice","body":"Long enough text"}"#),
            [("rating".to_owned(), "Rating is required".to_owned())]
        );
    }

    #[test]
    fn title_and_body_lengths() {
        assert_eq!(
            errors(r#"{"rating":1,"title":"ab","body":"too short"}"#),
            [
                ("body".to_owned(), BODY_LENGTH.to_owned()),
                ("title".to_owned(), TITLE_LENGTH.to_owned()),
            ]
        );
        assert_eq!(
            errors(r#"{"rating":1,"title":" ","body":""}"#),
            [
                ("body".to_owned(), "Review text is required".to_owned()),
                ("title".to_owned(), "Title is required".to_owned()),
            ]
        );
        let long = format!(
            r#"{{"rating":1,"title":"{}","body":"{}"}}"#,
            "t".repeat(121),
            "b".repeat(2001)
        );
        assert_eq!(
            errors(&long),
            [
                ("body".to_owned(), BODY_LENGTH.to_owned()),
                ("title".to_owned(), TITLE_LENGTH.to_owned()),
            ]
        );
        // The length counts the untrimmed text.
        assert!(bind(r#"{"rating":1,"title":"a  ","body":"x         "}"#).is_ok());
    }

    #[test]
    fn missing_products_are_the_error_page() {
        assert_eq!(
            missing_product(DomainError::ProductNotFound),
            ApiError::BootError(StatusCode::NOT_FOUND)
        );
        assert_eq!(
            missing_product(DomainError::Forbidden("no".into())),
            ApiError::Custom(StatusCode::FORBIDDEN, "no".into())
        );
        assert_eq!(
            product_id(&"/api/v1/products/77/reviews".parse().unwrap()).unwrap(),
            77
        );
    }

    #[test]
    fn moderation_notes_are_shown_only_to_moderators() {
        let at = chrono::NaiveDate::from_ymd_opt(2024, 1, 2)
            .unwrap()
            .and_hms_opt(3, 4, 5)
            .unwrap();
        let review = Review {
            id: 1,
            product_id: 2,
            product_name: "P".into(),
            username: "u".into(),
            rating: 4,
            title: "t".into(),
            body: "b".into(),
            status: "REJECTED".into(),
            moderation_note: Some("spam".into()),
            moderated_by: Some("admin".into()),
            created_at: at,
            updated_at: at,
        };
        assert_eq!(review.dto(true).moderation_note.as_deref(), Some("spam"));
        let public = crate::json::to_string(&review.dto(false));
        assert_eq!(
            public,
            r#"{"id":1,"productId":2,"productName":"P","username":"u","rating":4,"title":"t","body":"b","status":"REJECTED","moderationNote":null,"createdAt":"2024-01-02T03:04:05","updatedAt":"2024-01-02T03:04:05"}"#
        );
    }
}
