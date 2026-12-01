//! The internal API of llm-service (`X-Service-Token: ${LLM_SERVICE_TOKEN}`), which serves
//! `/api/v1/ollama/*` behind the gateway. The backend keeps what that API reads: it checks the
//! callers' tokens, answers their system prompts, the products the tool functions look up, and
//! stores the traffic records of the exchanges llm-service answered.
//!
//! * `POST /internal/v1/llm/introspect` `{"token"}`: what [`security::authenticate_token`] makes
//!   of a bearer token, `{"outcome":"user","username","roles"}` or `{"outcome":"invalid" |
//!   "internal" | "unavailable"}`.
//! * `GET /internal/v1/llm/prompts?username=`: the effective chat and tool system prompts; 404
//!   when the user no longer exists.
//! * `GET /internal/v1/llm/products/{id}`, `GET /internal/v1/llm/products?name=`: the product as
//!   `ProductDto`; 404 when there is none.
//! * `GET /internal/v1/llm/product-summaries?category&inStockOnly&limit&offset`: the ids and names
//!   `list_products` shows, and how many products match.
//! * `POST /internal/v1/traffic/records`: one exchange, captured as `TrafficLoggingFilter` would
//!   have captured it here ([`crate::traffic::ingest`]).

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{Method, StatusCode, Uri};
use axum::response::Response;
use serde::Serialize;
use sqlx::Row;

use crate::AppState;
use crate::error::{ApiError, ApiResult};
use crate::params::Query;
use crate::routing::{Access, Routes};
use crate::security::{self, AuthFailure, Principal};
use crate::users::store::Prompt;

pub(crate) fn routes(routes: &mut Routes) {
    use Access::ServiceToken;
    routes
        .route(
            Method::POST,
            "/internal/v1/llm/introspect",
            ServiceToken,
            introspect,
        )
        .route(
            Method::GET,
            "/internal/v1/llm/prompts",
            ServiceToken,
            prompts,
        )
        .route(
            Method::GET,
            "/internal/v1/llm/products",
            ServiceToken,
            product_by_name,
        )
        .route(
            Method::GET,
            "/internal/v1/llm/products/{id}",
            ServiceToken,
            product_by_id,
        )
        .route(
            Method::GET,
            "/internal/v1/llm/product-summaries",
            ServiceToken,
            product_summaries,
        )
        .route(
            Method::POST,
            "/internal/v1/traffic/records",
            ServiceToken,
            crate::traffic::ingest::record,
        );
}

fn ok<T: Serialize>(body: &T) -> Response {
    crate::error::response(StatusCode::OK, body)
}

fn not_found() -> Response {
    crate::error::empty(StatusCode::NOT_FOUND)
}

fn bad_request(message: &str) -> ApiError {
    ApiError::Argument(message.to_owned())
}

/// `POST /internal/v1/llm/introspect`.
async fn introspect(State(state): State<AppState>, bytes: Bytes) -> ApiResult<Response> {
    let body: serde_json::Value =
        serde_json::from_slice(&bytes).map_err(|_| bad_request("A JSON body is required"))?;
    let token = body
        .get("token")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| bad_request("token is required"))?;
    let outcome = security::authenticate_token(&state.jwt, &state.pool, token).await;
    Ok(ok(&match outcome {
        Ok(Principal::User(user)) => serde_json::json!({
            "outcome": "user",
            "username": user.username,
            "roles": user.roles.iter().map(|role| role.authority()).collect::<Vec<_>>(),
        }),
        // A token without a subject is not anonymous: `authenticate_token` answers Internal.
        Ok(Principal::Anonymous) | Err(AuthFailure::Internal) => {
            serde_json::json!({ "outcome": "internal" })
        }
        Err(AuthFailure::InvalidToken) => serde_json::json!({ "outcome": "invalid" }),
        Err(AuthFailure::DatabaseUnavailable) => serde_json::json!({ "outcome": "unavailable" }),
    }))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Prompts {
    chat_system_prompt: String,
    tool_system_prompt: String,
}

