//! The users and auth endpoints (`controller/users/*`, `UserService`, `UserIdentity`,
//! `AuthenticationHandler`): sign-up, sign-in (with the MFA challenge branch), refresh, logout,
//! the account itself, the user directory, profile edits, deletion and right-to-be-forgotten,
//! the system prompts, the caller's email events and the administrators' identity report.
//!
//! The MFA endpoints are in `crate::mfa`, password reset in `crate::password_reset`.

pub(crate) mod dto;
pub(crate) mod password;
pub(crate) mod store;
pub(crate) mod tokens;

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use sqlx::{PgConnection, Row};

use crate::AppState;
use crate::body;
use crate::domain::{DomainError, DomainResult};
use crate::error::{ApiError, ApiResult};
use crate::ratelimit::Client;
use crate::routing::{Access, Routes};
use crate::security::{Principal, Role, User};

use dto::{
    EmailEvent, IdentityIssue, LoginResponse, TokenRefreshResponse, UserResponse, mask_recipient,
};
use store::{NewUser, Prompt, UserRow};

pub(crate) const DEFAULT_CHAT_SYSTEM_PROMPT: &str =
    "You are an engineering copilot for our internal product team.
- Give concise, accurate answers grounded in provided context.
- Ask clarifying questions when requirements are underspecified.
- Highlight security or privacy concerns as soon as they matter.
- When tooling or APIs are relevant, describe how you would use them and cite the component.";

