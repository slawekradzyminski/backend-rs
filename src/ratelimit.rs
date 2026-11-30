//! `RateLimitService`, `AuthRateLimitGuard` and `ClientAddressResolver`: fixed windows per key,
//! off unless `security.rate-limit.enabled`. Every check counts the request first and rejects
//! when the count exceeds the policy's capacity, with 429 `ErrorDto` `Too many requests. Please
//! try again later.` and no rate-limit headers. A window starts with its first request and ends
//! when `start + window <= now`. Keys are `endpoint|keyType|lower(trim(key))`; at most
//! `cache.maximum-size` keys are kept, each forgotten `cache.expire-after-access` after its
//! last use.
//!
//! The controllers call the guard after the body was bound and validated, so an invalid body
//! never consumes a request.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::http::HeaderMap;
use sha2::{Digest, Sha256};

use crate::config::{RateLimitConfig, RateLimitPolicy};
use crate::domain::DomainError;
use crate::validation::{has_text, java_trim};

pub(crate) const RATE_LIMIT_MESSAGE: &str = "Too many requests. Please try again later.";

pub(crate) const SIGNUP_ENDPOINT: &str = "/api/v1/users/signup";
pub(crate) const SIGNIN_ENDPOINT: &str = "/api/v1/users/signin";
pub(crate) const MFA_SIGNIN_ENDPOINT: &str = "/api/v1/users/signin/2fa";
pub(crate) const MFA_MANAGEMENT_ENDPOINT: &str = "/api/v1/users/2fa";
pub(crate) const PASSWORD_FORGOT_ENDPOINT: &str = "/api/v1/users/password/forgot";
pub(crate) const PASSWORD_RESET_ENDPOINT: &str = "/api/v1/users/password/reset";
pub(crate) const REFRESH_ENDPOINT: &str = "/api/v1/users/refresh";
pub(crate) const EMAIL_ENDPOINT: &str = "/api/v1/email";
pub(crate) const QR_ENDPOINT: &str = "/api/v1/qr/create";
pub(crate) const GIFT_CARD_ENDPOINT: &str = "/api/v1/gift-cards";
pub(crate) const OLLAMA_ENDPOINT: &str = "/api/v1/ollama";

#[derive(Debug, Clone, Copy)]
struct Window {
    started_at: u64,
    count: u64,
    last_access: u64,
}

/// The limiter of one process.
#[derive(Debug)]
pub(crate) struct RateLimiter {
    config: RateLimitConfig,
    windows: Mutex<HashMap<String, Window>>,
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// `AuthRateLimitGuard.normalize`: `None` without text, else trimmed and lower-cased.
fn normalize(value: Option<&str>) -> Option<String> {
    let value = value?;
    if !has_text(value) {
        return None;
    }
    Some(java_trim(value).to_lowercase())
}

impl RateLimiter {
    #[must_use]
    pub(crate) fn new(config: RateLimitConfig) -> Self {
        RateLimiter {
            config,
            windows: Mutex::new(HashMap::new()),
        }
    }

    #[must_use]
    pub(crate) fn enabled(&self) -> bool {
        self.config.enabled
    }

    /// `RateLimitService.check` against the named policy.
    pub(crate) fn check(
        &self,
        endpoint: &str,
        key_type: &str,
        key: &str,
        policy: &str,
    ) -> Result<(), DomainError> {
        self.check_at(
            endpoint,
            key_type,
            key,
            self.config.policy(policy),
            now_millis(),
        )
    }

    fn check_at(
        &self,
        endpoint: &str,
        key_type: &str,
        key: &str,
        policy: RateLimitPolicy,
        now: u64,
    ) -> Result<(), DomainError> {
        if !self.config.enabled || !policy.is_active() || !has_text(key) {
            return Ok(());
        }
        let window = millis(policy.window);
        let cache_key = format!("{endpoint}|{key_type}|{}", java_trim(key).to_lowercase());
        let count = {
            let mut windows = self
                .windows
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.evict(&mut windows, now);
            let state = windows.entry(cache_key).or_insert(Window {
                started_at: now,
                count: 0,
                last_access: now,
            });
            if state.count > 0 && state.started_at.saturating_add(window) <= now {
                state.started_at = now;
                state.count = 0;
            }
            state.count += 1;
            state.last_access = now;
            state.count
        };
        let capacity = u64::try_from(policy.capacity).unwrap_or(0);
        let labels = [("endpoint", endpoint), ("key_type", key_type)];
        if count > capacity {
            crate::metrics::increment("security_rate_limit_blocked_total", &labels);
            return Err(DomainError::RateLimited(RATE_LIMIT_MESSAGE.to_owned()));
        }
        crate::metrics::increment("security_rate_limit_allowed_total", &labels);
        Ok(())
    }

