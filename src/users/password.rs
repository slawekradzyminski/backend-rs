//! `BCryptPasswordEncoder(12)`: `$2a$12$` hashes (Spring's prefix; the Rust crate's default would
//! be `$2b$`), verification of any `$2a$`, `$2b$` or `$2y$` hash. Both run on the blocking pool:
//! one hash at strength 12 takes about a quarter of a second.

use std::sync::LazyLock;

use regex::Regex;

pub(crate) const STRENGTH: u32 = 12;

/// `BCryptPasswordEncoder.BCRYPT_PATTERN`.
static BCRYPT_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\$2(a|y|b)?\$(\d\d)\$[./0-9A-Za-z]{53}$").expect("bcrypt pattern")
});

/// A new `$2a$12$` hash.
pub(crate) async fn hash(password: String) -> Result<String, String> {
    tokio::task::spawn_blocking(move || {
        bcrypt::hash_with_result(password.as_bytes(), STRENGTH)
            .map(|parts| parts.format_for_version(bcrypt::Version::TwoA))
            .map_err(|error| error.to_string())
    })
    .await
    .map_err(|error| error.to_string())?
}

/// `matches`: false for a missing or malformed hash.
pub(crate) async fn matches(password: String, encoded: Option<String>) -> bool {
    let Some(encoded) = encoded.filter(|encoded| !encoded.is_empty()) else {
        return false;
    };
    if !BCRYPT_PATTERN.is_match(&encoded) {
        tracing::warn!("Encoded password does not look like BCrypt");
        return false;
    }
    tokio::task::spawn_blocking(move || {
        bcrypt::verify(password.as_bytes(), &encoded).unwrap_or(false)
    })
    .await
    .unwrap_or(false)
}

/// The hash `DaoAuthenticationProvider` compares against for an unknown user, so that a missing
/// account takes as long as a wrong password.
static DUMMY: LazyLock<String> = LazyLock::new(|| {
    bcrypt::hash_with_result("userNotFoundPassword", STRENGTH)
        .map_or_default(|parts| parts.format_for_version(bcrypt::Version::TwoA))
});

/// The timing-attack mitigation for an unknown user.
pub(crate) async fn mitigate_timing(password: String) {
    let _ = tokio::task::spawn_blocking(move || {
        let _ = bcrypt::verify(password.as_bytes(), &DUMMY);
    })
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn hashes_are_2a_and_java_hashes_verify() {
        let hash = hash("client".into()).await.unwrap();
        assert!(hash.starts_with("$2a$12$"));
        // Written by the Java image's seed (`client` / `client`).
        let java = "$2a$12$21S71xm.jMiLuABkozjU.u0vitnauG3ThVvGSTlJ855kYSztcrKaq".to_owned();
        assert!(matches("client".into(), Some(java.clone())).await);
        assert!(!matches("client2".into(), Some(java)).await);
        assert!(!matches("x".into(), None).await);
        assert!(!matches("x".into(), Some("plain".into())).await);
    }

    #[tokio::test]
    async fn other_bcrypt_versions_verify_and_malformed_hashes_do_not() {
        let hash = hash("secret".into()).await.unwrap();
        assert_eq!(hash.len(), 60);
        assert!(matches("secret".into(), Some(hash.clone())).await);
        for prefix in ["$2b$", "$2y$"] {
            let other = hash.replacen("$2a$", prefix, 1);
            assert!(matches("secret".into(), Some(other)).await, "{prefix}");
        }
        assert!(!matches("secret".into(), Some(String::new())).await);
        assert!(!matches("secret".into(), Some(hash[..59].to_owned())).await);
        assert!(!matches("secret".into(), Some(hash.replacen("$2a$", "$2x$", 1))).await);
        assert!(!matches("secret".into(), Some(hash.replacen("$12$", "$1$", 1))).await);
    }

    #[test]
    fn the_pattern_is_springs() {
        let valid = format!("$2a$12${}", "a".repeat(53));
        assert!(BCRYPT_PATTERN.is_match(&valid));
        assert!(BCRYPT_PATTERN.is_match(&format!("$2$10${}", "./".repeat(26) + "x")));
        assert!(!BCRYPT_PATTERN.is_match(&format!("$2a$12${}", "a".repeat(52))));
        assert!(!BCRYPT_PATTERN.is_match(&format!("$2a$12${}!", "a".repeat(52))));
        assert!(!BCRYPT_PATTERN.is_match(&format!("$3a$12${}", "a".repeat(53))));
    }

    #[tokio::test]
    async fn unknown_users_still_take_a_verification() {
        // Completes without panicking whatever the password.
        mitigate_timing(String::new()).await;
        mitigate_timing("ż".repeat(100)).await;
        assert!(DUMMY.starts_with("$2a$12$"));
    }
}