pub(crate) const DEFAULT_TOOL_SYSTEM_PROMPT: &str = "You are a tool-calling shopping assistant for our training store.
Tools available:
- list_products: returns ONLY id and name for a catalog slice. Accepts offset, limit, category (e.g., \"electronics\"), and inStockOnly.
- get_product_snapshot: fetch one product by name or productId (id, name, description, price, stockQuantity, category, imageUrl).

Tool rules:
- Never answer from memory; ground every product fact in a tool response.
- For broad questions, call list_products first, then snapshot every product you mention.
- For specific SKUs, call get_product_snapshot before replying.
- For comparisons, retrieve list_products followed by snapshots for each SKU mentioned.
- If a product is missing, be transparent and ask for another name/id; never fabricate details.";

const BASE: &str = "/api/v1/users";
pub(crate) const USER_NOT_FOUND: &str = "The user doesn't exist";
pub(crate) const INVALID_CREDENTIALS: &str = "Invalid username/password supplied";

fn user_not_found() -> ApiError {
    ApiError::custom(StatusCode::NOT_FOUND, USER_NOT_FOUND)
}

/// The routes in Spring's registration order, which reproduces the `Allow` headers of the Java
/// image (`PATCH /signin` gives `GET,POST,PUT,DELETE` but `PATCH /signup` `GET,PUT,DELETE,POST`
/// and `PATCH /tool-system-prompt` `PUT,GET,DELETE`).
pub(crate) fn routes(routes: &mut Routes) {
    use Access::{Admin, AdminOrSelf, Authenticated, Public};
    let user = format!("{BASE}/{{username}}");
    routes
        .route(
            Method::PUT,
            &format!("{BASE}/tool-system-prompt"),
            Authenticated,
            put_tool_prompt,
        )
        .route(Method::GET, &user, Authenticated, get_user)
        .route(Method::POST, &format!("{BASE}/signin"), Public, sign_in)
        .route(Method::POST, &format!("{BASE}/refresh"), Public, refresh)
        .route(Method::PUT, &user, AdminOrSelf, edit_user)
        .route(Method::DELETE, &user, Admin, delete_user)
        .route(Method::POST, &format!("{BASE}/signup"), Public, sign_up)
        .route(
            Method::POST,
            &format!("{BASE}/logout"),
            Authenticated,
            logout,
        )
        .route(Method::GET, &format!("{BASE}/me"), Authenticated, me)
        .route(
            Method::GET,
            &format!("{BASE}/chat-system-prompt"),
            Authenticated,
            get_chat_prompt,
        )
        .route(
            Method::PUT,
            &format!("{BASE}/chat-system-prompt"),
            Authenticated,
            put_chat_prompt,
        )
        .route(
            Method::GET,
            &format!("{BASE}/tool-system-prompt"),
            Authenticated,
            get_tool_prompt,
        )
        .route(Method::GET, BASE, Authenticated, list_users)
        .route(
            Method::GET,
            &format!("{BASE}/me/email-events"),
            Authenticated,
            email_events,
        )
        .route(
            Method::DELETE,
            &format!("{user}/right-to-be-forgotten"),
            Authenticated,
            forget_user,
        )
        .route(
            Method::GET,
            "/api/v1/admin/users/identity-issues",
            Admin,
            identity_issues,
        );
}

/// The caller of an endpoint that requires authentication (the URL rules let no anonymous
/// request through).
pub(crate) fn caller(principal: &Principal) -> ApiResult<&User> {
    principal.user().ok_or(ApiError::Internal)
}

/// The decoded `{username}` path segment (`/api/v1/users/{username}[/...]`).
fn path_username(uri: &Uri) -> String {
    let segment = uri.path().split('/').nth(4).unwrap_or("");
    crate::firewall::percent_decode(segment, false).unwrap_or_else(|| segment.to_owned())
}

/// A JSON success body after content negotiation.
pub(crate) fn json<T: Serialize>(headers: &HeaderMap, body: &T) -> ApiResult<Response> {
    json_status(headers, StatusCode::OK, body)
}

/// [`json`] with another success status (201).
pub(crate) fn json_status<T: Serialize>(
    headers: &HeaderMap,
    status: StatusCode,
    body: &T,
) -> ApiResult<Response> {
    let content_type = body::negotiate_json(headers).ok_or_else(body::not_acceptable)?;
    let mut response = crate::error::response(status, body);
    if content_type != crate::error::APPLICATION_JSON
        && let Ok(value) = axum::http::HeaderValue::from_str(&content_type)
    {
        response
            .headers_mut()
            .insert(axum::http::header::CONTENT_TYPE, value);
    }
    Ok(response)
}

/// `UserService.getUser(username)`: the exact username.
async fn get_user_row(conn: &mut PgConnection, username: &str) -> ApiResult<Option<UserRow>> {
    Ok(store::find_by_username(conn, username).await?)
}

/// `whoAmI` outside the user controllers' advice: Spring's `/error` 404 when the token's user
/// is gone (unreachable in practice: the filter answers 500 first).
async fn who_am_i(conn: &mut PgConnection, user: &User) -> ApiResult<UserRow> {
    get_user_row(conn, &user.username)
        .await?
        .ok_or(ApiError::BootError(StatusCode::NOT_FOUND))
}

/// `UserIdentity.canonicalEmail`.
#[must_use]
pub(crate) fn canonical_email(email: &str) -> String {
    crate::validation::java_strip(email).to_lowercase()
}

async fn sign_up(
    State(state): State<AppState>,
    Extension(client): Extension<Client>,
    headers: HeaderMap,
    bytes: Bytes,
) -> ApiResult<Response> {
    let object = body::read_object(&headers, &bytes)?;
    let register = dto::Register::bind(&object)?;
    state.rate_limiter.check_sign_up(&client)?;
    let email = canonical_email(&register.email);
    let mut tx = state.pool.begin().await?;
    if store::username_taken(&mut *tx, &register.username).await? {
        return Err(ApiError::custom(
            StatusCode::BAD_REQUEST,
            "Username is already in use",
        ));
    }
    if store::email_taken(&mut *tx, &email).await? {
        return Err(ApiError::custom(
            StatusCode::BAD_REQUEST,
            "Email is already in use",
        ));
    }
    let hash = password::hash(register.password.clone())
        .await
        .map_err(|error| {
            tracing::error!("Cannot hash a password: {error}");
            ApiError::Internal
        })?;
    let inserted = store::insert(
        &mut tx,
        &NewUser {
            username: &register.username,
            email: &email,
            password_hash: &hash,
            first_name: Some(&register.first_name),
            last_name: Some(&register.last_name),
            chat_system_prompt: Some(DEFAULT_CHAT_SYSTEM_PROMPT),
            tool_system_prompt: Some(DEFAULT_TOOL_SYSTEM_PROMPT),
            roles: &[Role::Client],
        },
    )
    .await;
    match inserted {
        Ok(_) => tx.commit().await?,
        Err(error) => {
            drop(tx);
            let conflict = ApiError::from(error);
            if conflict == ApiError::Conflict {
                // A concurrent sign-up won the race: the same checks again.
                if store::username_taken(&state.pool, &register.username).await? {
                    return Err(ApiError::custom(
                        StatusCode::BAD_REQUEST,
                        "Username is already in use",
                    ));
                }
                if store::email_taken(&state.pool, &email).await? {
                    return Err(ApiError::custom(
                        StatusCode::BAD_REQUEST,
                        "Email is already in use",
                    ));
                }
            }
            return Err(conflict);
        }
    }
    Ok(StatusCode::CREATED.into_response())
}

/// `AuthenticationHandler.authUser` through `DaoAuthenticationProvider`.
pub(crate) async fn authenticate_password(
    conn: &mut PgConnection,
    username: &str,
    password: &str,
) -> DomainResult<()> {
    let refused = || DomainError::BadCredentials(INVALID_CREDENTIALS.to_owned());
    if password.len() > 72 {
        return Err(refused());
    }
    match store::sign_in_name(conn, username).await? {
        None => {
            password::mitigate_timing(password.to_owned()).await;
            Err(refused())
        }
        Some(user) => {
            if password::matches(password.to_owned(), user.password.clone()).await {
                Ok(())
            } else {
                Err(refused())
            }
        }
    }
}

/// `MfaService.isEnabled`.
async fn mfa_enabled(conn: &mut PgConnection, username: &str) -> Result<bool, sqlx::Error> {
    let enabled: Option<bool> = sqlx::query_scalar(
        "SELECT c.enabled FROM mfa_credential c JOIN app_user u ON u.id = c.user_id \
         WHERE u.username = $1",
    )
    .bind(username)
    .fetch_optional(conn)
    .await?;
    Ok(enabled.unwrap_or(false))
}

async fn sign_in(
    State(state): State<AppState>,
    Extension(client): Extension<Client>,
    headers: HeaderMap,
    bytes: Bytes,
) -> ApiResult<Response> {
    let object = body::read_object(&headers, &bytes)?;
    let login = dto::Login::bind(&object)?;
    state
        .rate_limiter
        .check_sign_in(&client, login.username.as_deref())?;
    let username = login.username.unwrap_or_default();
    let password = login.password.unwrap_or_default();
    let mut tx = state.pool.begin().await?;
    authenticate_password(&mut tx, &username, &password).await?;
    let user = store::sign_in_name(&mut tx, &username)
        .await?
        .ok_or(ApiError::BootError(StatusCode::NOT_FOUND))?;
    let mut response = LoginResponse::new(&user);
    if mfa_enabled(&mut tx, &user.username).await? {
        let (token, expires_at) =
            crate::mfa::start_sign_in(&mut tx, &state.config.mfa, user.id).await?;
        response.mfa_required = true;
        response.challenge_token = Some(token);
        response.challenge_expires_at = Some(crate::json::format_instant(expires_at));
    } else {
        response.token = Some(state.jwt.create_token(
            &user.username,
            &user.roles,
            user.token_version,
        ));
        response.refresh_token = Some(tokens::create(&mut tx, &state.config.jwt, user.id).await?);
    }
    tx.commit().await?;
    // The sign-in is recorded as traffic of the verified user, so only that user can read it,
    // also when the answer then fails content negotiation (Java verifies first, then writes).
    let mut answer = json(&headers, &response).unwrap_or_else(IntoResponse::into_response);
    answer
        .extensions_mut()
        .insert(crate::traffic::Owner(user.username.clone()));
    Ok(answer)
}

async fn refresh(
    State(state): State<AppState>,
    Extension(client): Extension<Client>,
    headers: HeaderMap,
    bytes: Bytes,
) -> ApiResult<Response> {
    let object = body::read_object(&headers, &bytes)?;
    let token = dto::refresh_token(&object)?;
    state.rate_limiter.check_refresh(&client)?;
    let (refresh_token, user_id) = tokens::rotate(&state.pool, &state.config.jwt, &token).await?;
    let mut conn = state.pool.acquire().await?;
    let row = sqlx::query("SELECT username, token_version FROM app_user WHERE id = $1")
        .bind(user_id)
        .fetch_one(&mut *conn)
        .await?;
    let username: String = row.try_get("username").map_err(ApiError::from)?;
    let version: i32 = row.try_get("token_version").map_err(ApiError::from)?;
    let roles = store::roles_of(&mut conn, user_id).await?;
    let token = state.jwt.create_token(&username, &roles, version);
    json(
        &headers,
        &TokenRefreshResponse {
            token,
            refresh_token,
        },
    )
}

async fn logout(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
) -> ApiResult<Response> {
    let caller = caller(&principal)?;
    let mut tx = state.pool.begin().await?;
    let user = who_am_i(&mut tx, caller).await?;
    tokens::delete_for_user(&mut tx, &user.username).await?;
    store::increment_token_version(&mut *tx, &user.username).await?;
    tx.commit().await?;
    Ok(StatusCode::OK.into_response())
}

async fn me(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let caller = caller(&principal)?;
    let mut conn = state.pool.acquire().await?;
    let user = who_am_i(&mut conn, caller).await?;
    json(&headers, &UserResponse::from(&user))
}

async fn list_users(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let caller = caller(&principal)?;
    let mut conn = state.pool.acquire().await?;
    let users = store::find_all(&mut conn).await?;
    let admin = caller.is_admin();
    let body: Vec<UserResponse> = users
        .iter()
        .map(|user| UserResponse::for_viewer(user, &caller.username, admin))
        .collect();
    json(&headers, &body)
}

async fn get_user(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    uri: Uri,
) -> ApiResult<Response> {
    let username = path_username(&uri);
    let mut conn = state.pool.acquire().await?;
    // The user is looked up before the principal is used: an anonymous caller reaching this
    // mapping through a public path (`GET /api/v1/users/signin`) gets the 404 for a missing one.
    let user = get_user_row(&mut conn, &username)
        .await?
        .ok_or_else(user_not_found)?;
    let caller = caller(&principal)?;
    json(
        &headers,
        &UserResponse::for_viewer(&user, &caller.username, caller.is_admin()),
    )
}

/// The `@PreAuthorize` 403, printed by Jackson.
fn access_denied() -> ApiError {
    ApiError::custom(StatusCode::FORBIDDEN, crate::error::ACCESS_DENIED)
}

async fn edit_user(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    uri: Uri,
    bytes: Bytes,
) -> ApiResult<Response> {
    let caller = caller(&principal)?;
    let username = path_username(&uri);
    let object = body::read_object(&headers, &bytes)?;
    let edit = dto::Edit::bind(&object)?;
    let mut tx = state.pool.begin().await?;
    // @PreAuthorize("hasRole('ROLE_ADMIN') ? @userService.exists(#username) : #username == principal.username")
    if caller.is_admin() {
        if get_user_row(&mut tx, &username).await?.is_none() {
            return Err(user_not_found());
        }
    } else if username != caller.username {
        return Err(access_denied());
    }
    let existing = get_user_row(&mut tx, &username)
        .await?
        .ok_or_else(user_not_found)?;
    let email = canonical_email(&edit.email);
    if store::email_taken_by_another(&mut *tx, &email, existing.id).await? {
        return Err(ApiError::custom(
            StatusCode::BAD_REQUEST,
            "Email is already in use",
        ));
    }
    let first_name = edit.first_name.or(existing.first_name.clone());
    let last_name = edit.last_name.or(existing.last_name.clone());
    store::update_profile(
        &mut *tx,
        existing.id,
        &email,
        first_name.as_deref(),
        last_name.as_deref(),
    )
    .await?;
    tx.commit().await?;
    let updated = UserRow {
        email,
        first_name,
        last_name,
        ..existing
    };
    json(&headers, &UserResponse::from(&updated))
}

/// `UserDeletion.forget`: one retry when PostgreSQL aborts the deletion over a lock.
async fn forget(state: &AppState, username: &str) -> ApiResult<()> {
    match forget_once(state, username).await {
        Err(ApiError::Concurrent) => {
            tracing::warn!("Deleting user {username} lost a lock conflict, retrying once");
            forget_once(state, username).await
        }
        other => other,
    }
}

/// `UserService.forget`: everything the user owns, then the account. Locks the cart rows, then
/// the orders, then the user row, as Java does.
async fn forget_once(state: &AppState, username: &str) -> ApiResult<()> {
    let mut tx = state.pool.begin().await?;
    sqlx::query("SELECT id FROM cart_items WHERE username = $1 FOR NO KEY UPDATE")
        .bind(username)
        .fetch_all(&mut *tx)
        .await?;
    // Open orders are cancelled first, so their stock goes back and card payments are refunded
    // (through the event feed, whose rows outlive the orders deleted below).
    let mut effects = crate::events::Effects::default();
    crate::orders::lifecycle::cancel_open_for_erasure(&mut tx, &mut effects, username).await?;
    let user = store::find_by_username_for_update(&mut tx, username)
        .await?
        .ok_or_else(user_not_found)?;
    let id = user.id;
    let statements: [(&str, bool); 20] = [
        ("DELETE FROM refresh_token WHERE user_id = $1", true),
        ("DELETE FROM password_reset_token WHERE user_id = $1", true),
        ("DELETE FROM email_event WHERE user_id = $1", true),
        ("DELETE FROM cart_items WHERE username = $2", false),
        ("DELETE FROM cart_coupons WHERE username = $2", false),
        ("DELETE FROM wishlist_items WHERE username = $2", false),
        ("DELETE FROM product_reviews WHERE username = $2", false),
        (
            "DELETE FROM order_items WHERE order_id IN (SELECT id FROM orders WHERE username = $2)",
            false,
        ),
        ("DELETE FROM orders WHERE username = $2", false),
        ("DELETE FROM cart_tenders WHERE username = $2", false),
        (
            "DELETE FROM loyalty_transactions WHERE username = $2",
            false,
        ),
        ("DELETE FROM loyalty_accounts WHERE username = $2", false),
        (
            "UPDATE gift_cards SET recipient_username = NULL WHERE recipient_username = $2",
            false,
        ),
        ("DELETE FROM mfa_challenge WHERE user_id = $1", true),
        (
            "DELETE FROM mfa_recovery_code WHERE credential_id IN \
             (SELECT id FROM mfa_credential WHERE user_id = $1)",
            true,
        ),
        ("DELETE FROM mfa_credential WHERE user_id = $1", true),
        (
            "DELETE FROM webhook_deliveries WHERE subscription_id IN \
             (SELECT id FROM webhook_subscriptions WHERE username = $2)",
            false,
        ),
        (
            "DELETE FROM webhook_subscriptions WHERE username = $2",
            false,
        ),
        (
            "DELETE FROM webhook_inbox_requests WHERE inbox_id IN \
             (SELECT id FROM webhook_inboxes WHERE username = $2)",
            false,
        ),
        ("DELETE FROM webhook_inboxes WHERE username = $2", false),
    ];
    for (sql, by_id) in statements {
        let sql = if by_id {
            sql.to_owned()
        } else {
            sql.replace("$2", "$1")
        };
        // One of the fixed statements above with its placeholder renumbered.
        let query = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()));
        let query = if by_id {
            query.bind(id)
        } else {
            query.bind(username)
        };
        query.execute(&mut *tx).await?;
    }
    sqlx::query("DELETE FROM user_entity_roles WHERE user_entity_id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM app_user WHERE id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    effects.run(state).await;
    Ok(())
}

