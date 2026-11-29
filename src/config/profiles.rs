//! The packaged `application*.yml` files of v3.25.2, flattened to `key = value` pairs with
//! their placeholders kept verbatim. Only properties that change behaviour are listed; Spring
//! plumbing that has no Rust counterpart (Hibernate, Logbook internals, springdoc package
//! filters) is left out.

pub type Layer = &'static [(&'static str, &'static str)];

/// `application.yml`.
pub const BASE: Layer = &[
    ("spring.grpc.server.enabled", "true"),
    ("spring.grpc.server.address", "${GRPC_HOST:127.0.0.1}"),
    ("spring.grpc.server.port", "${GRPC_PORT:9091}"),
    ("spring.grpc.server.inbound.message.max-size", "64KB"),
    ("spring.grpc.server.reflection.enabled", "false"),
    ("spring.graphql.http.path", "/api/v1/graphql"),
    ("spring.graphql.graphiql.enabled", "true"),
    ("spring.graphql.graphiql.path", "/api/v1/graphiql"),
    ("spring.datasource.hikari.connection-timeout", "5000"),
    (
        "spring.datasource.hikari.data-source-properties.loginTimeout",
        "30",
    ),
    ("spring.servlet.multipart.max-file-size", "2MB"),
    ("spring.servlet.multipart.max-request-size", "2MB"),
    ("spring.flyway.enabled", "true"),
    ("server.max-http-request-header-size", "64KB"),
    ("logging.file.name", "logs/application.log"),
    (
        "logging.pattern.console",
        "%d{yyyy-MM-dd HH:mm:ss} [%thread] %-5level [%X{traceId:-},%X{requestId:-}] %logger{36} - %msg%n",
    ),
    (
        "logging.pattern.file",
        "%d{yyyy-MM-dd HH:mm:ss} [%thread] %-5level [%X{traceId:-},%X{requestId:-}] %logger{36} - %msg%n",
    ),
    ("logging.level.root", "INFO"),
    ("logging.level.com.awesome.testing", "DEBUG"),
    (
        "security.jwt.token.require-secure-key",
        "${JWT_REQUIRE_SECURE_KEY:false}",
    ),
    (
        "security.jwt.refresh-token.legacy-uuid-format",
        "${JWT_REFRESH_TOKEN_LEGACY_UUID_FORMAT:false}",
    ),
    (
        "security.rate-limit.enabled",
        "${SECURITY_RATE_LIMIT_ENABLED:false}",
    ),
    (
        "security.rate-limit.trust-forwarded-headers",
        "${SECURITY_RATE_LIMIT_TRUST_FORWARDED_HEADERS:false}",
    ),
    (
        "security.rate-limit.cache.maximum-size",
        "${SECURITY_RATE_LIMIT_CACHE_MAXIMUM_SIZE:10000}",
    ),
    (
        "security.rate-limit.cache.expire-after-access",
        "${SECURITY_RATE_LIMIT_CACHE_EXPIRE_AFTER_ACCESS:1h}",
    ),
    (
        "security.rate-limit.policies.signup-ip.capacity",
        "${SECURITY_RATE_LIMIT_SIGNUP_IP_CAPACITY:10}",
    ),
    (
        "security.rate-limit.policies.signup-ip.window",
        "${SECURITY_RATE_LIMIT_SIGNUP_IP_WINDOW:1h}",
    ),
    (
        "security.rate-limit.policies.signin-ip.capacity",
        "${SECURITY_RATE_LIMIT_SIGNIN_IP_CAPACITY:20}",
    ),
    (
        "security.rate-limit.policies.signin-ip.window",
        "${SECURITY_RATE_LIMIT_SIGNIN_IP_WINDOW:5m}",
    ),
    (
        "security.rate-limit.policies.signin-username.capacity",
        "${SECURITY_RATE_LIMIT_SIGNIN_USERNAME_CAPACITY:10}",
    ),
    (
        "security.rate-limit.policies.signin-username.window",
        "${SECURITY_RATE_LIMIT_SIGNIN_USERNAME_WINDOW:15m}",
    ),
    (
        "security.rate-limit.policies.signin-ip-username.capacity",
        "${SECURITY_RATE_LIMIT_SIGNIN_IP_USERNAME_CAPACITY:5}",
    ),
    (
        "security.rate-limit.policies.signin-ip-username.window",
        "${SECURITY_RATE_LIMIT_SIGNIN_IP_USERNAME_WINDOW:5m}",
    ),
    (
        "security.rate-limit.policies.mfa-ip.capacity",
        "${SECURITY_RATE_LIMIT_MFA_IP_CAPACITY:10}",
    ),
    (
        "security.rate-limit.policies.mfa-ip.window",
        "${SECURITY_RATE_LIMIT_MFA_IP_WINDOW:5m}",
    ),
    (
        "security.rate-limit.policies.mfa-challenge.capacity",
        "${SECURITY_RATE_LIMIT_MFA_CHALLENGE_CAPACITY:5}",
    ),
    (
        "security.rate-limit.policies.mfa-challenge.window",
        "${SECURITY_RATE_LIMIT_MFA_CHALLENGE_WINDOW:5m}",
    ),
    (
        "security.rate-limit.policies.mfa-user.capacity",
        "${SECURITY_RATE_LIMIT_MFA_USER_CAPACITY:20}",
    ),
    (
        "security.rate-limit.policies.mfa-user.window",
        "${SECURITY_RATE_LIMIT_MFA_USER_WINDOW:15m}",
    ),
    (
        "security.rate-limit.policies.password-forgot-ip.capacity",
        "${SECURITY_RATE_LIMIT_PASSWORD_FORGOT_IP_CAPACITY:10}",
    ),
    (
        "security.rate-limit.policies.password-forgot-ip.window",
        "${SECURITY_RATE_LIMIT_PASSWORD_FORGOT_IP_WINDOW:15m}",
    ),
    (
        "security.rate-limit.policies.password-forgot-identifier.capacity",
        "${SECURITY_RATE_LIMIT_PASSWORD_FORGOT_IDENTIFIER_CAPACITY:3}",
    ),
    (
        "security.rate-limit.policies.password-forgot-identifier.window",
        "${SECURITY_RATE_LIMIT_PASSWORD_FORGOT_IDENTIFIER_WINDOW:30m}",
    ),
    (
        "security.rate-limit.policies.password-reset-ip.capacity",
        "${SECURITY_RATE_LIMIT_PASSWORD_RESET_IP_CAPACITY:10}",
    ),
    (
        "security.rate-limit.policies.password-reset-ip.window",
        "${SECURITY_RATE_LIMIT_PASSWORD_RESET_IP_WINDOW:15m}",
    ),
    (
        "security.rate-limit.policies.refresh-ip.capacity",
        "${SECURITY_RATE_LIMIT_REFRESH_IP_CAPACITY:60}",
    ),
    (
        "security.rate-limit.policies.refresh-ip.window",
        "${SECURITY_RATE_LIMIT_REFRESH_IP_WINDOW:15m}",
    ),
    (
        "security.rate-limit.policies.email-user.capacity",
        "${SECURITY_RATE_LIMIT_EMAIL_USER_CAPACITY:30}",
    ),
    (
        "security.rate-limit.policies.email-user.window",
        "${SECURITY_RATE_LIMIT_EMAIL_USER_WINDOW:15m}",
    ),
    (
        "security.rate-limit.policies.qr-user.capacity",
        "${SECURITY_RATE_LIMIT_QR_USER_CAPACITY:60}",
    ),
    (
        "security.rate-limit.policies.qr-user.window",
        "${SECURITY_RATE_LIMIT_QR_USER_WINDOW:15m}",
    ),
    (
        "security.rate-limit.policies.gift-card-user.capacity",
        "${SECURITY_RATE_LIMIT_GIFT_CARD_USER_CAPACITY:30}",
    ),
    (
        "security.rate-limit.policies.gift-card-user.window",
        "${SECURITY_RATE_LIMIT_GIFT_CARD_USER_WINDOW:15m}",
    ),
    (
        "security.rate-limit.policies.ollama-user.capacity",
        "${SECURITY_RATE_LIMIT_OLLAMA_USER_CAPACITY:20}",
    ),
    (
        "security.rate-limit.policies.ollama-user.window",
        "${SECURITY_RATE_LIMIT_OLLAMA_USER_WINDOW:5m}",
    ),
    (
        "security.rate-limit.policies.ollama-ip.capacity",
        "${SECURITY_RATE_LIMIT_OLLAMA_IP_CAPACITY:20}",
    ),
    (
        "security.rate-limit.policies.ollama-ip.window",
        "${SECURITY_RATE_LIMIT_OLLAMA_IP_WINDOW:5m}",
    ),
    (
        "security.rate-limit.policies.webhook-test-user.capacity",
        "${SECURITY_RATE_LIMIT_WEBHOOK_TEST_USER_CAPACITY:10}",
    ),
    (
        "security.rate-limit.policies.webhook-test-user.window",
        "${SECURITY_RATE_LIMIT_WEBHOOK_TEST_USER_WINDOW:15m}",
    ),
    (
        "security.rate-limit.policies.webhook-redeliver-user.capacity",
        "${SECURITY_RATE_LIMIT_WEBHOOK_REDELIVER_USER_CAPACITY:20}",
    ),
    (
        "security.rate-limit.policies.webhook-redeliver-user.window",
        "${SECURITY_RATE_LIMIT_WEBHOOK_REDELIVER_USER_WINDOW:15m}",
    ),
    ("app.tracing.enabled", "${TRACING_ENABLED:false}"),
    ("app.email.transport", "jms"),
    ("app.email.retry.enabled", "${APP_EMAIL_RETRY_ENABLED:true}"),
    (
        "app.email.retry.interval",
        "${APP_EMAIL_RETRY_INTERVAL:PT1M}",
    ),
    ("app.mfa.issuer", "${APP_MFA_ISSUER:Awesome Testing}"),
    (
        "app.mfa.encryption-password",
        "${APP_MFA_ENCRYPTION_PASSWORD:local-development-mfa-key-change-me}",
    ),
    (
        "app.mfa.encryption-salt",
        "${APP_MFA_ENCRYPTION_SALT:8f9c82cf1d4a63b107a82fc60e0c27ab}",
    ),
    (
        "app.mfa.require-secure-encryption",
        "${APP_MFA_REQUIRE_SECURE_ENCRYPTION:false}",
    ),
    ("app.mfa.challenge-ttl", "${APP_MFA_CHALLENGE_TTL:5m}"),
    ("app.mfa.setup-ttl", "${APP_MFA_SETUP_TTL:15m}"),
    ("app.mfa.period", "30s"),
    ("app.mfa.adjacent-time-steps", "1"),
    ("app.mfa.secret-bits", "160"),
    ("app.mfa.recovery-code-count", "8"),
    (
        "app.mfa.max-challenge-attempts",
        "${APP_MFA_MAX_CHALLENGE_ATTEMPTS:5}",
    ),
    ("app.mfa.challenge-token-bytes", "32"),
    ("app.seed-demo-data.enabled", "false"),
    (
        "app.bootstrap-admin.enabled",
        "${APP_BOOTSTRAP_ADMIN_ENABLED:false}",
    ),
    (
        "app.bootstrap-admin.username",
        "${APP_BOOTSTRAP_ADMIN_USERNAME:}",
    ),
    (
        "app.bootstrap-admin.password",
        "${APP_BOOTSTRAP_ADMIN_PASSWORD:}",
    ),
    ("app.bootstrap-admin.email", "${APP_BOOTSTRAP_ADMIN_EMAIL:}"),
    (
        "app.bootstrap-admin.first-name",
        "${APP_BOOTSTRAP_ADMIN_FIRST_NAME:Admin}",
    ),
    (
        "app.bootstrap-admin.last-name",
        "${APP_BOOTSTRAP_ADMIN_LAST_NAME:User}",
    ),
    (
        "app.bootstrap-products.enabled",
        "${APP_BOOTSTRAP_PRODUCTS_ENABLED:false}",
    ),
    (
        "app.bootstrap-products.catalog",
        "${APP_BOOTSTRAP_PRODUCTS_CATALOG:classpath:bootstrap/products.json}",
    ),
    (
        "app.cors.allowed-origin-patterns",
        "${APP_CORS_ALLOWED_ORIGIN_PATTERNS:http://localhost:8081,http://127.0.0.1:8081,http://host.docker.internal:8081}",
    ),
    (
        "app.traffic.event-queue-capacity",
        "${APP_TRAFFIC_EVENT_QUEUE_CAPACITY:1000}",
    ),
    (
        "app.traffic.persistence-queue-capacity",
        "${APP_TRAFFIC_PERSISTENCE_QUEUE_CAPACITY:1000}",
    ),
    (
        "app.traffic.persistence-batch-size",
        "${APP_TRAFFIC_PERSISTENCE_BATCH_SIZE:100}",
    ),
    (
        "app.traffic.persistence-flush-interval",
        "${APP_TRAFFIC_PERSISTENCE_FLUSH_INTERVAL:100}",
    ),
    (
        "app.traffic.max-body-length",
        "${APP_TRAFFIC_MAX_BODY_LENGTH:4000}",
    ),
    (
        "app.traffic.max-page-size",
        "${APP_TRAFFIC_MAX_PAGE_SIZE:100}",
    ),
    ("app.traffic.retention", "${APP_TRAFFIC_RETENTION:P1D}"),
    (
        "app.traffic.cleanup-interval",
        "${APP_TRAFFIC_CLEANUP_INTERVAL:PT24H}",
    ),
    (
        "app.traffic.obfuscate-emails",
        "${APP_TRAFFIC_OBFUSCATE_EMAILS:false}",
    ),
    (
        "app.traffic.legacy-public-access",
        "${APP_TRAFFIC_LEGACY_PUBLIC_ACCESS:false}",
    ),
    ("ollama.base-url", "http://localhost:11434"),
    (
        "orders.reservation.enabled",
        "${ORDERS_RESERVATION_ENABLED:true}",
    ),
    ("orders.reservation.ttl", "${ORDERS_RESERVATION_TTL:PT30M}"),
    (
        "orders.reservation.expiry-job.enabled",
        "${ORDERS_RESERVATION_EXPIRY_JOB_ENABLED:true}",
    ),
    (
        "orders.reservation.expiry-job.interval",
        "${ORDERS_RESERVATION_EXPIRY_JOB_INTERVAL:PT15S}",
    ),
    (
        "orders.reservation.expiry-job.initial-delay",
        "${ORDERS_RESERVATION_EXPIRY_JOB_INITIAL_DELAY:PT15S}",
    ),
    ("webhooks.enabled", "${WEBHOOKS_ENABLED:true}"),
    ("webhooks.allow-http", "${WEBHOOKS_ALLOW_HTTP:true}"),
    ("webhooks.allowed-ports", "${WEBHOOKS_ALLOWED_PORTS:}"),
    ("webhooks.timeout", "${WEBHOOKS_TIMEOUT:PT5S}"),
    ("webhooks.max-attempts", "${WEBHOOKS_MAX_ATTEMPTS:8}"),
    (
        "webhooks.initial-backoff",
        "${WEBHOOKS_INITIAL_BACKOFF:PT1M}",
    ),
    (
        "webhooks.auto-disable-after",
        "${WEBHOOKS_AUTO_DISABLE_AFTER:20}",
    ),
    ("webhooks.max-subscriptions-per-user", "5"),
    ("webhooks.max-inboxes-per-user", "3"),
    ("webhooks.inbox-request-limit", "50"),
    ("webhooks.async-dispatch", "true"),
    ("webhooks.retry.enabled", "${WEBHOOKS_RETRY_ENABLED:true}"),
    (
        "webhooks.retry.interval",
        "${WEBHOOKS_RETRY_INTERVAL:PT30S}",
    ),
    (
        "webhooks.retry.initial-delay",
        "${WEBHOOKS_RETRY_INITIAL_DELAY:PT30S}",
    ),
    ("webhooks.retry.batch-size", "20"),
    ("notifications.delivery", "${NOTIFICATIONS_DELIVERY:email}"),
    ("warehouse.service-token", "${WAREHOUSE_SERVICE_TOKEN:}"),
    (
        "warehouse.url",
        "${WAREHOUSE_URL:http://warehouse-service:4003}",
    ),
    (
        "warehouse.connect-timeout",
        "${WAREHOUSE_CONNECT_TIMEOUT:PT2S}",
    ),
    ("warehouse.read-timeout", "${WAREHOUSE_READ_TIMEOUT:PT5S}"),
    (
        "warehouse.backend-service-token",
        "${BACKEND_SERVICE_TOKEN:}",
    ),
    (
        "warehouse.stock-commands.enabled",
        "${WAREHOUSE_STOCK_COMMANDS_ENABLED:true}",
    ),
    (
        "warehouse.stock-commands.retry-interval",
        "${WAREHOUSE_STOCK_COMMANDS_RETRY_INTERVAL:PT5S}",
    ),
    (
        "warehouse.stock-commands.initial-delay",
        "${WAREHOUSE_STOCK_COMMANDS_INITIAL_DELAY:PT5S}",
    ),
    (
        "internal.service-tokens.warehouse",
        "${warehouse.service-token:}",
    ),
    (
        "internal.service-tokens.payment",
        "${PAYMENT_SERVICE_TOKEN:}",
    ),
    (
        "internal.service-tokens.notification",
        "${NOTIFICATION_SERVICE_TOKEN:}",
    ),
    ("payment.webhook-secret", "${PAYMENT_WEBHOOK_SECRET:}"),
    ("events.retention", "${EVENTS_RETENTION:P30D}"),
    (
        "events.retention-job.enabled",
        "${EVENTS_RETENTION_JOB_ENABLED:true}",
    ),
    (
        "events.retention-job.interval",
        "${EVENTS_RETENTION_JOB_INTERVAL:PT1H}",
    ),
    ("events.transport", "${EVENTS_TRANSPORT:feed}"),
    (
        "events.broker.address",
        "${EVENTS_BROKER_ADDRESS:awesome.commerce.events}",
    ),
    (
        "events.broker.relay-interval",
        "${EVENTS_RELAY_INTERVAL:PT1S}",
    ),
    ("events.broker.max-age", "${EVENTS_RELAY_MAX_AGE:PT24H}"),
    (
        "events.broker.duplicate-detection",
        "${EVENTS_BROKER_DUPLICATE_DETECTION:true}",
    ),
    (
        "springdoc.swagger-ui.oauth2-redirect-url",
        "${SWAGGER_UI_OAUTH2_REDIRECT_URL:http://localhost:8081/swagger-ui/oauth2-redirect.html}",
    ),
    (
        "management.tracing.sampling.probability",
        "${TRACING_SAMPLING_PROBABILITY:1.0}",
    ),
    (
        "management.opentelemetry.tracing.export.otlp.endpoint",
        "${TRACING_OTLP_ENDPOINT:http://jaeger:4318/v1/traces}",
    ),
    ("management.endpoints.web.exposure.include", "*"),
    ("management.health.jms.enabled", "false"),
];

