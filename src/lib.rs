//! Rust port of `test-secure-backend` v3.25.2. See `PORTING.md` for the plan and
//! `docs/contract/` for the observable contract this crate reproduces.

pub mod actuator;
pub mod config;
pub mod correlation;
pub mod db;
pub mod error;
pub mod firewall;
pub mod flyway;
pub mod json;
pub mod logging;
pub mod routes;
pub mod security;
pub mod telemetry;

use std::ops::Deref;
use std::sync::Arc;

use sqlx::PgPool;

use crate::config::Config;
use crate::error::JsonStyle;
use crate::routes::RouteTable;

/// Everything the handlers share.
pub struct Inner {
    pub config: Config,
    pub pool: PgPool,
    pub routes: RouteTable,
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
    #[must_use]
    pub fn new(config: Config, pool: PgPool) -> Self {
        AppState(Arc::new(Inner {
            config,
            pool,
            routes: RouteTable::default(),
        }))
    }

    /// The same state with the router's mapping table.
    #[must_use]
    pub fn with_routes(&self, routes: RouteTable) -> Self {
        AppState(Arc::new(Inner {
            config: self.config.clone(),
            pool: self.pool.clone(),
            routes,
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
