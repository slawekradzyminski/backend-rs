//! Rust port of `test-secure-backend` v3.25.2. See `PORTING.md` for the plan and
//! `docs/contract/` for the observable contract this crate reproduces.

pub(crate) mod actuator;
pub(crate) mod body;
pub mod config;
// The job, consumer and outbound-call helpers serve the background work of slices 3 to 10.
#[allow(dead_code)]
pub(crate) mod correlation;
pub mod db;
// The variants beyond those the ported services return yet belong to the later slices.
#[allow(dead_code)]
pub(crate) mod domain;
pub(crate) mod error;
pub(crate) mod firewall;
pub mod flyway;
pub(crate) mod internal;
// Formatters for the dates and ids of later slices are ported with the rest.
#[allow(dead_code)]
pub(crate) mod json;
pub mod jwt;
pub mod logging;
// Wired into the MFA endpoints in the rest of slice 3.
#[allow(dead_code)]
pub(crate) mod mfa;
// Used by MFA setup (slice 3) and `POST /api/v1/qr/create` (slice 4).
#[allow(dead_code)]
pub(crate) mod qr;
// The guards of the endpoints of slices 3 to 10 are ported with the limiter.
#[allow(dead_code)]
pub(crate) mod ratelimit;
pub mod routes;
pub(crate) mod routing;
pub(crate) mod security;
pub mod seed;
pub mod telemetry;
pub(crate) mod users;
pub(crate) mod validation;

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
    pub(crate) routes: RouteTable,
    pub(crate) jwt: JwtKeys,
    pub(crate) rate_limiter: Arc<RateLimiter>,
    pub(crate) service_tokens: ServiceTokenGuard,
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
    pub(crate) fn with_routes(&self, routes: RouteTable) -> Self {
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
    pub(crate) fn json_style(&self) -> JsonStyle {
        JsonStyle {
            pretty: self.config.indent_output,
        }
    }
}
