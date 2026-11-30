//! Failures of the business logic, independent of the protocol that reports them. Services
//! return [`DomainError`]; each front end maps it at its edge: REST with
//! `impl From<DomainError> for ApiError` (`crate::error`, the exact Java bodies), and later
//! GraphQL (graphql-java classifications) and gRPC (status codes) with their own mappers.
//!
//! The variants follow what Java's handlers distinguish: `CustomException`'s status, the
//! validation map, the data-access exceptions the global advice translates, and the rest.

use thiserror::Error;

/// What went wrong, in domain terms. The message is the one Java's exception carries.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub(crate) enum DomainError {
    /// The input breaks a rule (`CustomException` with 400).
    #[error("{0}")]
    Invalid(String),
    /// The caller is not who it claims, or the token or factor is wrong (401).
    #[error("{0}")]
    Unauthenticated(String),
    /// The caller may not do this (403).
    #[error("{0}")]
    Forbidden(String),
    /// The thing does not exist (404).
    #[error("{0}")]
    NotFound(String),
    /// The state does not allow it (409).
    #[error("{0}")]
    Conflict(String),
    /// It existed but has expired for good (410).
    #[error("{0}")]
    Gone(String),
    /// Wrong credentials (`BadCredentialsException`, 422 in REST).
    #[error("{0}")]
    BadCredentials(String),
    /// The request is well formed but cannot be processed (422, `UNPROCESSABLE_CONTENT`).
    #[error("{0}")]
    Unprocessable(String),
    /// A rate limit was exceeded (429).
    #[error("{0}")]
    RateLimited(String),
    /// `ProductNotFoundException`: an `ErrorDto` 404 where a controller advice handles it
    /// (products, cart), Spring's `/error` 404 elsewhere (reviews, wishlist).
    #[error("Product not found")]
    ProductNotFound,
    /// The precondition of a conditional request failed (412).
    #[error("{0}")]
    PreconditionFailed(String),
    /// The input is too large (413).
    #[error("{0}")]
    TooLarge(String),
    /// A service the backend depends on is unavailable (503, `CustomException`).
    #[error("{0}")]
    Unavailable(String),
    /// `IllegalArgumentException`: `{"error": ...}` in REST.
    #[error("{0}")]
    IllegalArgument(String),
    /// Constraint violations, field and message, already in output order.
    #[error("validation failed")]
    Validation(Vec<(String, String)>),
    /// A unique or foreign-key constraint refused a write (`DataIntegrityViolationException`).
    #[error("Operation conflicts with existing data")]
    DataIntegrity,
    /// A lock or serialization conflict (optimistic or pessimistic locking failure).
    #[error("Resource was changed concurrently, please retry")]
    ConcurrentModification,
    /// The database cannot be reached.
    #[error("Database unavailable")]
    DatabaseUnavailable,
    /// Anything unexpected; the detail is for the log only.
    #[error("internal error: {0}")]
    Internal(String),
}

pub(crate) type DomainResult<T> = Result<T, DomainError>;

impl From<sqlx::Error> for DomainError {
    /// Spring's data-access translation: `SQLState` classes 22 and 23 are integrity violations;
    /// serialization failures, deadlocks and lock timeouts are locking failures; an unreachable
    /// database is unavailable.
    fn from(error: sqlx::Error) -> Self {
        if crate::db::is_unavailable(&error) {
            tracing::warn!("Database unavailable: {error}");
            return DomainError::DatabaseUnavailable;
        }
        if let Some(database) = error.as_database_error() {
            match database.code().as_deref() {
                Some(code) if code.starts_with("22") || code.starts_with("23") => {
                    return DomainError::DataIntegrity;
                }
                Some("40001" | "40P01" | "55P03") => return DomainError::ConcurrentModification,
                _ => {}
            }
        }
        // Logged where the error is reported (each protocol's edge).
        DomainError::Internal(format!("database: {error}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ApiError;
    use axum::http::StatusCode;

    #[test]
    fn rest_maps_each_case_to_the_java_status_and_body() {
        let cases = [
            (DomainError::Invalid("x".into()), 400, r#"{"message":"x"}"#),
            (
                DomainError::Unauthenticated("x".into()),
                401,
                r#"{"message":"x"}"#,
            ),
            (
                DomainError::Forbidden("x".into()),
                403,
                r#"{"message":"x"}"#,
            ),
            (DomainError::NotFound("x".into()), 404, r#"{"message":"x"}"#),
            (DomainError::Conflict("x".into()), 409, r#"{"message":"x"}"#),
            (DomainError::Gone("x".into()), 410, r#"{"message":"x"}"#),
            (
                DomainError::BadCredentials("x".into()),
                422,
                r#"{"message":"x"}"#,
            ),
            (
                DomainError::RateLimited("x".into()),
                429,
                r#"{"message":"x"}"#,
            ),
            (
                DomainError::Validation(vec![("code".into(), "must not be blank".into())]),
                400,
                r#"{"code":"must not be blank"}"#,
            ),
            (
                DomainError::DataIntegrity,
                409,
                r#"{"message":"Operation conflicts with existing data"}"#,
            ),
            (
                DomainError::ConcurrentModification,
                409,
                r#"{"message":"Resource was changed concurrently, please retry"}"#,
            ),
            (
                DomainError::DatabaseUnavailable,
                503,
                r#"{"message":"Database unavailable"}"#,
            ),
        ];
        for (error, status, body) in cases {
            let api = ApiError::from(error.clone());
            let response = api.render("/x");
            assert_eq!(response.status().as_u16(), status, "{error:?}");
            if let ApiError::Custom(_, message) = &api {
                assert_eq!(format!(r#"{{"message":"{message}"}}"#), body);
            }
            if let ApiError::Validation(errors) = &api {
                assert_eq!(errors[0].0, "code");
            }
        }
        let internal = ApiError::from(DomainError::Internal("boom".into()));
        assert_eq!(internal, ApiError::Internal);
        assert_eq!(
            internal.render("/x").status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }
}
