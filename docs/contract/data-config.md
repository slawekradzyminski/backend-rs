# Backend v3.25.2: database, configuration, security, seed data, build/runtime (Rust port survey)

Source root: `scratchpad/java` (tag v3.25.2). Paths below are relative to it unless absolute.
Library versions (pom.xml): Spring Boot 4.1.2 (Spring Security 7.1.x, Hibernate 7), Flyway 12.4.0 +
flyway-database-postgresql, PostgreSQL JDBC 42.7.14, jjwt 0.13.0, otp-java 2.2.0 (bastiaanjansen),
Caffeine 3.3.1, ZXing 3.5.4, Java 25, GraalVM native image.

> Provenance note: some facts marked **[observed]** were read (read-only queries: `flyway_schema_history`,
> `pg_class`, role ordinals, JWKS, `/actuator/health`) from the user's running `awesome-light` stack
> (backend 3.25.1, same V1..V29) *before* the coordinator forbade touching running containers. No
> further container access happened after that rule. Everything else is from source, compose files and
> jar bytecode in `~/.m2`.

---

## 1. Database

### 1.1 Flyway configuration (effective)

Sources: `src/main/resources/application.yml`, `application-{local,docker,aitesters}.yml`, Spring Boot
defaults. There is no Java Flyway customization (`grep -ri flyway src/main/java` is empty), no
`FlywayConfigurationCustomizer`, no Java callbacks.

| Setting | Value | Where |
|---|---|---|
| `spring.flyway.enabled` | `true` | application.yml (also every runtime profile) |
| locations | `classpath:db/migration` (Boot default) | default |
| table | `flyway_schema_history` (default) | default |
| schema(s) | connection default schema, i.e. `public` (no `schemas`, no `currentSchema` in backend URL) | default |
| `baseline-on-migrate` | `true` | local, docker, aitesters |
| `baseline-version` | `1` | local, docker, aitesters |
| baseline description | `<< Flyway Baseline >>` (default) | default |
| `validate-on-migrate` | `true` (default) | default |
| `validate-migration-naming` | `true` | local, docker, aitesters |
| `out-of-order` | `false` (default) | default |
| `clean-disabled` | `true` (default) | default |
| `placeholder-replacement` | `true` (default, prefix `${`). No migration contains `${`, so no effect. | default |
| `installed-by` | unset → `SELECT current_user` (Flyway PostgreSQLDatabase.doGetCurrentUser) | default |
| `group` | `false` → one transaction per migration | default |
| `mixed` | `false` (no non-transactional statements are used) | default |
| SQL callbacks | `beforeMigrate.sql` in the migration location | db/migration |
| lock | PostgreSQL advisory lock, `LOCK_MAGIC_NUM = 77431708279161` + int discriminator (PostgreSQLAdvisoryLockTemplate) | flyway-database-postgresql |

`baseline-on-migrate=true, baseline-version=1` semantics: if the schema is **non-empty and has no history
table**, Flyway inserts a BASELINE row at version 1 (`type=BASELINE`, `script=<< Flyway Baseline >>`,
`description=<< Flyway Baseline >>`, `checksum=NULL`) and then runs V2..V29. On an **empty** schema it does
nothing special: creates the history table and runs V1..V29. This is why V3..V29 are guarded with
`to_regclass(...) IS NULL` checks: legacy databases baselined at V1 may miss tables ("token-only upgrades").

Unit-test profile only (`test`) disables Flyway; there is no `application-test.yml` in main (H2 is test scope).

### 1.2 `flyway_schema_history` table (Flyway 12 PostgreSQL template) **[observed]**

```
installed_rank integer      NOT NULL  -- PK flyway_schema_history_pk
version        varchar(50)
description    varchar(200) NOT NULL
type           varchar(20)  NOT NULL  -- 'SQL' (or 'BASELINE')
script         varchar(1000) NOT NULL
checksum       integer
installed_by   varchar(100) NOT NULL  -- current_user, e.g. 'postgres' / 'aitesters'
installed_on   timestamp without time zone NOT NULL DEFAULT now()
execution_time integer      NOT NULL  -- milliseconds
success        boolean      NOT NULL
INDEX flyway_schema_history_s_idx ON (success)
```

Flyway quotes identifiers when creating it (`"public"."flyway_schema_history"`). The INSERT omits
`installed_on` so the DB default `now()` (session time zone, UTC in all stacks) is used.

### 1.3 Checksum algorithm (verified against bytecode and live data)

`org.flywaydb.core.internal.resolver.ChecksumCalculator.calculateChecksumForResource`:

```
crc = CRC32()
reader = BufferedReader(resource.read(), 4096)      // UTF-8 (default encoding)
for line in reader.readLine():                      // splits on \n, \r, \r\n; terminators dropped
    line = BomFilter.FilterBomFromString(line)      // strips a leading U+FEFF (only matters on line 1)
    crc.update(line.getBytes(UTF_8))
return (int) crc.getValue()                          // signed i32
```

Equivalent Rust: `crc32fast` over the file bytes with a leading UTF-8 BOM removed and **all `\r` and `\n`
bytes removed**, then `as i32`. Checksum is computed on the raw file (before placeholder replacement).
None of the files has CR line endings; V13 is UTF-8 (contains `€`, `zł`, `£`).

Description = file name between `__` and `.sql` with `_` → space. Version = digits after `V`. Type `SQL`.

Expected history (computed with Python, matches the live DB exactly **[observed]**):

| rank/version | description | script | checksum |
|---|---|---|---|
| 1 | baseline schema | V1__baseline_schema.sql | 1505951929 |
| 2 | harden refresh tokens | V2__harden_refresh_tokens.sql | 926178474 |
| 3 | lock password reset tokens | V3__lock_password_reset_tokens.sql | 1579759830 |
| 4 | enforce inventory | V4__enforce_inventory.sql | 1735922057 |
| 5 | index commerce and traffic | V5__index_commerce_and_traffic.sql | 550214163 |
| 6 | store traffic payloads as text | V6__store_traffic_payloads_as_text.sql | -1666872186 |
| 7 | commerce and fulfilment | V7__commerce_and_fulfilment.sql | -2070961049 |
| 8 | order fulfilment state | V8__order_fulfilment_state.sql | 1283177706 |
| 9 | email retry and order refunds | V9__email_retry_and_order_refunds.sql | -770494420 |
| 10 | commerce foundation | V10__commerce_foundation.sql | -819819550 |
| 11 | payments | V11__payments.sql | -1233648833 |
| 12 | loyalty gift cards | V12__loyalty_gift_cards.sql | -1305416169 |
| 13 | tax and currency | V13__tax_and_currency.sql | -1453882763 |
| 14 | webhooks | V14__webhooks.sql | 360572375 |
| 15 | product search indexes | V15__product_search_indexes.sql | 1530820359 |
| 16 | domain event feed | V16__domain_event_feed.sql | -1144138433 |
| 17 | correlation ids | V17__correlation_ids.sql | -293665035 |
| 18 | case insensitive user identity | V18__case_insensitive_user_identity.sql | -258993360 |
| 19 | product image url not null | V19__product_image_url_not_null.sql | -498214486 |
| 20 | traffic owner and masking | V20__traffic_owner_and_masking.sql | 952205777 |
| 21 | mfa challenge attempts | V21__mfa_challenge_attempts.sql | -495796584 |
| 22 | user token version | V22__user_token_version.sql | 956622927 |
| 23 | order reservation expiry | V23__order_reservation_expiry.sql | -1816813551 |
| 24 | domain event span id | V24__domain_event_span_id.sql | -1171008049 |
| 25 | stock ledger projection | V25__stock_ledger_projection.sql | -913050089 |
| 26 | stock reservation claims | V26__stock_reservation_claims.sql | -1909752729 |
| 27 | domain event published at | V27__domain_event_published_at.sql | -1648814475 |
| 28 | drop frozen inventory movements | V28__drop_frozen_inventory_movements.sql | -851459528 |
| 29 | domain event feed position | V29__domain_event_feed_position.sql | -26654959 |

`installed_rank` is 1-based sequential (max+1). `success=true`. `installed_by='postgres'` on the
docker/local stacks, `aitesters` on the sandbox (the JDBC user).

**Validate-on-migrate behaviour to reproduce** (Java Flyway refuses to start if): an applied versioned
migration's checksum/description/type differs from the file; an applied version has no file
(`ignoreMigrationPatterns` default `*:future` only tolerates *future* versions, i.e. a DB migrated by a
newer backend is accepted); a resolved version below the highest applied is pending (out-of-order off →
"Detected resolved migration not applied"); a failed (`success=false`) row exists. Rust must at least:
skip applied versions, refuse checksum mismatch, refuse a failed row, accept unknown higher versions.

### 1.4 Callback `beforeMigrate.sql`

Flyway runs SQL callbacks named after the event (`beforeMigrate`) found in the locations, **before every
`migrate`, even when nothing is pending**, in its own transaction. Callbacks are **not recorded** in
`flyway_schema_history` and are not checksummed/validated. Content: a `DO $callback$` block that, only if
`traffic_log` exists and any of `request_body/request_headers/response_body/response_headers` is still of
type `oid` (pre-V6 large objects), rewrites each large object replacing every NUL byte with U+2400 (`␀`,
`convert_to(chr(9216),'UTF8')`) via `lo_get`/`lo_put`, so V6's `convert_from(lo_get(...),'UTF8')` does not fail.
On any schema at V6+ it is a no-op (columns are `text`). Rust port: execute it (simple-query, one
transaction) before migrating, never record it.

Execution notes for the Rust runner: all files are plain SQL plus `DO $tag$ ... $tag$` blocks (tags
`$migration$`, `$identity$`, `$callback$`); sqlx `raw_sql`/simple-query multi-statement execution inside one
transaction per file reproduces Flyway. V6 uses `CREATE TEMP TABLE ... ON COMMIT DROP` (needs the
transaction). V18 may `RAISE WARNING` (non-fatal). No `CREATE INDEX CONCURRENTLY` anywhere.

### 1.5 Migration summaries