const LOCAL: Layer = &[
    (
        "spring.datasource.url",
        "jdbc:postgresql://localhost:5432/testdb",
    ),
    ("spring.datasource.username", "postgres"),
    ("spring.datasource.password", "postgres"),
    ("spring.flyway.enabled", "true"),
    ("spring.flyway.baseline-on-migrate", "true"),
    ("spring.flyway.baseline-version", "1"),
    ("spring.flyway.validate-migration-naming", "true"),
    ("spring.jackson.serialization.indent-output", "true"),
    ("activemq.destination", "email"),
    ("server.port", "4001"),
    ("server.error.include-message", "always"),
    ("server.error.include-binding-errors", "always"),
    ("security.jwt.token.signing-key", "${JWT_SIGNING_KEY:}"),
    ("security.jwt.token.expire-length", "3600000"),
    ("management.endpoints.web.exposure.include", "*"),
    ("logging.level.root", "INFO"),
    ("logging.level.org.zalando.logbook", "TRACE"),
    (
        "logging.pattern.console",
        "%d{HH:mm:ss.SSS} [%thread] %-5level [%X{traceId:-},%X{requestId:-}] %logger{36} - %msg%n",
    ),
    ("ollama.base-url", "http://localhost:11434"),
    (
        "warehouse.service-token",
        "${WAREHOUSE_SERVICE_TOKEN:local-warehouse-token}",
    ),
    (
        "warehouse.backend-service-token",
        "${BACKEND_SERVICE_TOKEN:local-backend-token}",
    ),
    (
        "internal.service-tokens.payment",
        "${PAYMENT_SERVICE_TOKEN:local-payment-token}",
    ),
    (
        "internal.service-tokens.notification",
        "${NOTIFICATION_SERVICE_TOKEN:local-notification-token}",
    ),
    (
        "payment.webhook-secret",
        "${PAYMENT_WEBHOOK_SECRET:local-payment-webhook-secret}",
    ),
    (
        "password-reset.frontend-base-url",
        "http://localhost:8081/reset",
    ),
    ("password-reset.token-ttl", "30m"),
    ("password-reset.token-byte-length", "32"),
    ("password-reset.expose-token-in-response", "true"),
    ("password-reset.local-outbox-enabled", "true"),
    ("app.email.transport", "local-outbox"),
    ("app.seed-demo-data.enabled", "true"),
];

