//! Error responses in every shape the Java backend produces (`docs/contract/rest.md` 1.3/1.4):
//!
//! 1. `ErrorDto` `{"message": ...}` printed by Jackson (pretty or compact per profile);
//! 2. the validation map `{"field": "message", ...}`;
//! 3. the argument error `{"error": ...}`;
//! 4. the security filter's hand-written text block (`ErrorResponseDefinition`), always
//!    `{\n    "message": "<msg>"\n}\n`, not escaped, `application/json;charset=UTF-8`;
//! 5. Spring Boot's `/error` body `{"timestamp","status","error","path"}`.
//!
//! Tomcat's own HTML error page is here too, for requests rejected before Spring sees them.

use axum::body::Body;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use serde_json::{Map, Value};

use crate::domain::DomainError;

use crate::json;

/// Content type of the bodies the security filters write by hand.
pub(crate) const FILTER_JSON: &str = "application/json;charset=UTF-8";
pub(crate) const APPLICATION_JSON: &str = "application/json";

pub(crate) const UNAUTHORIZED: &str = "Unauthorized";
pub(crate) const ACCESS_DENIED: &str = "Access denied";
pub(crate) const INVALID_TOKEN: &str = "Invalid or expired token";
pub(crate) const INTERNAL_ERROR: &str = "Internal server error";
pub(crate) const DATABASE_UNAVAILABLE: &str = "Database unavailable";
pub(crate) const RESOURCE_NOT_FOUND: &str = "Resource not found";

/// How Jackson prints a response body (`spring.jackson.serialization.indent-output`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct JsonStyle {
    pub pretty: bool,
}

impl JsonStyle {
    /// A Jackson-printed `application/json` response.
    pub(crate) fn response<T: Serialize + ?Sized>(self, status: StatusCode, body: &T) -> Response {
        with_type(
            status,
            APPLICATION_JSON,
            json::to_bytes(body, self.pretty).into(),
        )
    }

    /// `ErrorDto`: `{"message": ...}`.
    #[must_use]
    pub(crate) fn message(self, status: StatusCode, message: &str) -> Response {
        #[derive(Serialize)]
        struct ErrorDto<'a> {
            message: &'a str,
        }
        self.response(status, &ErrorDto { message })
    }

    /// The validation map, in the given (already priority-sorted) key order.
    #[must_use]
    pub(crate) fn validation(self, errors: &[(String, String)]) -> Response {
        let mut map = Map::new();
        for (field, message) in errors {
            map.entry(field.clone())
                .or_insert_with(|| Value::String(message.clone()));
        }
        self.response(StatusCode::BAD_REQUEST, &Value::Object(map))
    }

    /// The argument error: `{"error": ...}` with 400.
    #[must_use]
    pub(crate) fn argument(self, message: &str) -> Response {
        #[derive(Serialize)]
        struct ArgumentError<'a> {
            error: &'a str,
        }
        self.response(StatusCode::BAD_REQUEST, &ArgumentError { error: message })
    }

    /// Spring Boot's `/error` body. Boot 4 ignores the `server.error.include-*` properties the
    /// profiles still set, so `message` never appears (observed under `local`, which sets
    /// `include-message: always`).
    #[must_use]
    pub(crate) fn boot_error(self, status: StatusCode, path: &str) -> Response {
        #[derive(Serialize)]
        struct BootError<'a> {
            timestamp: String,
            status: u16,
            error: &'a str,
            path: &'a str,
        }
        let body = BootError {
            timestamp: json::format_date(chrono::Utc::now()),
            status: status.as_u16(),
            error: status.canonical_reason().unwrap_or(""),
            path,
        };
        self.response(status, &body)
    }
}

fn with_type(status: StatusCode, content_type: &'static str, body: Body) -> Response {
    let mut response = (status, body).into_response();
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    response
}