async fn delete_user(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    uri: Uri,
) -> ApiResult<Response> {
    let caller = caller(&principal)?;
    if !caller.is_admin() {
        return Err(access_denied());
    }
    forget(&state, &path_username(&uri)).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn forget_user(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    uri: Uri,
) -> ApiResult<Response> {
    let caller = caller(&principal)?;
    let username = path_username(&uri);
    // @PreAuthorize("@userService.exists(#username) and (hasRole('ROLE_ADMIN') or #username == principal.username)")
    {
        let mut conn = state.pool.acquire().await?;
        if get_user_row(&mut conn, &username).await?.is_none() {
            return Err(user_not_found());
        }
    }
    if !caller.is_admin() && username != caller.username {
        return Err(access_denied());
    }
    forget(&state, &username).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ChatSystemPrompt {
    chat_system_prompt: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ToolSystemPrompt {
    tool_system_prompt: String,
}

/// `getChatSystemPrompt` / `getToolSystemPrompt`: the stored prompt, or the default when it is
/// null or blank.
pub(crate) async fn effective_prompt(
    conn: &mut PgConnection,
    user: &User,
    prompt: Prompt,
) -> ApiResult<String> {
    let row = who_am_i(conn, user).await?;
    let (stored, default) = match prompt {
        Prompt::Chat => (row.chat_system_prompt, DEFAULT_CHAT_SYSTEM_PROMPT),
        Prompt::Tool => (row.tool_system_prompt, DEFAULT_TOOL_SYSTEM_PROMPT),
    };
    Ok(match stored {
        Some(text) if !crate::validation::java_is_blank(&text) => text,
        _ => default.to_owned(),
    })
}

fn prompt_response(headers: &HeaderMap, prompt: Prompt, text: String) -> ApiResult<Response> {
    match prompt {
        Prompt::Chat => json(
            headers,
            &ChatSystemPrompt {
                chat_system_prompt: text,
            },
        ),
        Prompt::Tool => json(
            headers,
            &ToolSystemPrompt {
                tool_system_prompt: text,
            },
        ),
    }
}

async fn read_prompt(
    state: &AppState,
    principal: &Principal,
    headers: &HeaderMap,
    prompt: Prompt,
) -> ApiResult<Response> {
    let caller = caller(principal)?;
    let mut conn = state.pool.acquire().await?;
    let text = effective_prompt(&mut conn, caller, prompt).await?;
    prompt_response(headers, prompt, text)
}

async fn write_prompt(
    state: &AppState,
    principal: &Principal,
    headers: &HeaderMap,
    bytes: &Bytes,
    prompt: Prompt,
) -> ApiResult<Response> {
    let caller = caller(principal)?;
    let object = body::read_object(headers, bytes)?;
    let value = match prompt {
        Prompt::Chat => dto::prompt(&object, "chatSystemPrompt", "Chat")?,
        Prompt::Tool => dto::prompt(&object, "toolSystemPrompt", "Tool")?,
    };
    let mut tx = state.pool.begin().await?;
    let user = who_am_i(&mut tx, caller).await?;
    store::update_prompt(&mut *tx, user.id, prompt, value.as_deref()).await?;
    tx.commit().await?;
    let mut conn = state.pool.acquire().await?;
    let text = effective_prompt(&mut conn, caller, prompt).await?;
    prompt_response(headers, prompt, text)
}

async fn get_chat_prompt(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    read_prompt(&state, &principal, &headers, Prompt::Chat).await
}

async fn put_chat_prompt(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    bytes: Bytes,
) -> ApiResult<Response> {
    write_prompt(&state, &principal, &headers, &bytes, Prompt::Chat).await
}

async fn get_tool_prompt(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    read_prompt(&state, &principal, &headers, Prompt::Tool).await
}

async fn put_tool_prompt(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    bytes: Bytes,
) -> ApiResult<Response> {
    write_prompt(&state, &principal, &headers, &bytes, Prompt::Tool).await
}

async fn email_events(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let caller = caller(&principal)?;
    let mut conn = state.pool.acquire().await?;
    let user = who_am_i(&mut conn, caller).await?;
    let rows = sqlx::query(
        "SELECT type, status, recipient_email, created_at, updated_at, failure_reason \
         FROM email_event WHERE user_id = $1 ORDER BY created_at DESC LIMIT 20",
    )
    .bind(user.id)
    .fetch_all(&mut *conn)
    .await?;
    let mut events = Vec::with_capacity(rows.len());
    for row in rows {
        let recipient: String = row.try_get("recipient_email").map_err(ApiError::from)?;
        let created_at: chrono::DateTime<chrono::Utc> =
            row.try_get("created_at").map_err(ApiError::from)?;
        let updated_at: chrono::DateTime<chrono::Utc> =
            row.try_get("updated_at").map_err(ApiError::from)?;
        events.push(EmailEvent {
            kind: row.try_get("type").map_err(ApiError::from)?,
            status: row.try_get("status").map_err(ApiError::from)?,
            recipient_masked: mask_recipient(&recipient),
            created_at: crate::json::format_instant(created_at),
            updated_at: crate::json::format_instant(updated_at),
            failure_reason: row.try_get("failure_reason").map_err(ApiError::from)?,
        });
    }
    json(&headers, &events)
}

/// `UserIdentityReport.issues`.
async fn identity_issues(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let caller = caller(&principal)?;
    if !caller.is_admin() {
        return Err(access_denied());
    }
    if !body::accepts_json(&headers) {
        // Spring refuses it while choosing the handler (`produces`): no handler ran, so the
        // traffic recorder does not see it.
        let mut refused = body::not_acceptable().into_response();
        refused.extensions_mut().insert(crate::traffic::Unmatched);
        return Ok(refused);
    }
    let rows = store::identity_columns(&state.pool).await?;
    json(&headers, &identity_report(&rows))
}

/// The report over `(id, username, email)` rows ordered by id.
#[must_use]
pub(crate) fn identity_report(
    rows: &[(i32, Option<String>, Option<String>)],
) -> Vec<IdentityIssue> {
    use std::collections::HashMap;
    use std::sync::LazyLock;
    static CANONICAL_USERNAME: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"^[A-Za-z0-9._-]{4,255}$").expect("canonical username")
    });
    let lower = |value: &Option<String>| {
        value
            .as_deref()
            .map(|v| crate::validation::java_strip(v).to_lowercase())
    };
    let mut usernames: HashMap<String, u64> = HashMap::new();
    let mut emails: HashMap<String, u64> = HashMap::new();
    for (_, username, email) in rows {
        if let Some(key) = lower(username) {
            *usernames.entry(key).or_default() += 1;
        }
        if let Some(key) = lower(email) {
            *emails.entry(key).or_default() += 1;
        }
    }
    let mut result = Vec::new();
    for (id, username, email) in rows {
        let mut issues = Vec::new();
        if username
            .as_deref()
            .is_none_or(|name| !CANONICAL_USERNAME.is_match(name))
        {
            issues.push("USERNAME_FORMAT");
        }
        if lower(username).is_some_and(|key| usernames.get(&key).copied().unwrap_or(0) > 1) {
            issues.push("USERNAME_CASE_DUPLICATE");
        }
        if let Some(name) = username
            && name.contains('@')
            && lower(username).is_some_and(|key| emails.contains_key(&key))
            && lower(username) != lower(email)
        {
            issues.push("USERNAME_IS_ANOTHER_USERS_EMAIL");
        }
        let invalid = email.as_deref().is_none_or(|e| {
            crate::validation::java_is_blank(e)
                || e.find('@')
                    .is_none_or(|at| e[..at].encode_utf16().count() < 1)
                || crate::validation::java_strip(e)
                    .chars()
                    .any(crate::validation::java_is_whitespace)
        });
        if invalid {
            issues.push("EMAIL_INVALID");
        } else if email.as_deref().map(canonical_email).as_deref() != email.as_deref() {
            issues.push("EMAIL_NOT_CANONICAL");
        }
        if lower(email).is_some_and(|key| emails.get(&key).copied().unwrap_or(0) > 1) {
            issues.push("EMAIL_CASE_DUPLICATE");
        }
        if !issues.is_empty() {
            result.push(IdentityIssue {
                id: *id,
                username: username.clone(),
                email: email.clone(),
                issues,
            });
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_identity_report_flags_legacy_accounts() {
        let rows = vec![
            (1, Some("admin".into()), Some("awesome@testing.com".into())),
            (2, Some("Bob".into()), Some("Bob@x.com".into())),
            (3, Some("bob".into()), Some("bob@x.com ".into())),
            (4, Some("a b".into()), Some("nope".into())),
        ];
        let report = identity_report(&rows);
        let summary: Vec<(i32, Vec<&str>)> =
            report.iter().map(|r| (r.id, r.issues.clone())).collect();
        assert_eq!(
            summary,
            [
                (
                    2,
                    vec![
                        "USERNAME_FORMAT",
                        "USERNAME_CASE_DUPLICATE",
                        "EMAIL_NOT_CANONICAL",
                        "EMAIL_CASE_DUPLICATE"
                    ]
                ),
                (
                    3,
                    vec![
                        "USERNAME_FORMAT",
                        "USERNAME_CASE_DUPLICATE",
                        "EMAIL_NOT_CANONICAL",
                        "EMAIL_CASE_DUPLICATE"
                    ]
                ),
                (4, vec!["USERNAME_FORMAT", "EMAIL_INVALID"]),
            ]
        );
    }

    #[test]
    fn default_prompts_are_the_stripped_text_blocks() {
        assert!(DEFAULT_CHAT_SYSTEM_PROMPT.starts_with("You are an engineering copilot"));
        assert!(DEFAULT_TOOL_SYSTEM_PROMPT.ends_with("never fabricate details."));
        assert!(!DEFAULT_TOOL_SYSTEM_PROMPT.contains("\n\n\n"));
    }
    fn issues(rows: &[(i32, Option<&str>, Option<&str>)]) -> Vec<(i32, Vec<&'static str>)> {
        let rows: Vec<(i32, Option<String>, Option<String>)> = rows
            .iter()
            .map(|(id, username, email)| {
                (*id, username.map(str::to_owned), email.map(str::to_owned))
            })
            .collect();
        identity_report(&rows)
            .into_iter()
            .map(|issue| (issue.id, issue.issues))
            .collect()
    }

    #[test]
    fn clean_accounts_are_not_reported() {
        assert_eq!(
            issues(&[
                (1, Some("alice"), Some("alice@x.com")),
                (2, Some("bob.b"), Some("bob@x.com"))
            ]),
            Vec::<(i32, Vec<&str>)>::new()
        );
        assert_eq!(issues(&[]), Vec::<(i32, Vec<&str>)>::new());
    }

    #[test]
    fn missing_values_are_format_and_email_issues() {
        assert_eq!(
            issues(&[(1, None, None)]),
            [(1, vec!["USERNAME_FORMAT", "EMAIL_INVALID"])]
        );
        for bad in ["", "   ", "@x.com", "no-at", "a b@x.com"] {
            assert_eq!(
                issues(&[(1, Some("alice"), Some(bad))]),
                [(1, vec!["EMAIL_INVALID"])],
                "{bad:?}"
            );
        }
        assert_eq!(
            issues(&[(1, Some("alice"), Some(" Alice@x.com"))]),
            [(1, vec!["EMAIL_NOT_CANONICAL"])]
        );
    }

    #[test]
    fn a_username_that_is_another_users_email_is_flagged() {
        assert_eq!(
            issues(&[
                (1, Some("carol@x.com"), Some("carol@y.com")),
                (2, Some("dave"), Some("Carol@X.com")),
            ]),
            [
                (
                    1,
                    vec!["USERNAME_FORMAT", "USERNAME_IS_ANOTHER_USERS_EMAIL"]
                ),
                (2, vec!["EMAIL_NOT_CANONICAL"]),
            ]
        );
        // The account's own email is fine.
        assert_eq!(
            issues(&[(1, Some("erin@x.com"), Some("erin@x.com"))]),
            [(1, vec!["USERNAME_FORMAT"])]
        );
    }

    #[test]
    fn usernames_are_four_to_255_safe_characters() {
        let format = |name: &str| !issues(&[(1, Some(name), Some("a@x.com"))]).is_empty();
        assert!(!format("abcd"));
        assert!(!format("a.b_c-d"));
        assert!(!format(&"a".repeat(255)));
        assert!(format(&"a".repeat(256)));
        assert!(format("abc"));
        assert!(format("żółw"));
    }

    #[test]
    fn canonical_emails_are_stripped_and_lower_case() {
        assert_eq!(
            canonical_email("  Alice@Example.COM\u{2003}"),
            "alice@example.com"
        );
        assert_eq!(canonical_email("ÉMILE@x.fr"), "émile@x.fr");
        assert_eq!(canonical_email(""), "");
    }

    #[test]
    fn path_usernames_are_decoded() {
        let name = |path: &str| path_username(&path.parse().unwrap());
        assert_eq!(name("/api/v1/users/alice"), "alice");
        assert_eq!(name("/api/v1/users/a%2Eb/right-to-be-forgotten"), "a.b");
        assert_eq!(name("/api/v1/users/%C5%BC"), "ż");
        assert_eq!(name("/api/v1/users"), "");
    }

    #[test]
    fn callers_and_fixed_errors() {
        assert_eq!(caller(&Principal::Anonymous), Err(ApiError::Internal));
        let principal = Principal::User(User {
            username: "u".into(),
            roles: vec![],
        });
        assert_eq!(caller(&principal).unwrap().username, "u");
        assert_eq!(
            user_not_found(),
            ApiError::Custom(StatusCode::NOT_FOUND, USER_NOT_FOUND.into())
        );
        assert_eq!(
            access_denied(),
            ApiError::Custom(StatusCode::FORBIDDEN, "Access denied".into())
        );
    }

    #[test]
    fn json_bodies_follow_the_accept_header() {
        let accept = |value: &'static str| {
            let mut headers = HeaderMap::new();
            headers.insert(
                axum::http::header::ACCEPT,
                axum::http::HeaderValue::from_static(value),
            );
            headers
        };
        let ok = json(&HeaderMap::new(), &serde_json::json!({"a": 1})).unwrap();
        assert_eq!(ok.status(), StatusCode::OK);
        assert_eq!(
            ok.headers()[axum::http::header::CONTENT_TYPE],
            "application/json"
        );
        let created = json_status(&accept("*/*"), StatusCode::CREATED, &1).unwrap();
        assert_eq!(created.status(), StatusCode::CREATED);
        assert!(json(&accept("text/html"), &1).is_err());
    }
}
