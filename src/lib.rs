//! Rust port of `test-secure-backend` v3.25.2. See `PORTING.md` for the plan and
//! `docs/contract/` for the observable contract this crate reproduces.

pub mod actuator;
pub mod body;
pub mod config;
pub mod correlation;
pub mod db;
pub mod domain;
pub mod error;
pub mod firewall;
pub mod flyway;
pub mod internal;
pub mod json;
pub mod jwt;
pub mod logging;
pub mod mfa;
pub mod qr;
pub mod ratelimit;
pub mod routes;
pub mod routing;
pub mod security;
pub mod seed;
pub mod telemetry;
pub mod users;
pub mod validation;

use std::ops::Deref;
use std::sync::Arc;

use sqlx::PgPool;

use crate::config::Config;
use crate::error::JsonStyle;
use crate::internal::ServiceTokenGuard;
use crate::jwt::JwtKeys;
use crate::ratelimit::RateLimiter;
use crate::routing::RouteTable;

/// Everything the handlers share.
pub struct Inner {
    pub config: Config,
    pub pool: PgPool,
    pub routes: RouteTable,
    pub jwt: JwtKeys,
    pub rate_limiter: Arc<RateLimiter>,
    pub service_tokens: ServiceTokenGuard,
}

#[derive(Clone)]
pub struct AppState(Arc<Inner>);

impl Deref for AppState {
    type Target = Inner;

    fn deref(&self) -> &Inner {
        &self.0
    }
}

impl AppState {
    /// The state of one start; fails with Java's message when the JWT signing key is unusable.
    pub fn try_new(config: Config, pool: PgPool) -> Result<Self, String> {
        let jwt = JwtKeys::from_config(&config.jwt)?;
        Ok(Self::with_keys(config, pool, jwt))
    }

    /// [`AppState::try_new`] for tests: panics on an unusable signing key.
    #[must_use]
    pub fn new(config: Config, pool: PgPool) -> Self {
        Self::try_new(config, pool).expect("JWT signing key")
    }

    #[must_use]
    pub fn with_keys(config: Config, pool: PgPool, jwt: JwtKeys) -> Self {
        AppState(Arc::new(Inner {
            rate_limiter: Arc::new(RateLimiter::new(config.rate_limit.clone())),
            service_tokens: ServiceTokenGuard::new(&config.service_tokens),
            config,
            pool,
            routes: RouteTable::default(),
            jwt,
        }))
    }

    /// The same state with the router's mapping table.
    #[must_use]
    pub fn with_routes(&self, routes: RouteTable) -> Self {
        AppState(Arc::new(Inner {
            config: self.config.clone(),
            pool: self.pool.clone(),
            routes,
            jwt: self.jwt.clone(),
            rate_limiter: Arc::clone(&self.rate_limiter),
            service_tokens: self.service_tokens.clone(),
        }))
    }

    /// How Jackson prints bodies in this profile.
    #[must_use]
    pub fn json_style(&self) -> JsonStyle {
        JsonStyle {
            pretty: self.config.indent_output,
        }
    }
}
