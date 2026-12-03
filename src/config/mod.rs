//! The backend's configuration: every setting, bound from environment variables over the
//! defaults of the active profiles (`profiles.rs`). The variable names (`SPRING_*` included)
//! are the ones existing deployments pass, so they stay.
//!
//! The rest of the crate only reads fields from [`Config`]; the start-up checks that need nothing
//! but configuration run in [`Config::check_startup`].

pub mod profiles;
pub mod properties;

use std::collections::HashMap;
use std::time::Duration;

pub use properties::{ConfigError, Properties, parse_bool, parse_duration, parse_size};

use properties::{Result, Unit};

/// A secret setting (passwords, keys, tokens): used like a `String`, printed as `***` by
/// `Debug` so that a logged or panicking configuration never shows it.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.0.is_empty() { "\"\"" } else { "***" })
    }
}

impl std::ops::Deref for Secret {
    type Target = String;

    fn deref(&self) -> &String {
        &self.0
    }
}

impl From<String> for Secret {
    fn from(value: String) -> Self {
        Secret(value)
    }
}

impl From<&str> for Secret {
    fn from(value: &str) -> Self {
        Secret(value.to_owned())
    }
}

impl PartialEq<str> for Secret {
    fn eq(&self, other: &str) -> bool {
        self.0 == other
    }
}

impl PartialEq<&str> for Secret {
    fn eq(&self, other: &&str) -> bool {
        self.0 == *other
    }
}

/// The database connection (`SPRING_DATASOURCE_*`) with the JDBC URL taken apart.
#[derive(Debug, Clone)]
pub struct DatasourceConfig {
    pub url: String,
    pub host: String,
    pub port: u16,
    pub database: String,
    /// `currentSchema` from the URL, if any (migrations and queries then default to it).
    pub current_schema: Option<String>,
    pub username: String,
    pub password: Secret,
    /// Hikari `connection-timeout`: the longest a request waits for a pooled connection.
    pub connection_timeout: Duration,
    /// `loginTimeout` of the driver: the longest opening one connection may take.
    pub login_timeout: Duration,
    /// Hikari `maximum-pool-size` (default 10).
    pub maximum_pool_size: u32,
}

#[derive(Debug, Clone)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "one switch per Flyway setting"
)]
pub struct FlywayConfig {
    pub enabled: bool,
    pub baseline_on_migrate: bool,
    pub baseline_version: String,
    pub baseline_description: String,
    pub validate_on_migrate: bool,
    pub validate_migration_naming: bool,
    pub out_of_order: bool,
}

#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub port: u16,
    pub max_http_request_header_size: u64,
    /// `none` or `framework` (honour `X-Forwarded-*`).
    pub forward_headers_strategy: String,
    pub error_include_message: String,
    pub error_include_binding_errors: String,
    pub error_include_stacktrace: String,
}

#[derive(Debug, Clone)]
pub struct GrpcConfig {
    pub enabled: bool,
    pub address: String,
    pub port: u16,
    pub max_inbound_message_size: u64,
    pub reflection_enabled: bool,
}

#[derive(Debug, Clone)]
pub struct GraphqlConfig {
    pub path: String,
    pub graphiql_enabled: bool,
    pub graphiql_path: String,
}

#[derive(Debug, Clone)]
pub struct LoggingConfig {
    pub file_name: String,
    pub console_pattern: String,
    pub file_pattern: String,
    /// `logging.structured.format.console` (`ecs` in production).
    pub structured_console: Option<String>,
    pub root_level: String,
    pub app_level: String,
    /// `logging.level.org.zalando.logbook`: at `TRACE` Logbook logs, and so buffers, every
    /// request body before the handler runs (the traffic log then has bodies no handler read).
    pub logbook_level: String,
}

impl LoggingConfig {
    /// Logbook's `DefaultHttpLogWriter` is active only when its logger traces.
    #[must_use]
    pub fn logbook_buffers_bodies(&self) -> bool {
        matches!(
            self.logbook_level.to_ascii_uppercase().as_str(),
            "TRACE" | "ALL"
        )
    }
}

#[derive(Debug, Clone)]
pub struct JwtConfig {
    pub signing_key: Secret,
    pub expire_length: Duration,
    pub require_secure_key: bool,
    pub refresh_expire_length: Duration,
    pub refresh_legacy_uuid_format: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateLimitPolicy {
    pub capacity: i64,
    pub window: Duration,
}

impl RateLimitPolicy {
    /// `Policy.isActive`: a positive capacity and a positive window.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.capacity > 0 && !self.window.is_zero()
    }
}

/// The rate-limit policy names, in `RateLimitProperties.Policies` order.
pub const RATE_LIMIT_POLICIES: [&str; 18] = [
    "signup-ip",
    "signin-ip",
    "signin-username",
    "signin-ip-username",
    "mfa-ip",
    "mfa-challenge",
    "mfa-user",
    "password-forgot-ip",
    "password-forgot-identifier",
    "password-reset-ip",
    "refresh-ip",
    "email-user",
    "qr-user",
    "gift-card-user",
    "ollama-user",
    "ollama-ip",
    "webhook-test-user",
    "webhook-redeliver-user",
];

#[derive(Debug, Clone)]
pub struct RateLimitConfig {
    pub enabled: bool,
    pub trust_forwarded_headers: bool,
    pub cache_maximum_size: u64,
    pub cache_expire_after_access: Duration,
    pub policies: HashMap<&'static str, RateLimitPolicy>,
}