    /// Caffeine's expiry after access and its size bound (the least recently used keys go
    /// first; Caffeine's own choice is approximate).
    fn evict(&self, windows: &mut HashMap<String, Window>, now: u64) {
        let ttl = millis(self.config.cache_expire_after_access);
        windows.retain(|_, window| window.last_access.saturating_add(ttl) > now);
        let max = usize::try_from(self.config.cache_maximum_size).unwrap_or(usize::MAX);
        if windows.len() >= max && max > 0 {
            let mut by_age: Vec<(u64, String)> = windows
                .iter()
                .map(|(key, window)| (window.last_access, key.clone()))
                .collect();
            by_age.sort();
            for (_, key) in by_age.into_iter().take(windows.len() + 1 - max) {
                windows.remove(&key);
            }
        }
    }

    /// `ClientAddressResolver.resolve`: the first `X-Forwarded-For` entry when forwarded headers
    /// are trusted, else the remote address, else `unknown`.
    #[must_use]
    pub(crate) fn client_address(&self, client: &Client) -> String {
        if self.config.trust_forwarded_headers
            && let Some(first) = client.forwarded_for.as_deref()
        {
            let first = java_trim(first.split(',').next().unwrap_or(""));
            if has_text(first) {
                return first.to_owned();
            }
        }
        match client.remote.as_deref() {
            Some(remote) if has_text(remote) => remote.to_owned(),
            _ => "unknown".into(),
        }
    }

    pub(crate) fn check_sign_up(&self, client: &Client) -> Result<(), DomainError> {
        let ip = self.client_address(client);
        self.check(SIGNUP_ENDPOINT, "ip", &ip, "signup-ip")
    }

    /// The address first, then the username, then both (each counts even when a later one
    /// rejects).
    pub(crate) fn check_sign_in(
        &self,
        client: &Client,
        username: Option<&str>,
    ) -> Result<(), DomainError> {
        let ip = self.client_address(client);
        self.check(SIGNIN_ENDPOINT, "ip", &ip, "signin-ip")?;
        if let Some(username) = normalize(username) {
            self.check(SIGNIN_ENDPOINT, "username", &username, "signin-username")?;
            self.check(
                SIGNIN_ENDPOINT,
                "ip_username",
                &format!("{ip}|{username}"),
                "signin-ip-username",
            )?;
        }
        Ok(())
    }

    pub(crate) fn check_forgot_password(
        &self,
        client: &Client,
        identifier: Option<&str>,
    ) -> Result<(), DomainError> {
        let ip = self.client_address(client);
        self.check(PASSWORD_FORGOT_ENDPOINT, "ip", &ip, "password-forgot-ip")?;
        if let Some(identifier) = normalize(identifier) {
            self.check(
                PASSWORD_FORGOT_ENDPOINT,
                "identifier",
                &identifier,
                "password-forgot-identifier",
            )?;
        }
        Ok(())
    }

    pub(crate) fn check_mfa_sign_in(
        &self,
        client: &Client,
        challenge_token: Option<&str>,
    ) -> Result<(), DomainError> {
        let ip = self.client_address(client);
        self.check(MFA_SIGNIN_ENDPOINT, "ip", &ip, "mfa-ip")?;
        if let Some(token) = challenge_token.filter(|token| has_text(token)) {
            let digest = hex(&Sha256::digest(token.as_bytes()));
            self.check(MFA_SIGNIN_ENDPOINT, "challenge", &digest, "mfa-challenge")?;
        }
        Ok(())
    }

    pub(crate) fn check_mfa_management(&self, username: Option<&str>) -> Result<(), DomainError> {
        if let Some(username) = normalize(username) {
            self.check(MFA_MANAGEMENT_ENDPOINT, "username", &username, "mfa-user")?;
        }
        Ok(())
    }

