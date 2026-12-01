//! Two-factor authentication (`UserMfaController`, `MfaService`, `RecoveryCodeService`,
//! `MfaChallengeTokenService`): TOTP enrolment, the sign-in challenge, recovery codes and
//! disabling, with the rate limits of `AuthRateLimitGuard`.
//!
//! Transactions follow Java's: every operation runs in one transaction that rolls back on a
//! failure, except `completeSignIn` (`noRollbackFor = CustomException`), whose failed attempt
//! (and the consumption of the challenge after `max-challenge-attempts`) is committed before
//! the 401. Rows are locked as Hibernate's `PESSIMISTIC_WRITE` does (`FOR NO KEY UPDATE`) and
//! `@Version` columns are incremented on every update.

pub(crate) mod crypto;
pub(crate) mod recovery;
pub(crate) mod totp;

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use chrono::{DateTime, Duration, Utc};
use rand::Rng as _;
use serde::Serialize;
use sqlx::{PgConnection, Row};

use crate::AppState;
use crate::body::{self, Object};
use crate::config::MfaConfig;
use crate::domain::{DomainError, DomainResult};
use crate::error::ApiResult;
use crate::ratelimit::Client;
use crate::routing::{Access, Routes};
use crate::security::Principal;
use crate::users::dto::LoginResponse;
use crate::users::{self, store, tokens};
use crate::validation::Violations;

const INVALID_FACTOR: &str = "Invalid authenticator or recovery code";
const INVALID_CHALLENGE: &str = "Invalid or expired MFA challenge";
const ALREADY_ENABLED: &str = "Two-factor authentication is already enabled";
const NOT_ENABLED: &str = "Two-factor authentication is not enabled";

pub(crate) fn routes(routes: &mut Routes) {
    use Access::{Authenticated, Public};
    routes
        .route(
            Method::POST,
            "/api/v1/users/signin/2fa",
            Public,
            complete_sign_in,
        )
        .route(
            Method::GET,
            "/api/v1/users/2fa/status",
            Authenticated,
            status,
        )
        .route(
            Method::POST,
            "/api/v1/users/2fa/setup",
            Authenticated,
            setup,
        )
        .route(
            Method::POST,
            "/api/v1/users/2fa/confirm",
            Authenticated,
            confirm,
        )
        .route(
            Method::POST,
            "/api/v1/users/2fa/recovery-codes",
            Authenticated,
            replace_recovery_codes,
        )
        .route(
            Method::POST,
            "/api/v1/users/2fa/disable",
            Authenticated,
            disable,
        );
}

fn duration(value: std::time::Duration) -> Duration {
    Duration::from_std(value).unwrap_or(Duration::zero())
}

// ---------------------------------------------------------------------------------------------
// Request bodies (`dto/mfa`)
// ---------------------------------------------------------------------------------------------

fn strings<const N: usize>(object: &Object, names: [&str; N]) -> ApiResult<[Option<String>; N]> {
    let mut values: [Option<String>; N] = std::array::from_fn(|_| None);
    for (key, value) in &object.fields {
        if let Some(index) = names.iter().position(|name| name == key) {
            values[index] = body::string(value, key)?;
        }
    }
    Ok(values)
}

/// `MfaCodeRequestDto`.
fn code_request(object: &Object) -> ApiResult<String> {
    static SIX_DIGITS: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new("^[0-9]{6}$").expect("pattern"));
    let [code] = strings(object, ["code"])?;
    let mut v = Violations::new();
    v.field("code", code.as_deref())
        .not_blank("must not be blank")
        .pattern(
            &SIX_DIGITS,
            "Authenticator code must contain exactly 6 digits",
        );
    v.finish()?;
    Ok(code.unwrap_or_default())
}