| V | Summary |
|---|---|
| beforeMigrate | see 1.4 |
| 1 | Baseline (as Hibernate once generated it): `app_user` (int identity, unique username/email, unique (auth_provider, provider_subject), password, names, chat/tool system prompts varchar(5000), email_verified), `products`, `cart_items` (unique (username, product_id), nullable `version`), `orders` (status CHECK PENDING/PAID/SHIPPED/DELIVERED/CANCELLED, embedded address cols), `order_items`, `email_event` (int identity, status QUEUED/SENT_TO_SMTP_SINK/FAILED, type GENERIC/PASSWORD_RESET_*), `mfa_challenge`, `mfa_credential` (user unique), `mfa_recovery_code` (unique (credential_id, selector)), `password_reset_token`, `refresh_token` (plain `token` unique), `traffic_log` (oid payload columns, correlation_id unique, body length/truncation cols; idx on client_session_id, timestamp), `user_entity_roles(user_entity_id, roles smallint CHECK 0..1)`. |
| 2 | Refresh tokens hashed: add `token_hash varchar(64)` = hex SHA-256(token), `family_id varchar(36)` = random uuid, `created_at`, `consumed_at`, `replaced_by_token_hash`; drop `token` column (+ old constraint names), unique `uk_refresh_token_token_hash`, idx `idx_refresh_token_family_id`. Uses `gen_random_uuid()` (PG13+). |
| 3 | Guarded: `password_reset_token.version bigint NOT NULL` (default 0 then dropped), idx on user_id, expires_at. |
| 4 | Guarded: `products.version bigint NOT NULL DEFAULT 0`, CHECK stock>=0; `orders.inventory_state` (DEDUCTED/RESTORED/LEGACY_UNTRACKED, default LEGACY_UNTRACKED); create `inventory_movements` (dropped in V28). |
| 5 | Guarded indexes: orders(username,id), (username,status,id), (status,id); order_items(order_id), (product_id); cart_items(product_id); products(lower(category), id); traffic_log(client_session_id, timestamp DESC, id DESC); drop idx_traffic_log_client_session_id. |
| 6 | Convert traffic_log oid payload columns to `text` via `convert_from(lo_get(col),'UTF8')`, then `lo_unlink` old objects. |
| 7 | Replace roles CHECK with `ck_user_entity_roles_value` 0..2 (adds ROLE_WAREHOUSE); email type CHECK `ck_email_event_type` extended (BACK_IN_STOCK, ORDER_SHIPPED, ORDER_DELIVERED, RETURN_UPDATED); inventory movement types extended; orders: `subtotal_amount` (=total), `discount_amount` default 0, `coupon_code`, CHECK discount; tables `coupons`, `coupon_redemptions`, `cart_coupons`, `product_reviews`, `wishlist_items`, `order_idempotency_keys`. |
| 8 | `orders.fulfilment_state varchar(16)` default NONE, CHECK NONE/AWAITING_PICK/PICKED/PACKED/SHIPPED/DELIVERED/CANCELLED; idx (status, fulfilment_state, created_at, id). |
| 9 | email_event: destination, payload text, attempts, next_attempt_at, request_id uuid unique, idx (status,next_attempt_at); orders.refunded_amount + CHECK; table `order_refunds` (request_id unique). |
| 10 | email type CHECK extended: PAYMENT_RECEIVED, PAYMENT_FAILED, SHIPMENT_OUT_FOR_DELIVERY, SHIPMENT_DELIVERY_FAILED, LOYALTY_POINTS_EARNED, GIFT_CARD_ISSUED. |
| 11 | `order_payments` (payment_id unique; partial unique index one CAPTURED per order), `payment_notifications` (request_id unique), `payment_refund_outbox` (dropped in V16). |
| 12 | `gift_cards` (code CHECK `^GC-[A-Z0-9]{4}-[A-Z0-9]{4}-[A-Z0-9]{4}$`, amounts 1..1000), `gift_card_transactions` (type ISSUED/REDEEMED/RESTORED/DISABLED, unique (card,type,reference)), `loyalty_accounts` (PK username), `loyalty_transactions` (EARNED/REDEEMED/RESTORED/REVOKED, unique (username,type,reference)), `cart_tenders` (points NULL or >=100 and %100=0); orders gift_card_code/amount, points_redeemed/amount + CHECKs (`points_amount = points_redeemed/100.0`, tenders <= total); FKs to orders ON DELETE SET NULL. |
| 13 | `vat_rates` (32 rows seeded: EU27 + GB 20, CH 8.10, NO 25, US 0, CA 0; FI 25.50) and `currency_rates` (USD 1, EUR 1.08, PLN 0.25, GBP 1.27, CHF 1.13) with `updated_at=CURRENT_TIMESTAMP` (migration time); orders tax_country/tax_rate/tax_amount/net_amount + all-or-none CHECK; order_refunds.tax_amount. Not guarded for vat/currency tables (always created). |
| 14 | `webhook_subscriptions`, `webhook_deliveries` (uuid PK), `webhook_inboxes` (token unique), `webhook_inbox_requests` (body <= 16384). `IF NOT EXISTS`. |
| 15 | products idx lower(name),id; price,id; created_at DESC,id DESC. |
| 16 | `domain_events` (`sequence bigserial` PK, event_id uuid unique, type, order_id, username, occurred_at, recorded_at, payload text; idx recorded_at); `card_refund_requests` (PK request_id); migrate PENDING/SENT outbox rows, PENDING ones become `card-refund.requested` events with event_id `md5('card-refund.requested:'||request_id)::uuid` and hand-built JSON `{"amount":..,"orderId":..,"reason":..,"requestId":".."}`; drop `payment_refund_outbox`. |
| 17 | domain_events request_id varchar(128), trace_id varchar(32); email_event correlation_request_id, traceparent varchar(55); webhook_deliveries request_id, traceparent. |
| 18 | Unique functional indexes `ux_app_user_username_lower` / `ux_app_user_email_lower` only when no case collisions; else `RAISE WARNING` and continue. **The resulting schema can differ per DB.** |
| 19 | products.image_url: NULL → '', DEFAULT '', NOT NULL. |
| 20 | traffic_log.owner_username; tables `traffic_session_owner` (PK client_session_id), `traffic_masking_state` (id=1 CHECK, row (1,0) inserted). |
| 21 | mfa_challenge.failed_attempts int NOT NULL DEFAULT 0. |
| 22 | app_user.token_version int NOT NULL DEFAULT 0. |
| 23 | orders.reservation_expires_at timestamptz; partial idx (reservation_expires_at,id) WHERE status='PENDING' AND not null. |
| 24 | domain_events.span_id varchar(16). |
| 25 | products.stock_ledger_version bigint NOT NULL DEFAULT 0; orders.stock_reservation_id uuid + partial unique idx; table `stock_command_outbox` (`id bigserial`, command INITIAL_STOCK/DELETE, status PENDING/DONE, request_id unique, partial idx due). |
| 26 | `stock_reservation_claims(reservation_id uuid PK, created_at)`. |
| 27 | domain_events.published_at; rows older than 1 h at migration time marked published; partial idx (sequence) WHERE published_at IS NULL. |
| 28 | `DROP TABLE IF EXISTS inventory_movements`. |
| 29 | domain_events.feed_position bigint (= sequence for existing), unique idx, partial idx unpositioned; `domain_event_feed_head(id=1, last_position)` seeded with max. |

### 1.6 Resulting tables (public, after V29, fresh DB) **[observed list]**

40 application tables + `flyway_schema_history`:
`app_user, card_refund_requests, cart_coupons, cart_items, cart_tenders, coupon_redemptions, coupons,
currency_rates, domain_event_feed_head, domain_events, email_event, gift_card_transactions, gift_cards,
loyalty_accounts, loyalty_transactions, mfa_challenge, mfa_credential, mfa_recovery_code,
order_idempotency_keys, order_items, order_payments, order_refunds, orders, password_reset_token,
payment_notifications, product_reviews, products, refresh_token, stock_command_outbox,
stock_reservation_claims, traffic_log, traffic_masking_state, traffic_session_owner, user_entity_roles,
vat_rates, webhook_deliveries, webhook_inbox_requests, webhook_inboxes, webhook_subscriptions, wishlist_items`.

Key columns (final shape):

| Table | PK / id | Notable columns, constraints, indexes |
|---|---|---|
| app_user | `id int identity` | username/email unique (+ lower() unique idx if V18 created them), password (bcrypt), roles via `user_entity_roles`, token_version int, auth_provider/provider_subject unique pair, email_verified, chat/tool_system_prompt |
| user_entity_roles | none (no PK!) | user_entity_id FK, roles smallint 0..2 (**ordinal**: 0 ROLE_ADMIN, 1 ROLE_CLIENT, 2 ROLE_WAREHOUSE) **[observed]** |
| products | bigint identity | name, description text, price numeric(10,2), stock_quantity >=0, category, image_url NOT NULL default '', version bigint (@Version), stock_ledger_version, created_at/updated_at `timestamp(6)` |
| cart_items | bigint identity | unique (username, product_id), price, quantity, version (@Version, nullable col) |
| orders | bigint identity | status, inventory_state, fulfilment_state, totals (total/subtotal/discount/refunded), coupon, gift card, points, tax, reservation_expires_at timestamptz, stock_reservation_id uuid unique(partial), address cols, created_at/updated_at `timestamp(6)` |
| refresh_token | bigint identity | token_hash varchar(64) unique, family_id varchar(36) idx, user_id FK, expires_at, created_at, consumed_at, revoked bool, replaced_by_token_hash |
| password_reset_token | bigint identity | token_hash varchar(128) unique, user_id, requested_at, expires_at, consumed_at, request_ip(64), user_agent(255), version (@Version) |
| mfa_credential | bigint identity | user_id unique, secret_ciphertext varchar(2048), enabled, confirmed_at, setup_expires_at, last_accepted_time_step, version |
| mfa_challenge | bigint identity | token_hash varchar(64) unique, user_id, created/expires/consumed_at, failed_attempts, version |
| mfa_recovery_code | bigint identity | credential_id, selector varchar(8), verifier_hash (bcrypt), used_at, version; unique (credential_id, selector) |
| domain_events | `sequence bigserial` | event_id unique, feed_position unique, published_at; partial idx |
| stock_command_outbox | `id bigserial` | request_id unique |
| webhook_deliveries | `id uuid` (app-generated) | |
| loyalty_accounts / cart_tenders / cart_coupons | PK username | |
| vat_rates / currency_rates | char(2)/char(3) | seeded by V13 |
| traffic_masking_state / domain_event_feed_head | single row id=1 | |

### 1.7 Sequences **[observed]**

All identity/bigserial-backed: `app_user_id_seq, cart_items_id_seq, coupon_redemptions_id_seq,
coupons_id_seq, domain_events_sequence_seq, email_event_id_seq, gift_card_transactions_id_seq,
gift_cards_id_seq, loyalty_transactions_id_seq, mfa_challenge_id_seq, mfa_credential_id_seq,
mfa_recovery_code_id_seq, order_idempotency_keys_id_seq, order_items_id_seq, order_payments_id_seq,
order_refunds_id_seq, orders_id_seq, password_reset_token_id_seq, payment_notifications_id_seq,
product_reviews_id_seq, products_id_seq, refresh_token_id_seq, stock_command_outbox_id_seq,
traffic_log_id_seq, webhook_inbox_requests_id_seq, webhook_inboxes_id_seq, webhook_subscriptions_id_seq,
wishlist_items_id_seq`. No standalone `hibernate_sequence`; no `@SequenceGenerator` anywhere.

