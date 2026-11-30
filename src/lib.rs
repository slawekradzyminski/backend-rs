//! Rust port of `test-secure-backend` v3.25.2. See `PORTING.md` for the plan and
//! `docs/contract/` for the observable contract this crate reproduces.

pub(crate) mod actuator;
pub(crate) mod body;
pub(crate) mod cart;
pub(crate) mod catalog;
pub mod config;
// The job, consumer and outbound-call helpers serve the background work of slices 3 to 10.
#[allow(dead_code)]
pub(crate) mod correlation;
pub mod db;
pub(crate) mod decimal;
// The variants beyond those the ported services return yet belong to the later slices.
#[allow(dead_code)]
pub(crate) mod domain;
pub(crate) mod email;
pub(crate) mod error;
pub(crate) mod events;
pub(crate) mod firewall;
pub mod flyway;
pub(crate) mod graphql;
pub mod grpc;
pub(crate) mod internal;
// Formatters for the dates and ids of later slices are ported with the rest.
#[allow(dead_code)]
pub(crate) mod json;
pub mod jwt;
pub mod logging;
pub(crate) mod metrics;
pub(crate) mod mfa;
pub(crate) mod money;
pub(crate) mod notifications;
pub(crate) mod ollama;
pub(crate) mod openapi;
pub(crate) mod orders;
pub(crate) mod params;
pub(crate) mod password_reset;
pub(crate) mod qr;
// The guards of the endpoints of slices 3 to 10 are ported with the limiter.
#[allow(dead_code)]
pub(crate) mod ratelimit;
pub(crate) mod relay;
pub mod routes;
pub(crate) mod routing;
pub(crate) mod security;
pub mod seed;
pub(crate) mod stock;
pub mod telemetry;
pub(crate) mod traffic;
pub(crate) mod users;
pub(crate) mod validation;
pub(crate) mod webhooks;

use std::ops::Deref;
use std::sync::Arc;

use sqlx::PgPool;

use crate::config::Config;
use crate::email::Emails;
use crate::internal::ServiceTokenGuard;
use crate::jwt::JwtKeys;
use crate::mfa::crypto::MfaEncryptor;
use crate::ratelimit::RateLimiter;
use crate::relay::Relay;
use crate::routing::RouteTable;
use crate::stock::Stock;
use crate::traffic::Traffic;

/// Everything the handlers share.
pub struct Inner {
    pub config: Config,
    pub pool: PgPool,
    pub(crate) routes: RouteTable,
    pub(crate) jwt: JwtKeys,
    pub(crate) rate_limiter: Arc<RateLimiter>,
    pub(crate) service_tokens: ServiceTokenGuard,
    pub(crate) mfa_encryptor: Arc<MfaEncryptor>,
    pub(crate) emails: Arc<Emails>,
    pub(crate) stock: Arc<Stock>,
    pub(crate) relay: Arc<Relay>,
    pub(crate) traffic: Arc<Traffic>,
    pub(crate) metrics: Arc<crate::metrics::Metrics>,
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
        let config_mfa = config.mfa.clone();
        let config_for_emails = config.clone();
        let pool_for_emails = pool.clone();
        AppState(Arc::new(Inner {
            rate_limiter: Arc::new(RateLimiter::new(config.rate_limit.clone())),
            service_tokens: ServiceTokenGuard::new(&config.service_tokens),
            config,
            pool,
            routes: RouteTable::default(),
            jwt,
            mfa_encryptor: Arc::new(
                MfaEncryptor::new(
                    config_mfa.encryption_password.expose(),
                    config_mfa.encryption_salt.expose(),
                )
                .expect("a hexadecimal MFA salt (checked at start-up)"),
            ),
            stock: Arc::new(Stock::new(&config_for_emails, pool_for_emails.clone())),
            relay: Arc::new(Relay::new(&config_for_emails, pool_for_emails.clone())),
            traffic: Arc::new(Traffic::new(
                &config_for_emails.traffic,
                pool_for_emails.clone(),
            )),
            emails: Arc::new(Emails::new(&config_for_emails, pool_for_emails)),
            metrics: Arc::new(crate::metrics::Metrics::default()),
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
            mfa_encryptor: Arc::clone(&self.mfa_encryptor),
            emails: Arc::clone(&self.emails),
            stock: Arc::clone(&self.stock),
            relay: Arc::clone(&self.relay),
            traffic: Arc::clone(&self.traffic),
            metrics: Arc::clone(&self.metrics),
        }))
    }

    /// The background work of a start: the MFA keys derived, the email retry job running.
    pub async fn start_background_work(&self) {
        let encryptor = Arc::clone(&self.mfa_encryptor);
        let _ = tokio::task::spawn_blocking(move || encryptor.warm_up()).await;
        self.emails.start_retry_job(&self.config);
        // The seeded INITIAL_STOCK commands go out right after the seeding commit, as
        // `initialStockAfterCommit` asks; then the scheduled retry.
        self.stock.dispatch_soon();
        self.stock.start();
        crate::orders::lifecycle::start_expiry_job(self);
        crate::events::start_retention_job(self);
        crate::relay::start(self);
        crate::webhooks::delivery::start_retry_job(self);
        self.traffic.start();
    }
}