/// `GET /internal/v1/llm/prompts?username=`.
async fn prompts(State(state): State<AppState>, uri: Uri) -> ApiResult<Response> {
    let query = Query::of(&uri);
    let username = query
        .string("username")
        .ok_or_else(|| bad_request("username is required"))?;
    let user = security::User {
        username,
        roles: Vec::new(),
    };
    let mut conn = state.pool.acquire().await?;
    let chat = crate::users::effective_prompt(&mut conn, &user, Prompt::Chat).await;
    let chat = match chat {
        Ok(text) => text,
        Err(ApiError::BootError(StatusCode::NOT_FOUND)) => return Ok(not_found()),
        Err(error) => return Err(error),
    };
    let tool = crate::users::effective_prompt(&mut conn, &user, Prompt::Tool).await;
    let tool = match tool {
        Ok(text) => text,
        Err(ApiError::BootError(StatusCode::NOT_FOUND)) => return Ok(not_found()),
        Err(error) => return Err(error),
    };
    Ok(ok(&Prompts {
        chat_system_prompt: chat,
        tool_system_prompt: tool,
    }))
}

fn product_response(product: Option<&crate::catalog::Product>) -> Response {
    product.map_or_else(not_found, |product| {
        ok(&crate::catalog::ProductDto::from(product))
    })
}

/// `GET /internal/v1/llm/products/{id}`.
async fn product_by_id(State(state): State<AppState>, Path(id): Path<i64>) -> ApiResult<Response> {
    let mut conn = state.pool.acquire().await?;
    let product = crate::catalog::find_product(&mut conn, id).await?;
    Ok(product_response(product.as_ref()))
}

/// `GET /internal/v1/llm/products?name=`.
async fn product_by_name(State(state): State<AppState>, uri: Uri) -> ApiResult<Response> {
    let query = Query::of(&uri);
    let name = query
        .string("name")
        .ok_or_else(|| bad_request("name is required"))?;
    let product = crate::catalog::find_product_by_name(&state.pool, &name).await?;
    Ok(product_response(product.as_ref()))
}

#[derive(Serialize)]
struct Summary {
    id: i64,
    name: String,
}

#[derive(Serialize)]
struct Summaries {
    products: Vec<Summary>,
    total: i64,
}

/// `GET /internal/v1/llm/product-summaries`: `ProductService.listProducts` as the tool function
/// ran it (no ordering, as before). `category` is compared case-insensitively when it is not
/// blank; the caller lower-cases it.
async fn product_summaries(State(state): State<AppState>, uri: Uri) -> ApiResult<Response> {
    let query = Query::of(&uri);
    let category = query.string("category").unwrap_or_default();
    let in_stock = query.string("inStockOnly").as_deref() == Some("true");
    let number = |name: &str, default: i64| -> ApiResult<i64> {
        query.string(name).map_or(Ok(default), |text| {
            text.parse()
                .map_err(|_| bad_request(&format!("{name} must be a number")))
        })
    };
    let limit = number("limit", 25)?.clamp(1, 100);
    let offset = number("offset", 0)?.max(0);
    let mut filters = vec!["true"];
    if !category.trim().is_empty() {
        filters.push("lower(category) = $1");
    }
    if in_stock {
        filters.push("stock_quantity > 0");
    }
    let filter = filters.join(" AND ");
    // Fixed predicates only; the category is bound as `$1`, limit and offset are numbers.
    let count_sql = format!("SELECT count(*) FROM products WHERE {filter} AND $1 = $1");
    let total: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(count_sql.as_str()))
        .bind(&category)
        .fetch_one(&state.pool)
        .await?;
    let rows_sql = format!(
        "SELECT id, name FROM products WHERE {filter} AND $1 = $1 LIMIT {limit} OFFSET {offset}"
    );
    let products = sqlx::query(sqlx::AssertSqlSafe(rows_sql.as_str()))
        .bind(&category)
        .fetch_all(&state.pool)
        .await?
        .iter()
        .map(|row| {
            Ok(Summary {
                id: row.try_get("id")?,
                name: row.try_get("name")?,
            })
        })
        .collect::<Result<Vec<_>, sqlx::Error>>()?;
    Ok(ok(&Summaries { products, total }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_arguments_are_bad_requests() {
        assert!(matches!(bad_request("x"), ApiError::Argument(text) if text == "x"));
        assert_eq!(not_found().status(), StatusCode::NOT_FOUND);
    }
}