/// Whether Spring's `/error` mapping picks `errorHtml` (`produces = text/html`): the caller's
/// most preferred media range (highest quality, first on a tie) is `text/html`.
#[must_use]
pub(crate) fn prefers_html(headers: &axum::http::HeaderMap) -> bool {
    let mut best: Option<(f32, String)> = None;
    for value in headers
        .get_all(header::ACCEPT)
        .iter()
        .filter_map(|value| value.to_str().ok())
    {
        for item in value.split(',') {
            let mut parts = item.split(';');
            let range = parts.next().unwrap_or("").trim().to_ascii_lowercase();
            if range.is_empty() {
                continue;
            }
            let quality = parts
                .filter_map(|p| p.trim().strip_prefix("q="))
                .find_map(|q| q.trim().parse::<f32>().ok())
                .unwrap_or(1.0);
            if best.as_ref().is_none_or(|(q, _)| quality > *q) {
                best = Some((quality, range));
            }
        }
    }
    best.is_some_and(|(_, range)| range == "text/html")
}

/// Spring Boot's Whitelabel error page (`BasicErrorController.errorHtml`, no message).
#[must_use]
pub(crate) fn whitelabel(status: StatusCode) -> Response {
    let created = chrono::Utc::now().format("%a %b %d %H:%M:%S UTC %Y");
    let reason = status.canonical_reason().unwrap_or("");
    let body = format!(
        "<html><body><h1>Whitelabel Error Page</h1><p>This application has no explicit mapping for /error, so you are seeing this as a fallback.</p><div id='created'>{created}</div><div>There was an unexpected error (type={reason}, status={}).</div></body></html>",
        status.as_u16()
    );
    let mut response = with_type(status, "text/html;charset=UTF-8", body.into());
    response
        .headers_mut()
        .insert(header::CONTENT_LANGUAGE, HeaderValue::from_static("en-US"));
    response
}

/// The text block of `ErrorResponseDefinition.sendErrorResponse`. The message is inserted as is
/// (no JSON escaping), exactly like Java's `String.formatted`.
#[must_use]
pub(crate) fn filter_body(message: &str) -> String {
    format!("{{\n    \"message\": \"{message}\"\n}}\n")
}

/// A response written by a security filter.
#[must_use]
pub(crate) fn filter_error(status: StatusCode, message: &str) -> Response {
    with_type(status, FILTER_JSON, filter_body(message).into())
}

/// Tomcat's error page (`ErrorReportValve` without details), for requests Tomcat rejects
/// before any filter runs.
#[must_use]
pub(crate) fn tomcat_error(status: StatusCode) -> Response {
    let title = format!(
        "HTTP Status {} \u{2013} {}",
        status.as_u16(),
        status.canonical_reason().unwrap_or("")
    );
    let body = format!(
        "<!doctype html><html lang=\"en\"><head><title>{title}</title><style type=\"text/css\">body {{font-family:Tahoma,Arial,sans-serif;}} h1, h2, h3, b {{color:white;background-color:#525D76;}} h1 {{font-size:22px;}} h2 {{font-size:16px;}} h3 {{font-size:14px;}} p {{font-size:12px;}} a {{color:black;}} .line {{height:1px;background-color:#525D76;border:none;}}</style></head><body><h1>{title}</h1></body></html>"
    );
    let mut response = with_type(status, "text/html;charset=utf-8", body.into());
    response
        .headers_mut()
        .insert(header::CONTENT_LANGUAGE, HeaderValue::from_static("en"));
    response
}

/// What a handler can fail with, rendered by the pipeline in the profile's JSON style (the
/// variants mirror the Java exception handlers of `rest.md` 1.4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ApiError {
    /// `CustomException(message, status)`: Jackson `ErrorDto`.
    Custom(StatusCode, String),
    /// `MethodArgumentNotValidException`: the validation map, already in output order.
    Validation(Vec<(String, String)>),
    /// `HttpMessageNotReadableException`: `{field: expected}` or `{"error": ...}`.
    Unreadable(String, String),
    /// `IllegalArgumentException` and argument conversion errors: `{"error": ...}`.
    Argument(String),
    /// `UserNotFoundException` outside the user controllers' advice: Spring's `/error` body.
    BootError(StatusCode),
    /// `DataIntegrityViolationException`: 409 `Operation conflicts with existing data`.
    Conflict,
    /// Optimistic or pessimistic locking failure: 409 `Resource was changed concurrently, please retry`.
    Concurrent,
    /// The database cannot be reached: 503 `Database unavailable` (Jackson, from the advice).
    DatabaseUnavailable,
    /// Anything unhandled: `JwtTokenFilter`'s catch-all 500 text block.
    Internal,
}