### 1.8 JPA mapping facts that matter for behaviour

- `spring.jpa.hibernate.ddl-auto: validate` in local/docker/aitesters (Hibernate only validates; Rust: no-op,
  but a mismatch would have failed Java startup). `open-in-view: false`.
  `hibernate.id.new_generator_mappings=false` is set but irrelevant.
- **ID generation**: every `@GeneratedValue` is `GenerationType.IDENTITY` → `INSERT ... RETURNING id`; IDs
  come from the identity/bigserial sequences. Natural/explicit PKs: `webhook_deliveries.id` (UUID chosen
  by app), `card_refund_requests.request_id`, `stock_reservation_claims.reservation_id`, username PKs.
  `app_user.id` and `email_event.id` are **int4** (Java `Integer`), others bigint.
- **@Version optimistic locking** on: `ProductEntity.version` (also used as ETag), `CartItemEntity.version`,
  `CouponEntity.version`, `MfaChallengeEntity`, `MfaCredentialEntity`, `MfaRecoveryCodeEntity`,
  `PasswordResetTokenEntity`. Hibernate does `UPDATE ... SET version=version+1 WHERE id=? AND version=?` and
  raises on 0 rows. New entities start at `version=0`. Product `stock_ledger_version` is
  `updatable=false`, changed only by bulk UPDATE (does not bump version/updated_at).
- **Enums**: every `@Enumerated` is `EnumType.STRING`. Exception: `UserEntity.roles`
  (`@ElementCollection(fetch=EAGER) List<Role>` with no `@Enumerated`) → **ORDINAL smallint** in
  `user_entity_roles`. Element collection = bag: Hibernate deletes all rows for the user and reinserts on
  change.
- **Timestamps**: `Instant` fields ↔ `timestamptz` (MFA, tokens, email_event, domain_events, payments,
  stock outbox, traffic, webhooks, reservation_expires_at). `LocalDateTime` ↔ `timestamp(6)` without time
  zone (products, orders created/updated, coupons, reviews, wishlist, gift cards, loyalty, refunds,
  idempotency, cart_coupons, cart_tenders, vat/currency updated_at). The JVM default zone in the image is
  UTC (no TZ set, debian base) and the PG server is `Etc/UTC` **[observed]**, so LocalDateTime values are
  UTC wall clock. Microsecond precision (rate-limit `Clock.tick(1µs)` is `@Primary`, see 3.8).
- `@CreationTimestamp`/`@UpdateTimestamp` (products, orders, coupons, gift cards, loyalty, reviews,
  refunds, idempotency, wishlist, cart_tenders) **override** any value set by code: seeded orders built
  with `createdAt(now-7d)` are stored with the insert time **[observed]**; created_at and updated_at are
  generated separately and can differ by ~1 µs.
- `@PrePersist/@PreUpdate`: orders default discount/refunded=0, fulfilment NONE,
  `subtotal = total + discount` when null; products image_url null→'' and stock_ledger_version null→0.

---

## 2. Configuration

### 2.1 Design rule

`application.yml` header: all profiles share one bean graph (native image freezes beans at build time);
profiles only change properties. Conditional behaviour is runtime checks, not `@ConditionalOnProperty`.
The only `@Profile` annotations are `!test` on `SetupData`, `BootstrapAdmin`, `BootstrapProducts`,
`BrokerConfig`, `RandomDelayGenerator` (always active outside unit tests). No `@ConditionalOn*` in main.

Spring relaxed binding: **any** property can be set by env var (upper-case, `.`/`-` → `_`), e.g.
`OLLAMA_BASE_URL` → `ollama.base-url`, `SPRING_DATASOURCE_URL`, `PASSWORD_RESET_EXPOSE_TOKEN_IN_RESPONSE`,
`SERVER_FORWARD_HEADERS_STRATEGY`, `LOGGING_STRUCTURED_FORMAT_CONSOLE`,
`MANAGEMENT_ENDPOINTS_WEB_EXPOSURE_INCLUDE`. The Rust port must honour every env var the compose files
pass (2.5), not just the `${...}` placeholders. Spring Boot also accepts JDBC URL form
`jdbc:postgresql://host:port/db?currentSchema=...` (Rust must strip `jdbc:`).

Durations: Spring accepts ISO-8601 (`PT5S`, `P1D`) and simple (`5m`, `1h`, `30s`, `100` = ms for plain
numbers where the field is Duration). `app.traffic.persistence-flush-interval: 100` is millis. Sizes
`64KB`, `2MB`.

### 2.2 Profiles and what they change

| Profile | File | Effect |
|---|---|---|
| (default) | application.yml | everything in 2.3; **no datasource**, so a datasource profile or SPRING_DATASOURCE_* is required |
| local | application-local.yml | PG `localhost:5432/testdb` postgres/postgres; Flyway baseline; ddl validate; Jackson `indent-output: true`; port 4001; `server.error.include-message/binding-errors: always`; JWT key from `JWT_SIGNING_KEY`; actuator exposure `*`; logbook TRACE; ollama `http://localhost:11434`; **default service tokens** (`warehouse.service-token`=`local-warehouse-token`, `backend-service-token`=`local-backend-token`, payment `local-payment-token`, notification `local-notification-token`, webhook secret `local-payment-webhook-secret`); password reset `expose-token-in-response: true`, local outbox on; `app.email.transport: local-outbox`; `seed-demo-data: true` |
| docker | application-docker.yml | PG `postgres:5432/testdb`; Flyway baseline; Artemis `tcp://activemq:61616` admin/admin, pool 10, trust-all; indent-output true; port 4001; errors `never` (message, binding errors, stacktrace); JWT from env; actuator `*`; logbook TRACE; ollama `http://ollama:11434`; reset base URL default `http://localhost:8081/reset`, expose false, local outbox false; email transport stays `jms`; no seed |
| server | application-server.yml | `app.traffic.obfuscate-emails: true`, `legacy-public-access: true` (permits `/api/v1/traffic/**` anonymously); `security.jwt.refresh-token.legacy-uuid-format: true` (UUID refresh tokens); logbook INFO; `lazy-initialization: false`; format_sql false. Always combined with `docker` in prod |
| aitesters | application-aitesters.yml | PG `aitesters-postgres:5432/aitesters` user aitesters, password `${SPRING_DATASOURCE_PASSWORD:}`; Flyway baseline; indent-output **false**; errors never; actuator `${MANAGEMENT_ENDPOINTS_WEB_EXPOSURE_INCLUDE:health,info,prometheus}`; logbook INFO; ollama `http://ollama-mock:11434`; reset base `${PASSWORD_RESET_FRONTEND_BASE_URL:https://aitesters.byst.re/reset}`, expose false, local outbox **on** with `require-outbox-access-key: true`, key `${LOCAL_EMAIL_OUTBOX_ACCESS_KEY:}` (blank → startup failure); email transport local-outbox; seed demo data true; obfuscate-emails true. No Artemis section (relies on SPRING_ARTEMIS_* env) |
| demo | application-demo.yml | `app.seed-demo-data.enabled: true` |
| grpc | application-grpc.yml | `spring.grpc.server.enabled: true` (already true in base; kept for compatibility) |
| graphql | (no file) | included by compose (`SPRING_PROFILES_INCLUDE=graphql,grpc`); no effect |
| test | (test resources) | disables Flyway, seeding, broker, random delay |

Startup guards tied to profiles:
- `PasswordResetTokenExposureGuard`: if `password-reset.expose-token-in-response=true` and active profiles
  contain `server` or `aitesters` → `IllegalStateException` (startup fails). This is why the compatibility
  stack (`local,server`) sets `PASSWORD_RESET_EXPOSE_TOKEN_IN_RESPONSE=false`.
- `LocalEmailOutboxController.validateConfiguration`: `require-outbox-access-key=true` with blank key → fail.
- `MfaSecurityConfig`: blank MFA password/salt → fail; with `require-secure-encryption` the dev
  password/salt are rejected, password < 32 chars rejected, salt must match `[0-9a-fA-F]{32,}`.
- `JwtTokenProvider.init`: blank key with `require-secure-key` → fail; RSA < 2048 bits → fail.
- `BootstrapAdmin`: when enabled, username/email/password required, password ≥ 16 chars; existing user
  with same username or email that is not identical+admin → fail.
- `PasswordResetService.buildResetLink` (runtime, not startup): base URL must be absolute http(s) with host.

### 2.3 Base properties (application.yml + code defaults)