impl RateLimitConfig {
    /// The policy of `name` (one of [`RATE_LIMIT_POLICIES`]).
    #[must_use]
    pub fn policy(&self, name: &str) -> RateLimitPolicy {
        self.policies[name]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmailTransport {
    Jms,
    LocalOutbox,
}

#[derive(Debug, Clone)]
pub struct EmailConfig {
    pub transport: EmailTransport,
    pub retry_enabled: bool,
    pub retry_interval: Duration,
    pub retry_initial_delay: Duration,
}

#[derive(Debug, Clone)]
pub struct MfaConfig {
    pub issuer: String,
    pub encryption_password: Secret,
    pub encryption_salt: Secret,
    pub require_secure_encryption: bool,
    pub challenge_ttl: Duration,
    pub setup_ttl: Duration,
    pub period: Duration,
    pub adjacent_time_steps: i32,
    pub secret_bits: i32,
    pub recovery_code_count: i32,
    pub challenge_token_bytes: i32,
    pub max_challenge_attempts: i32,
}

#[derive(Debug, Clone)]
pub struct BootstrapAdminConfig {
    pub enabled: bool,
    pub username: String,
    pub password: Secret,
    pub email: String,
    pub first_name: String,
    pub last_name: String,
}

#[derive(Debug, Clone)]
pub struct BootstrapProductsConfig {
    pub enabled: bool,
    /// A resource location (`classpath:...` for the built-in catalog, or `file:...`).
    pub catalog: String,
}

#[derive(Debug, Clone)]
pub struct TrafficConfig {
    pub event_queue_capacity: i32,
    pub persistence_queue_capacity: i32,
    pub persistence_batch_size: i32,
    pub persistence_flush_interval: Duration,
    pub max_body_length: i32,
    pub max_page_size: i32,
    pub retention: Duration,
    pub cleanup_interval: Duration,
    pub obfuscate_emails: bool,
    pub legacy_public_access: bool,
    pub excluded_paths: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct OllamaConfig {
    pub base_url: String,
    pub max_tool_call_iterations: i32,
}

#[derive(Debug, Clone)]
pub struct ReservationConfig {
    pub enabled: bool,
    pub ttl: Duration,
    pub expiry_job_enabled: bool,
    pub expiry_job_interval: Duration,
    pub expiry_job_initial_delay: Duration,
}

#[derive(Debug, Clone)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "one switch per webhook setting"
)]
pub struct WebhookConfig {
    pub enabled: bool,
    pub allow_http: bool,
    pub allowed_ports: Vec<u16>,
    pub timeout: Duration,
    pub max_attempts: i32,
    pub initial_backoff: Duration,
    pub auto_disable_after: i32,
    pub max_subscriptions_per_user: i32,
    pub max_inboxes_per_user: i32,
    pub inbox_request_limit: i32,
    pub async_dispatch: bool,
    pub retry_enabled: bool,
    pub retry_interval: Duration,
    pub retry_initial_delay: Duration,
    pub retry_batch_size: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotificationDelivery {
    Email,
    Feed,
}

#[derive(Debug, Clone)]
pub struct WarehouseConfig {
    pub service_token: Secret,
    pub url: String,
    pub connect_timeout: Duration,
    pub read_timeout: Duration,
    pub backend_service_token: Secret,
    pub stock_commands_enabled: bool,
    pub stock_commands_retry_interval: Duration,
    pub stock_commands_initial_delay: Duration,
    pub abandoned_reservations_async: bool,
}

/// `X-Service-Token` secrets of the `/internal/v1` callers; blank disables that caller.
#[derive(Debug, Clone)]
pub struct ServiceTokens {
    pub warehouse: Secret,
    pub payment: Secret,
    pub notification: Secret,
    /// llm-service (`LLM_SERVICE_TOKEN`): `/internal/v1/llm/**` and the traffic records.
    pub llm: Secret,
    /// delivery-service (`DELIVERY_SERVICE_TOKEN`): the JWK set, the event feed and order details.
    pub delivery: Secret,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventTransport {
    Feed,
    Broker,
}

#[derive(Debug, Clone)]
pub struct EventsConfig {
    pub retention: Duration,
    pub retention_job_enabled: bool,
    pub retention_job_interval: Duration,
    pub retention_job_initial_delay: Duration,
    pub transport: EventTransport,
    pub broker_address: String,
    pub relay_interval: Duration,
    pub relay_initial_delay: Duration,
    pub max_age: Duration,
    pub duplicate_detection: bool,
}

#[derive(Debug, Clone)]
pub struct ArtemisConfig {
    pub broker_url: String,
    pub user: String,
    pub password: Secret,
    /// `activemq.destination`, the email queue (required: the start fails without it).
    pub email_destination: String,
}

#[derive(Debug, Clone)]
pub struct PasswordResetConfig {
    pub frontend_base_url: String,
    pub token_ttl: Duration,
    pub token_byte_length: i32,
    pub expose_token_in_response: bool,
    pub local_outbox_enabled: bool,
    pub require_outbox_access_key: bool,
    pub outbox_access_key: Secret,
}

#[derive(Debug, Clone)]
pub struct ManagementConfig {
    pub exposure: Vec<String>,
    pub tracing_sampling_probability: f64,
    pub otlp_endpoint: String,
    pub health_jms_enabled: bool,
}

impl ManagementConfig {
    /// Whether an actuator endpoint is published over HTTP (`exposure.include`).
    #[must_use]
    pub fn exposes(&self, endpoint: &str) -> bool {
        self.exposure
            .iter()
            .any(|item| item == "*" || item == endpoint)
    }
}

#[derive(Debug, Clone)]
pub struct TracingConfig {
    pub enabled: bool,
    pub endpoint: String,
    pub probability: f64,
}

/// The whole configuration of one start.
#[derive(Debug, Clone)]
pub struct Config {
    pub profiles: Vec<String>,
    pub server: ServerConfig,
    pub datasource: DatasourceConfig,
    pub flyway: FlywayConfig,
    pub grpc: GrpcConfig,
    pub graphql: GraphqlConfig,
    pub multipart_max_file_size: u64,
    pub multipart_max_request_size: u64,
    pub logging: LoggingConfig,
    pub jwt: JwtConfig,
    pub rate_limit: RateLimitConfig,
    pub tracing: TracingConfig,
    pub email: EmailConfig,
    pub mfa: MfaConfig,
    pub seed_demo_data: bool,
    pub bootstrap_admin: BootstrapAdminConfig,
    pub bootstrap_products: BootstrapProductsConfig,
    pub cors_allowed_origin_patterns: Vec<String>,
    pub traffic: TrafficConfig,
    pub ollama: OllamaConfig,
    pub reservation: ReservationConfig,
    pub webhooks: WebhookConfig,
    pub notification_delivery: NotificationDelivery,
    pub warehouse: WarehouseConfig,
    pub service_tokens: ServiceTokens,
    pub payment_webhook_secret: Secret,
    pub events: EventsConfig,
    pub artemis: ArtemisConfig,
    pub swagger_oauth2_redirect_url: String,
    pub password_reset: PasswordResetConfig,
    pub management: ManagementConfig,
    /// `APP_BUG_MODE`: the planted training defects of [`crate::bugs`].
    pub bug_mode: bool,
    /// `APP_DEPLOYMENT=production` (trimmed, any case).
    pub production_deployment: bool,
}

/// `PasswordResetTokenExposureGuard.SHARED_PROFILES`.
const SHARED_PROFILES: [&str; 2] = ["aitesters", "server"];
const BUG_MODE_REFUSED: &str =
    "APP_BUG_MODE must be off in production: it plants defects for training";
const DEVELOPMENT_MFA_PASSWORD: &str = "local-development-mfa-key-change-me";
const DEVELOPMENT_MFA_SALT: &str = "8f9c82cf1d4a63b107a82fc60e0c27ab";

const DEFAULT_EXCLUDED_TRAFFIC_PATHS: [&str; 7] = [
    "/api/v1/traffic/logs",
    "/api/v1/traffic/logs/",
    "/api/v1/users/2fa",
    "/api/v1/users/signin/2fa",
    "/v3/api-docs",
    "/v3/api-docs.yaml",
    "/v3/api-docs/",
];

fn port(props: &Properties, name: &str, default: u16) -> Result<u16> {
    props.int(name, default)
}

fn ranged(props: &Properties, name: &str, default: i32, min: i32, max: i32) -> Result<i32> {
    let value = props.int(name, default)?;
    if value < min || value > max {
        return Err(ConfigError(format!(
            "{name}={value}: must be between {min} and {max}"
        )));
    }
    Ok(value)
}

/// The environment variable part of a rate-limit policy name (`signup-ip` → `SIGNUP_IP`).
fn policy_env(name: &str) -> String {
    name.replace('-', "_").to_ascii_uppercase()
}

impl Config {
    /// Reads the configuration from the process environment.
    pub fn from_env() -> std::result::Result<Self, ConfigError> {
        Self::from_vars(std::env::vars().collect())
    }

    /// Reads the configuration from a snapshot of environment variables. Unknown variables are
    /// ignored.
    pub fn from_vars(vars: HashMap<String, String>) -> std::result::Result<Self, ConfigError> {
        let props = Properties::new(vars);
        Self::from_properties(&props)
    }