const DOCKER: Layer = &[
    (
        "spring.datasource.url",
        "jdbc:postgresql://postgres:5432/testdb",
    ),
    ("spring.datasource.username", "postgres"),
    ("spring.datasource.password", "postgres"),
    ("spring.flyway.enabled", "true"),
    ("spring.flyway.baseline-on-migrate", "true"),
    ("spring.flyway.baseline-version", "1"),
    ("spring.flyway.validate-migration-naming", "true"),
    ("spring.artemis.mode", "native"),
    ("spring.artemis.broker-url", "tcp://activemq:61616"),
    ("spring.artemis.user", "admin"),
    ("spring.artemis.password", "admin"),
    ("spring.artemis.pool.enabled", "true"),
    ("spring.artemis.pool.max-connections", "10"),
    ("spring.jackson.serialization.indent-output", "true"),
    ("activemq.destination", "email"),
    ("server.port", "4001"),
    ("server.error.include-message", "never"),
    ("server.error.include-binding-errors", "never"),
    ("server.error.include-stacktrace", "never"),
    ("security.jwt.token.signing-key", "${JWT_SIGNING_KEY:}"),
    ("security.jwt.token.expire-length", "3600000"),
    ("management.endpoints.web.exposure.include", "*"),
    ("logging.level.root", "INFO"),
    ("logging.level.org.zalando.logbook", "TRACE"),
    (
        "logging.pattern.console",
        "%d{HH:mm:ss.SSS} [%thread] %-5level [%X{traceId:-},%X{requestId:-}] %logger{36} - %msg%n",
    ),
    ("ollama.base-url", "http://ollama:11434"),
    (
        "password-reset.frontend-base-url",
        "${PASSWORD_RESET_FRONTEND_BASE_URL:http://localhost:8081/reset}",
    ),
    ("password-reset.token-ttl", "30m"),
    ("password-reset.token-byte-length", "32"),
    ("password-reset.expose-token-in-response", "false"),
    ("password-reset.local-outbox-enabled", "false"),
];