| Property | Env var (placeholder) | Default | Meaning |
|---|---|---|---|
| spring.grpc.server.address | GRPC_HOST | 127.0.0.1 | gRPC bind |
| spring.grpc.server.port | GRPC_PORT | 9091 | gRPC port; inbound max 64KB; reflection off (fixed) |
| spring.graphql.http.path / graphiql.path | – | /api/v1/graphql, /api/v1/graphiql (enabled) | |
| spring.datasource.hikari.connection-timeout | – | 5000 ms | pool wait then 503 "Database unavailable"; loginTimeout 30 s; pool size Hikari default 10 |
| spring.servlet.multipart.max-file-size/request | – | 2MB | CSV import accepts 1 MB, 413 beyond |
| server.max-http-request-header-size | – | 64KB | |
| server.servlet.encoding | – | UTF-8 forced | |
| logging.file.name | – | logs/application.log | app deletes `logs/*` at startup (`JwtAuthServiceApp.cleanupLogs`) |
| logging pattern | – | `%d [%thread] %-5level [%X{traceId:-},%X{requestId:-}] %logger{36} - %msg%n` | smoke test greps `[traceId,requestId]` in logs |
| logging.level | – | root INFO, com.awesome.testing DEBUG | |
| security.jwt.token.signing-key | JWT_SIGNING_KEY (in profiles) | "" → ephemeral RSA-2048 | base64 PKCS#8 (PEM headers stripped, MIME base64) |
| security.jwt.token.expire-length | – | 3600000 ms | access token lifetime 1 h |
| security.jwt.token.require-secure-key | JWT_REQUIRE_SECURE_KEY | false | |
| security.jwt.refresh-token.expire-length | – | 604800000 ms (7 d) | code default |
| security.jwt.refresh-token.legacy-uuid-format | JWT_REFRESH_TOKEN_LEGACY_UUID_FORMAT | false (server: true) | |
| security.rate-limit.enabled | SECURITY_RATE_LIMIT_ENABLED | false | |
| security.rate-limit.trust-forwarded-headers | SECURITY_RATE_LIMIT_TRUST_FORWARDED_HEADERS | false | |
| security.rate-limit.cache.maximum-size | SECURITY_RATE_LIMIT_CACHE_MAXIMUM_SIZE | 10000 | |
| security.rate-limit.cache.expire-after-access | SECURITY_RATE_LIMIT_CACHE_EXPIRE_AFTER_ACCESS | 1h | |
| security.rate-limit.policies.* | SECURITY_RATE_LIMIT_<POLICY>_CAPACITY / _WINDOW | see 3.8 | |
| app.tracing.enabled | TRACING_ENABLED | false | |
| app.email.transport | – (APP_EMAIL_TRANSPORT via relaxed) | jms | jms or local-outbox |
| app.email.retry.enabled / interval / initial-delay | APP_EMAIL_RETRY_ENABLED / APP_EMAIL_RETRY_INTERVAL / – | true / PT1M / PT1M | |
| app.mfa.issuer | APP_MFA_ISSUER | Awesome Testing | |
| app.mfa.encryption-password | APP_MFA_ENCRYPTION_PASSWORD | local-development-mfa-key-change-me | |
| app.mfa.encryption-salt | APP_MFA_ENCRYPTION_SALT | 8f9c82cf1d4a63b107a82fc60e0c27ab | hex |
| app.mfa.require-secure-encryption | APP_MFA_REQUIRE_SECURE_ENCRYPTION | false | |
| app.mfa.challenge-ttl | APP_MFA_CHALLENGE_TTL | 5m | |
| app.mfa.setup-ttl | APP_MFA_SETUP_TTL | 15m | |
| app.mfa.period / adjacent-time-steps / secret-bits / recovery-code-count / challenge-token-bytes | – | 30s / 1 / 160 / 8 / 32 | |
| app.mfa.max-challenge-attempts | APP_MFA_MAX_CHALLENGE_ATTEMPTS | 5 | |
| app.seed-demo-data.enabled | – | false (local, demo, aitesters: true) | |
| app.bootstrap-admin.enabled/username/password/email/first-name/last-name | APP_BOOTSTRAP_ADMIN_* | false/""/""/""/Admin/User | |
| app.bootstrap-products.enabled | APP_BOOTSTRAP_PRODUCTS_ENABLED | false | |
| app.bootstrap-products.catalog | APP_BOOTSTRAP_PRODUCTS_CATALOG | classpath:bootstrap/products.json | Spring Resource (also `file:`) |
| app.cors.allowed-origin-patterns | APP_CORS_ALLOWED_ORIGIN_PATTERNS | http://localhost:8081,http://127.0.0.1:8081,http://host.docker.internal:8081 | comma list, patterns |
| app.traffic.event-queue-capacity | APP_TRAFFIC_EVENT_QUEUE_CAPACITY | 1000 (1..100000) | |
| app.traffic.persistence-queue-capacity | APP_TRAFFIC_PERSISTENCE_QUEUE_CAPACITY | 1000 (1..10000) | |
| app.traffic.persistence-batch-size | APP_TRAFFIC_PERSISTENCE_BATCH_SIZE | 100 (1..1000) | |
| app.traffic.persistence-flush-interval | APP_TRAFFIC_PERSISTENCE_FLUSH_INTERVAL | 100 (ms) | |
| app.traffic.max-body-length | APP_TRAFFIC_MAX_BODY_LENGTH | 4000 | |
| app.traffic.max-page-size | APP_TRAFFIC_MAX_PAGE_SIZE | 100 | |
| app.traffic.retention | APP_TRAFFIC_RETENTION | P1D | |
| app.traffic.cleanup-interval | APP_TRAFFIC_CLEANUP_INTERVAL | PT24H | |
| app.traffic.obfuscate-emails | APP_TRAFFIC_OBFUSCATE_EMAILS | false (server/aitesters true) | |
| app.traffic.legacy-public-access | APP_TRAFFIC_LEGACY_PUBLIC_ACCESS | false (server true) | |
| app.traffic.excluded-paths | – | /api/v1/traffic/logs(/), /api/v1/users/2fa, /api/v1/users/signin/2fa, /v3/api-docs(.yaml, /) | |
| (ignored) | APP_TRAFFIC_OBFUSCATE_AUTHORIZATION, APP_TRAFFIC_OBFUSCATE_SENSITIVE_BODY_FIELDS | – | removed; still passed by compatibility compose; must be accepted silently |
| ollama.base-url | OLLAMA_BASE_URL (relaxed) | http://localhost:11434 | |
| ollama.max-tool-call-iterations | OLLAMA_MAX_TOOL_CALL_ITERATIONS (relaxed) | 8 | |
| orders.reservation.enabled | ORDERS_RESERVATION_ENABLED | true | |
| orders.reservation.ttl | ORDERS_RESERVATION_TTL | PT30M | |
| orders.reservation.expiry-job.enabled/interval/initial-delay | ORDERS_RESERVATION_EXPIRY_JOB_ENABLED/_INTERVAL/_INITIAL_DELAY | true/PT15S/PT15S | |
| webhooks.enabled | WEBHOOKS_ENABLED | true | |
| webhooks.allow-http | WEBHOOKS_ALLOW_HTTP | true | |
| webhooks.allowed-ports | WEBHOOKS_ALLOWED_PORTS | "" | extra to 80/443 |
| webhooks.timeout / max-attempts / initial-backoff / auto-disable-after | WEBHOOKS_TIMEOUT / _MAX_ATTEMPTS / _INITIAL_BACKOFF / _AUTO_DISABLE_AFTER | PT5S / 8 / PT1M / 20 | |
| webhooks.max-subscriptions-per-user / max-inboxes-per-user / inbox-request-limit / async-dispatch | – | 5 / 3 / 50 / true | |
| webhooks.retry.enabled/interval/initial-delay/batch-size | WEBHOOKS_RETRY_ENABLED/_INTERVAL/_INITIAL_DELAY / – | true/PT30S/PT30S/20 | |
| notifications.delivery | NOTIFICATIONS_DELIVERY | email | email or feed |
| warehouse.service-token | WAREHOUSE_SERVICE_TOKEN | "" (local: local-warehouse-token) | alias of internal.service-tokens.warehouse |
| warehouse.url | WAREHOUSE_URL | http://warehouse-service:4003 | |
| warehouse.connect-timeout / read-timeout | WAREHOUSE_CONNECT_TIMEOUT / WAREHOUSE_READ_TIMEOUT | PT2S / PT5S | |
| warehouse.backend-service-token | BACKEND_SERVICE_TOKEN | "" (local: local-backend-token) | Bearer on stock commands |
| warehouse.stock-commands.enabled/retry-interval/initial-delay | WAREHOUSE_STOCK_COMMANDS_ENABLED/_RETRY_INTERVAL/_INITIAL_DELAY | true/PT5S/PT5S | |
| warehouse.abandoned-reservations.async | – | true | code default |
| internal.service-tokens.warehouse | (= warehouse.service-token) | "" | blank → that caller's endpoints 404 |
| internal.service-tokens.payment | PAYMENT_SERVICE_TOKEN | "" (local: local-payment-token) | |
| internal.service-tokens.notification | NOTIFICATION_SERVICE_TOKEN | "" (local: local-notification-token) | |
| payment.webhook-secret | PAYMENT_WEBHOOK_SECRET | "" (local: local-payment-webhook-secret) | HMAC-SHA256 `X-Payment-Signature: t=..,v1=..`, 5 min tolerance |
| events.retention | EVENTS_RETENTION | P30D | |
| events.retention-job.enabled/interval/initial-delay | EVENTS_RETENTION_JOB_ENABLED/_INTERVAL / – | true/PT1H/PT5M | |
| events.transport | EVENTS_TRANSPORT | feed | feed or broker |
| events.broker.address | EVENTS_BROKER_ADDRESS | awesome.commerce.events | |
| events.broker.relay-interval / relay-initial-delay | EVENTS_RELAY_INTERVAL / – | PT1S / PT5S | |
| events.broker.max-age | EVENTS_RELAY_MAX_AGE | PT24H | |
| events.broker.duplicate-detection | EVENTS_BROKER_DUPLICATE_DETECTION | true | `_AMQ_DUPL_ID` |
| spring.artemis.broker-url / user / password | SPRING_ARTEMIS_BROKER_URL / _USER / _PASSWORD | tcp://localhost:61616 / admin / admin | BrokerConfig defaults |
| activemq.destination | – | email (profiles set it; base has none → required by PasswordResetService `@Value("${activemq.destination}")`) | |
| springdoc.swagger-ui.oauth2-redirect-url | SWAGGER_UI_OAUTH2_REDIRECT_URL | http://localhost:8081/swagger-ui/oauth2-redirect.html | |
| password-reset.frontend-base-url | PASSWORD_RESET_FRONTEND_BASE_URL (docker/aitesters) | http://localhost:8081/reset | |
| password-reset.token-ttl / token-byte-length | – | 30m / 32 (min 16) | |
| password-reset.expose-token-in-response | PASSWORD_RESET_EXPOSE_TOKEN_IN_RESPONSE (relaxed) | false (local true) | |
| password-reset.local-outbox-enabled | – | true (docker false) | |
| password-reset.require-outbox-access-key / outbox-access-key | – / LOCAL_EMAIL_OUTBOX_ACCESS_KEY (aitesters) | false / "" | header `X-Local-Outbox-Key`, constant-time compare |
| management.tracing.sampling.probability | TRACING_SAMPLING_PROBABILITY | 1.0 | |
| management.opentelemetry.tracing.export.otlp.endpoint | TRACING_OTLP_ENDPOINT | http://jaeger:4318/v1/traces | service.name `backend`, W3C propagation |
| management.endpoints.web.exposure.include | MANAGEMENT_ENDPOINTS_WEB_EXPOSURE_INCLUDE | * | prod: health,info,prometheus |
| management.health.jms.enabled | – | false | broker not part of health |
| server.forward-headers-strategy | SERVER_FORWARD_HEADERS_STRATEGY | none (compose: framework) | see risk list |
| logging.structured.format.console | LOGGING_STRUCTURED_FORMAT_CONSOLE | unset (server/aitesters: ecs) | ECS JSON console, MDC requestId/traceId/spanId top-level |
| spring.jackson.serialization.indent-output | – | false; local/docker **true**; aitesters false | pretty JSON `"k" : v` (Jackson DefaultPrettyPrinter) |
| server.error.include-* | – | local: message/binding always; docker/aitesters: never | |
| logbook.* | – | json style, obfuscates headers authorization/x-secret/x-service-token/cookie and body fields password,newPassword,confirmPassword,token,refreshToken,accessToken,challengeToken,code,secret,otpAuthUri,qrCodeDataUri,recoveryCodes; excludes swagger, api-docs, actuator, favicon, ollama generate/chat, 2fa, /internal/**, graphql | request log only |

### 2.4 Profile → effective-value table for env vars that differ

| Env var | local | docker(,demo) | docker,server (prod) | aitesters |
|---|---|---|---|---|
| SPRING_DATASOURCE_URL default | localhost:5432/testdb | postgres:5432/testdb | postgres:5432/testdb | aitesters-postgres:5432/aitesters |
| SPRING_DATASOURCE_PASSWORD default | postgres | postgres | postgres (prod env file overrides) | "" |
| JWT_SIGNING_KEY | "" → ephemeral | "" → ephemeral | env file (required by JWT_REQUIRE_SECURE_KEY=true) | env file |
| refresh token format | 43-char base64url | 43-char | UUID (server) | 43-char |
| service tokens default | local-*-token | "" (disabled) | env file | env file |
| app.email.transport | local-outbox | jms | jms | local-outbox |
| local outbox endpoint | active, no key | 404 | 404 | active, key required |
| expose reset token | true | false | false (guard) | false (guard) |
| seed demo data | yes | demo: yes | no (bootstrap admin + products via env) | yes |
| error message in body | always | never | never | never |
| JSON indent | yes | yes | yes | no |
| actuator exposure | * | * | health,info,prometheus | health,info,prometheus |
| traffic emails obfuscated | no | no | yes | yes |
| traffic legacy public access | no | no | yes | no |
| ollama.base-url default | localhost:11434 | ollama:11434 | env | ollama-mock:11434 |

### 2.5 How awesome-localstack runs the backend

Image everywhere: `slawekradzyminski/backend:3.25.1@sha256:767f97...` (working tree; memory notes prod
runs 3.25.2). Overridable via `COMPAT_BACKEND_IMAGE` (compatibility) and `GRPC_BACKEND_IMAGE` (grpc
overlay) — the natural hooks for swapping in the Rust image.

| File / service | Profiles | Env (beyond defaults) | Ports / health / deps |
|---|---|---|---|
| `docker-compose.yml` backend | `docker,demo` | SPRING_ARTEMIS_BROKER_URL tcp://activemq:61616, SPRING_DATASOURCE_URL/USERNAME/PASSWORD, SERVER_FORWARD_HEADERS_STRATEGY=framework, PASSWORD_RESET_FRONTEND_BASE_URL, SWAGGER_UI_OAUTH2_REDIRECT_URL, APP_CORS_ALLOWED_ORIGIN_PATTERNS, OLLAMA_BASE_URL=http://ollama-dmr-adapter:11434, OLLAMA_MAX_TOOL_CALL_ITERATIONS (8), JWT_SIGNING_KEY (blank), WAREHOUSE_SERVICE_TOKEN, PAYMENT_SERVICE_TOKEN, PAYMENT_WEBHOOK_SECRET, NOTIFICATION_SERVICE_TOKEN (all `local-*-change-me` defaults), WAREHOUSE_URL, BACKEND_SERVICE_TOKEN, NOTIFICATIONS_DELIVERY=feed, WEBHOOKS_ENABLED=false, EVENTS_TRANSPORT=broker (default), EVENTS_BROKER_ADDRESS | expose 4001; image HEALTHCHECK; depends_on activemq started, ollama-dmr-adapter healthy, postgres healthy; `models:` DMR_MODEL_ENDPOINT/OLLAMA_MODEL env injected by Docker Model Runner |
| `lightweight-docker-compose.yml` backend | `local` | as above minus Artemis/broker; OLLAMA_BASE_URL=http://ollama-mock:11434 | expose 4001; explicit healthcheck (bash /dev/tcp GET /actuator/health, interval 10s, retries 30, start 60s); depends_on postgres healthy |
| `docker-compose.server.yml` backend (prod) | `docker,server` + include `graphql,grpc` | env_file `.env.runtime` (Ansible Vault: POSTGRES_PASSWORD, SPRING_DATASOURCE_PASSWORD, ARTEMIS_USER/PASSWORD, SPRING_ARTEMIS_USER/PASSWORD, SPRING_ACTIVEMQ_USER/PASSWORD, APP_BOOTSTRAP_ADMIN_*, APP_MFA_ENCRYPTION_PASSWORD/SALT, JWT_SIGNING_KEY, WAREHOUSE/PAYMENT/NOTIFICATION_SERVICE_TOKEN, PAYMENT_WEBHOOK_SECRET, BACKEND_SERVICE_TOKEN, LOCAL_EMAIL_OUTBOX_ACCESS_KEY, APP_BOOTSTRAP_PRODUCTS_ENABLED=true); environment: GRPC_HOST=0.0.0.0, GRPC_PORT=9091, GRPC_REFLECTION_ENABLED=false (no-op), LOGGING_STRUCTURED_FORMAT_CONSOLE=ecs, SECURITY_RATE_LIMIT_ENABLED=true, TRUST_FORWARDED_HEADERS=true, raised capacities (signup-ip 2000, signin-ip 4000, signin-username 2000, signin-ip-username 1000, mfa-ip 600, mfa-challenge 80, mfa-user 20, forgot-ip 2000, forgot-identifier 20, reset-ip 2000, refresh-ip 12000, email-user 6000, qr-user 12000, ollama-user/ip 4000), OLLAMA_BASE_URL=http://ollama-mock:11434, reset/swagger URLs on awesome.byst.re, APP_MFA_REQUIRE_SECURE_ENCRYPTION=true, JWT_REQUIRE_SECURE_KEY=true, MANAGEMENT_ENDPOINTS_WEB_EXPOSURE_INCLUDE=health,info,prometheus, CORS incl. awesome.byst.re, NOTIFICATIONS_DELIVERY=feed, WEBHOOKS_ENABLED=false, WAREHOUSE_URL, EVENTS_TRANSPORT=broker | ports `127.0.0.1:9091:9091` (gRPC); expose 4001; healthcheck bash /dev/tcp (interval 10s, timeout 5s, retries 6, start_period 30s, start_interval 2s); `command: ["-Xmx384m"]`; mem_limit 640m; depends_on postgres healthy, activemq started, ollama-mock started |
| server `aitesters-backend` | `aitesters` + include `graphql,grpc` | env_file `.env.aitesters` (same keys, sandbox secrets, SPRING_DATASOURCE_PASSWORD); SPRING_DATASOURCE_URL aitesters-postgres, USERNAME aitesters, APP_BOOTSTRAP_ADMIN_ENABLED=false (overrides env file), lower rate-limit capacities (forgot/reset-ip 100, refresh 600, email 300, qr 600, ollama 200), CORS aitesters hosts, EVENTS_BROKER_ADDRESS=aitesters.commerce.events, WAREHOUSE_URL=http://aitesters-warehouse-service:4003, SPRING_ARTEMIS_BROKER_URL | `127.0.0.1:9092:9091`; same healthcheck; `-Xmx256m`; mem 448m; depends on activemq healthy |
| `docker-compose.compatibility.yml` backend / admin-backend | `local,server` / `local` | PASSWORD_RESET_EXPOSE_TOKEN_IN_RESPONSE=false, rate limit on with raised capacities, WAREHOUSE_URL, WAREHOUSE_SERVICE_TOKEN=compat-warehouse-service-token, BACKEND_SERVICE_TOKEN=compat-backend-service-token; admin-backend adds APP_TRAFFIC_OBFUSCATE_* (two ignored) | 14001 / 14002 → 4001; healthcheck every 5s × 60; `-Xmx512m`, 768m |
| `docker-compose.broker.yml` | overlay | EVENTS_TRANSPORT=broker, SPRING_ARTEMIS_USER/PASSWORD admin | depends activemq healthy |
| `docker-compose.chaos.yml` | overlay | datasource via toxiproxy:15432, ORDERS_RESERVATION_TTL, WAREHOUSE_URL toxiproxy:14005, Artemis toxiproxy:16161 | |
| `docker-compose.grpc.yml` | overlay | SPRING_PROFILES_INCLUDE, GRPC_HOST/PORT, GRPC_REFLECTION_ENABLED | `127.0.0.1:${GRPC_HOST_PORT:-9091}:9091` |
| `docker-compose.tracing.yml` | overlay | TRACING_ENABLED=true, TRACING_OTLP_ENDPOINT, TRACING_SAMPLING_PROBABILITY | |
| `docker-compose.security.yml` | overlay | WAREHOUSE_URL via Burp host port | `127.0.0.1:${SECURITY_BACKEND_PORT:-19001}:4001` |
| `docker-compose.monitoring.yml` | overlay | MANAGEMENT_ENDPOINTS_WEB_EXPOSURE_INCLUDE=health,info,prometheus | Prometheus scrapes /actuator/prometheus |
| `docker-compose.model-mock.yml` | overlay | OLLAMA_BASE_URL=http://ollama:11434 | |

No volumes are mounted into the backend in any compose file (no JWT key files: keys arrive as the
`JWT_SIGNING_KEY` env var). The DB shares `testdb` with warehouse/payment/notification, which use their own
schemas (`warehouse`, `payment`, `notification`, created by `postgres/service-roles.sh`); the backend owns
`public`. warehouse/payment/notification services depend on `backend: service_healthy` because they fetch
the JWKS at startup.

Healthcheck contract: `GET /actuator/health` over HTTP/1.0 to 127.0.0.1:4001 must return status line
`HTTP/1.1 200 ...` (the probe reads the second token). Requires `bash` in the image. Body **[observed]**:
`{"groups":["liveness","readiness"],"status":"UP"}`, Content-Type
`application/vnd.spring-boot.actuator.v3+json`. `/actuator/health/**`, `/actuator/info`,
`/actuator/prometheus` are anonymous; other `/actuator/**` need ROLE_ADMIN.

---

## 3. Security

### 3.1 JWT (security/JwtTokenProvider.java)

- Algorithm **RS256** (jjwt `Jwts.SIG.RS256`). Key: `security.jwt.token.signing-key` = base64 (MIME
  decoder, so line breaks allowed) **PKCS#8 DER RSA private key**; `-----BEGIN/END PRIVATE KEY-----` lines
  are stripped. Must be an `RSAPrivateCrtKey`; public key derived from modulus + public exponent. Minimum
  2048 bits. Blank key → ephemeral 2048-bit key per start (tokens die on restart) unless
  `JWT_REQUIRE_SECURE_KEY=true` → startup failure. (`JWT_SECRET_KEY` used in native-smoke is an unused
  legacy name.)
- **kid** = RFC 7638 JWK thumbprint: SHA-256 of `{"e":"<b64url e>","kty":"RSA","n":"<b64url n>"}`,
  base64url without padding. Big integers are encoded unsigned (leading 0x00 stripped).
- Header: `{"kid":"...","alg":"RS256"}` (jjwt order: kid set first, then alg added on sign; no `typ`).
  Verify exact header serialization if byte-identical tokens matter (they do not for verification).
- Claims (jjwt builder order): `sub` = stored username, `auth` = array of objects
  **`[{"authority":"ROLE_ADMIN"}, ...]`** (Jackson-serialized `SimpleGrantedAuthority`; test
  `JwtTokenProviderTest` asserts `findValuesAsText("authority")`), `ver` = int token version, `iat`, `exp`
  (seconds; exp = iat + 3600 s). No `iss`, `aud`, `jti`, no MFA claim.
- Verification: signature + exp via jjwt (default clock skew 0). Then `getAuthentication` loads the user by
  `sub` (exact username, else single case-insensitive match) and rejects if `user.token_version != ver`
  (missing/non-numeric `ver` counts as 0) → 401 `Invalid or expired token`. Roles used for authorization
  come from the **database**, not from the token's `auth` claim.
- Filter (`JwtTokenFilter`): `Authorization: Bearer <token>` (exact prefix, case-sensitive). No header →
  continue anonymous. Invalid/expired → 401 body below. User no longer exists →
  `UsernameNotFoundException` is not a `CustomException`, so it falls into the generic branch → **500
  `Internal server error`** (quirk to preserve or consciously fix). DB unavailable → 503 `Database
  unavailable`. Error body written by `ErrorResponseDefinition.sendErrorResponse`, literally:
  ```
  {
      "message": "<msg>"
  }
  ```
  (text block: 4-space indent, trailing newline), `Content-Type: application/json;charset=UTF-8`. Same writer
  for 403 `Access denied`, 401 `Unauthorized` (entry point), internal API 404 `Not found` / 401
  `Invalid service token`.
- Revocation (`token_version`): incremented by logout (`UPDATE ... tokenVersion+1`) and password reset.
  MFA confirm/disable only delete refresh tokens (do not bump version).
- **JWKS**: only `GET /internal/v1/jwks.json` (the class Javadoc mentions `/.well-known/jwks.json` but no such
  mapping exists). Guarded by `X-Service-Token` of warehouse, payment or notification (401 otherwise, 404 if
  none of those tokens configured). Body: `{"keys":[{"kty":"RSA","use":"sig","alg":"RS256","kid":..,"n":..,"e":"AQAB"}]}`
  (member order kty,use,alg,kid,n,e; pretty-printed under local/docker **[observed]**).
- Also used by STOMP (`/api/v1/ws-traffic/**`) and gRPC auth (same `getAuthentication`).

### 3.2 Refresh tokens (service/token/RefreshTokenService.java)

- Value: 32 random bytes → base64url no padding (43 chars); with `legacy-uuid-format=true` (server profile)
  a random UUID string (36 chars). native-smoke asserts both formats per profile.
- Stored as `token_hash` = lowercase hex SHA-256(UTF-8 value); `family_id` = random UUID per sign-in;
  `expires_at = now + 7 d`; `revoked=false`.
- Rotation (`/api/v1/users/refresh`, `@Transactional(noRollbackFor=CustomException)`), lookup
  `SELECT ... FOR UPDATE` by hash:
  - not found → 401 `Invalid refresh token`;
  - `consumed_at` set (replay) → `UPDATE refresh_token SET revoked=true WHERE family_id=?` **committed**, then 401;
  - revoked or `expires_at <= now` → 401;
  - else old row revoked=true, consumed_at=now, replaced_by_token_hash=new hash; insert new row same family,
    new 7 d expiry; new access token for the user.
- Logout (`removeAllTokensForUser`): DELETE all rows of the user + token_version++. `revokeToken(value,
  username)` (owner check) revokes family. Password reset, MFA confirm, MFA disable, user delete delete all.

### 3.3 Passwords

- `BCryptPasswordEncoder(12)` (no `DelegatingPasswordEncoder`, no `{bcrypt}` prefix). Hashes are
  `$2a$12$...` **[observed]**. Rust `bcrypt` crate defaults to `$2b$`; use `hash_with_result(.., 12)` +
  `Version::TwoA` to store identical-format hashes (verification of either works).
- Max 72 UTF-8 bytes: `PasswordPolicy.exceedsBcryptLimit` → sign-in with longer password = 422
  `Invalid username/password supplied`; signup/reset validation `Maximum password length: 72 bytes`.
  Min length 8 (entity), username 4..255 `^[A-Za-z0-9._-]*$`, emails canonicalized `strip().toLowerCase()`.
- Sign-in via `AuthenticationManager` (DaoAuthenticationProvider + `MyUserDetails`): bad password or unknown
  user (hidden as BadCredentials, with Spring's dummy-hash timing protection) → 422 `Invalid username/password
  supplied`; other AuthenticationException → 401 `Unauthorized`. Accounts are always enabled/non-locked.
- Recovery code verifiers are also BCrypt(12).

### 3.4 MFA / TOTP (security/mfa, service/mfa)

- Secret: otp-java `SecretGenerator.generate(160)` = 20 random bytes, Base32 (Apache commons-codec, RFC 4648
  alphabet, 32 chars, no padding). TOTP: HMAC-SHA1, 6 digits, period 30 s; the Base32 string's ASCII bytes are
  handed to otp-java which Base32-decodes them.
- otpauth URI (otp-java `getURI(issuer, account)`): `otpauth://totp/<enc(issuer)>:<enc(username)>?<query>`
  where enc = `URLEncoder.encode(UTF-8)` with `+` → `%20`, and the query comes from a `HashMap` whose
  iteration order for these keys is (computed with jshell): **`period=30&digits=6&secret=<B32>&issuer=<enc>&algorithm=SHA1`**.
  Example: `otpauth://totp/Awesome%20Testing:client?period=30&digits=6&secret=ABC...&issuer=Awesome%20Testing&algorithm=SHA1`.
  Empty issuer → `otpauth://totp/:<account>?…&issuer=&…` (otp-java 2.2.0 output; an earlier note
  here said the label is just the account, which is wrong).
- Setup (`POST /api/v1/users/2fa/setup` family; REST paths covered elsewhere): 409 if enabled; stores
  encrypted secret, `created_at`, `setup_expires_at = now + 15 m`, clears confirmed/last step; returns
  `secret`, `otpAuthUri`, `qrCodeDataUri` (`data:image/png;base64,` + ZXing PNG), `expiresAt`.
- Confirm: 409 `Start two-factor setup first` / `already enabled`; 410 `Two-factor setup has expired`;
  wrong code 401 `Invalid authenticator or recovery code`; success enables, stores matched time step,
  generates recovery codes, deletes all refresh tokens.
- Code verification (`TotpService.findMatchingTimeStep`): code must match `\d{6}`; current step
  `epochSecond/30`; checks offsets in order 0, -1, +1 (window ±1); a step `<= last_accepted_time_step`
  is rejected (replay protection); constant-time compare; matched step is persisted.
- Second factor at sign-in/disable: a 6-digit code → TOTP; anything else → recovery code.
- Recovery codes: 8 codes × 20 chars from alphabet `23456789ABCDEFGHJKLMNPQRSTUVWXYZ`; selector = first 8,
  verifier = last 12 BCrypt(12)-hashed; displayed as `XXXX-XXXX-XXXX-XXXX-XXXX`; input normalized by removing
  `-` and spaces and upper-casing; single use (`used_at`), lookup `FOR UPDATE` by (credential, selector, unused).
  Regenerate requires password + TOTP code (recovery code not accepted there).
- Disable: password + second factor; deletes challenges, recovery codes, credential, refresh tokens.
- Sign-in challenge: when MFA enabled, password sign-in returns a challenge instead of tokens. Challenge
  token = 32 random bytes base64url (43 chars); stored SHA-256 hex; TTL 5 m; previous challenges of the user
  deleted. `/api/v1/users/signin/2fa` (`noRollbackFor`): unknown/consumed/expired → 401 `Invalid or expired MFA
  challenge`; wrong code → `failed_attempts++`, consumed when ≥ 5 (committed), 401; success consumes and issues
  access + refresh tokens.
- Secret encryption (`VersionedMfaTextEncryptor`): new writes `"v2:" + hex(iv16 || AES-256-GCM(ciphertext||tag16))`,
  key = **PBKDF2-HMAC-SHA256(password, hexdecode(salt), 600000 iterations, 256 bit)** (Spring Security 7.1
  `AesGcmBytesEncryptor.withPassword`, verified by bytecode), 16-byte random IV, 128-bit tag, no AAD.
  Stored length 3 + 128 = 131 chars **[observed]**. Legacy (no prefix) = same layout with key
  PBKDF2-HMAC-SHA1(1024 iterations, 256 bit) (old `Encryptors.delux`); decrypt only.
  The same encryptor encrypts webhook signing secrets (`webhook_subscriptions.secret`).
  Derive the key once at startup (600k iterations is ~0.3 s).

### 3.5 Password reset

- Token: `max(16, 32)` random bytes base64url (43 chars); stored SHA-256 hex in `token_hash`; TTL 30 m;
  `request_ip` (`getRemoteAddr()`, not the rate-limit key) and `user_agent` stored. Request deletes the user's tokens and all
  expired tokens first.
- `POST /api/v1/users/password/forgot` always answers `If the account exists, password reset instructions have
  been sent.`; `token` included only when `expose-token-in-response`. Identifier containing `@` → email (single
  case-insensitive match) else exact username fallback; otherwise username (exact, then single ci match).
- Link: `frontend-base-url` with query `token=<raw>` replaced (`UriComponentsBuilder.replaceQueryParam`, encoded).
  Emails (PASSWORD_RESET_REQUESTED / CONFIRMED) go via `EmailService` to `activemq.destination` (`email`).
- Reset: confirm mismatch 400 `Passwords do not match`; unknown 400 `Invalid password reset token`; expired →
  400 `Password reset token has expired` (the code deletes the row, but the `CustomException` rolls the
  transaction back, so the row stays); consumed 400 `... was already used`; success: new bcrypt,
  token_version++, delete refresh tokens and all reset tokens, confirmation email. Metrics
  `password.reset.requested/completed`.

### 3.6 Authorization rules (WebSecurityConfig)

Stateless, CSRF off. Permit-all: ASYNC/ERROR dispatch, `/v3/api-docs*`, `GET /api/v1/graphiql`,
`/api/v1/users/{signin,signin/2fa,signup,refresh,password/forgot,password/reset}`, swagger-ui/resources/webjars,
`/actuator/health(/**)`, `/actuator/info`, `/actuator/prometheus`, `/api/v1/ws-traffic/**`, `/internal/**`
(service-token filter runs before), `/api/v1/traffic/**` only with legacy-public-access. ADMIN: `/actuator/**`,
`/api/v1/admin/**`, POST `/api/v1/products`, PUT/DELETE `/api/v1/products/{id}`, PUT `/api/v1/orders/{id}/status`,
GET `/api/v1/orders/admin`, DELETE `/api/v1/users/{username}`; PUT `/api/v1/users/{username}` = admin or self
(chat/tool-system-prompt PUTs just authenticated). Everything else authenticated. These URL rules run
before body validation (catalog X-23: 403 beats 400). `@EnableMethodSecurity` `@PreAuthorize` as second line.

### 3.7 CORS

`allowedOriginPatterns` from `APP_CORS_ALLOWED_ORIGIN_PATTERNS` (comma list); methods GET, POST, PUT, PATCH,
DELETE, OPTIONS; allowed headers Authorization, Content-Type, X-Requested-With, X-Client-Session-Id, Accept,
Cache-Control, Last-Event-ID, x-requested-with, Idempotency-Key, If-Match, If-None-Match, X-Request-Id,
traceparent; exposed Content-Type, X-Client-Session-Id, X-Requested-With, Cache-Control, Last-Event-ID, ETag,
Idempotent-Replayed, Content-Disposition, X-Request-Id; credentials true; max-age 3600; registered for `/**`
but **no CORS config for `/internal/**`**. Spring adds `Vary: Origin, Access-Control-Request-Method,
Access-Control-Request-Headers` on every response **[observed]**. Spring Security default headers:
`X-Content-Type-Options: nosniff`, `X-XSS-Protection: 0`, `Cache-Control: no-cache, no-store, max-age=0,
must-revalidate`, `Pragma: no-cache`, `Expires: 0`, `X-Frame-Options: DENY` (not on the service-token filter's
early 401). `X-Request-Id` echoed on every response (CorrelationFilter).

### 3.8 Rate limiting (security/ratelimit)

- Off unless `SECURITY_RATE_LIMIT_ENABLED=true`. Fixed window per key in a Caffeine cache (max 10000 entries,
  expire 1 h after access). Key `endpoint|keyType|lower(trim(key))`. Window starts at the first request;
  resets when `start + window <= now`. Request is rejected when count (including this one) `> capacity`
  → `CustomException` 429 `Too many requests. Please try again later.` (rendered by the global handler; no
  Retry-After header). Policy inactive when capacity ≤ 0 or window ≤ 0. Metrics
  `security.rate_limit.allowed/blocked{endpoint,key_type}`.
- Client address: `X-Forwarded-For` first entry when `trust-forwarded-headers`, else `getRemoteAddr()`,
  `"unknown"` if blank. Note: with `SERVER_FORWARD_HEADERS_STRATEGY=framework` Spring's ForwardedHeaderFilter
  already rewrites `getRemoteAddr()` from forwarded headers.

| Policy | Default capacity / window | Keys (endpoint constant) |
|---|---|---|
| signup-ip | 10 / 1h | `/api/v1/users/signup` ip |
| signin-ip | 20 / 5m | `/api/v1/users/signin` ip |
| signin-username | 10 / 15m | signin username (lowercased) |
| signin-ip-username | 5 / 5m | signin `ip|username` |
| mfa-ip | 10 / 5m | `/api/v1/users/signin/2fa` ip |
| mfa-challenge | 5 / 5m | signin/2fa sha256(challengeToken) |
| mfa-user | 20 / 15m | `/api/v1/users/2fa` username |
| password-forgot-ip | 10 / 15m | `/api/v1/users/password/forgot` ip |
| password-forgot-identifier | 3 / 30m | forgot identifier |
| password-reset-ip | 10 / 15m | `/api/v1/users/password/reset` ip |
| refresh-ip | 60 / 15m | `/api/v1/users/refresh` ip |
| email-user | 30 / 15m | `/api/v1/email` username, else ip (same policy) |
| qr-user | 60 / 15m | `/api/v1/qr/create` username else ip |
| gift-card-user | 30 / 15m | `/api/v1/gift-cards` username else ip (lookups and cart apply share it) |
| ollama-user / ollama-ip | 20 / 5m each | `/api/v1/ollama` username, else ip |
| webhook-test-user / webhook-redeliver-user | 10 / 15m, 20 / 15m | WebhookRateLimitGuard |

Sign-in checks ip first, then username, then ip|username (each increments even if a later one blocks).
`RateLimitConfig` registers `@Primary Clock` ticking in microseconds (also used by traffic retention).

### 3.9 Internal service authentication (context for JWKS)

`ServiceTokenFilter` (before Spring Security) on `/internal/**`: route table (first full regex match):
`/internal/v1/orders/\d+/payment` → PAYMENT; `/internal/v1/orders/\d+` → WAREHOUSE, PAYMENT;
`/internal/v1/jwks\.json` and `/internal/v1/events` → WAREHOUSE, PAYMENT, NOTIFICATION;
`/internal/v1/webhooks/export` → NOTIFICATION; `/internal/v1/inventory/(levels|export)` and
`/internal/v1/orders/by-reservation/[^/]+` → WAREHOUSE; otherwise WAREHOUSE. None of the accepted callers has
a token → 404 `Not found`; header `X-Service-Token` missing/wrong → 401 `Invalid service token`.

---

## 4. Bootstrap and seed data

Runner order: `TrafficHistoryMasker` (ApplicationRunner, HIGHEST_PRECEDENCE: re-masks stored traffic if
`traffic_masking_state.rules_version < 1`, batches of 500), `BootstrapAdmin` (@Order 0), `BootstrapProducts`
(@Order 1), `JwtAuthServiceApp.run` → `SetupData` (@Order 2). (ApplicationRunner/CommandLineRunner ordering
by @Order across both types.) All after Flyway.

### 4.1 BootstrapAdmin (`APP_BOOTSTRAP_ADMIN_ENABLED=true`, prod only)
Looks up by username **or** email (exact). Exists with same username+email and ROLE_ADMIN → skip (password
not updated). Exists otherwise → startup failure. Else inserts admin with bcrypt password, roles [ADMIN],
first/last name (defaults Admin/User). No system prompts set (NULL) unlike signup.

### 4.2 BootstrapProducts (`APP_BOOTSTRAP_PRODUCTS_ENABLED=true`, prod and aitesters env files)
Only when `products` is empty: loads the catalog (Jackson list of {name, description, price, stockQuantity,
category, imageUrl}); empty catalog → failure; `saveAll` and an `INITIAL_STOCK` stock command per product
(`stock_command_outbox`, actor `system`, sent to warehouse-service after commit). imageUrl stored as given.

### 4.3 SetupData (`app.seed-demo-data.enabled`: local, demo, aitesters) — idempotent per start

1. Users (`SetupUsers`): existing exact username → reused (never updated). If username or email taken
   case-insensitively by another account → skip with warning (null handle). Else insert bcrypt(12):

| username | password | email | first/last | role |
|---|---|---|---|---|
| admin | LocalDemoAdmin123! | awesome@testing.com | Slawomir Radzyminski | ROLE_ADMIN |
| client | client | alice.smith@yahoo.com | Alice Smith | ROLE_CLIENT |
| client2 | client2 | bob.johnson@google.com | Bob Johnson | ROLE_CLIENT |
| client3 | client3 | charlie.brown@example.com | Charlie Brown | ROLE_CLIENT |
| warehouse | warehouse | warehouse@awesome-testing.test | Wanda Picker | ROLE_WAREHOUSE |

   Seeded users get NULL chat/tool system prompts (signup sets defaults). Insert order fixes ids 1..5 on a
   fresh DB.
2. `normalizeProductImageUrls`: every product: null → '', `http://localhost:8082/images/` and
   `http://127.0.0.1:8082/images/` prefixes → `/images/`.
3. Products (`SetupProducts`): only if table empty; from `bootstrap/products.json` (8 items), imageUrl
   prefixed with `/images/` unless already; each with INITIAL_STOCK stock command:

| name | category | price | stock | image |
|---|---|---|---|---|
| iPhone 13 Pro | Electronics | 999.99 | 50 | /images/iphone.png |
| Samsung Galaxy S21 | Electronics | 799.99 | 75 | /images/samsung.png |
| MacBook Pro 14 | Computers | 1999.99 | 25 | /images/mac.png |
| PlayStation 5 | Gaming | 499.99 | 30 | /images/ps5.png |
| Ninja Foodi 9-in-1 | Home & Kitchen | 249.99 | 100 | /images/ninja.png |
| Clean Code | Books | 44.99 | 200 | /images/cleancode.png |
| Apple Watch Series 7 | Wearables | 399.99 | 60 | /images/applewatch.png |
| Sony WH-1000XM4 | Audio | 349.99 | 85 | /images/sony.png |

   (descriptions in the JSON file; copy it verbatim.) Handles resolved by name for later steps.
4. Orders + cart (`SetupOrders`): only if `orders` empty. Each order: one item, total = price × qty,
   address `123 Main St, New York, NY 10001, USA`, inventory_state LEGACY_UNTRACKED (no stock deduction,
   no reservation, no events), subtotal = total, created_at = insert time (backdating lost, see 1.8):
   client: iPhone×1 DELIVERED, MacBook×1 SHIPPED, PS5×1 PENDING; client2: iPhone×1 PAID; admin: iPhone×2
   PENDING, PS5×1 SHIPPED. Cart client2: Apple Watch×1, Sony×2 (price snapshot, version 0). Missing user or
   product → row skipped.
5. Coupons (`SetupCommerce`): insert if code absent; `active=true`, `per_user_limit=1`, `redemption_count=0`;
   validity relative to `LocalDateTime.now()` at first seed:
   WELCOME10 PERCENTAGE 10, min 50.00; SAVE50 FIXED_AMOUNT 50, min 300.00, max_redemptions 100; EXPIRED20
   PERCENTAGE 20, valid now-30d..now-1d; SPRING25 PERCENTAGE 25, valid now+7d..now+37d.

Whole SetupData runs in one transaction (`@Transactional`). VAT/currency reference data come from V13, not code.

---

## 5. Build and runtime

### 5.1 Dockerfile (published native image)
- Build stage `ghcr.io/graalvm/native-image-community:25` (digest-pinned), installs `security/java/blocked.certs`
  (sha256-checked), `./mvnw -Pnative native:compile` with OTEL_* env stripped; output `target/backend` (+ `*.so`).
- Runtime `debian:trixie-slim` (pinned digest) — **keeps bash** for the `/dev/tcp` healthcheck. User/group
  `app` uid/gid **10001**, `/app/logs` owned by app, `WORKDIR /app`, binary `/app/backend`, `USER 10001`,
  `EXPOSE 4001`, `ENTRYPOINT ["/app/backend"]`, `CMD ["-Xmx384m"]` (compose overrides with `-Xmx256m/384m/512m`
  — **the Rust binary must accept and ignore a `-Xmx...` argument**).
- `HEALTHCHECK --interval=10s --timeout=5s --start-period=30s --retries=6 CMD bash -ec "exec 3<>/dev/tcp/127.0.0.1/4001; printf 'GET /actuator/health HTTP/1.0\r\nHost: localhost\r\n\r\n' >&3; read -r _ status _ <&3; test \"$status\" = 200"`.
- Ports: HTTP 4001 (all profiles set `server.port: 4001`; base has none → 8080 if no profile!), gRPC 9091 on
  `GRPC_HOST` (127.0.0.1 by default, prod 0.0.0.0).
- No TZ → UTC. Netty allocator forced to `pooled` (JVM-only concern).
- `Dockerfile.jvm`: unpublished fallback, curl healthcheck, user `app`.

### 5.2 scripts/native-smoke.sh `<image>` (CI: publish-image.yml `bash scripts/native-smoke.sh "$IMAGE"`)
Takes **any image as `$1`**; needs docker, openssl, uuidgen or /proc. Creates network `native-smoke-<pid>`
with postgres 16.14 (`postgres` alias), Artemis 2.55.0 (`artemis`), `scripts/warehouse-stub.py` in
python:3.13-slim (alias `warehouse-service:4003`, `STUB_TOKEN=local-backend-token`, test hooks
`/__stub/requests`, `/__stub/items/<id>`), ollama-mock 1.0.11 (`ollama-mock`), later Jaeger 2.22.0. Health via
`docker exec <backend> bash -ec '/dev/tcp...'` (image must contain bash) up to 60 s. Requests run from
`curlimages/curl:8.17.0` inside the network against `http://backend:4001`. Reads RSS from `/proc/1/status`
(the backend must be PID 1 in the container). Phases:
1. `docker,server` + include `graphql,grpc`, Artemis, bootstrap admin (random 16+ password), bootstrap products,
   random MFA password/salt, `OLLAMA_BASE_URL`, `BACKEND_SERVICE_TOKEN=local-backend-token`: admin sign-in;
   refresh token must match `^[0-9a-f-]{36}$`; 4 concurrent `/api/v1/ollama/chat` → 200; no
   `UnsupportedFeatureError` in logs; products list; GraphQL `{ products(limit: 1) { total items { name } } }`;
   `/api/v1/qr/create` → `200 image/png`; signup validation 400 containing `"username":"Username is required"`
   and `"password":"Maximum password length: 72 bytes"`; signin with numeric password → 400
   `"password":"Must be a string"`; `/api/v1/admin/users/identity-issues` 200; local outbox 404; logout 200
   then `/api/v1/users/me` 401 with `Invalid or expired token`.
2. DB dropped/recreated, `local` with `ORDERS_RESERVATION_TTL=PT8S`, job interval/initial delay PT1S: seeded
   admin `admin/LocalDemoAdmin123!`; refresh token `^[A-Za-z0-9_-]{43}$`; outbox 200; checkout; feed
   (`X-Service-Token: local-payment-token`, `/internal/v1/events?types=order.created&limit=5`) with
   `"type":"order.created"`, `"data":{"orderId":`, `"nextCursor":`, `"spanId":"`; `limit=0` → 400; stub saw
   reservation + confirm with requestId/traceparent; projection; warehouse disconnected → checkout 503
   `Inventory service unavailable`, adjustment 503, reads 200; level push (`local-warehouse-token`) applied 1
   ignored 2; export; `/internal/v1/inventory/receipts` 404; create product → stock item exists before 201,
   orderable; delete → 204 and stub item gone; `reservationExpiresAt` format `YYYY-MM-DDTHH:MM:SS.mmmZ`;
   admin expire-reservation 200 CANCELLED then 409; expiry job cancels first order; feed events
   `order.reservation-expired`, `stock.restore-requested` (`"actor":"system","lines":[..],"orderId":`),
   `order.cancelled` without stock fields; no reflection errors in logs.
3. `local` + `TRACING_ENABLED=true`, Jaeger: traceparent continued into feed `traceId`/`spanId`, log line
   contains `[<traceId>,<X-Request-Id>]`, Jaeger has service `backend` with span `http post /api/v1/orders`.
4. `local` + `NOTIFICATIONS_DELIVERY=feed`, `WEBHOOKS_ENABLED=false`: inbox + webhook create 201, export with
   secret (notification token; payment token 401), test ping 409, gift card issue → `notification.requested`
   with `"template":"GIFT_CARD_ISSUED"`.
Most JSON assertions strip spaces (`tr -d ' '`) because local/docker indent output.

### 5.3 scripts/verify-docker.sh
Uses the repo's own `docker-compose.yml` (backend `build: .`, image tag `backend:verify-docker`, profiles
`docker,demo`, ports 4001, 5432, 8081, 61616, 11434; Artemis, real Ollama `ollama-qwen35-2b`).
`VERIFY_DOCKER_SKIP_BUILD=true` uses a preloaded `backend:verify-docker` — **tag any image as
`backend:verify-docker` to test it**. `VERIFY_DOCKER_TIMEOUT` (default 900 s). Polls
`http://localhost:4001/v3/api-docs`; signs up random user (with `roles` field), signs in; pulls model
`qwen3.5:2b`; extracts token with `sed 's/.*"token" : "\([^"]*\)".*/'` (**requires pretty JSON
`"token" : "`**, i.e. docker-profile indent); `/api/v1/ollama/generate` and `/chat` with `stream:false,
think:false` must contain `"done" : true` (pretty print again). Exits 0 if login contains `token`.

