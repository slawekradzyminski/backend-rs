//! Password reset (`PasswordResetController`, `PasswordResetService`,
//! `PasswordResetTokenGenerator`, `PasswordResetEmailFactory`).
//!
//! - `POST /api/v1/users/password/forgot` always answers 202 with the same message, so the
//!   response does not tell whether the account exists; the raw token is included only with
//!   `password-reset.expose-token-in-response` (refused at start-up under `server` and
//!   `aitesters`). For an account it deletes the user's tokens and every expired one, stores the
//!   SHA-256 hex of a new token (`max(16, token-byte-length)` random bytes, base64url) valid for
//!   `token-ttl` with the caller's address and `User-Agent`, and queues the
//!   `PASSWORD_RESET_REQUESTED` email with the reset link.
//! - `POST /api/v1/users/password/reset` checks the confirmation first, then the token: unknown,
//!   expired (its deletion is rolled back with the 400, as in Java) or used. Success sets the
//!   `BCrypt` hash, increments the token version (every access token dies), deletes the refresh
//!   tokens and all reset tokens, and queues `PASSWORD_RESET_CONFIRMED`.

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rand::Rng as _;
use serde::Serialize;
use sqlx::{PgConnection, Row};

use crate::AppState;
use crate::body::{self, Object};
use crate::config::PasswordResetConfig;
use crate::domain::{DomainError, DomainResult};
use crate::email::{self, EmailDto};
use crate::error::{ApiError, ApiResult};
use crate::ratelimit::Client;
use crate::routing::{Access, Routes};
use crate::users::dto::MAX_BYTES_MESSAGE;
use crate::users::store::{self, UserRow};
use crate::users::{self, password, tokens};
use crate::validation::Violations;

const FORGOT_MESSAGE: &str = "If the account exists, password reset instructions have been sent.";

pub(crate) fn routes(routes: &mut Routes) {
    routes
        .route(
            Method::POST,
            "/api/v1/users/password/forgot",
            Access::Public,
            forgot,
        )
        .route(
            Method::POST,
            "/api/v1/users/password/reset",
            Access::Public,
            reset,
        );
}

fn strings<const N: usize>(object: &Object, names: [&str; N]) -> ApiResult<[Option<String>; N]> {
    let mut values: [Option<String>; N] = std::array::from_fn(|_| None);
    for (key, value) in &object.fields {
        if let Some(index) = names.iter().position(|name| name == key) {
            values[index] = body::string(value, key)?;
        }
    }
    Ok(values)
}

#[derive(Serialize)]
struct ForgotResponse {
    message: &'static str,
    token: Option<String>,
}

/// `UserIdentity.findByUsernameOrEmail`: with `@` the only account with that email, else the
/// exact (legacy) username; without `@` the sign-in name rules.
async fn find_account(conn: &mut PgConnection, identifier: &str) -> DomainResult<Option<UserRow>> {
    if identifier.contains('@') {
        let email = users::canonical_email(identifier);
        if let Some(user) = store::find_by_email(conn, &email).await? {
            return Ok(Some(user));
        }
        return Ok(store::find_by_username(conn, identifier).await?);
    }
    Ok(store::sign_in_name(conn, identifier).await?)
}

/// `buildResetLink`: the base URL with its `token` query parameter replaced; the base must be an
/// absolute http(s) URL with a host.
pub(crate) fn reset_link(base: &str, token: &str) -> Result<String, String> {
    let invalid = || "password-reset.frontend-base-url must be an absolute HTTP(S) URL".to_owned();
    let (scheme, rest) = base.split_once("://").ok_or_else(invalid)?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return Err(invalid());
    }
    let (rest, fragment) = match rest.split_once('#') {
        Some((rest, fragment)) => (rest, Some(fragment)),
        None => (rest, None),
    };
    let (rest, query) = match rest.split_once('?') {
        Some((rest, query)) => (rest, Some(query)),
        None => (rest, None),
    };
    let (authority, path) = match rest.find('/') {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, ""),
    };
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let host = host.strip_prefix('[').map_or_else(
        || host.split(':').next().unwrap_or(""),
        |v6| v6.split(']').next().unwrap_or(""),
    );
    if host.trim().is_empty() || base.chars().any(char::is_whitespace) {
        return Err(invalid());
    }
    let mut params: Vec<&str> = query.map_or_else(Vec::new, |query| {
        query
            .split('&')
            .filter(|param| !param.is_empty())
            .filter(|param| param.split('=').next() != Some("token"))
            .collect()
    });
    let token_param = format!("token={token}");
    params.push(&token_param);
    let mut link = format!("{scheme}://{authority}{path}?{}", params.join("&"));
    if let Some(fragment) = fragment {
        link.push('#');
        link.push_str(fragment);
    }
    Ok(link)
}