    pub(crate) fn check_reset_password(&self, client: &Client) -> Result<(), DomainError> {
        let ip = self.client_address(client);
        self.check(PASSWORD_RESET_ENDPOINT, "ip", &ip, "password-reset-ip")
    }

    pub(crate) fn check_refresh(&self, client: &Client) -> Result<(), DomainError> {
        let ip = self.client_address(client);
        self.check(REFRESH_ENDPOINT, "ip", &ip, "refresh-ip")
    }

    /// The username's budget, or the address's when anonymous, under one policy
    /// (`checkAuthenticatedOrIp`: email, QR and gift cards).
    pub(crate) fn check_user_or_ip(
        &self,
        client: &Client,
        username: Option<&str>,
        endpoint: &str,
        policy: &str,
    ) -> Result<(), DomainError> {
        if let Some(username) = normalize(username) {
            return self.check(endpoint, "username", &username, policy);
        }
        let ip = self.client_address(client);
        self.check(endpoint, "ip", &ip, policy)
    }

    /// `checkOllama`: separate policies for users and addresses.
    pub(crate) fn check_ollama(
        &self,
        client: &Client,
        username: Option<&str>,
    ) -> Result<(), DomainError> {
        if let Some(username) = normalize(username) {
            return self.check(OLLAMA_ENDPOINT, "username", &username, "ollama-user");
        }
        let ip = self.client_address(client);
        self.check(OLLAMA_ENDPOINT, "ip", &ip, "ollama-ip")
    }
}

/// Lower-case hex.
#[must_use]
pub(crate) fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// What the limiter knows about the caller.
#[derive(Debug, Clone, Default)]
pub(crate) struct Client {
    /// `getRemoteAddr()` (already rewritten from forwarded headers when the server trusts them).
    pub remote: Option<String>,
    pub forwarded_for: Option<String>,
}

impl Client {
    /// The caller of a request: the peer address, or with `server.forward-headers-strategy`
    /// `framework`/`native` the first `X-Forwarded-For` entry as Spring's
    /// `ForwardedHeaderFilter` rewrites it.
    #[must_use]
    pub(crate) fn from_request(
        headers: &HeaderMap,
        peer: Option<SocketAddr>,
        trust_forwarded: bool,
    ) -> Self {
        let forwarded_for = headers
            .get("x-forwarded-for")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let mut remote = peer.map(|peer| peer.ip().to_string());
        if trust_forwarded
            && let Some(first) = forwarded_for
                .as_deref()
                .and_then(|value| value.split(',').next())
                .map(str::trim)
                .filter(|value| !value.is_empty())
        {
            remote = Some(first.to_owned());
        }
        Client {
            remote,
            forwarded_for,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    fn limiter(capacity: &str) -> RateLimiter {
        let vars = [
            ("SPRING_PROFILES_ACTIVE", "local"),
            ("SECURITY_RATE_LIMIT_ENABLED", "true"),
            ("SECURITY_RATE_LIMIT_SIGNIN_IP_CAPACITY", capacity),
            ("SECURITY_RATE_LIMIT_SIGNIN_IP_WINDOW", "1s"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
        RateLimiter::new(Config::from_vars(vars).unwrap().rate_limit)
    }

    #[test]
    fn capacity_n_allows_n_requests_per_window() {
        let limiter = limiter("2");
        let policy = limiter.config.policy("signin-ip");
        let check = |now| limiter.check_at(SIGNIN_ENDPOINT, "ip", " 1.2.3.4 ", policy, now);
        assert!(check(1_000).is_ok());
        assert!(check(1_500).is_ok());
        assert!(check(1_999).is_err());
        assert!(check(2_000).is_ok());
        assert!(
            limiter
                .check_at(SIGNIN_ENDPOINT, "ip", "   ", policy, 2_000)
                .is_ok()
        );
    }

    #[test]
    fn forwarded_for_counts_only_when_trusted() {
        let limiter = limiter("2");
        let client = Client {
            remote: Some("10.0.0.1".into()),
            forwarded_for: Some(" 1.1.1.1 , 2.2.2.2".into()),
        };
        assert_eq!(limiter.client_address(&client), "10.0.0.1");
        assert_eq!(
            limiter.client_address(&Client::default()),
            "unknown".to_owned()
        );
    }
}