### 5.4 scripts/verify-local.sh
Runs `./mvnw spring-boot:run -Dspring-boot.run.profiles=local` (Java-only, needs local PG on 5432); polls
`/v3/api-docs`; signup + signin; success if response contains `token`. Not usable for a Rust image as is
(would need replacing the start command).

---

## 6. Risks and parity traps for the Rust port

1. Flyway parity: checksum = CRC32 of bytes without CR/LF/BOM as signed i32 (table 1.3 verified); description
   underscores → spaces; `installed_by=current_user`; `installed_on` via DB default; callback never recorded
   but run every start; baseline-on-migrate for non-empty schemas without history; advisory lock so a Java and
   Rust instance cannot migrate concurrently (use the same lock id if both may run).
2. V18 is data-dependent (indexes may be missing); V13 seeds rates with migration-time timestamps; V16 has
   md5-derived UUIDs — fine as long as the SQL is executed verbatim.
3. Roles stored as ordinal smallint 0/1/2; reordering the Rust enum breaks every account.
4. JWT `auth` claim is an array of `{"authority": "..."}` objects; other services (warehouse, payment,
   notification) may read it — keep shape, `ver` int, `sub`, `iat/exp` seconds, `kid` thumbprint, RS256,
   JWKS only under `/internal/v1/jwks.json` with service token. Roles for authorization come from the DB.