/// `MfaChallengeRequestDto`: `(challengeToken, code)`.
fn challenge_request(object: &Object) -> ApiResult<(String, String)> {
    let [token, code] = strings(object, ["challengeToken", "code"])?;
    let mut v = Violations::new();
    v.field("challengeToken", token.as_deref())
        .not_blank("must not be blank")
        .size(0, 255);
    v.field("code", code.as_deref())
        .not_blank("must not be blank")
        .size(6, 32);
    v.finish()?;
    Ok((token.unwrap_or_default(), code.unwrap_or_default()))
}

/// `MfaProtectedActionRequestDto`: `(password, code)`.
fn protected_request(object: &Object) -> ApiResult<(String, String)> {
    let [password, code] = strings(object, ["password", "code"])?;
    let mut v = Violations::new();
    v.field("password", password.as_deref())
        .not_blank("must not be blank")
        .size(0, 255);
    v.field("code", code.as_deref())
        .not_blank("must not be blank")
        .size(6, 32);
    v.finish()?;
    Ok((password.unwrap_or_default(), code.unwrap_or_default()))
}

// ---------------------------------------------------------------------------------------------
// Response bodies
// ---------------------------------------------------------------------------------------------

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct StatusResponse {
    enabled: bool,
    unused_recovery_codes: i64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SetupResponse {
    secret: String,
    otp_auth_uri: String,
    qr_code_data_uri: String,
    expires_at: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RecoveryCodesResponse {
    recovery_codes: Vec<String>,
}

// ---------------------------------------------------------------------------------------------
// Rows
// ---------------------------------------------------------------------------------------------

struct Credential {
    id: i64,
    secret_ciphertext: String,
    enabled: bool,
    last_accepted_time_step: Option<i64>,
    setup_expires_at: DateTime<Utc>,
}

/// `findByUserIdForUpdate`.
async fn credential_for_update(
    conn: &mut PgConnection,
    user_id: i32,
) -> DomainResult<Option<Credential>> {
    let row = sqlx::query(
        "SELECT id, secret_ciphertext, enabled, last_accepted_time_step, setup_expires_at \
         FROM mfa_credential WHERE user_id = $1 FOR NO KEY UPDATE",
    )
    .bind(user_id)
    .fetch_optional(&mut *conn)
    .await?;
    row.map(|row| {
        Ok(Credential {
            id: row.try_get("id")?,
            secret_ciphertext: row.try_get("secret_ciphertext")?,
            enabled: row.try_get("enabled")?,
            last_accepted_time_step: row.try_get("last_accepted_time_step")?,
            setup_expires_at: row.try_get("setup_expires_at")?,
        })
    })
    .transpose()
    .map_err(|error: sqlx::Error| DomainError::from(error))
}

/// `enabledCredentialForUpdate`.
async fn enabled_credential(conn: &mut PgConnection, user_id: i32) -> DomainResult<Credential> {
    credential_for_update(conn, user_id)
        .await?
        .filter(|credential| credential.enabled)
        .ok_or_else(|| DomainError::Conflict(NOT_ENABLED.to_owned()))
}

/// `existingUser`: the account of the token's username, 404 `The user doesn't exist`.
async fn existing_user(conn: &mut PgConnection, username: &str) -> DomainResult<store::UserRow> {
    store::find_by_username(conn, username)
        .await?
        .ok_or_else(|| DomainError::NotFound(users::USER_NOT_FOUND.to_owned()))
}

async fn count_unused(conn: &mut PgConnection, credential_id: i64) -> DomainResult<i64> {
    Ok(sqlx::query_scalar(
        "SELECT count(*) FROM mfa_recovery_code WHERE credential_id = $1 AND used_at IS NULL",
    )
    .bind(credential_id)
    .fetch_one(conn)
    .await?)
}

// ---------------------------------------------------------------------------------------------
// The second factor
// ---------------------------------------------------------------------------------------------

/// `requireTotp`: the matched time step, or 401.
fn require_totp(
    state: &AppState,
    credential: &Credential,
    code: &str,
    now: DateTime<Utc>,
) -> DomainResult<i64> {
    let secret = state
        .mfa_encryptor
        .decrypt(&credential.secret_ciphertext)
        .map_err(|error| DomainError::Internal(format!("MFA secret: {error}")))?;
    let config = &state.config.mfa;
    let period = i64::try_from(config.period.as_secs()).unwrap_or(30);
    totp::find_matching_step(
        &secret,
        code,
        credential.last_accepted_time_step,
        now.timestamp(),
        period,
        config.adjacent_time_steps,
    )
    .ok_or_else(|| DomainError::Unauthenticated(INVALID_FACTOR.to_owned()))
}

async fn accept_step(conn: &mut PgConnection, credential_id: i64, step: i64) -> DomainResult<()> {
    sqlx::query(
        "UPDATE mfa_credential SET last_accepted_time_step = $2, version = version + 1 \
         WHERE id = $1",
    )
    .bind(credential_id)
    .bind(step)
    .execute(conn)
    .await?;
    Ok(())
}

/// `RecoveryCodeService.consume`: marks the code used when selector and verifier match.
async fn consume_recovery_code(
    conn: &mut PgConnection,
    credential_id: i64,
    submitted: &str,
) -> DomainResult<bool> {
    let Some((selector, verifier)) = recovery::split(submitted) else {
        return Ok(false);
    };
    let row = sqlx::query(
        "SELECT id, verifier_hash FROM mfa_recovery_code \
         WHERE credential_id = $1 AND selector = $2 AND used_at IS NULL FOR NO KEY UPDATE",
    )
    .bind(credential_id)
    .bind(&selector)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else {
        return Ok(false);
    };
    let id: i64 = row.try_get("id")?;
    let hash: String = row.try_get("verifier_hash")?;
    if !crate::users::password::matches(verifier, Some(hash)).await {
        return Ok(false);
    }
    sqlx::query("UPDATE mfa_recovery_code SET used_at = $2, version = version + 1 WHERE id = $1")
        .bind(id)
        .bind(tokens::now())
        .execute(conn)
        .await?;
    Ok(true)
}

/// `requireSecondFactor`: six digits are a TOTP code, anything else a recovery code.
async fn require_second_factor(
    state: &AppState,
    conn: &mut PgConnection,
    credential: &Credential,
    code: &str,
) -> DomainResult<()> {
    if totp::is_six_digits(code) {
        let step = require_totp(state, credential, code, tokens::now())?;
        return accept_step(conn, credential.id, step).await;
    }
    if consume_recovery_code(conn, credential.id, code).await? {
        Ok(())
    } else {
        Err(DomainError::Unauthenticated(INVALID_FACTOR.to_owned()))
    }
}

/// `replaceCodes`: deletes the credential's codes and stores new ones; the codes as shown.
async fn replace_codes(
    conn: &mut PgConnection,
    config: &MfaConfig,
    credential_id: i64,
) -> DomainResult<Vec<String>> {
    sqlx::query("DELETE FROM mfa_recovery_code WHERE credential_id = $1")
        .bind(credential_id)
        .execute(&mut *conn)
        .await?;
    let count = usize::try_from(config.recovery_code_count).unwrap_or(0);
    let codes: Vec<String> = (0..count).map(|_| recovery::generate_compact()).collect();
    // The verifiers are hashed in parallel (BCrypt 12 takes a quarter of a second each).
    let tasks: Vec<_> = codes
        .iter()
        .map(|code| {
            tokio::spawn(crate::users::password::hash(
                code[recovery::SELECTOR_LENGTH..].to_owned(),
            ))
        })
        .collect();
    let mut hashes = Vec::with_capacity(tasks.len());
    for task in tasks {
        hashes.push(
            task.await
                .map_err(|error| error.to_string())
                .and_then(|h| h),
        );
    }
    let now = tokens::now();
    for (code, hash) in codes.iter().zip(hashes) {
        let hash = hash.map_err(DomainError::Internal)?;
        sqlx::query(
            "INSERT INTO mfa_recovery_code (created_at, selector, used_at, verifier_hash, version, \
             credential_id) VALUES ($1, $2, NULL, $3, 0, $4)",
        )
        .bind(now)
        .bind(&code[..recovery::SELECTOR_LENGTH])
        .bind(hash)
        .bind(credential_id)
        .execute(&mut *conn)
        .await?;
    }
    Ok(codes.iter().map(|code| recovery::format(code)).collect())
}

// ---------------------------------------------------------------------------------------------
// Sign-in challenge
// ---------------------------------------------------------------------------------------------

/// `startSignIn`: replaces the user's challenges with a new one; the raw token and its expiry.
pub(crate) async fn start_sign_in(
    conn: &mut PgConnection,
    config: &MfaConfig,
    user_id: i32,
) -> DomainResult<(String, DateTime<Utc>)> {
    sqlx::query("DELETE FROM mfa_challenge WHERE user_id = $1")
        .bind(user_id)
        .execute(&mut *conn)
        .await?;
    let length = usize::try_from(config.challenge_token_bytes).unwrap_or(32);
    let mut bytes = vec![0u8; length];
    rand::rng().fill_bytes(&mut bytes);
    let raw = URL_SAFE_NO_PAD.encode(&bytes);
    let now = tokens::now();
    let expires_at = now + duration(config.challenge_ttl);
    sqlx::query(
        "INSERT INTO mfa_challenge (consumed_at, created_at, expires_at, failed_attempts, \
         token_hash, user_id, version) VALUES (NULL, $1, $2, 0, $3, $4, 0)",
    )
    .bind(now)
    .bind(expires_at)
    .bind(tokens::hash(&raw))
    .bind(user_id)
    .execute(&mut *conn)
    .await?;
    Ok((raw, expires_at))
}

/// `completeSignIn`, inside a transaction the caller commits whatever the outcome.
async fn complete(
    state: &AppState,
    conn: &mut PgConnection,
    token: &str,
    code: &str,
) -> DomainResult<LoginResponse> {
    let invalid = || DomainError::Unauthenticated(INVALID_CHALLENGE.to_owned());
    let row = sqlx::query(
        "SELECT id, user_id, expires_at, consumed_at, failed_attempts FROM mfa_challenge \
         WHERE token_hash = $1 FOR NO KEY UPDATE",
    )
    .bind(tokens::hash(token))
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(invalid)?;
    let id: i64 = row.try_get("id")?;
    let user_id: i32 = row.try_get("user_id")?;
    let expires_at: DateTime<Utc> = row.try_get("expires_at")?;
    let consumed_at: Option<DateTime<Utc>> = row.try_get("consumed_at")?;
    let failed_attempts: i32 = row.try_get("failed_attempts")?;
    let now = tokens::now();
    if consumed_at.is_some() || expires_at <= now {
        return Err(invalid());
    }
    let credential = enabled_credential(conn, user_id).await?;
    if let Err(wrong) = require_second_factor(state, conn, &credential, code).await {
        if matches!(wrong, DomainError::Unauthenticated(_)) {
            let attempts = failed_attempts + 1;
            let consumed = (attempts >= state.config.mfa.max_challenge_attempts).then_some(now);
            sqlx::query(
                "UPDATE mfa_challenge SET failed_attempts = $2, consumed_at = $3, \
                 version = version + 1 WHERE id = $1",
            )
            .bind(id)
            .bind(attempts)
            .bind(consumed)
            .execute(&mut *conn)
            .await?;
        }
        return Err(wrong);
    }
    sqlx::query("UPDATE mfa_challenge SET consumed_at = $2, version = version + 1 WHERE id = $1")
        .bind(id)
        .bind(now)
        .execute(&mut *conn)
        .await?;
    let user = sqlx::query_scalar::<_, String>("SELECT username FROM app_user WHERE id = $1")
        .bind(user_id)
        .fetch_one(&mut *conn)
        .await?;
    let user = existing_user(conn, &user).await?;
    let mut response = LoginResponse::new(&user);
    response.token = Some(
        state
            .jwt
            .create_token(&user.username, &user.roles, user.token_version),
    );
    response.refresh_token = Some(tokens::create(conn, &state.config.jwt, user.id).await?);
    Ok(response)
}

// ---------------------------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------------------------

async fn complete_sign_in(
    State(state): State<AppState>,
    Extension(client): Extension<Client>,
    headers: HeaderMap,
    bytes: Bytes,
) -> ApiResult<Response> {
    let object = body::read_object(&headers, &bytes)?;
    let (token, code) = challenge_request(&object)?;
    state
        .rate_limiter
        .check_mfa_sign_in(&client, Some(&token))?;
    let mut tx = state.pool.begin().await?;
    let outcome = complete(&state, &mut tx, &token, &code).await;
    match outcome {
        Ok(response) => {
            tx.commit().await?;
            users::json(&headers, &response)
        }
        // `noRollbackFor = CustomException`: the counted attempt stays.
        Err(
            error @ (DomainError::Unauthenticated(_)
            | DomainError::Conflict(_)
            | DomainError::NotFound(_)),
        ) => {
            tx.commit().await?;
            Err(error.into())
        }
        Err(error) => Err(error.into()),
    }
}

async fn status(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let caller = users::caller(&principal)?;
    let mut conn = state.pool.acquire().await?;
    let row = sqlx::query(
        "SELECT c.id, c.enabled FROM mfa_credential c JOIN app_user u ON u.id = c.user_id \
         WHERE u.username = $1",
    )
    .bind(&caller.username)
    .fetch_optional(&mut *conn)
    .await?;
    let mut response = StatusResponse {
        enabled: false,
        unused_recovery_codes: 0,
    };
    if let Some(row) = row {
        let enabled: bool = row.try_get("enabled").map_err(DomainError::from)?;
        if enabled {
            let id: i64 = row.try_get("id").map_err(DomainError::from)?;
            response.enabled = true;
            response.unused_recovery_codes = count_unused(&mut conn, id).await?;
        }
    }
    users::json(&headers, &response)
}

async fn setup(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let caller = users::caller(&principal)?;
    state
        .rate_limiter
        .check_mfa_management(Some(&caller.username))?;
    let mut tx = state.pool.begin().await?;
    let user = existing_user(&mut tx, &caller.username).await?;
    let credential = credential_for_update(&mut tx, user.id).await?;
    if credential.as_ref().is_some_and(|c| c.enabled) {
        return Err(DomainError::Conflict(ALREADY_ENABLED.to_owned()).into());
    }
    let config = &state.config.mfa;
    let now = tokens::now();
    let secret = totp::generate_secret(config.secret_bits);
    let ciphertext = state.mfa_encryptor.encrypt(&secret);
    let expires_at = now + duration(config.setup_ttl);
    match credential {
        Some(existing) => {
            sqlx::query(
                "UPDATE mfa_credential SET secret_ciphertext = $2, created_at = $3, \
                 setup_expires_at = $4, confirmed_at = NULL, last_accepted_time_step = NULL, \
                 version = version + 1 WHERE id = $1",
            )
            .bind(existing.id)
            .bind(&ciphertext)
            .bind(now)
            .bind(expires_at)
            .execute(&mut *tx)
            .await?;
        }
        None => {
            sqlx::query(
                "INSERT INTO mfa_credential (confirmed_at, created_at, enabled, \
                 last_accepted_time_step, secret_ciphertext, setup_expires_at, version, user_id) \
                 VALUES (NULL, $1, false, NULL, $2, $3, 0, $4)",
            )
            .bind(now)
            .bind(&ciphertext)
            .bind(expires_at)
            .bind(user.id)
            .execute(&mut *tx)
            .await?;
        }
    }
    let period = i64::try_from(config.period.as_secs()).unwrap_or(30);
    let uri = totp::otp_auth_uri(&secret, &config.issuer, &user.username, period);
    let png = crate::qr::png(&uri)
        .map_err(|error| DomainError::Internal(format!("Unable to create QR code: {error:?}")))?;
    let response = SetupResponse {
        secret,
        otp_auth_uri: uri,
        qr_code_data_uri: format!("data:image/png;base64,{}", STANDARD.encode(png)),
        expires_at: crate::json::format_instant(expires_at),
    };
    tx.commit().await?;
    users::json(&headers, &response)
}

async fn confirm(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    bytes: Bytes,
) -> ApiResult<Response> {
    let caller = users::caller(&principal)?;
    let object = body::read_object(&headers, &bytes)?;
    let code = code_request(&object)?;
    state
        .rate_limiter
        .check_mfa_management(Some(&caller.username))?;
    let mut tx = state.pool.begin().await?;
    let user = existing_user(&mut tx, &caller.username).await?;
    let credential = credential_for_update(&mut tx, user.id)
        .await?
        .ok_or_else(|| DomainError::Conflict("Start two-factor setup first".to_owned()))?;
    if credential.enabled {
        return Err(DomainError::Conflict(ALREADY_ENABLED.to_owned()).into());
    }
    if credential.setup_expires_at < tokens::now() {
        return Err(DomainError::Gone("Two-factor setup has expired".to_owned()).into());
    }
    let step = require_totp(&state, &credential, &code, tokens::now())?;
    sqlx::query(
        "UPDATE mfa_credential SET enabled = true, confirmed_at = $2, \
         last_accepted_time_step = $3, version = version + 1 WHERE id = $1",
    )
    .bind(credential.id)
    .bind(tokens::now())
    .bind(step)
    .execute(&mut *tx)
    .await?;
    let codes = replace_codes(&mut tx, &state.config.mfa, credential.id).await?;
    tokens::delete_for_user(&mut tx, &user.username).await?;
    tx.commit().await?;
    users::json(
        &headers,
        &RecoveryCodesResponse {
            recovery_codes: codes,
        },
    )
}

async fn replace_recovery_codes(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    bytes: Bytes,
) -> ApiResult<Response> {
    let caller = users::caller(&principal)?;
    let object = body::read_object(&headers, &bytes)?;
    let (password, code) = protected_request(&object)?;
    state
        .rate_limiter
        .check_mfa_management(Some(&caller.username))?;
    let mut tx = state.pool.begin().await?;
    let user = existing_user(&mut tx, &caller.username).await?;
    users::authenticate_password(&mut tx, &caller.username, &password).await?;
    let credential = enabled_credential(&mut tx, user.id).await?;
    let step = require_totp(&state, &credential, &code, tokens::now())?;
    accept_step(&mut tx, credential.id, step).await?;
    let codes = replace_codes(&mut tx, &state.config.mfa, credential.id).await?;
    tx.commit().await?;
    users::json(
        &headers,
        &RecoveryCodesResponse {
            recovery_codes: codes,
        },
    )
}

async fn disable(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    bytes: Bytes,
) -> ApiResult<Response> {
    let caller = users::caller(&principal)?;
    let object = body::read_object(&headers, &bytes)?;
    let (password, code) = protected_request(&object)?;
    state
        .rate_limiter
        .check_mfa_management(Some(&caller.username))?;
    let mut tx = state.pool.begin().await?;
    let user = existing_user(&mut tx, &caller.username).await?;
    users::authenticate_password(&mut tx, &caller.username, &password).await?;
    let credential = enabled_credential(&mut tx, user.id).await?;
    require_second_factor(&state, &mut tx, &credential, &code).await?;
    for (sql, id) in [
        (
            "DELETE FROM mfa_challenge WHERE user_id = $1",
            i64::from(user.id),
        ),
        (
            "DELETE FROM mfa_recovery_code WHERE credential_id = $1",
            credential.id,
        ),
        ("DELETE FROM mfa_credential WHERE id = $1", credential.id),
    ] {
        if sql.contains("user_id") {
            sqlx::query(sql)
                .bind(user.id)
                .execute(&mut *tx)
                .await
                .map_err(DomainError::from)?;
        } else {
            sqlx::query(sql)
                .bind(id)
                .execute(&mut *tx)
                .await
                .map_err(DomainError::from)?;
        }
    }
    tokens::delete_for_user(&mut tx, &user.username).await?;
    tx.commit().await?;
    Ok(StatusCode::OK.into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ApiError;

    fn object(json: &str) -> Object {
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("application/json"),
        );
        body::read_object(&headers, json.as_bytes()).unwrap()
    }

    fn errors<T>(result: ApiResult<T>) -> Vec<(String, String)> {
        match result {
            Err(ApiError::Validation(errors)) => errors,
            Err(other) => panic!("expected a validation error, got {other:?}"),
            Ok(_) => panic!("expected a validation error, the body was accepted"),
        }
    }

    #[test]
    fn codes_are_exactly_six_ascii_digits() {
        assert_eq!(
            code_request(&object(r#"{"code":"012345"}"#)).unwrap(),
            "012345"
        );
        for bad in ["12345", "1234567", " 12345", "12345a", "١٢٣٤٥٦"] {
            assert_eq!(
                errors(code_request(&object(&format!(r#"{{"code":"{bad}"}}"#)))),
                [(
                    "code".to_owned(),
                    "Authenticator code must contain exactly 6 digits".to_owned()
                )],
                "{bad}"
            );
        }
        assert_eq!(
            errors(code_request(&object("{}"))),
            [("code".to_owned(), "must not be blank".to_owned())]
        );
    }

    #[test]
    fn challenges_take_a_token_and_a_code_or_recovery_code() {
        assert_eq!(
            challenge_request(&object(
                r#"{"challengeToken":"t","code":"ABCD-EFGH-JKLM-NPQR-STUV"}"#
            ))
            .unwrap(),
            ("t".to_owned(), "ABCD-EFGH-JKLM-NPQR-STUV".to_owned())
        );
        assert_eq!(
            errors(challenge_request(&object("{}"))),
            [
                ("challengeToken".to_owned(), "must not be blank".to_owned()),
                ("code".to_owned(), "must not be blank".to_owned()),
            ]
        );
        assert_eq!(
            errors(challenge_request(&object(&format!(
                r#"{{"challengeToken":"{}","code":"12345"}}"#,
                "t".repeat(256)
            )))),
            [
                (
                    "challengeToken".to_owned(),
                    "size must be between 0 and 255".to_owned()
                ),
                (
                    "code".to_owned(),
                    "size must be between 6 and 32".to_owned()
                ),
            ]
        );
        assert_eq!(
            errors(challenge_request(&object(&format!(
                r#"{{"challengeToken":"t","code":"{}"}}"#,
                "1".repeat(33)
            )))),
            [(
                "code".to_owned(),
                "size must be between 6 and 32".to_owned()
            )]
        );
    }

    #[test]
    fn protected_actions_need_the_password_and_a_code() {
        assert_eq!(
            protected_request(&object(r#"{"password":"pw","code":"123456"}"#)).unwrap(),
            ("pw".to_owned(), "123456".to_owned())
        );
        assert_eq!(
            errors(protected_request(&object(
                r#"{"password":" ","code":"123456"}"#
            ))),
            [("password".to_owned(), "must not be blank".to_owned())]
        );
        assert!(matches!(
            protected_request(&object(r#"{"password":true}"#)),
            Err(ApiError::Unreadable(..))
        ));
    }

    #[test]
    fn durations_convert_and_saturate_at_zero() {
        assert_eq!(
            duration(std::time::Duration::from_secs(90)),
            Duration::seconds(90)
        );
        assert_eq!(duration(std::time::Duration::MAX), Duration::zero());
    }

    #[test]
    fn string_fields_bind_by_name_in_any_order() {
        let [b, a, missing] =
            strings(&object(r#"{"a":"1","b":null,"c":"3"}"#), ["b", "a", "x"]).unwrap();
        assert_eq!((b, a, missing), (None, Some("1".to_owned()), None));
    }
}
