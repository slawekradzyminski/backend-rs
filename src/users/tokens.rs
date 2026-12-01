//! Refresh tokens (`RefreshTokenService`): 32 random bytes as unpadded base64url (43 characters),
//! or a random UUID with `security.jwt.refresh-token.legacy-uuid-format` (the `server` profile);
//! stored as the lower-case hex SHA-256 of the value, grouped in families (one per sign-in),
//! valid for `security.jwt.refresh-token.expire-length` (7 days).
//!
//! Rotation locks the row by hash: unknown, revoked or expired tokens are 401 `Invalid refresh
//! token`; a token that was already rotated (a replay) revokes its whole family, and that
//! revocation is committed before the 401.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, Duration, Utc};
use rand::Rng as _;
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool, Row};

use crate::config::JwtConfig;
use crate::domain::{DomainError, DomainResult};
use crate::ratelimit::hex;

pub(crate) const INVALID_REFRESH_TOKEN: &str = "Invalid refresh token";

fn invalid() -> DomainError {
    DomainError::Unauthenticated(INVALID_REFRESH_TOKEN.to_owned())
}

/// `hashToken`.
#[must_use]
pub(crate) fn hash(value: &str) -> String {
    hex(&Sha256::digest(value.as_bytes()))
}

/// A new token value.
#[must_use]
pub(crate) fn new_value(config: &JwtConfig) -> String {
    if config.refresh_legacy_uuid_format {
        return uuid::Uuid::new_v4().to_string();
    }
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

/// The microsecond clock PostgreSQL stores.
#[must_use]
pub(crate) fn now() -> DateTime<Utc> {
    let now = Utc::now();
    now - Duration::nanoseconds(i64::from(now.timestamp_subsec_nanos() % 1000))
}

fn lifetime(config: &JwtConfig) -> Duration {
    Duration::milliseconds(
        i64::try_from(config.refresh_expire_length.as_millis()).unwrap_or(i64::MAX),
    )
}

async fn insert(
    conn: &mut PgConnection,
    config: &JwtConfig,
    user_id: i32,
    family: &str,
    value: &str,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO refresh_token (created_at, expires_at, family_id, revoked, token_hash, user_id) \
         VALUES ($1, $2, $3, false, $4, $5)",
    )
    .bind(now)
    .bind(now + lifetime(config))
    .bind(family)
    .bind(hash(value))
    .bind(user_id)
    .execute(conn)
    .await?;
    Ok(())
}

/// `createToken(user)`: a new family.
pub(crate) async fn create(
    conn: &mut PgConnection,
    config: &JwtConfig,
    user_id: i32,
) -> Result<String, sqlx::Error> {
    let value = new_value(config);
    let family = uuid::Uuid::new_v4().to_string();
    insert(conn, config, user_id, &family, &value, now()).await?;
    Ok(value)
}

/// `rotateToken`: the new value and the token's user id. Commits its own transaction, also when
/// a replay revoked the family.
pub(crate) async fn rotate(
    pool: &PgPool,
    config: &JwtConfig,
    value: &str,
) -> DomainResult<(String, i32)> {
    let mut tx = pool.begin().await?;
    let row = sqlx::query(
        "SELECT id, user_id, family_id, revoked, expires_at, consumed_at FROM refresh_token \
         WHERE token_hash = $1 FOR NO KEY UPDATE",
    )
    .bind(hash(value))
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else {
        tx.commit().await?;
        return Err(invalid());
    };
    let id: i64 = row.try_get("id")?;
    let user_id: i32 = row.try_get("user_id")?;
    let family: String = row.try_get("family_id")?;
    let revoked: bool = row.try_get("revoked")?;
    let expires_at: DateTime<Utc> = row.try_get("expires_at")?;
    let consumed_at: Option<DateTime<Utc>> = row.try_get("consumed_at")?;
    let now = now();
    if consumed_at.is_some() {
        sqlx::query("UPDATE refresh_token SET revoked = true WHERE family_id = $1")
            .bind(&family)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        return Err(invalid());
    }
    if revoked || expires_at <= now {
        tx.commit().await?;
        return Err(invalid());
    }
    let replacement = new_value(config);
    sqlx::query(
        "UPDATE refresh_token SET consumed_at = $2, replaced_by_token_hash = $3, revoked = true \
         WHERE id = $1",
    )
    .bind(id)
    .bind(now)
    .bind(hash(&replacement))
    .execute(&mut *tx)
    .await?;
    insert(&mut tx, config, user_id, &family, &replacement, now).await?;
    tx.commit().await?;
    Ok((replacement, user_id))
}

/// `removeAllTokensForUser`.
pub(crate) async fn delete_for_user(
    conn: &mut PgConnection,
    username: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "DELETE FROM refresh_token WHERE user_id IN (SELECT id FROM app_user WHERE username = $1)",
    )
    .bind(username)
    .execute(conn)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_and_hashes_have_java_formats() {
        let mut config = crate::config::Config::from_vars(
            [("SPRING_PROFILES_ACTIVE".to_owned(), "local".to_owned())].into(),
        )
        .unwrap()
        .jwt;
        let value = new_value(&config);
        assert_eq!(value.len(), 43);
        assert!(
            value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        );
        config.refresh_legacy_uuid_format = true;
        assert_eq!(new_value(&config).len(), 36);
        assert_eq!(
            hash("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn hashes_are_lower_case_hex_sha256() {
        assert_eq!(
            hash(""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(hash("ż").len(), 64);
        assert_ne!(hash("a"), hash("A"));
    }

    #[test]
    fn values_are_random_and_the_clock_is_in_microseconds() {
        let config = crate::config::Config::from_vars(
            [("SPRING_PROFILES_ACTIVE".to_owned(), "local".to_owned())].into(),
        )
        .unwrap()
        .jwt;
        assert_ne!(new_value(&config), new_value(&config));
        assert_eq!(now().timestamp_subsec_nanos() % 1000, 0);
        assert_eq!(
            lifetime(&config).num_milliseconds(),
            i64::try_from(config.refresh_expire_length.as_millis()).unwrap()
        );
        assert_eq!(
            invalid(),
            DomainError::Unauthenticated(INVALID_REFRESH_TOKEN.into())
        );
    }
}