5. Key parsing: MIME base64 PKCS#8 with optional PEM armour; ephemeral key when blank unless
   `JWT_REQUIRE_SECURE_KEY`; ≥ 2048 bits.
6. BCrypt `$2a$12$`; 72-byte limit semantics; unknown user and bad password both 422 with same message
   (constant-time dummy hash).
7. MFA ciphertext `v2:` AES-256-GCM, PBKDF2-SHA256 600k; legacy unprefixed PBKDF2-SHA1 1024; same key also
   decrypts webhook secrets. Startup validation of secure encryption settings.
8. otpauth query parameter order is a HashMap artefact (`period, digits, secret, issuer, algorithm`) and `%20`
   encoding; frontend/e2e tests may compare it or parse it.
9. TOTP window order (0, -1, +1) and `<= last step` replay rule; challenge attempt counting must commit even on
   failure (same for refresh-token family revocation) — Rust transactions must commit before returning 401.
10. Error envelope from filters is the hand-written text block (`{\n    "message": "..."\n}\n`), different from
    Jackson pretty printing; and Jackson `indent-output` differs per profile (local/docker/server pretty,
    aitesters compact). verify-docker.sh and e2e regexes depend on `"token" : "`.
11. Unknown user with valid JWT → 500 (UsernameNotFoundException path) — decide whether to keep.
12. Spring relaxed env binding: every env var in compose (including ignored `APP_TRAFFIC_OBFUSCATE_AUTHORIZATION`,
    `GRPC_REFLECTION_ENABLED`, `SPRING_ACTIVEMQ_*`, `JWT_SECRET_KEY`) must be tolerated; JDBC URLs
    (`jdbc:postgresql://...`) must be parsed; Spring Duration formats (`PT5S`, `5m`, `1h`, bare ms) and
    comma-separated lists.