/// Marks a response whose body the pipeline still has to render (see [`ApiError`]).
#[derive(Debug, Clone)]
pub(crate) struct Pending(pub ApiError);

impl ApiError {
    #[must_use]
    pub(crate) fn custom(status: StatusCode, message: &str) -> Self {
        ApiError::Custom(status, message.to_owned())
    }

    /// The response in `style`; `path` is used by the `/error` body.
    #[must_use]
    pub(crate) fn render(&self, style: JsonStyle, path: &str) -> Response {
        match self {
            ApiError::Custom(status, message) => style.message(*status, message),
            ApiError::Validation(errors) => style.validation(errors),
            ApiError::Unreadable(key, message) => {
                let mut map = Map::new();
                map.insert(key.clone(), Value::String(message.clone()));
                style.response(StatusCode::BAD_REQUEST, &Value::Object(map))
            }
            ApiError::Argument(message) => style.argument(message),
            ApiError::BootError(status) => style.boot_error(*status, path),
            ApiError::Conflict => style.message(
                StatusCode::CONFLICT,
                "Operation conflicts with existing data",
            ),
            ApiError::Concurrent => style.message(
                StatusCode::CONFLICT,
                "Resource was changed concurrently, please retry",
            ),
            ApiError::DatabaseUnavailable => {
                style.message(StatusCode::SERVICE_UNAVAILABLE, DATABASE_UNAVAILABLE)
            }
            ApiError::Internal => filter_error(StatusCode::INTERNAL_SERVER_ERROR, INTERNAL_ERROR),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut response = StatusCode::INTERNAL_SERVER_ERROR.into_response();
        response.extensions_mut().insert(Pending(self));
        response
    }
}

impl From<sqlx::Error> for ApiError {
    fn from(error: sqlx::Error) -> Self {
        DomainError::from(error).into()
    }
}

/// The REST edge of [`DomainError`]: the status and body Java's advice gives each case.
impl From<DomainError> for ApiError {
    fn from(error: DomainError) -> Self {
        match error {
            DomainError::Invalid(message) => ApiError::Custom(StatusCode::BAD_REQUEST, message),
            DomainError::Unauthenticated(message) => {
                ApiError::Custom(StatusCode::UNAUTHORIZED, message)
            }
            DomainError::Forbidden(message) => ApiError::Custom(StatusCode::FORBIDDEN, message),
            DomainError::NotFound(message) => ApiError::Custom(StatusCode::NOT_FOUND, message),
            DomainError::Conflict(message) => ApiError::Custom(StatusCode::CONFLICT, message),
            DomainError::Gone(message) => ApiError::Custom(StatusCode::GONE, message),
            DomainError::BadCredentials(message) => {
                ApiError::Custom(StatusCode::UNPROCESSABLE_ENTITY, message)
            }
            DomainError::RateLimited(message) => {
                ApiError::Custom(StatusCode::TOO_MANY_REQUESTS, message)
            }
            DomainError::Validation(errors) => ApiError::Validation(errors),
            DomainError::ProductNotFound => {
                ApiError::custom(StatusCode::NOT_FOUND, "Product not found")
            }
            DomainError::PreconditionFailed(message) => {
                ApiError::Custom(StatusCode::PRECONDITION_FAILED, message)
            }
            DomainError::TooLarge(message) => {
                ApiError::Custom(StatusCode::PAYLOAD_TOO_LARGE, message)
            }
            DomainError::Unavailable(message) => {
                ApiError::Custom(StatusCode::SERVICE_UNAVAILABLE, message)
            }
            DomainError::IllegalArgument(message) => ApiError::Argument(message),
            DomainError::DataIntegrity => ApiError::Conflict,
            DomainError::ConcurrentModification => ApiError::Concurrent,
            DomainError::DatabaseUnavailable => ApiError::DatabaseUnavailable,
            DomainError::Internal(detail) => {
                tracing::error!("Unexpected error: {detail}");
                ApiError::Internal
            }
        }
    }
}

pub(crate) type ApiResult<T> = std::result::Result<T, ApiError>;

/// An empty response without a content type (some 404s).
#[must_use]
pub(crate) fn empty(status: StatusCode) -> Response {
    status.into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browsers_get_the_whitelabel_page() {
        let mut headers = axum::http::HeaderMap::new();
        assert!(!prefers_html(&headers));
        headers.insert(header::ACCEPT, HeaderValue::from_static("text/html"));
        assert!(prefers_html(&headers));
        headers.insert(
            header::ACCEPT,
            HeaderValue::from_static("application/json, text/html"),
        );
        assert!(!prefers_html(&headers));
        headers.insert(
            header::ACCEPT,
            HeaderValue::from_static("text/html;q=0.5, */*;q=0.9"),
        );
        assert!(!prefers_html(&headers));
        let page = whitelabel(StatusCode::NOT_FOUND);
        assert_eq!(
            page.headers()[header::CONTENT_TYPE],
            "text/html;charset=UTF-8"
        );
        assert_eq!(page.headers()[header::CONTENT_LANGUAGE], "en-US");
    }
    use http_body_util::BodyExt;

    async fn bytes(response: Response) -> Vec<u8> {
        response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec()
    }

    #[tokio::test]
    async fn the_filter_body_is_the_java_text_block() {
        let response = filter_error(StatusCode::UNAUTHORIZED, UNAUTHORIZED);
        assert_eq!(response.headers()[header::CONTENT_TYPE], FILTER_JSON);
        let body = bytes(response).await;
        assert_eq!(body, b"{\n    \"message\": \"Unauthorized\"\n}\n");
        assert_eq!(body.len(), 34);
        assert_eq!(filter_body(INTERNAL_ERROR).len(), 43);
        assert_eq!(filter_body("Invalid service token").len(), 43);
        // Not escaped, as String.formatted does not escape.
        assert_eq!(filter_body("a\"b"), "{\n    \"message\": \"a\"b\"\n}\n");
    }

    #[tokio::test]
    async fn jackson_bodies_follow_the_profile() {
        let pretty = JsonStyle { pretty: true };
        let body = bytes(pretty.message(StatusCode::NOT_FOUND, RESOURCE_NOT_FOUND)).await;
        assert_eq!(body, b"{\n  \"message\" : \"Resource not found\"\n}");
        assert_eq!(body.len(), 38);
        let compact = JsonStyle { pretty: false };
        let body = bytes(compact.argument("Malformed JSON request body")).await;
        assert_eq!(body, br#"{"error":"Malformed JSON request body"}"#);
        let body = bytes(compact.validation(&[
            ("productId".into(), "must not be null".into()),
            ("quantity".into(), "must not be null".into()),
            ("productId".into(), "ignored".into()),
        ]))
        .await;
        assert_eq!(
            body,
            br#"{"productId":"must not be null","quantity":"must not be null"}"#
        );
    }

    #[tokio::test]
    async fn the_boot_error_body_has_four_fields() {
        let response = JsonStyle { pretty: true }.boot_error(StatusCode::BAD_REQUEST, "//x");
        assert_eq!(response.headers()[header::CONTENT_TYPE], APPLICATION_JSON);
        let body = String::from_utf8(bytes(response).await).unwrap();
        let (head, tail) = body.split_at(17);
        assert_eq!(head, "{\n  \"timestamp\" :");
        assert!(tail.ends_with(
            "Z\",\n  \"status\" : 400,\n  \"error\" : \"Bad Request\",\n  \"path\" : \"//x\"\n}"
        ));
    }

    #[tokio::test]
    async fn the_tomcat_page_is_byte_exact() {
        let response = tomcat_error(StatusCode::BAD_REQUEST);
        assert_eq!(response.headers()[header::CONTENT_LANGUAGE], "en");
        assert_eq!(bytes(response).await.len(), 435);
        assert_eq!(
            bytes(tomcat_error(StatusCode::NOT_IMPLEMENTED)).await.len(),
            443
        );
    }
}