/// `buildResetRequestEmail`.
fn request_email(user: &UserRow, link: &str, ttl_minutes: i64) -> EmailDto {
    let plural = if ttl_minutes == 1 { "" } else { "s" };
    let message = format!(
        "Hi {},\n\nWe received a request to reset the password for your account on Awesome Shop.\n\
         You can create a new password by visiting the link below. The link remains valid for the next {ttl_minutes} minute{plural}.\n\n\
         {link}\n\nIf you did not request this change, you can safely ignore this email.\n\n\
         Thanks,\nAwesome Shop Team\n",
        user.username
    );
    EmailDto {
        to: Some(user.email.clone()),
        subject: Some("Password reset requested".into()),
        message: Some(message),
        template: Some("PASSWORD_RESET_REQUESTED".into()),
        // `Map.of` iteration order in the v3.25.2 image.
        properties: vec![
            ("expiresInMinutes".into(), Some(ttl_minutes.to_string())),
            ("resetLink".into(), Some(link.to_owned())),
            ("username".into(), Some(user.username.clone())),
        ],
    }
}

/// `buildResetConfirmationEmail`.
fn confirmation_email(user: &UserRow) -> EmailDto {
    let message = format!(
        "Hi {},\n\nThis is a confirmation that the password for your Awesome Shop account was just updated.\n\
         If you performed this change, no action is needed. If you did not, please request another reset immediately.\n\n\
         Thanks,\nAwesome Shop Team\n",
        user.username
    );
    EmailDto {
        to: Some(user.email.clone()),
        subject: Some("Your password has been changed".into()),
        message: Some(message),
        template: Some("PASSWORD_RESET_CONFIRMED".into()),
        properties: vec![("username".into(), Some(user.username.clone()))],
    }
}