const SERVER: Layer = &[
    ("app.traffic.obfuscate-emails", "true"),
    ("app.traffic.legacy-public-access", "true"),
    ("security.jwt.refresh-token.legacy-uuid-format", "true"),
    ("logging.level.org.zalando.logbook", "INFO"),
    ("spring.main.lazy-initialization", "false"),
];

const AITESTERS: Layer = &[
    (
        "spring.datasource.url",
        "jdbc:postgresql://aitesters-postgres:5432/aitesters",
    ),
    ("spring.datasource.username", "aitesters"),
    (
        "spring.datasource.password",
        "${SPRING_DATASOURCE_PASSWORD:}",
    ),
    ("spring.flyway.enabled", "true"),
    ("spring.flyway.baseline-on-migrate", "true"),
    ("spring.flyway.baseline-version", "1"),
    ("spring.flyway.validate-migration-naming", "true"),
    ("spring.jackson.serialization.indent-output", "false"),
    ("activemq.destination", "email"),
    ("server.port", "4001"),
    ("server.error.include-message", "never"),
    ("server.error.include-binding-errors", "never"),
    ("server.error.include-stacktrace", "never"),
    ("security.jwt.token.signing-key", "${JWT_SIGNING_KEY:}"),
    ("security.jwt.token.expire-length", "3600000"),
    (
        "management.endpoints.web.exposure.include",
        "${MANAGEMENT_ENDPOINTS_WEB_EXPOSURE_INCLUDE:health,info,prometheus}",
    ),
    ("logging.level.root", "INFO"),
    ("logging.level.org.zalando.logbook", "INFO"),
    ("ollama.base-url", "http://ollama-mock:11434"),
    (
        "password-reset.frontend-base-url",
        "${PASSWORD_RESET_FRONTEND_BASE_URL:https://aitesters.byst.re/reset}",
    ),
    ("password-reset.token-ttl", "30m"),
    ("password-reset.token-byte-length", "32"),
    ("password-reset.expose-token-in-response", "false"),
    ("password-reset.local-outbox-enabled", "true"),
    ("password-reset.require-outbox-access-key", "true"),
    (
        "password-reset.outbox-access-key",
        "${LOCAL_EMAIL_OUTBOX_ACCESS_KEY:}",
    ),
    ("app.email.transport", "local-outbox"),
    ("app.seed-demo-data.enabled", "true"),
    ("app.traffic.obfuscate-emails", "true"),
];

const DEMO: Layer = &[("app.seed-demo-data.enabled", "true")];

const GRPC: Layer = &[("spring.grpc.server.enabled", "true")];

/// The packaged file of a profile, if there is one (`graphql` has none).
#[must_use]
pub fn layer(profile: &str) -> Option<Layer> {
    match profile {
        "local" => Some(LOCAL),
        "docker" => Some(DOCKER),
        "server" => Some(SERVER),
        "aitesters" => Some(AITESTERS),
        "demo" => Some(DEMO),
        "grpc" => Some(GRPC),
        _ => None,
    }
}