    fn from_properties(p: &Properties) -> Result<Self> {
        let url = p.optional("SPRING_DATASOURCE_URL")?.ok_or_else(|| {
            ConfigError(
                "Failed to configure a DataSource: 'url' attribute is not specified and no embedded datasource could be configured."
                    .into(),
            )
        })?;
        let jdbc = parse_jdbc_url(&url)?;
        let datasource = DatasourceConfig {
            host: jdbc.host,
            port: jdbc.port,
            database: jdbc.database,
            current_schema: jdbc.current_schema,
            url,
            username: p.string("SPRING_DATASOURCE_USERNAME", "")?,
            password: p.string("SPRING_DATASOURCE_PASSWORD", "")?.into(),
            connection_timeout: p
                .duration("SPRING_DATASOURCE_HIKARI_CONNECTION_TIMEOUT", "30000")?,
            login_timeout: p.duration_in(
                "SPRING_DATASOURCE_HIKARI_DATA_SOURCE_PROPERTIES_LOGINTIMEOUT",
                "0",
                Unit::Seconds,
            )?,
            maximum_pool_size: p.int("SPRING_DATASOURCE_HIKARI_MAXIMUM_POOL_SIZE", 10)?,
        };
        let email_destination = p.optional("ACTIVEMQ_DESTINATION")?.ok_or_else(|| {
            ConfigError(
                "Could not resolve placeholder 'activemq.destination' in value \"${activemq.destination}\"".into(),
            )
        })?;

        let mut policies = HashMap::new();
        for name in RATE_LIMIT_POLICIES {
            let (capacity, window) = default_policy(name);
            policies.insert(
                name,
                RateLimitPolicy {
                    capacity: p.int(
                        &format!("SECURITY_RATE_LIMIT_{}_CAPACITY", policy_env(name)),
                        capacity,
                    )?,
                    window: p.duration(
                        &format!("SECURITY_RATE_LIMIT_{}_WINDOW", policy_env(name)),
                        window,
                    )?,
                },
            );
        }

        let transport_text = p.string("APP_EMAIL_TRANSPORT", "jms")?;
        let email_transport = match transport_text.trim().to_lowercase().as_str() {
            "jms" => EmailTransport::Jms,
            "local-outbox" => EmailTransport::LocalOutbox,
            other => {
                return Err(ConfigError(format!(
                    "app.email.transport must be 'jms' or 'local-outbox' but was '{other}'"
                )));
            }
        };
        let delivery_text = p.string("NOTIFICATIONS_DELIVERY", "email")?;
        let notification_delivery = match delivery_text.trim().to_ascii_lowercase().as_str() {
            "email" => NotificationDelivery::Email,
            "feed" => NotificationDelivery::Feed,
            _ => {
                return Err(ConfigError(format!(
                    "Failed to bind properties under 'notifications.delivery' to com.awesome.testing.service.notification.NotificationProperties$Delivery: invalid value '{delivery_text}'"
                )));
            }
        };
        let events_text = p.string("EVENTS_TRANSPORT", "feed")?;
        let events_transport = match events_text.trim().to_ascii_lowercase().as_str() {
            "feed" => EventTransport::Feed,
            "broker" => EventTransport::Broker,
            _ => {
                return Err(ConfigError(format!(
                    "events.transport must be 'feed' or 'broker' but was '{events_text}'"
                )));
            }
        };
        let allowed_ports = p
            .list("WEBHOOKS_ALLOWED_PORTS", "")?
            .iter()
            .map(|item| {
                item.parse::<u16>().map_err(|_| {
                    ConfigError(format!(
                        "Failed to bind properties under 'webhooks.allowed-ports' to java.util.List<java.lang.Integer>: invalid value '{item}'"
                    ))
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let excluded_default = DEFAULT_EXCLUDED_TRAFFIC_PATHS.join(",");
        let tracing_enabled = p.boolean("TRACING_ENABLED", false)?;
        let otlp_endpoint = p.string("TRACING_OTLP_ENDPOINT", "http://jaeger:4318/v1/traces")?;
        let probability = p.float("TRACING_SAMPLING_PROBABILITY", 0.1)?;

        Ok(Config {
            profiles: p.profiles().to_vec(),
            server: ServerConfig {
                port: port(p, "SERVER_PORT", 8080)?,
                max_http_request_header_size: p
                    .size("SERVER_MAX_HTTP_REQUEST_HEADER_SIZE", "8KB")?,
                forward_headers_strategy: p
                    .string("SERVER_FORWARD_HEADERS_STRATEGY", "none")?
                    .trim()
                    .to_ascii_lowercase(),
                error_include_message: p.string("SERVER_ERROR_INCLUDE_MESSAGE", "never")?,
                error_include_binding_errors: p
                    .string("SERVER_ERROR_INCLUDE_BINDING_ERRORS", "never")?,
                error_include_stacktrace: p.string("SERVER_ERROR_INCLUDE_STACKTRACE", "never")?,
            },
            datasource,
            flyway: FlywayConfig {
                enabled: p.boolean("SPRING_FLYWAY_ENABLED", true)?,
                baseline_on_migrate: p.boolean("SPRING_FLYWAY_BASELINE_ON_MIGRATE", false)?,
                baseline_version: p.string("SPRING_FLYWAY_BASELINE_VERSION", "1")?,
                baseline_description: p.string(
                    "SPRING_FLYWAY_BASELINE_DESCRIPTION",
                    "<< Flyway Baseline >>",
                )?,
                validate_on_migrate: p.boolean("SPRING_FLYWAY_VALIDATE_ON_MIGRATE", true)?,
                validate_migration_naming: p
                    .boolean("SPRING_FLYWAY_VALIDATE_MIGRATION_NAMING", false)?,
                out_of_order: p.boolean("SPRING_FLYWAY_OUT_OF_ORDER", false)?,
            },
            grpc: GrpcConfig {
                enabled: p.boolean("SPRING_GRPC_SERVER_ENABLED", true)?,
                address: p.string("GRPC_HOST", "127.0.0.1")?,
                port: port(p, "GRPC_PORT", 9091)?,
                max_inbound_message_size: p
                    .size("SPRING_GRPC_SERVER_INBOUND_MESSAGE_MAX_SIZE", "4MB")?,
                reflection_enabled: p.boolean("SPRING_GRPC_SERVER_REFLECTION_ENABLED", false)?,
            },
            graphql: GraphqlConfig {
                path: p.string("SPRING_GRAPHQL_HTTP_PATH", "/graphql")?,
                graphiql_enabled: p.boolean("SPRING_GRAPHQL_GRAPHIQL_ENABLED", false)?,
                graphiql_path: p.string("SPRING_GRAPHQL_GRAPHIQL_PATH", "/graphiql")?,
            },
            multipart_max_file_size: p.size("SPRING_SERVLET_MULTIPART_MAX_FILE_SIZE", "1MB")?,
            multipart_max_request_size: p
                .size("SPRING_SERVLET_MULTIPART_MAX_REQUEST_SIZE", "10MB")?,
            logging: LoggingConfig {
                file_name: p.string("LOGGING_FILE_NAME", "logs/application.log")?,
                console_pattern: p.string("LOGGING_PATTERN_CONSOLE", "")?,
                file_pattern: p.string("LOGGING_PATTERN_FILE", "")?,
                structured_console: p
                    .optional("LOGGING_STRUCTURED_FORMAT_CONSOLE")?
                    .map(|format| format.trim().to_ascii_lowercase())
                    .filter(|format| !format.is_empty()),
                root_level: p.string("LOGGING_LEVEL_ROOT", "INFO")?,
                app_level: p.string("LOGGING_LEVEL_COM_AWESOME_TESTING", "DEBUG")?,
                logbook_level: p.string("LOGGING_LEVEL_ORG_ZALANDO_LOGBOOK", "INFO")?,
            },
            jwt: JwtConfig {
                signing_key: p.string("JWT_SIGNING_KEY", "")?.into(),
                expire_length: Duration::from_millis(
                    p.int("SECURITY_JWT_TOKEN_EXPIRE_LENGTH", 3_600_000u64)?,
                ),
                require_secure_key: p.boolean("JWT_REQUIRE_SECURE_KEY", false)?,
                refresh_expire_length: Duration::from_millis(
                    p.int("SECURITY_JWT_REFRESH_TOKEN_EXPIRE_LENGTH", 604_800_000u64)?,
                ),
                refresh_legacy_uuid_format: p
                    .boolean("JWT_REFRESH_TOKEN_LEGACY_UUID_FORMAT", false)?,
            },
            rate_limit: RateLimitConfig {
                enabled: p.boolean("SECURITY_RATE_LIMIT_ENABLED", false)?,
                trust_forwarded_headers: p
                    .boolean("SECURITY_RATE_LIMIT_TRUST_FORWARDED_HEADERS", false)?,
                cache_maximum_size: p.int("SECURITY_RATE_LIMIT_CACHE_MAXIMUM_SIZE", 10_000u64)?,
                cache_expire_after_access: p
                    .duration("SECURITY_RATE_LIMIT_CACHE_EXPIRE_AFTER_ACCESS", "1h")?,
                policies,
            },
            tracing: TracingConfig {
                enabled: tracing_enabled,
                endpoint: otlp_endpoint.clone(),
                probability,
            },
            email: EmailConfig {
                transport: email_transport,
                retry_enabled: p.boolean("APP_EMAIL_RETRY_ENABLED", true)?,
                retry_interval: p.duration("APP_EMAIL_RETRY_INTERVAL", "PT1M")?,
                retry_initial_delay: p.duration("APP_EMAIL_RETRY_INITIAL_DELAY", "PT1M")?,
            },
            mfa: MfaConfig {
                issuer: p.string("APP_MFA_ISSUER", "Awesome Testing")?,
                encryption_password: p.string("APP_MFA_ENCRYPTION_PASSWORD", "")?.into(),
                encryption_salt: p.string("APP_MFA_ENCRYPTION_SALT", "")?.into(),
                require_secure_encryption: p.boolean("APP_MFA_REQUIRE_SECURE_ENCRYPTION", false)?,
                challenge_ttl: p.duration("APP_MFA_CHALLENGE_TTL", "5m")?,
                setup_ttl: p.duration("APP_MFA_SETUP_TTL", "15m")?,
                period: p.duration("APP_MFA_PERIOD", "30s")?,
                adjacent_time_steps: p.int("APP_MFA_ADJACENT_TIME_STEPS", 1)?,
                secret_bits: p.int("APP_MFA_SECRET_BITS", 160)?,
                recovery_code_count: p.int("APP_MFA_RECOVERY_CODE_COUNT", 8)?,
                challenge_token_bytes: p.int("APP_MFA_CHALLENGE_TOKEN_BYTES", 32)?,
                max_challenge_attempts: p.int("APP_MFA_MAX_CHALLENGE_ATTEMPTS", 5)?,
            },
            seed_demo_data: p.boolean("APP_SEED_DEMO_DATA_ENABLED", false)?,
            bootstrap_admin: BootstrapAdminConfig {
                enabled: p.boolean("APP_BOOTSTRAP_ADMIN_ENABLED", false)?,
                username: p.string("APP_BOOTSTRAP_ADMIN_USERNAME", "")?,
                password: p.string("APP_BOOTSTRAP_ADMIN_PASSWORD", "")?.into(),
                email: p.string("APP_BOOTSTRAP_ADMIN_EMAIL", "")?,
                first_name: p.string("APP_BOOTSTRAP_ADMIN_FIRST_NAME", "Admin")?,
                last_name: p.string("APP_BOOTSTRAP_ADMIN_LAST_NAME", "User")?,
            },
            bootstrap_products: BootstrapProductsConfig {
                enabled: p.boolean("APP_BOOTSTRAP_PRODUCTS_ENABLED", false)?,
                catalog: p.string(
                    "APP_BOOTSTRAP_PRODUCTS_CATALOG",
                    "classpath:bootstrap/products.json",
                )?,
            },
            cors_allowed_origin_patterns: p.list(
                "APP_CORS_ALLOWED_ORIGIN_PATTERNS",
                "http://localhost:8081,http://127.0.0.1:8081,http://host.docker.internal:8081",
            )?,
            traffic: TrafficConfig {
                event_queue_capacity: ranged(
                    p,
                    "APP_TRAFFIC_EVENT_QUEUE_CAPACITY",
                    1000,
                    1,
                    100_000,
                )?,
                persistence_queue_capacity: ranged(
                    p,
                    "APP_TRAFFIC_PERSISTENCE_QUEUE_CAPACITY",
                    1000,
                    1,
                    10_000,
                )?,
                persistence_batch_size: ranged(
                    p,
                    "APP_TRAFFIC_PERSISTENCE_BATCH_SIZE",
                    100,
                    1,
                    1000,
                )?,
                persistence_flush_interval: p
                    .duration("APP_TRAFFIC_PERSISTENCE_FLUSH_INTERVAL", "100")?,
                max_body_length: p.int("APP_TRAFFIC_MAX_BODY_LENGTH", 4000)?,
                max_page_size: p.int("APP_TRAFFIC_MAX_PAGE_SIZE", 100)?,
                retention: p.duration("APP_TRAFFIC_RETENTION", "P1D")?,
                cleanup_interval: p.duration("APP_TRAFFIC_CLEANUP_INTERVAL", "PT24H")?,
                obfuscate_emails: p.boolean("APP_TRAFFIC_OBFUSCATE_EMAILS", false)?,
                legacy_public_access: p.boolean("APP_TRAFFIC_LEGACY_PUBLIC_ACCESS", false)?,
                excluded_paths: p.list("APP_TRAFFIC_EXCLUDED_PATHS", &excluded_default)?,
            },
            ollama: OllamaConfig {
                base_url: p.string("OLLAMA_BASE_URL", "")?,
                max_tool_call_iterations: p.int("OLLAMA_MAX_TOOL_CALL_ITERATIONS", 8)?,
            },
            reservation: ReservationConfig {
                enabled: p.boolean("ORDERS_RESERVATION_ENABLED", true)?,
                ttl: p.duration("ORDERS_RESERVATION_TTL", "PT30M")?,
                expiry_job_enabled: p.boolean("ORDERS_RESERVATION_EXPIRY_JOB_ENABLED", true)?,
                expiry_job_interval: p
                    .duration("ORDERS_RESERVATION_EXPIRY_JOB_INTERVAL", "PT15S")?,
                expiry_job_initial_delay: p
                    .duration("ORDERS_RESERVATION_EXPIRY_JOB_INITIAL_DELAY", "PT15S")?,
            },
            webhooks: WebhookConfig {
                enabled: p.boolean("WEBHOOKS_ENABLED", true)?,
                allow_http: p.boolean("WEBHOOKS_ALLOW_HTTP", true)?,
                allowed_ports,
                timeout: p.duration("WEBHOOKS_TIMEOUT", "PT5S")?,
                max_attempts: p.int("WEBHOOKS_MAX_ATTEMPTS", 8)?,
                initial_backoff: p.duration("WEBHOOKS_INITIAL_BACKOFF", "PT1M")?,
                auto_disable_after: p.int("WEBHOOKS_AUTO_DISABLE_AFTER", 20)?,
                max_subscriptions_per_user: p.int("WEBHOOKS_MAX_SUBSCRIPTIONS_PER_USER", 5)?,
                max_inboxes_per_user: p.int("WEBHOOKS_MAX_INBOXES_PER_USER", 3)?,
                inbox_request_limit: p.int("WEBHOOKS_INBOX_REQUEST_LIMIT", 50)?,
                async_dispatch: p.boolean("WEBHOOKS_ASYNC_DISPATCH", true)?,
                retry_enabled: p.boolean("WEBHOOKS_RETRY_ENABLED", true)?,
                retry_interval: p.duration("WEBHOOKS_RETRY_INTERVAL", "PT30S")?,
                retry_initial_delay: p.duration("WEBHOOKS_RETRY_INITIAL_DELAY", "PT30S")?,
                retry_batch_size: p.int("WEBHOOKS_RETRY_BATCH_SIZE", 20)?,
            },
            notification_delivery,
            warehouse: WarehouseConfig {
                service_token: p.string("WAREHOUSE_SERVICE_TOKEN", "")?.into(),
                url: p.string("WAREHOUSE_URL", "http://warehouse-service:4003")?,
                connect_timeout: p.duration("WAREHOUSE_CONNECT_TIMEOUT", "PT2S")?,
                read_timeout: p.duration("WAREHOUSE_READ_TIMEOUT", "PT5S")?,
                backend_service_token: p.string("BACKEND_SERVICE_TOKEN", "")?.into(),
                stock_commands_enabled: p.boolean("WAREHOUSE_STOCK_COMMANDS_ENABLED", true)?,
                stock_commands_retry_interval: p
                    .duration("WAREHOUSE_STOCK_COMMANDS_RETRY_INTERVAL", "PT5S")?,
                stock_commands_initial_delay: p
                    .duration("WAREHOUSE_STOCK_COMMANDS_INITIAL_DELAY", "PT5S")?,
                abandoned_reservations_async: p
                    .boolean("WAREHOUSE_ABANDONED_RESERVATIONS_ASYNC", true)?,
            },
            service_tokens: ServiceTokens {
                // `${internal.service-tokens.warehouse:${warehouse.service-token:}}`
                warehouse: match p.optional("INTERNAL_SERVICE_TOKENS_WAREHOUSE")? {
                    Some(token) => token.into(),
                    None => p.string("WAREHOUSE_SERVICE_TOKEN", "")?.into(),
                },
                payment: p.string("PAYMENT_SERVICE_TOKEN", "")?.into(),
                notification: p.string("NOTIFICATION_SERVICE_TOKEN", "")?.into(),
                llm: p.string("LLM_SERVICE_TOKEN", "")?.into(),
                delivery: p.string("DELIVERY_SERVICE_TOKEN", "")?.into(),
            },
            payment_webhook_secret: p.string("PAYMENT_WEBHOOK_SECRET", "")?.into(),
            events: EventsConfig {
                retention: p.duration("EVENTS_RETENTION", "P30D")?,
                retention_job_enabled: p.boolean("EVENTS_RETENTION_JOB_ENABLED", true)?,
                retention_job_interval: p.duration("EVENTS_RETENTION_JOB_INTERVAL", "PT1H")?,
                retention_job_initial_delay: p
                    .duration("EVENTS_RETENTION_JOB_INITIAL_DELAY", "PT5M")?,
                transport: events_transport,
                broker_address: p.string("EVENTS_BROKER_ADDRESS", "awesome.commerce.events")?,
                relay_interval: p.duration("EVENTS_RELAY_INTERVAL", "PT1S")?,
                relay_initial_delay: p.duration("EVENTS_BROKER_RELAY_INITIAL_DELAY", "PT5S")?,
                max_age: p.duration("EVENTS_RELAY_MAX_AGE", "PT24H")?,
                duplicate_detection: p.boolean("EVENTS_BROKER_DUPLICATE_DETECTION", true)?,
            },
            artemis: ArtemisConfig {
                broker_url: p.string("SPRING_ARTEMIS_BROKER_URL", "tcp://localhost:61616")?,
                user: p.string("SPRING_ARTEMIS_USER", "admin")?,
                password: p.string("SPRING_ARTEMIS_PASSWORD", "admin")?.into(),
                email_destination,
            },
            swagger_oauth2_redirect_url: p.string(
                "SWAGGER_UI_OAUTH2_REDIRECT_URL",
                "http://localhost:8081/swagger-ui/oauth2-redirect.html",
            )?,
            password_reset: PasswordResetConfig {
                frontend_base_url: p.string(
                    "PASSWORD_RESET_FRONTEND_BASE_URL",
                    "http://localhost:8081/reset",
                )?,
                token_ttl: p.duration("PASSWORD_RESET_TOKEN_TTL", "30m")?,
                token_byte_length: p.int("PASSWORD_RESET_TOKEN_BYTE_LENGTH", 32)?,
                expose_token_in_response: p
                    .boolean("PASSWORD_RESET_EXPOSE_TOKEN_IN_RESPONSE", false)?,
                local_outbox_enabled: p.boolean("PASSWORD_RESET_LOCAL_OUTBOX_ENABLED", true)?,
                require_outbox_access_key: p
                    .boolean("PASSWORD_RESET_REQUIRE_OUTBOX_ACCESS_KEY", false)?,
                outbox_access_key: p.string("LOCAL_EMAIL_OUTBOX_ACCESS_KEY", "")?.into(),
            },
            management: ManagementConfig {
                exposure: p.list("MANAGEMENT_ENDPOINTS_WEB_EXPOSURE_INCLUDE", "health")?,
                tracing_sampling_probability: probability,
                otlp_endpoint,
                health_jms_enabled: p.boolean("MANAGEMENT_HEALTH_JMS_ENABLED", true)?,
            },
            bug_mode: p.boolean("APP_BUG_MODE", false)?,
            production_deployment: p
                .optional("APP_DEPLOYMENT")?
                .is_some_and(|deployment| deployment.trim().eq_ignore_ascii_case("production")),
        })
    }

    /// Whether `profile` is active.
    #[must_use]
    pub fn has_profile(&self, profile: &str) -> bool {
        self.profiles.iter().any(|active| active == profile)
    }

    /// Whether the `X-Forwarded-*` headers are honoured (`server.forward-headers-strategy`).
    #[must_use]
    pub fn trusts_forwarded_headers(&self) -> bool {
        self.server.forward_headers_strategy == "framework"
            || self.server.forward_headers_strategy == "native"
    }

    /// The start-up checks that need nothing but configuration; the first failure stops the
    /// start with its message (the texts are kept stable for operators' runbooks).
    pub fn check_startup(&self) -> std::result::Result<(), ConfigError> {
        // JwtTokenProvider.init
        if self.jwt.signing_key.trim().is_empty() && self.jwt.require_secure_key {
            return Err(ConfigError("JWT signing key must be configured".into()));
        }
        // MfaSecurityConfig.mfaTextEncryptor
        let mfa = &self.mfa;
        if mfa.encryption_password.trim().is_empty() {
            return Err(ConfigError(
                "APP_MFA_ENCRYPTION_PASSWORD must be configured".into(),
            ));
        }
        if mfa.encryption_salt.trim().is_empty() {
            return Err(ConfigError(
                "APP_MFA_ENCRYPTION_SALT must be configured".into(),
            ));
        }
        if mfa.require_secure_encryption {
            if mfa.encryption_password == DEVELOPMENT_MFA_PASSWORD
                || mfa
                    .encryption_salt
                    .eq_ignore_ascii_case(DEVELOPMENT_MFA_SALT)
            {
                return Err(ConfigError(
                    "Production MFA encryption must not use the development key".into(),
                ));
            }
            if mfa.encryption_password.encode_utf16().count() < 32 {
                return Err(ConfigError(
                    "Production MFA encryption password must contain at least 32 characters".into(),
                ));
            }
            let salt = &mfa.encryption_salt;
            if salt.len() < 32 || !salt.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(ConfigError(
                    "Production MFA encryption salt must contain at least 16 random bytes in hexadecimal"
                        .into(),
                ));
            }
        }
        // PasswordResetTokenExposureGuard.verify
        if let Err(error) = crate::mfa::crypto::parse_hex(self.mfa.encryption_salt.expose()) {
            return Err(ConfigError(format!(
                "Failed to instantiate [org.springframework.security.crypto.encrypt.TextEncryptor]: {error}"
            )));
        }
        if self.bug_mode {
            let shared = SHARED_PROFILES
                .into_iter()
                .any(|profile| self.has_profile(profile));
            if self.production_deployment || shared {
                return Err(ConfigError(BUG_MODE_REFUSED.into()));
            }
        }
        if self.password_reset.expose_token_in_response {
            let shared: Vec<&str> = SHARED_PROFILES
                .into_iter()
                .filter(|profile| self.has_profile(profile))
                .collect();
            if !shared.is_empty() {
                return Err(ConfigError(format!(
                    "password-reset.expose-token-in-response must be false with the {} profile: it returns reset tokens to any caller",
                    shared.join(", ")
                )));
            }
        }
        // LocalEmailOutboxController.validateConfiguration
        if self.password_reset.require_outbox_access_key
            && self.password_reset.outbox_access_key.trim().is_empty()
        {
            return Err(ConfigError(
                "password-reset.outbox-access-key must be configured when protected outbox access is enabled"
                    .into(),
            ));
        }
        Ok(())
    }
}

/// The capacity and window of a policy in `RateLimitProperties.Policies` when nothing sets them.
fn default_policy(name: &str) -> (i64, &'static str) {
    match name {
        "signup-ip" => (10, "1h"),
        "signin-ip" | "mfa-ip" | "ollama-user" | "ollama-ip" => (20, "5m"),
        "signin-username" | "password-forgot-ip" | "password-reset-ip" | "webhook-test-user" => {
            (10, "15m")
        }
        "signin-ip-username" | "mfa-challenge" => (5, "5m"),
        "mfa-user" | "webhook-redeliver-user" => (20, "15m"),
        "password-forgot-identifier" => (3, "30m"),
        "refresh-ip" | "qr-user" => (60, "15m"),
        "email-user" | "gift-card-user" => (30, "15m"),
        _ => (0, "0"),
    }
}

/// The parts of a `jdbc:postgresql://` URL the backend needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JdbcUrl {
    pub host: String,
    pub port: u16,
    pub database: String,
    pub current_schema: Option<String>,
}

/// `jdbc:postgresql://host[:port][,host2...]/database[?param=value&...]`; the first host is
/// used, a missing port is 5432 and a missing database is the user's default (`postgres`
/// here, as the driver would ask the server).
pub fn parse_jdbc_url(url: &str) -> Result<JdbcUrl> {
    let unsupported = || {
        ConfigError(format!(
            "Driver org.postgresql.Driver claims to not accept jdbcUrl, {url}"
        ))
    };
    let rest = url
        .trim()
        .strip_prefix("jdbc:postgresql:")
        .ok_or_else(unsupported)?;
    let rest = rest.strip_prefix("//").ok_or_else(unsupported)?;
    let (location, query) = rest.split_once('?').unwrap_or((rest, ""));
    let (authority, database) = location.split_once('/').unwrap_or((location, ""));
    let first = authority.split(',').next().unwrap_or("");
    let (host, port) = split_host_port(first, 5432).ok_or_else(unsupported)?;
    let host = if host.is_empty() {
        "localhost".to_owned()
    } else {
        host
    };
    let mut current_schema = None;
    for pair in query.split('&') {
        if let Some((key, value)) = pair.split_once('=')
            && key == "currentSchema"
            && !value.is_empty()
        {
            current_schema = Some(value.to_owned());
        }
    }
    Ok(JdbcUrl {
        host,
        port,
        database: if database.is_empty() {
            "postgres".to_owned()
        } else {
            database.to_owned()
        },
        current_schema,
    })
}

fn split_host_port(authority: &str, default_port: u16) -> Option<(String, u16)> {
    if let Some(stripped) = authority.strip_prefix('[') {
        let (host, rest) = stripped.split_once(']')?;
        let port = match rest.strip_prefix(':') {
            Some(port) => port.parse().ok()?,
            None => default_port,
        };
        return Some((host.to_owned(), port));
    }
    match authority.rsplit_once(':') {
        Some((host, port)) => Some((host.to_owned(), port.parse().ok()?)),
        None => Some((authority.to_owned(), default_port)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    fn config(pairs: &[(&str, &str)]) -> Config {
        Config::from_vars(vars(pairs)).unwrap()
    }

    #[test]
    fn jdbc_urls_are_taken_apart() {
        let url =
            parse_jdbc_url("jdbc:postgresql://pg:6543/shop?currentSchema=warehouse&ssl=false")
                .unwrap();
        assert_eq!(url.host, "pg");
        assert_eq!(url.port, 6543);
        assert_eq!(url.database, "shop");
        assert_eq!(url.current_schema.as_deref(), Some("warehouse"));
        let url = parse_jdbc_url("jdbc:postgresql://a,b:1/db").unwrap();
        assert_eq!((url.host.as_str(), url.port), ("a", 5432));
        let url = parse_jdbc_url("jdbc:postgresql://[::1]:5433/db").unwrap();
        assert_eq!((url.host.as_str(), url.port), ("::1", 5433));
        assert!(parse_jdbc_url("postgres://x/y").is_err());
    }

    #[test]
    fn the_local_profile_matches_application_local_yml() {
        let config = config(&[("SPRING_PROFILES_ACTIVE", "local")]);
        assert_eq!(config.server.port, 4001);
        assert_eq!(config.datasource.host, "localhost");
        assert_eq!(config.datasource.database, "testdb");
        assert_eq!(config.datasource.username, "postgres");
        assert_eq!(config.datasource.connection_timeout, Duration::from_secs(5));
        assert_eq!(config.datasource.login_timeout, Duration::from_secs(30));
        assert_eq!(config.datasource.maximum_pool_size, 10);
        assert!(config.flyway.baseline_on_migrate);
        assert!(config.password_reset.expose_token_in_response);
        assert_eq!(config.email.transport, EmailTransport::LocalOutbox);
        assert!(config.seed_demo_data);
        assert_eq!(config.service_tokens.warehouse, "local-warehouse-token");
        assert_eq!(config.service_tokens.payment, "local-payment-token");
        assert_eq!(
            config.warehouse.backend_service_token,
            "local-backend-token"
        );
        assert_eq!(
            config.payment_webhook_secret,
            "local-payment-webhook-secret"
        );
        assert!(config.management.exposes("prometheus"));
        assert_eq!(config.multipart_max_file_size, 2 << 20);
        assert_eq!(config.server.max_http_request_header_size, 64 << 10);
        assert!(
            config
                .logging
                .console_pattern
                .starts_with("%d{HH:mm:ss.SSS}")
        );
        assert!(config.check_startup().is_ok());
    }

    #[test]
    fn production_profiles_compose_in_order() {
        let config = config(&[
            ("SPRING_PROFILES_ACTIVE", "docker,server"),
            ("SPRING_PROFILES_INCLUDE", "graphql,grpc"),
            (
                "SPRING_DATASOURCE_URL",
                "jdbc:postgresql://postgres:5432/testdb",
            ),
            (
                "MANAGEMENT_ENDPOINTS_WEB_EXPOSURE_INCLUDE",
                "health,info,prometheus",
            ),
            ("LOGGING_STRUCTURED_FORMAT_CONSOLE", "ecs"),
            ("GRPC_HOST", "0.0.0.0"),
            ("GRPC_REFLECTION_ENABLED", "false"),
            ("APP_TRAFFIC_OBFUSCATE_AUTHORIZATION", "true"),
            ("SECURITY_RATE_LIMIT_ENABLED", "true"),
            ("SECURITY_RATE_LIMIT_SIGNIN_IP_CAPACITY", "4000"),
            ("NOTIFICATIONS_DELIVERY", "feed"),
            ("EVENTS_TRANSPORT", "broker"),
        ]);
        assert_eq!(config.profiles, ["graphql", "grpc", "docker", "server"]);
        assert!(config.traffic.legacy_public_access);
        assert!(config.traffic.obfuscate_emails);
        assert!(config.jwt.refresh_legacy_uuid_format);
        assert!(!config.password_reset.local_outbox_enabled);
        assert_eq!(config.email.transport, EmailTransport::Jms);
        assert_eq!(config.service_tokens.warehouse, "");
        assert!(!config.management.exposes("env"));
        assert!(config.management.exposes("info"));
        assert_eq!(config.logging.structured_console.as_deref(), Some("ecs"));
        assert_eq!(config.grpc.address, "0.0.0.0");
        assert_eq!(config.artemis.broker_url, "tcp://activemq:61616");
        assert!(config.rate_limit.enabled);
        assert_eq!(config.rate_limit.policy("signin-ip").capacity, 4000);
        assert_eq!(
            config.rate_limit.policy("signin-ip").window,
            Duration::from_mins(5)
        );
        assert_eq!(config.notification_delivery, NotificationDelivery::Feed);
        assert_eq!(config.events.transport, EventTransport::Broker);
    }

    #[test]
    fn aitesters_is_compact_and_needs_the_outbox_key() {
        let config = config(&[("SPRING_PROFILES_ACTIVE", "aitesters")]);
        assert_eq!(config.datasource.username, "aitesters");
        assert_eq!(config.datasource.password, "");
        assert_eq!(config.management.exposure, ["health", "info", "prometheus"]);
        assert_eq!(
            config.check_startup().unwrap_err().0,
            "password-reset.outbox-access-key must be configured when protected outbox access is enabled"
        );
        let config = Config::from_vars(vars(&[
            ("SPRING_PROFILES_ACTIVE", "aitesters"),
            ("LOCAL_EMAIL_OUTBOX_ACCESS_KEY", "k"),
        ]))
        .unwrap();
        assert!(config.check_startup().is_ok());
    }

    #[test]
    fn the_reset_token_guard_names_the_shared_profiles() {
        let config = config(&[("SPRING_PROFILES_ACTIVE", "local,server")]);
        assert_eq!(
            config.check_startup().unwrap_err().0,
            "password-reset.expose-token-in-response must be false with the server profile: it returns reset tokens to any caller"
        );
        let config = config_with_reset_false();
        assert!(config.check_startup().is_ok());
    }

    #[test]
    fn bug_mode_is_refused_in_production_and_shared_profiles() {
        let check = |pairs: &[(&str, &str)]| {
            let mut all = vec![
                (
                    "SPRING_DATASOURCE_URL",
                    "jdbc:postgresql://postgres:5432/testdb",
                ),
                ("ACTIVEMQ_DESTINATION", "email"),
                ("PASSWORD_RESET_EXPOSE_TOKEN_IN_RESPONSE", "false"),
                ("LOCAL_EMAIL_OUTBOX_ACCESS_KEY", "k"),
                ("APP_BUG_MODE", "true"),
            ];
            all.extend_from_slice(pairs);
            config(&all).check_startup().err().map(|e| e.0)
        };
        let refused = Some(
            "APP_BUG_MODE must be off in production: it plants defects for training".to_owned(),
        );
        for profiles in ["server", "aitesters", "local,server", "docker,server"] {
            assert_eq!(
                check(&[("SPRING_PROFILES_ACTIVE", profiles)]),
                refused,
                "{profiles}"
            );
        }
        for deployment in ["production", " Production "] {
            assert_eq!(
                check(&[
                    ("SPRING_PROFILES_ACTIVE", "docker"),
                    ("APP_DEPLOYMENT", deployment)
                ]),
                refused
            );
        }
        for profiles in ["local", "docker", "docker,demo"] {
            assert_eq!(check(&[("SPRING_PROFILES_ACTIVE", profiles)]), None);
        }
        assert_eq!(
            check(&[
                ("SPRING_PROFILES_ACTIVE", "docker"),
                ("APP_DEPLOYMENT", "staging")
            ]),
            None
        );
    }

    #[test]
    fn bug_mode_is_off_by_default_and_parsed_as_a_boolean() {
        let local = |extra: &[(&str, &str)]| {
            let mut all = vec![("SPRING_PROFILES_ACTIVE", "local")];
            all.extend_from_slice(extra);
            Config::from_vars(vars(&all))
        };
        let config = local(&[]).unwrap();
        assert!(!config.bug_mode);
        assert!(!config.production_deployment);
        assert!(!local(&[("APP_BUG_MODE", "")]).unwrap().bug_mode);
        for on in ["true", "ON", "yes", "1"] {
            assert!(local(&[("APP_BUG_MODE", on)]).unwrap().bug_mode, "{on}");
        }
        for off in ["false", "off", "No", "0"] {
            assert!(!local(&[("APP_BUG_MODE", off)]).unwrap().bug_mode, "{off}");
        }
        let error = local(&[("APP_BUG_MODE", "maybe")]).unwrap_err();
        assert!(error.0.contains("APP_BUG_MODE"), "{}", error.0);
        // Production without bug mode starts as before.
        let config = local(&[("APP_DEPLOYMENT", "production")]).unwrap();
        assert!(config.production_deployment);
        assert!(config.check_startup().is_ok());
    }

    fn config_with_reset_false() -> Config {
        config(&[
            ("SPRING_PROFILES_ACTIVE", "local,server"),
            ("PASSWORD_RESET_EXPOSE_TOKEN_IN_RESPONSE", "false"),
        ])
    }

    #[test]
    fn secure_key_settings_are_enforced() {
        let base = [("SPRING_PROFILES_ACTIVE", "local")];
        let with = |extra: &[(&str, &str)]| {
            let mut all = base.to_vec();
            all.extend_from_slice(extra);
            config(&all).check_startup().err().map(|e| e.0)
        };
        assert_eq!(
            with(&[("JWT_REQUIRE_SECURE_KEY", "true")]).as_deref(),
            Some("JWT signing key must be configured")
        );
        assert_eq!(
            with(&[
                ("JWT_REQUIRE_SECURE_KEY", "true"),
                ("JWT_SIGNING_KEY", "  ")
            ])
            .as_deref(),
            Some("JWT signing key must be configured")
        );
        assert_eq!(
            with(&[("APP_MFA_ENCRYPTION_PASSWORD", "")]).as_deref(),
            Some("APP_MFA_ENCRYPTION_PASSWORD must be configured")
        );
        assert_eq!(
            with(&[("APP_MFA_REQUIRE_SECURE_ENCRYPTION", "true")]).as_deref(),
            Some("Production MFA encryption must not use the development key")
        );
        assert_eq!(
            with(&[
                ("APP_MFA_REQUIRE_SECURE_ENCRYPTION", "true"),
                ("APP_MFA_ENCRYPTION_PASSWORD", "short"),
                (
                    "APP_MFA_ENCRYPTION_SALT",
                    "00112233445566778899aabbccddeeff"
                ),
            ])
            .as_deref(),
            Some("Production MFA encryption password must contain at least 32 characters")
        );
        assert_eq!(
            with(&[
                ("APP_MFA_REQUIRE_SECURE_ENCRYPTION", "true"),
                ("APP_MFA_ENCRYPTION_PASSWORD", &"p".repeat(32)),
                (
                    "APP_MFA_ENCRYPTION_SALT",
                    "not-hex-not-hex-not-hex-not-hex-"
                ),
            ])
            .as_deref(),
            Some(
                "Production MFA encryption salt must contain at least 16 random bytes in hexadecimal"
            )
        );
        assert_eq!(
            with(&[
                ("APP_MFA_REQUIRE_SECURE_ENCRYPTION", "true"),
                ("APP_MFA_ENCRYPTION_PASSWORD", &"p".repeat(32)),
                (
                    "APP_MFA_ENCRYPTION_SALT",
                    "00112233445566778899AABBCCDDEEFF"
                ),
            ]),
            None
        );
    }

    #[test]
    fn without_a_profile_there_is_no_datasource() {
        let error = Config::from_vars(vars(&[])).unwrap_err();
        assert!(error.0.starts_with("Failed to configure a DataSource"));
        let error = Config::from_vars(vars(&[("SPRING_DATASOURCE_URL", "jdbc:postgresql://x/y")]))
            .unwrap_err();
        assert!(error.0.contains("activemq.destination"));
        let config = config(&[
            ("SPRING_DATASOURCE_URL", "jdbc:postgresql://x/y"),
            ("ACTIVEMQ_DESTINATION", "email"),
        ]);
        assert_eq!(config.server.port, 8080);
    }

    #[test]
    fn invalid_values_name_the_variable() {
        let error = Config::from_vars(vars(&[
            ("SPRING_PROFILES_ACTIVE", "local"),
            ("ORDERS_RESERVATION_TTL", "soon"),
        ]))
        .unwrap_err();
        assert!(error.0.contains("ORDERS_RESERVATION_TTL"), "{}", error.0);
        let error = Config::from_vars(vars(&[
            ("SPRING_PROFILES_ACTIVE", "local"),
            ("APP_TRAFFIC_PERSISTENCE_BATCH_SIZE", "0"),
        ]))
        .unwrap_err();
        assert!(error.0.contains("must be between 1 and 1000"));
    }

    #[test]
    fn debug_output_hides_secrets() {
        let secrets = [
            ("SPRING_DATASOURCE_PASSWORD", "db-secret-value"),
            ("JWT_SIGNING_KEY", "jwt-secret-value"),
            ("WAREHOUSE_SERVICE_TOKEN", "warehouse-secret-value"),
            ("BACKEND_SERVICE_TOKEN", "backend-secret-value"),
            ("PAYMENT_SERVICE_TOKEN", "payment-secret-value"),
            ("NOTIFICATION_SERVICE_TOKEN", "notification-secret-value"),
            ("PAYMENT_WEBHOOK_SECRET", "webhook-secret-value"),
            ("APP_MFA_ENCRYPTION_PASSWORD", "mfa-secret-value"),
            (
                "APP_MFA_ENCRYPTION_SALT",
                "00112233445566778899aabbccddeeff",
            ),
            ("APP_BOOTSTRAP_ADMIN_PASSWORD", "admin-secret-value"),
            ("SPRING_ARTEMIS_PASSWORD", "broker-secret-value"),
            ("LOCAL_EMAIL_OUTBOX_ACCESS_KEY", "outbox-secret-value"),
        ];
        let mut vars: Vec<(String, String)> =
            vec![("SPRING_PROFILES_ACTIVE".into(), "aitesters".into())];
        vars.extend(
            secrets
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned())),
        );
        let config = Config::from_vars(vars.into_iter().collect()).unwrap();
        let printed = format!("{config:?}");
        for (name, value) in secrets {
            assert!(!printed.contains(value), "{name} is printed");
        }
        assert!(printed.contains("***"));
        assert_eq!(config.mfa.encryption_password.expose(), "mfa-secret-value");
    }

    #[test]
    fn jdbc_urls_default_host_port_and_database() {
        let url = parse_jdbc_url(" jdbc:postgresql://db ").unwrap();
        assert_eq!(
            url,
            JdbcUrl {
                host: "db".into(),
                port: 5432,
                database: "postgres".into(),
                current_schema: None,
            }
        );
        let url = parse_jdbc_url("jdbc:postgresql:///shop?currentSchema=&x=1").unwrap();
        assert_eq!(url.host, "localhost");
        assert_eq!(url.database, "shop");
        assert_eq!(url.current_schema, None);
        let url = parse_jdbc_url("jdbc:postgresql://[fe80::1]/db").unwrap();
        assert_eq!((url.host.as_str(), url.port), ("fe80::1", 5432));
        for bad in [
            "jdbc:postgresql:shop",
            "jdbc:mysql://h/db",
            "jdbc:postgresql://h:port/db",
            "jdbc:postgresql://h:70000/db",
            "jdbc:postgresql://[::1/db",
        ] {
            let error = parse_jdbc_url(bad).unwrap_err();
            assert_eq!(
                error.0,
                format!("Driver org.postgresql.Driver claims to not accept jdbcUrl, {bad}"),
                "{bad}"
            );
        }
    }

    #[test]
    fn rate_limit_policies_have_their_defaults_and_env_names() {
        assert_eq!(policy_env("signin-ip-username"), "SIGNIN_IP_USERNAME");
        for name in RATE_LIMIT_POLICIES {
            let (capacity, window) = default_policy(name);
            assert!(capacity > 0, "{name}");
            assert_ne!(window, "0", "{name}");
        }
        assert_eq!(default_policy("password-forgot-identifier"), (3, "30m"));
        assert_eq!(default_policy("unknown"), (0, "0"));
        let config = config(&[
            ("SPRING_PROFILES_ACTIVE", "local"),
            ("SECURITY_RATE_LIMIT_MFA_CHALLENGE_CAPACITY", "9"),
            ("SECURITY_RATE_LIMIT_MFA_CHALLENGE_WINDOW", "PT2M"),
        ]);
        let policy = config.rate_limit.policy("mfa-challenge");
        assert_eq!(policy.capacity, 9);
        assert_eq!(policy.window, Duration::from_mins(2));
        assert!(policy.is_active());
        assert!(
            !RateLimitPolicy {
                capacity: 1,
                window: Duration::ZERO
            }
            .is_active()
        );
    }

    #[test]
    fn forwarded_headers_and_exposure_follow_their_settings() {
        let config = config(&[
            ("SPRING_PROFILES_ACTIVE", "local"),
            ("SERVER_FORWARD_HEADERS_STRATEGY", "native"),
            ("MANAGEMENT_ENDPOINTS_WEB_EXPOSURE_INCLUDE", "health, info"),
        ]);
        assert!(config.trusts_forwarded_headers());
        assert!(config.management.exposes("info"));
        assert!(!config.management.exposes("prometheus"));
        assert!(config.has_profile("local"));
        assert!(!config.has_profile("Local"));
        let none = Config::from_vars(vars(&[
            ("SPRING_PROFILES_ACTIVE", "local"),
            ("SERVER_FORWARD_HEADERS_STRATEGY", "none"),
            ("MANAGEMENT_ENDPOINTS_WEB_EXPOSURE_INCLUDE", "*"),
        ]))
        .unwrap();
        assert!(!none.trusts_forwarded_headers());
        assert!(none.management.exposes("anything"));
    }

    #[test]
    fn ports_must_fit_sixteen_bits() {
        let error = Config::from_vars(vars(&[
            ("SPRING_PROFILES_ACTIVE", "local"),
            ("SERVER_PORT", "70000"),
        ]))
        .unwrap_err();
        assert!(error.0.starts_with("SERVER_PORT=70000"), "{}", error.0);
        assert_eq!(
            config(&[("SPRING_PROFILES_ACTIVE", "local"), ("GRPC_PORT", " 9999 ")])
                .grpc
                .port,
            9999
        );
    }
}