13. Profile composition semantics (`SPRING_PROFILES_ACTIVE` + `SPRING_PROFILES_INCLUDE`, later profile wins:
    `docker,server`, `local,server`) and startup guards (token exposure with server/aitesters, outbox key,
    MFA secure, JWT secure, bootstrap admin conflicts) must fail startup the same way.
14. Timestamps: LocalDateTime columns are UTC wall clock `timestamp(6)`; `@CreationTimestamp` ignores
    caller-provided values; microsecond precision; created_at vs updated_at generated separately.
15. Optimistic locking columns must be incremented by the Rust writes (products version is the ETag).
16. Container contract: `bash` present, PID 1 is the server (RSS read from `/proc/1/status`), uid 10001,
    `/app/logs` writable, binary accepts/ignores `-Xmx...` CMD args, health on 127.0.0.1:4001 returns
    `{"groups":["liveness","readiness"],"status":"UP"}` with actuator v3 content type; `/actuator/prometheus`
    anonymous (Prometheus scrapes Spring/Micrometer metric names — dashboards and alerts depend on them).
17. Rate limiter is per-process memory, fixed window, increments on every check, IP resolution depends on both
    `trust-forwarded-headers` and `SERVER_FORWARD_HEADERS_STRATEGY=framework`.
18. Seed idempotency: users never updated, products only into empty table, orders only into empty table,
    coupons by code; seeded orders bypass the warehouse (LEGACY_UNTRACKED, no events) while seeded/bootstrapped
    products emit INITIAL_STOCK outbox commands.
19. Default `server.port` without a profile would be 8080 in Java; every deployment sets a profile.
20. native-smoke.sh is reusable for the Rust image as `scripts/native-smoke.sh <rust-image>`; verify-docker.sh via
    `VERIFY_DOCKER_SKIP_BUILD=true` after `docker tag <rust-image> backend:verify-docker`; verify-local.sh is
    Maven-only.