fn new_token(config: &PasswordResetConfig) -> String {
    let length = usize::try_from(config.token_byte_length.max(16)).unwrap_or(32);
    let mut bytes = vec![0u8; length];
    rand::rng().fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

async fn forgot(
    State(state): State<AppState>,
    Extension(client): Extension<Client>,
    headers: HeaderMap,
    bytes: Bytes,
) -> ApiResult<Response> {
    let object = body::read_object(&headers, &bytes)?;
    let [identifier] = strings(&object, ["identifier"])?;
    let mut v = Violations::new();
    v.field("identifier", identifier.as_deref())
        .not_blank("Identifier is required");
    v.finish()?;
    let identifier = identifier.unwrap_or_default();
    state
        .rate_limiter
        .check_forgot_password(&client, Some(&identifier))?;
    let config = &state.config.password_reset;
    let now = tokens::now();
    let mut tx = state.pool.begin().await?;
    let mut token = None;
    let mut queued = None;
    if let Some(user) = find_account(&mut tx, &identifier).await? {
        sqlx::query("DELETE FROM password_reset_token WHERE user_id = $1 OR expires_at < $2")
            .bind(user.id)
            .bind(now)
            .execute(&mut *tx)
            .await?;
        let raw = new_token(config);
        let ttl = chrono::Duration::from_std(config.token_ttl).unwrap_or(chrono::Duration::zero());
        let user_agent = headers
            .get(header::USER_AGENT)
            .and_then(|value| value.to_str().ok());
        sqlx::query(
            "INSERT INTO password_reset_token (consumed_at, expires_at, request_ip, requested_at, \
             token_hash, user_agent, user_id, version) VALUES (NULL, $1, $2, $3, $4, $5, $6, 0)",
        )
        .bind(now + ttl)
        .bind(client.remote.as_deref())
        .bind(now)
        .bind(tokens::hash(&raw))
        .bind(user_agent)
        .bind(user.id)
        .execute(&mut *tx)
        .await?;
        let link = reset_link(&config.frontend_base_url, &raw).map_err(|error| {
            tracing::error!("{error}");
            ApiError::Internal
        })?;
        let email = request_email(&user, &link, ttl.num_minutes());
        if let Some(id) = email::queue_for_user(&state, &mut tx, user.id, &email).await? {
            queued = Some((id, email));
        }
        tracing::info!("Password reset token created for user {}", user.username);
        token = Some(raw);
    }
    tx.commit().await?;
    if let Some((id, email)) = queued {
        state
            .emails
            .schedule(id, email, state.config.artemis.email_destination.clone());
    }
    crate::metrics::increment("password_reset_requested_total", &[]);
    let body = ForgotResponse {
        message: FORGOT_MESSAGE,
        token: token.filter(|_| config.expose_token_in_response),
    };
    let mut response = users::json(&headers, &body)?;
    *response.status_mut() = StatusCode::ACCEPTED;
    Ok(response)
}

async fn reset(
    State(state): State<AppState>,
    Extension(client): Extension<Client>,
    headers: HeaderMap,
    bytes: Bytes,
) -> ApiResult<Response> {
    let object = body::read_object(&headers, &bytes)?;
    let [token, new_password, confirm] =
        strings(&object, ["token", "newPassword", "confirmPassword"])?;
    let mut v = Violations::new();
    v.field("token", token.as_deref())
        .not_blank("Token is required");
    v.field("newPassword", new_password.as_deref())
        .not_blank("Password is required")
        .min_length_unless_blank(8, "Minimum password length: 8 characters")
        .max_utf8_bytes(72, MAX_BYTES_MESSAGE);
    v.field("confirmPassword", confirm.as_deref())
        .not_blank("Password confirmation is required");
    v.finish()?;
    state.rate_limiter.check_reset_password(&client)?;
    let (token, new_password) = (token.unwrap_or_default(), new_password.unwrap_or_default());
    if Some(&new_password) != confirm.as_ref() {
        return Err(DomainError::Invalid("Passwords do not match".into()).into());
    }
    let mut tx = state.pool.begin().await?;
    let row = sqlx::query(
        "SELECT id, user_id, expires_at, consumed_at FROM password_reset_token \
         WHERE token_hash = $1 FOR NO KEY UPDATE",
    )
    .bind(tokens::hash(&token))
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| DomainError::Invalid("Invalid password reset token".into()))?;
    let user_id: i32 = row.try_get("user_id").map_err(DomainError::from)?;
    let expires_at: chrono::DateTime<chrono::Utc> =
        row.try_get("expires_at").map_err(DomainError::from)?;
    let consumed_at: Option<chrono::DateTime<chrono::Utc>> =
        row.try_get("consumed_at").map_err(DomainError::from)?;
    if expires_at < tokens::now() {
        // Deleted, then rolled back with the 400 (the transaction rolls back on the exception).
        return Err(DomainError::Invalid("Password reset token has expired".into()).into());
    }
    if consumed_at.is_some() {
        return Err(DomainError::Invalid("Password reset token was already used".into()).into());
    }
    let user = store::find_by_id(&mut tx, user_id)
        .await?
        .ok_or(ApiError::Internal)?;
    let hash = password::hash(new_password).await.map_err(|error| {
        tracing::error!("Cannot hash a password: {error}");
        ApiError::Internal
    })?;
    sqlx::query(
        "UPDATE app_user SET password = $2, token_version = token_version + 1 WHERE id = $1",
    )
    .bind(user.id)
    .bind(&hash)
    .execute(&mut *tx)
    .await?;
    tokens::delete_for_user(&mut tx, &user.username).await?;
    sqlx::query("DELETE FROM password_reset_token WHERE user_id = $1")
        .bind(user.id)
        .execute(&mut *tx)
        .await?;
    let email = confirmation_email(&user);
    let queued = email::queue_for_user(&state, &mut tx, user.id, &email).await?;
    tx.commit().await?;
    if let Some(id) = queued {
        state
            .emails
            .schedule(id, email, state.config.artemis.email_destination.clone());
    }
    crate::metrics::increment("password_reset_completed_total", &[]);
    Ok(StatusCode::OK.into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reset_links_replace_the_token_parameter() {
        assert_eq!(
            reset_link("http://localhost:8081/reset", "abc").unwrap(),
            "http://localhost:8081/reset?token=abc"
        );
        assert_eq!(
            reset_link("https://x.test/r?a=1&token=old#top", "abc").unwrap(),
            "https://x.test/r?a=1&token=abc#top"
        );
        assert_eq!(
            reset_link("HTTPS://x.test", "t").unwrap(),
            "HTTPS://x.test?token=t"
        );
        assert!(reset_link("ftp://x.test/r", "t").is_err());
        assert!(reset_link("/reset", "t").is_err());
        assert!(reset_link("http:///reset", "t").is_err());
    }

    fn user() -> UserRow {
        UserRow {
            id: 1,
            username: "client".into(),
            email: "client@example.com".into(),
            password: None,
            first_name: None,
            last_name: None,
            chat_system_prompt: None,
            tool_system_prompt: None,
            token_version: 0,
            roles: vec![],
        }
    }

    #[test]
    fn reset_links_keep_the_authority_path_and_other_parameters() {
        let link = |base: &str| reset_link(base, "T").unwrap();
        assert_eq!(link("http://user@host/p"), "http://user@host/p?token=T");
        assert_eq!(link("http://[::1]:8080/r"), "http://[::1]:8080/r?token=T");
        assert_eq!(link("http://h/r?token"), "http://h/r?token=T");
        assert_eq!(
            link("http://h/r?tokenx=1&&a=2"),
            "http://h/r?tokenx=1&a=2&token=T"
        );
        assert_eq!(link("http://h/r?token=a&token=b"), "http://h/r?token=T");
        assert_eq!(link("http://h?x=1#f#g"), "http://h?x=1&token=T#f#g");
        assert_eq!(link("http://h/#/reset"), "http://h/?token=T#/reset");
    }

    #[test]
    fn reset_links_need_an_http_host() {
        for bad in [
            "http://h /r",
            "http://:80/",
            "http://[]/",
            "http://user@/r",
            "mailto://x",
            "",
            "http//h",
        ] {
            assert_eq!(
                reset_link(bad, "T"),
                Err("password-reset.frontend-base-url must be an absolute HTTP(S) URL".into()),
                "{bad}"
            );
        }
    }

    #[test]
    fn request_emails_carry_the_link_and_the_ttl() {
        let email = request_email(&user(), "http://h/r?token=T", 30);
        assert_eq!(email.to.as_deref(), Some("client@example.com"));
        assert_eq!(email.subject.as_deref(), Some("Password reset requested"));
        assert_eq!(email.template.as_deref(), Some("PASSWORD_RESET_REQUESTED"));
        let message = email.message.unwrap();
        assert!(message.starts_with("Hi client,\n\n"));
        assert!(message.contains("valid for the next 30 minutes.\n\nhttp://h/r?token=T\n\n"));
        assert!(message.ends_with("Thanks,\nAwesome Shop Team\n"));
        assert_eq!(
            email.properties,
            [
                ("expiresInMinutes".to_owned(), Some("30".to_owned())),
                (
                    "resetLink".to_owned(),
                    Some("http://h/r?token=T".to_owned())
                ),
                ("username".to_owned(), Some("client".to_owned())),
            ]
        );
        let single = request_email(&user(), "l", 1).message.unwrap();
        assert!(single.contains("for the next 1 minute.\n"));
    }

    #[test]
    fn confirmation_emails_name_the_user() {
        let email = confirmation_email(&user());
        assert_eq!(
            email.subject.as_deref(),
            Some("Your password has been changed")
        );
        assert_eq!(email.template.as_deref(), Some("PASSWORD_RESET_CONFIRMED"));
        assert!(
            email
                .message
                .unwrap()
                .starts_with("Hi client,\n\nThis is a confirmation")
        );
        assert_eq!(
            email.properties,
            [("username".to_owned(), Some("client".to_owned()))]
        );
    }

    #[test]
    fn tokens_have_at_least_sixteen_random_bytes() {
        let mut config = crate::config::Config::from_vars(
            [("SPRING_PROFILES_ACTIVE".to_owned(), "local".to_owned())].into(),
        )
        .unwrap()
        .password_reset;
        let decoded_length =
            |config: &PasswordResetConfig| URL_SAFE_NO_PAD.decode(new_token(config)).unwrap().len();
        config.token_byte_length = 4;
        assert_eq!(decoded_length(&config), 16);
        config.token_byte_length = 48;
        assert_eq!(decoded_length(&config), 48);
        assert_ne!(new_token(&config), new_token(&config));
        assert!(
            new_token(&config)
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        );
    }

    #[test]
    fn string_fields_must_be_strings() {
        let object = |json: &str| {
            let mut headers = HeaderMap::new();
            headers.insert(
                header::CONTENT_TYPE,
                axum::http::HeaderValue::from_static("application/json"),
            );
            body::read_object(&headers, json.as_bytes()).unwrap()
        };
        let [token, password] = strings(
            &object(r#"{"token":"t","newPassword":null}"#),
            ["token", "newPassword"],
        )
        .unwrap();
        assert_eq!((token.as_deref(), password), (Some("t"), None));
        assert!(matches!(
            strings(&object(r#"{"token":1}"#), ["token"]),
            Err(ApiError::Unreadable(..))
        ));
    }
}
