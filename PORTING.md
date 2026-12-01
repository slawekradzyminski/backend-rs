# Porting test-secure-backend to Rust

> Historical record. The parity harness and golden replay described below
> (`scripts/parity`, `tests/golden`) were removed on 1 December 2026; they are in the git
> history. The repository's own tests are the baseline now.

`backend-rs` is a Rust port of `test-secure-backend` (Java 25, Spring Boot 4.1.2, GraalVM
native). It reproduces what the backend's consumers observe on the wire: the frontend,
the AI Testers API course, the e2e reference suite, and the warehouse, payment and
notification services.

| | |
| --- | --- |
| Source of truth | tag `v3.25.2` = `origin/master` `58470cf` (production since 2026-11-27) |
| Reference image | `slawekradzyminski/backend@sha256:bc90224a5839…` (local, label `revision=58470cf`) |
| Size of the original | 560 main Java files, about 32k lines; 29 Flyway migrations plus a `beforeMigrate` callback |

This file is the index and the plan. The full contract, with a citation for each fact,
lives in four documents, written from the v3.25.2 source:

| Document | Covers |
| --- | --- |
| [docs/contract/rest.md](docs/contract/rest.md) | **Public REST.** The 111 operations with auth, constraints and messages, response field order and nulls, every status code. Also error shapes, the security filter chain, rate limits, `PageDto`, Jackson formatting per profile, springdoc and its quirks. |
| [docs/contract/protocols.md](docs/contract/protocols.md) | **Everything that is not REST.** GraphQL; gRPC (`awesome.inventory.v1`, 4 RPCs); the STOMP/SockJS traffic feed, traffic capture and masking; the Ollama proxy (SSE, tool calling); `/internal/v1` and the event feed; the Artemis broker; webhooks; the 11 background jobs; correlation, logging and actuator. |
| [docs/contract/data-config.md](docs/contract/data-config.md) | **Data, config and security.** Flyway config, the checksum algorithm, the 29 migrations, the final schema (40 tables). Properties and env vars per profile, plus how each compose file runs the backend. JWT/JWKS, refresh tokens, BCrypt, MFA/TOTP, password reset, CORS, rate limiting. Seed data, the image, and the smoke scripts. |
| [docs/contract/consumers.md](docs/contract/consumers.md) | **What the consumers assert.** The course l20 suite, the status of each intentional course bug, the compatibility gate, the e2e suite and how sibling ports ran it on an isolated stack, and gateway routing. |

Labels in those documents say where each fact came from:
- *source*: read from the code.
- *[observed] / [live 3.25.1]*: seen on a running 3.25.1 stack while the documents were written.
- *production*: anonymous GETs on `awesome.byst.re`.

## 1. Consumers and routing (summary)

**Gateway.** nginx sends the following to the backend:
- everything under `/api/v1/`: REST, `POST /api/v1/graphql`, `GET /api/v1/graphiql` and the Ollama SSE endpoints;
- the SockJS endpoint `/api/v1/ws-traffic/**`;
- `/swagger-ui/**` and `/v3/api-docs*`;
- actuator: all of it on the lightweight stack, only `/actuator/health` on the server stack.

The gateway answers `/internal/` itself with 404, and the more specific prefixes for
warehouse, payment and notification are routed away from the backend.

**gRPC.** Port 9091, plaintext, published on loopback only.

**Sibling services.** They call `/internal/v1/...` with `X-Service-Token`, read the
event feed, and verify JWTs. They consume the Artemis topic `awesome.commerce.events`
and the anycast queue `email`.

**Course gate.** `--lessons l20` runs on the course's `master` branch (`641551c`):
190 tests, all REST. It reads only a few fields from `/v3/api-docs`. No consumer
validates responses against the OpenAPI document.

**e2e suite.** 827 tests across REST, GraphQL, the WebSocket feed, SSE and the
broker-driven flows. Its `bugs/` reports are all resolved and none of its tests is
`fixme`, so any failure is a regression.

## 2. Intentional behaviour to keep, and a conflict with the brief

The brief lists eight course "intentional bugs". Checked against the v3.25.2 source, only
one of them is still live behaviour. Details are in
[consumers.md §0](docs/contract/consumers.md) and [rest.md §5](docs/contract/rest.md).

| Bug | In 3.25.2 | What the port does |
| --- | --- | --- |
| A valid-signature JWT for a deleted user (repeated right-to-be-forgotten) | **Still present.** Any request with that token gets 500 `{"message":"Internal server error"}`, GraphQL included. | **Reproduce.** |
| Traffic-log detail 500 | Fixed in 3.9.0 (V6 moved large-object payloads to text); returns 200 | Follow 3.25.2 |
| 2FA OpenAPI error schemas | Fixed: `ErrorDto` / `ValidationErrorsDto` declared | Serve the 3.25.2 document |
| Inventory OpenAPI error responses | Fixed: 400/404/409/503 declared | Serve the 3.25.2 document |
| GraphQL all-failed fields counted as `PARTIAL_ERROR` | Fixed; now `ERROR` | Follow 3.25.2 |
| Malformed GraphQL JSON → 401 | Fixed in 3.10.0; now 400 | Follow 3.25.2 |
| GraphQL setup timeouts | Not a backend bug (test budget) | Nothing to port |
| Product delete with a cart reference → 500 | Fixed; now 409 `Product is referenced by existing data` | Follow 3.25.2 |

Other quirks that stay as Java has them:
- **Stale token on a public endpoint.** A request with a stale Bearer token gets 401
  even on public endpoints such as signin, because authentication runs before the body
  is read.
- **Inventory 400 body.** The inventory list and detail document their 400 as
  `{"message"}`, but the body is `{"error":"lowStockThreshold must be at least 1"}`.
- **Some 404s use the `/error` body.** A few product-not-found 404s on the wishlist and
  review endpoints return Spring's `/error` body.
- **Ollama messages carry two extra booleans.** They come from Java validation methods
  (`@AssertTrue` getters).
- **Anonymous traffic endpoints stay open.** `/api/v1/traffic/info`, the logs list and
  detail, and the anonymous `/topic/traffic` feed when it is enabled.

**Decision (owner, 2026-11-29): follow production 3.25.2.** The bugs Java has already
fixed stay fixed in the port. Only the stale-JWT 500 is reproduced.

## 3. Schema and Flyway history

- `migrations/` holds `V1__…` to `V29__…` and `beforeMigrate.sql`, byte for byte from
  v3.25.2 (`src/flyway.rs` embeds them). Never edit an applied migration.
- **Flyway behaviour to reproduce.** Table `public.flyway_schema_history`, Flyway 12 template;
  `baseline-on-migrate` at version 1; validate-on-migrate; out-of-order off.
- **Checksum.** CRC32 over the file bytes with the BOM and all CR/LF removed, stored as a
  signed i32. Values computed for V1–V29 match a live history table
  ([data-config.md §1.3](docs/contract/data-config.md)).
- **History rows.** `installed_by` is `current_user`; `installed_on` comes from the column default.
- **`beforeMigrate.sql`** runs on every start, even with nothing pending, and is never recorded.
- **sqlx's migrator is not used.** Its `_sqlx_migrations` table and SHA-384 checksums differ
  from Flyway's. A small Flyway-compatible runner (about 300 lines) applies each migration
  in its own transaction, writes identical history rows, and refuses to start on:
  - a checksum mismatch;
  - a failed row;
  - a pending version below the applied maximum.
- **Hand-over test, both ways.** A database migrated by Java must start under Rust, and a
  database migrated by Rust must start under Java (the warehouse port did the same).
- **Schema facts that bind the code:**
  - **IDs.** All are IDENTITY or bigserial; `webhook_deliveries` uses app-generated UUIDs.
  - **Roles.** `user_entity_roles` stores ordinals: 0 admin, 1 client, 2 warehouse.
    This order is frozen.
  - **Optimistic locking.** `@Version` columns (products, which also drive the ETag;
    cart_items; coupons; the MFA tables; password_reset_token) are checked and incremented
    exactly as Hibernate does.
  - **Timestamps.** `LocalDateTime` columns are UTC `timestamp(6)`. On the wire they drop
    trailing zero fractions and carry no offset.
  - **V18 indexes.** V18 may skip its case-insensitive unique indexes, so the code must
    not rely on them.

## 4. Security and tokens (summary)

Full detail is in [data-config.md §3](docs/contract/data-config.md).

**JWT access tokens**
- RS256 with a base64 PKCS#8 key from `JWT_SIGNING_KEY`; a throwaway key per start when it is blank.
- The `kid` is the RFC 7638 thumbprint.
- Claims are `sub`, `ver` (token version), `iat`, `exp` (1 h) and `auth: [{"authority":"ROLE_X"}]`.
- JWKS is served only at `/internal/v1/jwks.json`, behind the service token.

**Refresh tokens**
- 43-char base64url values (UUIDs under `server`), stored as SHA-256 hex.
- Grouped in families with a 7-day lifetime; replaying a used token revokes the whole family.
- The revocation is committed before the 401 is sent.

**Passwords.** BCrypt strength 12 with the `$2a$` prefix. Rust crates default to `$2b$`,
so the prefix is set explicitly.

**MFA**
- TOTP: SHA1, 6 digits, 30 s, ±1 step, with replay protection.
- 8 recovery codes, each a selector plus a bcrypt verifier.
- Challenges allow 5 wrong attempts, and each failure is committed before the 401.
- Secrets are stored as `v2:` AES-GCM with a PBKDF2-SHA256 key (600k iterations). The
  retired format must still be readable.
- The otpauth URI keeps its query order and `%20` encoding.

**Rate limits.** Off by default. When on: fixed windows per key, checked after
validation, 429 with no headers.

**Error bodies.** The security filter writes a hand-made JSON text block, not Jackson
output. It is used for 401, URL-level 403, and the catch-all 500 and 503. A 403 from
`@PreAuthorize` is printed by Jackson instead.

## 5. Configuration and profiles (summary)

- **Profiles in use.** `local`, `docker`, `server`, `aitesters`, plus `demo` and `grpc`.
  Every property, env var and default is tabled in
  [data-config.md §2](docs/contract/data-config.md).
- **Property binding.** The port binds Spring's relaxed env-var names
  (`SPRING_DATASOURCE_URL` with a `jdbc:` URL, `APP_*`, `JWT_*`, and others). It parses
  Spring duration strings, applies profile defaults in the same order, and ignores
  unknown variables, as Spring does.
- **JVM flag.** It accepts and ignores the JVM `-Xmx…` argument that compose passes.
- **JSON formatting depends on the profile.** local, docker and server use Jackson's pretty
  printer: two-space indent, `"key" : value`, `[ a, b ]`. aitesters uses compact output.
  The port needs a serde_json `Formatter` that reproduces `DefaultPrettyPrinter`.
  `verify-docker.sh` greps for `"token" : "`, and production SSE chunks and email bodies
  are pretty-printed too.
- **Startup guards to reproduce.** No exposed reset token under `server` or `aitesters`;
  the aitesters outbox key; secure MFA and JWT settings; bootstrap-admin conflicts.
- **Seed data.** SetupData (5 demo users, 8 products, 6 orders, a cart, 4 coupons), plus
  BootstrapAdmin and BootstrapProducts, with the same idempotency rules.

## 6. Container contract

- **Port and user.** Port 4001 (gRPC on 9091), uid 10001.
- **Logs.** Writable `/app/logs`.
- **PID 1.** The binary runs as PID 1, because the smoke test reads `/proc/1/status`.
- **Healthcheck.** The compose healthchecks run bash `/dev/tcp`, so the distroless image
  carries bash the way `warehouse-service-rs` does. The alternative is an exec probe,
  which would mean changing awesome-localstack, and that is out of scope.
- **Metrics.** `/actuator/prometheus` stays anonymous and keeps the Micrometer metric
  names that the dashboards use.
- **Logs format.** ECS JSON logs in production.

## 7. Hard parts and chosen approach

| Area | Risk | Approach |
| --- | --- | --- |
| Broker publish | Java uses the Artemis core protocol and no Rust client speaks it. The relay depends on duplicate-detection ids, message group id, correlation id, long-typed `sequence` and `orderId`, transacted batches, and detecting the broker's duplicate rejection (the 3.25.2 fix). | Use `fe2o3-amqp` on 61616 like the siblings, setting `_AMQ_DUPL_ID`, the group id and typed application properties. Spike first: check what core JMS consumers (the Java services) and AMQP consumers (the Rust services) see. Run the stack's `verify-event-broker.sh` with the Rust image. |
| Event feed | Two different "sequence" values: the feed serves the commit-order `feed_position`, the broker carries the insert `sequence`. Every feed GET takes a write lock to assign positions. | Port `assignPositions` literally, with the same lock and SQL. |
| Traffic feed | The frontend uses a SockJS client (`trafficPage.tsx`). | Implement the SockJS endpoints the client uses (`/info`, the websocket transport, and xhr-streaming/polling if the client falls back to them), with a minimal STOMP 1.2 frame codec over axum WebSockets. |
| GraphQL | Parity means graphql-java's error texts and classifications, `errors` before `data`, and the 200/400 status split by Accept header (`application/graphql-response+json`). Depth is capped at 20 and complexity at 1000. | Use `async-graphql` for parsing, validation and execution, plus a response mapper that rewrites messages and `extensions.classification` into graphql-java's form. A side-by-side diff against the Java image covers every error class the e2e suite and the course's graphql branch use. |
| gRPC | Metadata admin-token auth also covers the health service; 64 KB message limit; reflection off. | `tonic` + `prost` with the same proto, an auth interceptor on every service, and `tonic-health`. |
| OpenAPI | 111 operations of springdoc output. Server URL rewriting depends on the request. | Capture `/v3/api-docs` from the 3.25.2 image under each profile and serve it as static JSON, keeping the request-dependent `servers` rewrite (warehouse-rs did the same). Serve Swagger UI from pinned static assets. |
| Ids and crypto | `UUID.nameUUIDFromBytes` (MD5, no namespace) is not `Uuid::new_v3`. The webhook secret encryption reuses the MFA encryptor. | Small dedicated functions, each tested against values produced by Java. |
| Money | `BigDecimal` scale matters on the wire, for example `40.00` against `40.0`. | `rust_decimal` with serde arbitrary precision, scales kept as stored. |

**Crates.**
- Web, async and JSON: axum 0.8, tokio, tower, serde, serde_json (`arbitrary_precision`, `preserve_order`).
- Database and data types: sqlx 0.8 (postgres, chrono, uuid, rust_decimal), rust_decimal, chrono, uuid.
- Auth and crypto: jsonwebtoken, rsa, bcrypt, the `aes-gcm`, `pbkdf2`, `hmac`, `sha1`, `sha2` and `md-5` crates, base64, rand.
- HTTP client: reqwest (warehouse calls, webhooks, Ollama).
- Broker: fe2o3-amqp.
- GraphQL and gRPC: async-graphql, tonic and prost.
- Tracing: tracing, tracing-subscriber, opentelemetry-otlp (the same settings as the siblings).

**Tooling.** The same as the sibling ports: edition 2024; `rust-toolchain.toml` 1.100;
clippy pedantic with `-D warnings`; `unsafe_code = "forbid"`; a cargo-chef Dockerfile on
`rust:1.100-trixie` with distroless `cc-debian13`; CI that runs fmt, clippy, tests
(Postgres in Docker), the image build and `native-smoke.sh`.

## 8. Slice plan

Each slice ends with fmt, clippy and tests green and one local commit. Every slice adds
its endpoints to a side-by-side parity harness. The harness replays the same requests
against the Java 3.25.2 image and the Rust build, each on its own disposable Postgres, on
ports 20000–20999, and diffs status, headers that matter and bodies. It is modelled on
`notification-service-rs/scripts/parity/run.py`.

| # | Slice | Contents | Done when |
| --- | --- | --- | --- |
| 0 | Skeleton (**done**) | Cargo setup, lints, `AGENTS.md`, CI, Dockerfile (bash, ignore `-Xmx`, PID 1); config and profile binding; Jackson-compatible JSON formatter; error shapes and the security filter text block; `X-Request-Id` and correlation; logging; actuator health and info; 404 and 405 | Health parity with Java; formatter unit tests against Java samples |
| 1 | Database (**done**) | `migrations/` copied byte for byte; Flyway-compatible runner with validation; `beforeMigrate`; hand-over tests in both directions | `flyway_schema_history` identical to Java's, row for row |
| 2 | Identity (**done**) | signup, signin, refresh, logout, me, users CRUD, right-to-be-forgotten (including the stale-JWT 500); JWT, kid and token_version; refresh families; BCrypt `$2a$`; rate limiting; seed and bootstrap data; service-token auth; `/internal/v1/jwks.json` | `native-smoke.sh` auth part passes; the course l20 user specs pass |
| 3 | MFA and password reset (**done**) | TOTP setup, confirm, challenge, recovery codes and disable; v2 secret encryption; password reset tokens; email events and their outbox; the `email` queue producer (AMQP 1.0) and the email retry job | MFA parity cases; a secret encrypted by Java decrypts in Rust |
| 4 | Catalog and inventory (**done**) | products (ETag/version), search criteria and errors, CSV import and export, admin inventory, reviews, wishlist, stock command outbox, warehouse ledger client, QR | Parity for the catalog; the l20 product and inventory specs pass |
| 5 | Cart and tenders (**done**) | cart, coupons, gift cards, loyalty, tax and currency | Parity for those endpoints |
| 6 | Orders and fulfilment (**done**) | checkout (idempotency keys), orders and status changes, reservations and their expiry job, payments, notifications from the payment service, refunds; `/internal/v1` for warehouse, payment and notification; the domain event feed with positions | The whole l20 gate passes against a Java-free stack in feed mode |
| 7 | Broker (**done**) | AMQP 1.0 relay (EventRelay with duplicate handling), reconnects (the `email` queue producer came with slice 3) | `verify-event-broker.sh` passes with the Rust image; Java and Rust consumers both accept the messages |
| 8 | Webhooks (**done**) | subscriptions, signing, the dispatcher and retries, delivery log, inbox, webhook rate limit | Webhook parity cases; the e2e webhook specs pass |
| 9 | Traffic (**done**) | capture filter, sanitizer and masking state, owner and session binding, the REST read API, retention job, SockJS and STOMP feed | The frontend traffic page works; the e2e traffic specs pass |
| 10 | Ollama proxy (**done**) | generate, chat, chat with tools, SSE framing (pretty-printed chunks), function calling against products, timeouts | Ollama parity against `ollama-mock-rs` |
| 11 | GraphQL (**done**) | schema, resolvers, auth, error mapping, depth and complexity limits, GraphiQL, GraphQL traffic capture | The e2e GraphQL specs and the course's graphql-branch specs pass |
| 12 | gRPC (**done**) | `awesome.inventory.v1` on 9091, auth, health | Java's gRPC integration expectations; the e2e gRPC specs pass |
| 13 | OpenAPI and metrics (**done**) | static `/v3/api-docs` per profile, Swagger UI, `/actuator/prometheus` with the Micrometer names | Document identical to Java's; the dashboards' metric names are present |
| 14 | Verification (**done**) | `native-smoke.sh` and `verify-docker.sh` against the Rust image; course gate `--lessons l20` with `COMPAT_BACKEND_IMAGE`; full e2e suite on project `backend-rs-e2e`, ports in the 20000–20999 range; broker verification | 190/190, 827/827 and both scripts pass, recorded in §10 |

Slices 2 to 6 come first because the gate and most of the e2e suite need them. Slices 7
to 12 are independent of each other after slice 6. Each slice runs at most one heavy
image build at a time, because Docker has a 16 GB VM.

## 9. Deliberate differences

Each difference is recorded here with a test.

| Area | Java | Rust | Why / test |
| --- | --- | --- | --- |
| Log lines | logger is the abbreviated Java class (`c.a.t.security.JwtTokenProvider`), thread `http-nio-4001-exec-1` | logger is the Rust module path (`backend_rs::routes`), thread `tokio-rt-worker` | Nothing parses them; the pattern, `[traceId,requestId]` and the ECS field names are kept (`logging::tests`). |
| Connection opening | Hikari waits 5 s for a pooled connection, the driver 30 s to open one | sqlx counts opening a connection against the same 5 s | sqlx has no separate login timeout; only a very slow database link behaves differently (`db::pool`). |
| Pool warm-up | Hikari `minimumIdle` = `maximumPoolSize` (10 connections opened at start and kept) | connections opened on demand (`min_connections(0)`), at most 10 | Not observable by clients; lower idle load (`db::pool`). |
| Flyway lock | `pg_try_advisory_xact_lock` polled per transaction | one session-level `pg_try_advisory_lock` around the whole run, retried like Flyway (50 retries, 1 s apart, then `Number of retries exceeded while attempting to acquire PostgreSQL advisory lock`) | Same key (77433833903597, observed in `pg_locks` during a Java start), so a Java and a Rust start still exclude each other (`concurrent_starts_migrate_once`, `a_held_lock_is_retried_then_refused`). |
| Flyway messages | Flyway's log lines and exception texts | the same first lines (`Successfully validated 29 migrations`, `Migration checksum mismatch for migration version N`, `Detected failed migration to version N`, ...) without Flyway's trailing help links | Only people read them (`tests/migrations.rs`). |
| JWT algorithms | jjwt verifies whatever RSA algorithm the header names (RS256/384/512, PS*) with the backend's public key | only `RS256` headers verify; anything else is 401 | Only the holder of the private key could sign another algorithm, and nobody does (`jwt::tests`). |
| Administrator actuator endpoints | `env`, `beans`, `conditions`, `configprops` (500 in 3.25.2), `loggers`, `mappings`, `metrics`, `scheduledtasks`, `threaddump`, `sbom`, `flyway`, `logfile` describe the JVM and the Spring context | 404 `Resource not found` for an administrator (anonymous 401 and non-admin 403 are unchanged); `GET /actuator` lists the same links as Java | They describe the Java runtime; no consumer reads them (parity `actuator-*`). |
| Lone surrogates in request JSON | Jackson keeps an escaped unpaired surrogate (`"\ud800"`); writing it as UTF-8 (database, bcrypt) turns it into `?` | the escape becomes `?` before binding | Same stored and compared values; only `@VisibleText` on a value made solely of lone surrogates differs (Java: invisible, Rust: `?`) (`body::tests`, parity `*-lone-surrogate*`). |
| Rate-limit keys | the remote address as Java prints it (`0:0:0:0:0:0:0:1`) | Rust's form (`::1`) | Only the name of a bucket; the counting is the same (parity `rl-*`). |
| Email domains | `IDN.toASCII` checks each label after punycode | labels are checked for length (63) as written; non-ASCII labels are not punycode-encoded first | Only a non-ASCII label close to 63 characters differs (`validation::tests`, parity `signup-email-*`). |
| Validation ties | Two fields failing with the same message (`must not be blank` on `password` and `code`) are printed in Hibernate Validator's hash-set order, which changes between requests for the same body | declaration order | The set has no stable order to reproduce; consumers compare these maps as maps (l20 `toEqual`). Parity cases compare them with sorted keys (`unordered_keys`). |
| `email` queue transport | Artemis core protocol (`JmsTemplate`, transacted session); message properties `__AMQ_CID`, `_AMQ_ROUTING_TYPE` | AMQP 1.0 (`fe2o3-amqp`) on the same acceptor; the broker adds `NATIVE_MESSAGE_ID`, `JMS_AMQP_*` | The consumer sees the same durable `TextMessage`, body and `_awesome_` property; the Java consumer image delivers both identically (`scripts/parity/email_broker.py`). A failed send stores Java's `Uncategorized exception occurred during JMS processing`; the client's detail is logged only. |
| Peer address of a reset request | `getRemoteAddr()` | the socket peer (or the forwarded address under the same rule) | Same value behind the same proxy; only where the process runs changes it (a host binary sees 127.0.0.1 where a container sees the bridge gateway). |
| Parity comparison (owner decision, 2026-11-30) | — | — | Consumers read values, not Jackson's layout: the harness compares JSON bodies by parsed value (key order, pretty printing and the text of equal numbers ignored, decimals exact) and `Allow` as a set; cases tagged `exact` (CSV export, QR PNGs) stay byte for byte (`scripts/parity/run.py`). |
| Product search 400 key order | `Map.copyOf` hash order (fixed in the native image) | insertion order (`minPrice, maxPrice, minRating, inStock, page, size, q, category, sort`) | No consumer reads key order (`search::tests`, parity `search-error-*`). |
| CSV import row errors | a row's violations in Hibernate Validator's hash-set order | declaration order (parse failures first) | Order within a row is not observed; parity sorts them (`sort_errors`). |
| `GET /api/v1/products/{id}` refused by `Accept` | 406 also carries the `ETag` | 406 without `ETag` | Nobody reads the tag of a 406. |
| `LocalDateTime` request fields (coupon validity, gift card expiry) | Jackson's `LocalDateTimeDeserializer`: ISO strings, also arrays like `[2026,12,1,10,0]` and a few lenient forms | ISO-8601 local date-time strings only (`2026-12-01T10:00[:00[.f]]`); anything else is `Must be a valid ISO-8601 date-time` | The frontend and the e2e suite send ISO strings; the error text is Java's (`body::tests`, parity `cart-coupon-create-bad-date`). |
| JSON text layout | Jackson's `DefaultPrettyPrinter` under `local`, `docker` and `server` (`"key" : value`, `[ 1 ]`, `{ }`), compact under `aitesters`; doubles as `Double.toString` (`1.0E7`); `\u001F` upper-case escapes | compact `serde_json` output in every profile (also the `email` queue payload and `email_event.payload`); doubles in `serde_json`'s form; decimals keep their scale | Every consumer parses JSON; the l20 course and e2e assert values, not layout (`json::tests`, parity compares by parsed value). |
| Configuration sources | Spring's relaxed binding accepts any property under several names (`SPRING_GRPC_SERVER_ADDRESS` and `GRPC_HOST`, `SECURITY_RATE_LIMIT_POLICIES_SIGNIN_IP_CAPACITY` and `SECURITY_RATE_LIMIT_SIGNIN_IP_CAPACITY`), resolves `${...}` placeholders inside values and reports bad values as binding failures | one variable per setting: the `${VAR:default}` name the YAML documents, otherwise the property's upper-case name; values are taken literally; profile defaults are tables keyed by those names; errors read `NAME=value: ...` | Every name the compose files, Ansible and the scripts pass is still read (checked against awesome-localstack, the e2e and course repos); only the unused alternative spellings are gone (`config::tests`, `config::properties::tests`). |
| Event broker transport | `JmsTemplate` (core protocol) sends each batch of up to 100 events in one transacted session; a duplicate id fails the transaction (`AMQ222059`) and the batch is resent one by one | AMQP 1.0 (`fe2o3-amqp`, as the sibling services) to the multicast address with the `topic` capability, each message settled by the broker before the next; the broker drops a duplicate id silently | Consumers see the same body, `type`, `eventId`, `sequence`, `orderId`, group (`_AMQ_GROUP_ID=order-N`), `_AMQ_DUPL_ID`, `JMSCorrelationID` and `traceparent`; the transport adds its own properties (`NATIVE_MESSAGE_ID`, `JMS_AMQP_*` instead of `__AMQ_CID`, `_AMQ_ROUTING_TYPE`) (`scripts/parity/event_broker.py`). |
| Webhook URL parsing | `java.net.URI` | the WHATWG parser (`url`), with the host taken as written for the messages | Every URL a consumer sends parses the same; only exotic forms differ (numeric IPv4 shorthands such as `0x7f.1` are refused either way: unresolvable in Java, loopback in Rust) (`webhooks::policy::tests`, parity `wh-create-*`). |
| Webhook HTTP client | a hand-written HTTP/1.1 client on a socket connected to the vetted address (8 KB header cap, SNI and host name verification by the JDK) | `reqwest` (rustls) pinned to the vetted addresses with `resolve_to_addrs`, no redirects, one deadline, 4 KB of the body read; `Request failed: <cause>` carries the client's text | Same targets and outcomes; only the wording of connection failures differs. Parity delivers to built-in inboxes only, so nothing leaves the machine. |
| Captured traffic headers | request header names as the client sent them (Tomcat keeps the case), response names as Spring set them | HTTP/1 header names arrive lower-cased in hyper, so both are stored in their conventional spelling (`Content-Type`, `X-Request-Id`, `X-XSS-Protection`) | Values and masking are the same; header names are case-insensitive (`traffic::tests`, parity `traffic-*`). |
| Captured response bodies | the bytes the client got, so the pretty-printed JSON of `local`, decoded with the response's charset (Tomcat's ISO-8859-1 when none is set) | the compact JSON Rust sends, decoded as UTF-8 | The stored text parses to the same value; only the `responseBody*Length` counts follow the layout (parity masks them). |
| Captured request bodies | what the handler read through `ContentCachingRequestWrapper` (nothing when it never read the body) | the body as sent, first `max-body-length` bytes | Only a body sent to an endpoint that ignores it is recorded in Rust and not in Java. |
| Live traffic feed transports | Spring's SockJS: WebSocket, xhr-streaming, xhr-polling, eventsource, iframes | `info`, the WebSocket transport and the raw WebSocket | The frontend's `sockjs-client` opens the WebSocket transport in every supported browser; the gateway proxies the upgrade (`scripts/parity/traffic_feed.mjs`). |
| Ollama streams | Spring writes each chunk as `data:` lines of Jackson's pretty-printed JSON under `local` (one `data:` per text line), and a tool result's `content` is pretty-printed JSON text | one compact `data:<json>` line per chunk; tool results compact; the error body of unreadable JSON (`Invalid JSON format: ...`) carries the Rust binder's detail instead of Jackson's exception text | SSE parsers join data lines to the same JSON, and the course parses tool results with `JSON.parse`; status, field names, values and the chunk sequence are the same (parity `ollama-*`). |
| Item order inside an order | `order_items` rows in the order the database plan returns them: the fetch join (`orders LEFT JOIN order_items LEFT JOIN products`, no `ORDER BY`) for order reads, the lazy collection for orders loaded by id | the same two query shapes (one order bound as `o.id = $1`, several as `= ANY`), so a single order reads in Java's order; for a page of several orders the plan can still pick another join order | The list carries ids; no consumer depends on the position of an item. Parity compares pages with items sorted (`unordered_page`), single orders exactly. |
| Path variables with a dot (`/api/v1/products/1.5`) | Spring adds `Content-Disposition: inline;filename=f.txt` (RFD protection) to the 400 | no such header | Same status and body; the header is not read. |
| Prometheus meters | everything Micrometer binds: JVM (memory, GC, threads, classes, buffers), Tomcat, executors, scheduled tasks, Spring Security and Spring Data observations, HikariCP timers, disk space, application start times, the long-task `*_active_seconds` timers | the meters with a meaning outside the JVM: `http_server_requests_seconds` (same labels; `exception` and `error` always `none`, as Java's handled errors), the GraphQL request and data-fetcher timers, process and system CPU, files and load (Linux), uptime and start time, `logback_events_total` (counted from the log events), the pool gauges (`hikaricp_connections*`, `jdbc_connections*` from sqlx), and every application meter (`events_relay_*`, `traffic_*`, `security_rate_limit_*_total`, `password_reset_*_total`) | The Grafana JVM panels have no Rust equivalent and stay empty; the HTTP, pool, process and application panels read the same names and labels. A request refused by Spring Security after the handler mapping is labelled with its pattern in Java and `UNKNOWN` in Rust. |
| Container healthcheck | `bash` probe of `/actuator/health` | the same `bash` probe: the image copies `bash` into distroless because the Compose files run that command | The sibling Rust services use a built-in `healthcheck` subcommand; switch when the Compose probe for the backend changes. |
| Swagger UI definitions | `swagger-config` lists backend JSON, backend YAML, "Payment service" and "Warehouse service" | the same four plus "Notification service" (`/notification/v3/api-docs`, routed by the gateway) | notification-service publishes its OpenAPI document behind the gateway, but Java never listed it, so the explorer missed one of the APIs (golden `swagger-config` answers edited). |
| Swagger UI under `/webjars/swagger-ui/` | the raw webjar (petstore initializer) | not served (404) | Nothing links to it; `/swagger-ui/index.html` is the documented entry. |
| gRPC server | grpc-java under Spring gRPC: interceptors (traffic, then authentication) run before the message is read; `spring.grpc.server.reflection.enabled` could turn on reflection behind the same authentication (the image fixes it off) | tonic: authentication and the 64 KiB check run in the handler after tonic decodes the message (its own limit raised to 4 MiB so the check answers with grpc-java's `RESOURCE_EXHAUSTED` text); no reflection service (`UNIMPLEMENTED`, as with Java's setting) | Same status codes and descriptions for every case in `95-grpc.json`, including the oversized message with and without a token; only a message over 4 MiB is refused by tonic before authentication (`OUT_OF_RANGE`). |
| GraphQL engine | graphql-java under Spring for GraphQL | async-graphql's dynamic schema behind the same transport; parse, validation, coercion, selection and limit errors are rewritten into graphql-java's texts, classifications and locations (`graphql::errors`), and `__schema`/`__type` are answered from Java's captured introspection (`graphql/introspection.json`) | The consumer-visible results are the same for every case in `90-graphql.json` (263 checks). Validation messages of rules no case exercises fall back to async-graphql's wording with the `ValidationError` classification; when one document breaks several rules, graphql-java may list more errors than async-graphql (which stops at the first failing rule group). |
| GraphQL traffic summary | `ProtocolDetails` written by the indenting mapper | the same text (`json::to_jackson_pretty`), lengths included | The stored `responseBody` and its length match (parity `gql-traffic-db`). |
| `GraphQL` media types | Spring's content negotiation | the same answers for the cases observed (JSON by default and for wildcards, `application/graphql-response+json` by quality, 415 with `Accept: application/json` for anything else, 406 for an unparseable `Accept`, Spring's 415 page for an unparseable `Content-Type`) | Rarer `Accept` combinations (several entries with equal quality and parameters) may pick the other JSON type (parity `gql-accept-*`, `gql-ct-*`). |

Not ported: the Logbook request/response log lines.

**List order.** `GET /api/v1/users` has no `ORDER BY` in Java (`findAll`), so both sides
return the table's physical order, and both only rewrite a row when a value changes
(Hibernate's dirty checking). Physical order still depends on each server's page usage (free
space, pruning on reads), so the parity harness compares these lists sorted by id
(`"unordered"`). A cart's items (`cart_items` read without `ORDER BY` on both sides) are
compared sorted by product id for the same reason, also inside captured traffic bodies.

## 10. Verification results

### Slice 0 (2026-11-29)

- `cargo test`: 46 unit tests and 7 in-process HTTP tests (health against a disposable
  `postgres:16.14`, DOWN with 503 against an unreachable one).
- Parity harness `scripts/parity/run.py`, 59 cases × profiles `local` and `aitesters`:
  **118/118 identical** against `bc90224a5839` (status, the security/CORS/`Allow`/`Connection`
  headers, `X-Request-Id` echoed or generated, body bytes with the `/error` timestamp masked),
  with the binary and with the image (`RUST_IMAGE=backend-rs:local`, local: 59/59).
- Image: health via the Compose `bash /dev/tcp` probe 200, Docker `HEALTHCHECK` healthy, PID 1
  is `/app/backend` (RSS 5 MB idle), uid 10001, `/app/logs/application.log` written, `-Xmx256m`
  ignored, `docker stop` exits 0 after the graceful-shutdown message.

What the Java image showed (all now in tests):

- **Jackson 3 pretty printing is byte-identical to Jackson 2's `DefaultPrettyPrinter`**:
  `"key" : value`, two spaces per *object* level (arrays do not indent), arrays inline
  (`[ "ROLE_ADMIN" ]`, `[ {` … `} ]`), empty `{ }` and `[ ]`, `\n`, no trailing newline.
  Escapes: only `"`, `\\` and controls (`\b \t \n \f \r`, others `\u00XX` upper-case hex);
  `/`, DEL, U+2028 and non-ASCII stay raw. The actuator is always compact.
- **`server.error.include-message: always` has no effect** (Boot 4): the `/error` body is
  always `{"timestamp","status","error","path"}`, the timestamp with milliseconds.
- **Profiles**: `SPRING_PROFILES_INCLUDE` comes before `SPRING_PROFILES_ACTIVE`
  (`"demo", "grpc", "local"` for include `demo,grpc` + active `local`); a later profile wins.
- **Request rejection layers**: Tomcat (HTML 400, no `X-Request-Id`: bytes outside
  `0x21..0x7E`, `"<>[\]^`{|}`, bad `%`, `%2F`, `%5C`, `%00`; `CONNECT` 501); `TRACE` 405
  `Allow: OPTIONS`; `StrictHttpFirewall` 400 `/error` body without security headers (`//`, dot
  segments, `;`, `%2e`, `%25`, `%3b`, `%0a`, `%0d`, `%e2%80%a8/9`, methods other than the seven
  standard ones); after authorization an invalid query escape is the filter's 500 text block.
  Tomcat adds `Connection: close` to 400, 408, 411, 413, 414, 500, 501 and 503.
- **405 `Allow` is the union over every mapping whose pattern matches, in handler-method
  registration order**: `PATCH /api/v1/users/signin` gives `Allow: GET,POST,PUT,DELETE`
  because `/{username}` (GET, PUT, DELETE) matches too. `OPTIONS` answers 200 with
  `Allow: GET,HEAD,OPTIONS` and an empty `Accept-Patch`. A public path that is not mapped is
  404 `Resource not found` (Jackson); a non-public one is 401 first.
- Health: DB down → 503 `{"groups":["liveness","readiness"],"status":"DOWN"}` after the 5 s
  pool timeout; `/liveness` and `/readiness` stay UP; `/actuator/health/db` is an empty 404.
- ECS lines: `@timestamp` (nanoseconds), `log`, `process`, `service: {"node": {}}`, `message`,
  then `traceId`, `spanId`, `requestId`, then `ecs`. The file log stays in the base pattern.

### Slice 1 (2026-11-29)

- `migrations/`: V1..V29 and `beforeMigrate.sql` byte-identical to v3.25.2 (`cmp`); checksums
  equal the table in data-config.md 1.3 (`flyway::tests`).
- `cargo test`: 52 unit, 7 HTTP and 7 migration tests (fresh database: 29 rows, 41 tables, a
  second start is a no-op; legacy V1 schema baselined; non-empty schema without
  baseline-on-migrate refused; checksum mismatch, failed row and missing lower version
  refused; a V30 from a newer backend accepted; a failing migration rolled back without a
  history row; two concurrent starts migrate once).
- `scripts/parity/run.py --schema`, binary and image (`RUST_IMAGE=backend-rs:local`, profiles
  local and aitesters): **126/126 identical**: the 118 HTTP cases plus
  - `flyway_schema_history` row for row (rank, version, description, type, script, checksum,
    installed_by, success; 29 rows) after a fresh start of each;
  - `pg_dump --schema-only` identical (2206 lines, history table included);
  - hand-over: Java started on the Rust-migrated database and Rust on the Java-migrated one,
    both healthy, Java logged `Successfully validated 29 migrations`, neither history changed;
  - legacy baseline: a database holding V1's tables without history, started by each side,
    gives the same `<< Flyway Baseline >>` row at rank 1 plus V2..V29 and the same schema.
- Flyway order on the Java image: validate, create history (with baseline if the schema has
  objects), `beforeMigrate` callback, then the migrations; the Java image starts with only a
  PostgreSQL (profile `local`, no broker, warehouse or Ollama needed).
- Not run yet: the Java repo's `scripts/native-smoke.sh` (it signs in from its first phase, so
  it needs slice 2; it also names its containers `native-smoke-*`, outside this repo's prefix).
- Fixed on the way: a per-layer `EnvFilter` on both log outputs dropped random lines; one global
  filter now (seen as missing Flyway lines in the parity logs).

### Slice 2 (2026-11-30)

- `cargo test`: 72 unit, 7 HTTP, 5 identity (`tests/auth.rs`: seeded sign-in, rotation and
  replay, logout revocation, stale token on a public endpoint, the deleted-user 500 on three
  paths, validation order and both 403 printers, the 429 after validation, the service-token
  guard) and 7 migration tests.
- Parity harness (`scripts/parity/cases/10-users.json`, 360 cases, plus `--seed` and
  `--cross`), binary against `bc90224a5839`: **1258/1258 identical** over five runs (with
  the image, `RUST_IMAGE=backend-rs:local`, local: 401/401):
  - `local` 401, `aitesters` 401 and `local+server` 412 (the compatibility stack's
    profiles: UUID refresh tokens, legacy public traffic): every endpoint of the slice
    anonymous, as client, admin and warehouse, with garbage, unsigned, HS256, empty, stale
    (after logout) and deleted-user tokens; malformed, empty, `null`, whitespace, array,
    number, string, trailing-garbage and BOM bodies; wrong JSON types and duplicate keys;
    explicit nulls; unknown fields; every content-type and `Accept` variant; the 405 `Allow`
    of each users path; CORS preflights and simple requests (allowed, refused, same origin,
    trailing slash, method and header lists, `/internal`); the service-token guard
    (missing, wrong, empty, other caller, `//`, `;`, dot segments, `TRACE`); the logout
    filter; the actuator discovery document; refresh-token rows after rotation and replay;
  - `local:ratelimit` 27 (low capacities: invalid bodies not counted, the per-ip,
    per-username and ip+username order, case-insensitive username buckets, untrusted
    `X-Forwarded-For`, 429 without headers);
  - seeding (`--seed`, 10 tables per run): `app_user` (bcrypt `$2a$12$`), roles, the 8
    products, 6 orders, order items, the cart, the 4 coupons with their relative validity,
    the 8 `INITIAL_STOCK` commands, `traffic_masking_state` and every sequence;
  - cross-checks (`--cross`, a `local:sharedkey` run with one `JWT_SIGNING_KEY` with MIME
    line breaks on both sides, its 10 seed checks plus 7): identical JWK
    sets; a Java token accepted by Rust and a Rust token by Java; a Java bcrypt hash signs in
    on Rust; a Java refresh-token row rotates on Rust, and its replay revokes the family.
- AI Testers course l20 (`641551c`, unchanged snapshot without `.env`), `tests/api/users`
  and `tests/api/admin/users` against two Rust backends (`local,server`, the compatibility
  stack's environment and rate-limit capacities) on 20301/20302: **54 passed, 29 failed**.
  Every failure is slice 3: the 23 `2fa/*` specs that need the MFA endpoints, the 5
  password forgot/reset specs and the email-events 200 (it waits for a password-reset email).
  All sign-up, sign-in, refresh, logout, me, directory, profile edit, admin delete,
  right-to-be-forgotten and prompt specs pass, as do the 2FA 401-without-JWT specs.
- `native-smoke.sh`'s production-profile auth checks, run by hand against the image
  (`docker,server`, bootstrap admin and products): admin sign-in with a UUID refresh token,
  signup validation, strict JSON types, the identity report, logout revoking the access token;
  8 products and 8 pending stock commands; RSS 10 MiB. The script itself needs slices 4-10
  (Ollama, GraphQL, QR, checkout).

What the Java image showed (all now in tests or parity cases):

- **Filter order.** `ServiceTokenFilter` runs before Spring Security's firewall, but only when
  both the decoded, dot-segment-free path (servlet mapping) and the raw path are internal:
  `/internal//x` is 401 without a token, `/internal/../api/x` is the firewall's 400. Its
  early answers carry no security headers. Then CORS (before any token), then Spring
  Security's default `LogoutFilter`, still enabled: GET, POST, PUT and DELETE `/logout`
  redirect 302 to `http://<host>/login?logout`, even with a stale token.
- **CORS.** A refused origin, method or preflight header list is 403 `Invalid CORS request`
  without a content type; the allowed subset of requested headers is echoed; a same-origin
  preflight is an empty 200; `HEAD` with an allowed origin is refused (not in the method
  list).
- **Bodies.** No content type with an empty body is "required", with a body 415
  `application/octet-stream`; an unparsable content type 415 `(none)`; `*/*` and
  `application/*` are 400 `{"error":"Content-Type cannot contain wildcard type '*'"}`
  (`subtype`); a UTF-8 BOM is skipped; binding stops at the first mistyped field in document
  order. Success bodies follow `Accept` (`application/problem+json`,
  `application/json;charset=UTF-8` are echoed as the content type; `text/html` is 406);
  error bodies ignore it.
- **Tokens.** A valid signature whose subject is gone is the 500 on every path, including
  `/actuator/health` and `/internal/**` behind a valid service token. Sign-in matches the
  username case-insensitively when unambiguous and returns the stored one.

### Slice 3 (2026-11-30)

- `cargo test`: 89 unit (crypto against Spring Security 7.1.2 and v3.25.2 ciphertexts, TOTP
  against RFC 6238 and the Java image, otp-java URI vectors, ten QR PNGs byte-identical to the
  Java image's, recovery codes, reset links, email payloads, routing rules), 2 MFA/reset
  end-to-end tests (`tests/mfa.rs`) plus the earlier identity, HTTP and migration tests.
- Parity harness, binary against `bc90224a5839`, case files `10-users.json` and
  `20-mfa-reset-email.json` (generated by `scripts/parity/gen/mfa_cases.py`): **2548/2548 identical** (`--seed --cross`): `local` 688, `aitesters` 612, `local+server` 623,
  `docker` 612, `local:ratelimit` 27, `local:mfaratelimit` 19, `local:emailretry` 20,
  `local:sharedkey` 10 seed checks plus 13 cross-checks:
  - every MFA endpoint and error path (validation, wrong types, 401/406/405/OPTIONS, 409/410,
    422 before the MFA state, replayed TOTP steps, recovery codes as factors, superseded and
    consumed challenges, five failed attempts committed, setup expiry, a 406 setup that still
    replaced the secret), password forgot/reset (enumeration-safe answers, email and username
    identifiers, expired/used/unknown tokens, token version, refresh-token deletion), the
    email endpoint (enum ordinals, map values, GENERIC-only rule), the outbox (key, 404,
    403), with `mfa_credential`, `mfa_recovery_code`, `mfa_challenge`, `password_reset_token`,
    `refresh_token` and `email_event` rows (payload, ids, destination) compared;
  - variants `local:mfaratelimit` (MFA user/ip, forgot identifier, reset ip, email user) and
    `local:emailretry` (the retry job every second: stale QUEUED, due and not-due FAILED,
    exhausted, the outbox contents);
  - cross-checks (`--cross`): a Java v2 secret, a retired `Encryptors.delux` secret, a Java
    challenge and a Java recovery code used in Rust; a Rust secret used in Java; the Rust setup
    QR PNG equals Java's PNG for the same otpauth URI (also with the image).
- With the image built at `fe4589c` (`RUST_IMAGE=backend-rs:local`, `aitesters` and `--cross`):
  615/615, including the QR bytes produced by the statically linked zlib on Linux.
- `scripts/parity/email_broker.py` (Artemis 2.55.0, the Java consumer image 3.6.0, Mailpit),
  `docker` profile, binary and image: 6/6. Both backends put a durable TextMessage with the
  same pretty JSON body and `_awesome_` on queue `email`; the consumer delivered both with the
  same text; with the broker down both events became FAILED with the same reason.
- AI Testers course l20 at the clean snapshot, `tests/api/users`, `tests/api/admin/users` and
  `tests/api/email` against two Rust backends (`local,server` and `local`, the compatibility
  stack's environment and rate-limit capacities) on 20301/20302: **86 passed, 0 failed**
  (slice 2: 54 passed, 29 failed in this scope).

What the Java image showed (all now in tests or parity cases):

- The otpauth URI with an empty issuer keeps the `:` (`otpauth://totp/:client?...&issuer=&...`).
- The reset-email properties print in the image's `Map.of` order (`expiresInMinutes`,
  `resetLink`, `username`); an email's `properties` from a request keep their order, the last
  duplicate wins, a missing map prints `{ }`.
- An expired reset token is deleted and then restored by the rollback; a 406 does not undo the
  setup's new secret; the five failed challenge attempts survive the 401s.
- A `/error` 404 (the outbox under `docker`) answers `Accept: text/html` with Spring Boot's
  Whitelabel page (`text/html;charset=UTF-8`, `Content-Language: en-US`), JSON otherwise.
- Hibernate's `@Version`: one increment per flush of a changed row (setup, confirm, each
  accepted TOTP step, each used recovery code, each challenge update).

Found on the way: under `docker` (no seeded `client`, so an empty bearer token is anonymous)
`GET /api/v1/users/signin` reached the `{username}` handler, which used the principal before
looking the user up (500 instead of Java's 404); fixed. The harness now also runs `docker`
(bootstrap admin, the `jms` transport without a broker).

Review fixes made before this slice's endpoints (commits `b9abaa4`..`03c4cfb`): routes declared
with their access rule (`routing`), a protocol-neutral `DomainError`, handler panics as the
filter's 500, `pub(crate)` visibility, no reliance on serde_json's private number key, a
bounded Flyway lock wait, Flyway validation of dotted versions, secrets redacted in `Debug`,
database tests failing under `CI`, the pool comment. Full parity after them: 1258/1258.

### Slice 4 (2026-11-30)

- `cargo test`: 103 unit tests (Java `BigDecimal` parsing, `toString` and scale-sensitive
  equality; Spring's number, boolean and enum conversions; `@HttpUrl` against `java.net.URI`
  cases; ETag matching; CSV codec and multipart; search criteria; ledger replies) and a catalog
  end-to-end test (`tests/catalog.rs`, with an in-process stand-in for the stock ledger:
  `INITIAL_STOCK` sent before the 201, ETag/304/412, a stock change through the ledger, admin
  adjustment, inventory threshold error, search errors, wishlist 201/200 and `/error` 404, the
  empty-body delete 404), plus the earlier identity, MFA, HTTP and migration tests.
- Parity harness, binary against `bc90224a5839`, with the owner's comparison rule of
  2026-11-30 (JSON by parsed value; `scripts/parity/run.py`, committed on its own first, all
  slice 2-3 cases still identical): case files `10-users.json`, `20-mfa-reset-email.json` and
  the new `30-catalog.json` (294 cases, generated by `scripts/parity/gen/catalog_cases.py`),
  profiles `local`, `aitesters`, `local+server`, `docker`, `local:ratelimit`,
  `local:mfaratelimit`, `local:emailretry` and `local:sharedkey` (`--seed --cross`):
  **3684 checks, 3676 identical, 8 allowed differences** (two cases × four profiles, §9), no
  failure. Each side talks to its own deterministic stock ledger (`scripts/parity/warehouse_mock.py`,
  ports 20105/20106); `ledger` cases compare the calls each backend made (method, path, body,
  bearer token, `X-Request-Id`, `traceparent`), `ledger_mode` cases make the ledger answer 500,
  garbage, 409 without a message or 401. Covered: product list/get/create/update/delete with
  ETags (`If-None-Match` and `If-Match` variants), wrong JSON types, `@HttpUrl` cases, stock
  changes through the ledger and with it down, the outbox rows (`INITIAL_STOCK` and `DELETE`,
  superseded commands, attempts, last errors), search (every sort, filters, facets, every error),
  admin inventory (filters, clamps, threshold and enum errors, adjustments with idempotent
  replay, conflicts, ledger failures, movements and their empty page), reviews (eligibility from
  a delivered order, validation, moderation, summary, `/error` 404s), the wishlist, CSV export
  and import (dry run, row and header errors, malformed files, updates through the ledger,
  multipart errors), QR (PNG bytes, `Accept` 406 before and after validation, 415, too long),
  and `/internal/v1/inventory/export` and `/levels` (which warehouse-service needs before it
  turns ready).
- AI Testers course l20 at the clean snapshot, `tests/api/products`, `tests/api/admin/products`,
  `tests/api/admin/inventory`, `tests/api/qr`, `tests/api/users`, `tests/api/admin/users` and
  `tests/api/email` against two Rust backends (`local,server` on 20301 and `local` on 20302, the
  compatibility stack's environment), each with its own `warehouse-service-rs` 1.1.0
  (`fb09157257e9`, ports 20321/20322, schema `warehouse` in the backend's disposable database):
  **126 passed, 1 failed**. The failure is `product-id-movements` "records order deduction and
  cancellation restoration", whose `disposableOrder` fixture needs the cart (slice 5) and
  orders (slice 6).

What the Java image showed (all now in tests or parity cases):

- Hibernate's dirty check compares a price with its scale: `PUT {"price":10.0}` on a stored
  `10.00` writes the row and bumps the version (ETag); `12.50` on `12.50` does not. The response
  shows the request's value (`1E+1`, `12.5`) while the column stores two decimals.
- Product timestamps in a create or update response are the entity's in-memory values at
  microsecond precision, taken one after the other (`createdAt` and `updatedAt` differ).
- A 304 carries the `ETag` but no cache headers (Spring Security does not add them to a 304).
- JSON binding: an `int` field rejects floats (`1.0`, `1e0`), strings and booleans; a number
  beyond `int` is `Malformed JSON request body`; `""` is null for numbers, booleans and UUIDs but
  an error for enums; booleans accept any JSON integer and `"true"`; enums accept the ordinal as
  a number or a digit string.
- Product search's 400 map is `Map.copyOf` (hash order fixed in the native image); not
  reproduced (§9).
- Stock commands travel over HTTP (`StockLedgerClient`, `PUT`/`DELETE
  /internal/v1/stock/items/{id}`), not the broker; the dispatcher (after commit, before a create
  response, every `WAREHOUSE_STOCK_COMMANDS_RETRY_INTERVAL`) is therefore part of this slice, and
  the seeded `INITIAL_STOCK` commands are sent at start-up as in Java.
- warehouse-service-rs stays `IMPORTING` (503 on every stock call) until the backend serves
  `/internal/v1/inventory/export`, so that endpoint and `/levels` came with this slice.

### Slice 5 (2026-11-30)

- Written in this session without a subagent, under the owner's parity rule (values, not
  Jackson's bytes). Money uses `rust_decimal` with BigDecimal's `setScale`/`divide` HALF_UP
  (`src/money.rs`) and prints as JSON numbers with their scale.
- `cargo test`: unit tests for the cart summary shape, coupon pricing, the tender split, points
  and tiers, the country resolver, VAT breakdown, currency amounts and codes, gift card codes,
  and the `Long` and `LocalDateTime` body binders.
- Parity harness, binary against `bc90224a5839`, case file `40-cart.json` (168 cases, generated
  by `scripts/parity/gen/cart_cases.py`), profiles `local`, `aitesters`, `local+server` and
  `docker`: **672/672 identical**. Covered: cart lines (validation, unknown product, stock 409s,
  quantity 0 deletes, price-change flags, version rows), coupons (admin CRUD and validation,
  percentage and window rules, duplicate codes, applying, minimum order, future and inactive
  coupons in the cart, delete), gift cards (issue validation and recipients, list filters and
  the `ErrorDto` for bad parameters, get with ledger, disable, lookup, applying, disabled cards
  in the cart), loyalty (empty account, ledger paging, points validation, insufficient balance,
  capped redemption, removal), VAT (codes and names, admin upsert 201/200, UK alias, tax preview
  with zero rate and empty cart) and currencies (conversion rules and errors, admin upsert, USD
  base rule). Gift card codes are random per side; the harness normalises them.
- Java detail matched: Hibernate writes a cart line (and bumps its version) only when the
  quantity or price changed.
- AI Testers course l20 at the clean snapshot, `tests/api/cart` plus the slice 2-4 scope
  (`products`, `admin/products`, `admin/inventory`, `qr`, `users`, `admin/users`, `email`),
  same setup as slice 4: **142 passed, 1 failed**. The failure is still `product-id-movements`
  "records order deduction and cancellation restoration"; its fixture now gets past the cart
  and stops at `POST /api/v1/orders` (404, slice 6).

### Slice 6 (2026-11-30)

- Written in this session without a subagent. New modules: `orders` (checkout saga, lifecycle,
  synchronous listeners, payments and refunds, the internal order API), `events` (recording,
  feed positions, the internal feed and its retention job), `notifications` (renderer, feed
  recorder, email delivery after commit, back-in-stock). Java's `AFTER_COMMIT` listeners are
  `events::Effects`, run by the caller after its commit; the synchronous `@EventListener`s run
  inside `events::publish` in Spring's component-scan order (payment before tender).
- Seams closed: checkout spends the cart's coupon, gift card and points; cancellations and
  refunds restore them and revoke earned points; paid orders earn points after commit and email
  `LOYALTY_POINTS_EARNED`; `GIFT_CARD_ISSUED`, `PAYMENT_RECEIVED`, `PAYMENT_FAILED`, the
  warehouse templates and back-in-stock notifications go out as emails or, with
  `notifications.delivery=feed`, as `notification.requested` events; right-to-be-forgotten and
  the admin delete cancel open orders first (stock restore and card refund events);
  `GET /internal/v1/products`.
- Found by the l20 run: Hibernate's `PESSIMISTIC_WRITE` on PostgreSQL is `FOR NO KEY UPDATE`.
  With plain `FOR UPDATE`, concurrent checkouts of one product deadlocked (the `order_items`
  insert takes `FOR KEY SHARE` on the product, the projection then locks it), and the saga
  retried until `409 Cart changed during checkout`. Every lock Java takes through JPA now uses
  `FOR NO KEY UPDATE`.
- `cargo test`: unit tests for the payload format, feed parameters, the request hash and
  patterns, status and fulfilment transitions, the signature verifier, payment result binding
  and the email texts.
- Parity harness, binary against `bc90224a5839`, case file `50-orders.json` (generated by
  `scripts/parity/gen/order_cases.py`), profile `local` (the only one with service tokens and a
  payment secret): **183/183 identical** before the four `/internal/v1/products` cases were
  added. Covered: checkout validation, idempotency keys (replay with `Idempotent-Replayed`,
  other address 409, bad keys), projection 409, ledger 503 with the abandoned release, the
  ledger calls each side made, order reads and pages, status changes (root enum bodies,
  forward-only rules, fulfilment block), coupon redemption and release, VAT, a fully tendered
  order paid after commit, payment results (signature, malformed and invalid bodies, 422 amount,
  capture, replay, failure), the internal order API (ids, pages, by-reservation, fulfilment
  steps, warehouse cancel, refunds with replays and limits), reservation expiry through the admin
  time control, warehouse notifications, the event feed (parameters, paging, type filters, each
  caller) and the database rows behind them (`domain_events` sequence and payloads, orders, items,
  idempotency keys, payments, notifications, card refunds, refunds, coupons, loyalty and gift
  card ledgers, claims, emails, product projection), and erasure of a user with an open order.
  The harness gained `sign` (an `X-Payment-Signature` per side), reservations in the warehouse
  mock and row-level diffs for database cases.
- AI Testers course l20 at the clean snapshot, every spec, same setup as slice 4: **178 passed,
  12 failed**. All failures belong to later slices: `ollama` (7, slice 10), `openapi` (2, slice
  13) and `traffic` (3, slice 9). The order specs and the inventory movements spec pass.

### Slice 7 (2026-11-30)

- `src/relay.rs`: the outbox relay of `events.transport=broker` (batches of 100 in sequence order,
  at most 20 per run, stale rows past `events.broker.max-age` marked without sending, backoff from
  1 s to 30 s with one log line per outage, a `publish <type>` producer span per event). The
  pending count is kept for `events_relay_pending` (slice 13).
- `scripts/parity/event_broker.py`: Artemis 2.55.0 with awesome-localstack's
  `artemis/commerce-events.properties`, the Java image relaying to `awesome.commerce.events` and
  the Rust binary to `aitesters.commerce.events`, the same story on both (checkout, signed
  capture, cancel): **9/9**. Every event published; the three consumer queues of each address
  hold the same messages (body, type, event id, sequence, order id, group, duplicate id,
  correlation id, traceparent); with the broker stopped a checkout still answers 201 and its
  events wait, then drain once the broker is back.

### Slice 8 (2026-11-30)

- `src/webhooks`: subscriptions (CRUD, rotation, limits, events normalised), inboxes, the SSRF
  guard, signing, deliveries (claim with a lease, outcome, backoff, auto-disable), test pings,
  redelivery, the delivery log, the admin list, the retry job, the notification-service export
  and the after-commit fan-out of committed commerce events. Secrets are encrypted with the MFA
  key like Java's, so either side reads the other's rows.
- Parity harness, `60-webhooks.json` (generated by `scripts/parity/gen/webhook_cases.py`), profile
  `local`: **96/96 identical**. Covered: every validation and SSRF refusal message (inboxes of
  other users, schemes, credentials, internal names, single labels, private, loopback,
  link-local, IPv4-mapped IPv6, ports, length), CRUD with ownership 403/404, rotation, test pings
  into an inbox and the stored request, the delivery log (pages, status filter, bad UUIDs),
  redelivery, an order's `order.created` and `order.cancelled` delivered after commit, disabled
  subscriptions, a deleted inbox (refused for good), the subscription and inbox limits, the admin
  list, the export and the rows behind them.
- The full parity regression (all case files, every profile, `--seed --cross`) after slices 6-8:
  3467/3475 before the multi-order item-order cases were compared by item id, the rest being the
  6 recorded differences.

### Slice 9 (2026-11-30)

- `src/traffic`: the capture in the pipeline (requests a handler answered, not internal, excluded,
  refused or unmatched), the sanitizer with Java's patterns, the buffered persistence (flush every
  `persistence-flush-interval`, and before every read), session owners (bound on the first
  authenticated record; the sign-in is recorded as the signed-in user's), the read API with both
  visibility models (owner only, and legacy public access), retention, the start-up history
  masking, and the live feed (`SockJS` WebSocket transport with STOMP).
- Parity harness, `70-traffic.json` (generated by `scripts/parity/gen/traffic_cases.py`), profiles
  `local` (owner-only) and `local+server` (legacy public access, emails masked): **84/84
  identical**. Covered: what is and is not captured (401, 404, internal), masking of passwords,
  query secrets, gift card paths and emails, the cookie session, every filter and its errors,
  paging, other users' sessions, anonymous readers, entries by correlation id, the stored rows
  and the session owners.
- `scripts/parity/traffic_feed.mjs` against both backends: **5/5** (SockJS info, CONNECT,
  SUBSCRIBE and the MESSAGE of a request in the session; refusals without a token, for a foreign
  topic and for a session bound to another user).

### Slice 10 (2026-11-30)

- `src/ollama`: generate, chat and function-calling chat as server-sent events from Ollama's NDJSON,
  the user's system and tool prompts first, the backend tools (`get_product_snapshot`,
  `list_products` with the leaked-markup repair), the tool definitions, upstream errors passed
  through with their status, and the Ollama advice's 400 body.
- Parity harness, `80-ollama.json` (generated by `scripts/parity/gen/ollama_cases.py`) with
  `ollama-mock-rs` (`ee7f04672ea8`) started by the harness for both sides, profile `local`:
  **23/23 identical** (event by event, including the two validation getters Jackson writes on
  every message). Covered: generate (with think and options), chat (history, prompt
  replacement), the tool loop for list and snapshot, every validation message, unknown models
  (404 passed through), anonymous callers.

### Slice 11 (2026-11-30)

- `src/graphql`: the commerce schema (`commerce.graphqls`) as an async-graphql dynamic schema,
  the query and mutation resolvers over the REST services (access as `CommerceAccess`, validation
  as `validated(...)`, failures classified as `CommerceGraphQlConfig`), the depth (20) and
  complexity (1000) limits measured as graphql-java does (fragments expanded, a spread repeated
  counts once), good-faith introspection, `GraphQlRequestLimitFilter` (64 KiB, no batching),
  the transport (content types, `Accept`, malformed bodies in the REST error format, 405/404 for
  other methods), GraphiQL (redirect and page) and the GraphQL traffic summary
  (`traffic::protocol`, shared with gRPC).
- Parity harness, `90-graphql.json` (generated by `scripts/parity/gen/graphql_cases.py`), profile
  `local`: **263/263 identical**. Covered: transport and limits, every parse, validation,
  coercion, selection and limit error the course and e2e suites use (and the common others),
  full introspection, every query and mutation with their access rules and failures, the traffic
  summary rows.
- The course's GraphQL specs (`ai-testers-api` branch `graphql`, `tests/api/graphql` and
  `tests/api/admin/graphql`, exported read-only) against two Rust backends with
  warehouse-service-rs: **121/121 passed**.
- Orders and traffic parity re-run after the lifecycle and traffic refactors: see the slice 14
  regression run.

### Slice 12 (2026-11-30)

- `src/grpc`: `awesome.inventory.v1.InventoryService` (`GetStock`, `ListInventory`,
  `AdjustStock`, `ListStockMovements`) and `grpc.health.v1.Health` on `GRPC_HOST:GRPC_PORT`
  (default `127.0.0.1:9091`), current administrator JWT from the `authorization` metadata, the
  fixed status descriptions of `InventoryGrpcService.status`, the inbound size limit, and the
  `GRPC` traffic rows with `x-correlation-id` in the trailers (`grpc::traffic`). The tonic code
  is generated from `proto/` by `tonic-prost-build` and checked in (`src/grpc/generated`), so the
  image build needs no `protoc`.
- Parity harness, `95-grpc.json` (generated by `scripts/parity/gen/grpc_cases.py`): the harness
  maps each side's gRPC port (Java 20108, Rust 20109) and runs every call through
  `examples/grpc_probe.rs` (status code, description, response message, correlation trailer).
  Profile `local`: **70/70 identical**. Covered: missing, malformed, invalid and customer tokens
  for every RPC; defaults and every validation rule; replays and conflicts; insufficient stock;
  the 64 KiB limit with and without a token; movements paging; health (server, named and unknown
  services); the stored `GRPC` rows and the traffic API.

### Slice 13 (2026-11-30)

- `src/openapi.rs`: `/v3/api-docs`, `/v3/api-docs.yaml` and `/v3/api-docs/swagger-config` from
  the Java image's documents (captured under `local` with rate limiting on, `resources/openapi`),
  adjusted per configuration as the Java customizers do (429 responses, the outbox path, legacy
  traffic access, the outbox access key) with the request's base URL as the generated server;
  Swagger UI's files under `/swagger-ui/` and the authenticated `/swagger-ui.html` redirect.
  The YAML is adjusted as text: every captured variant (`local`, `local` with rate limiting,
  `docker`, `local,server`, `aitesters`) is reproduced byte for byte
  (`openapi::tests::variants_match_the_captured_documents`, run against the captures).
- `src/metrics.rs`: `/actuator/prometheus` (see §9 for the meters published). With the same
  request mix on both sides the HTTP timer's label sets are identical.
- Parity harness, `97-openapi.json` (generated by `scripts/parity/gen/openapi_cases.py`),
  profiles `local`, `local:ratelimit`, `docker`, `local+server` and `aitesters`: **all identical**
  (64 checks in the five-profile run, 28 in `local` after the Swagger UI header fixes).

### Slice 14 (2026-12-01)

Final verification of the image built from 0674fe6 (`backend-rs:local`):

- Parity harness, all case files, profiles `local`, `aitesters`, `local+server`,
  `local:ratelimit`, `local:mfaratelimit`, `local:emailretry` and `docker`: **5062/5070
  identical, the other 8 the documented allowances** (RFD `Content-Disposition`, the ETag on
  a 406), `PARITY OK`.
- `native-smoke.sh` from v3.25.2 (container prefix `backend-rs-smoke` only): **passed**,
  including tracing to Jaeger (RSS 20 MiB with tracing off, 22 MiB with it on).
- `verify-docker.sh`, adapted (`scratchpad smoke/verify-docker-rs.sh`: isolated project on
  127.0.0.1:20501, ollama-mock-rs instead of a real model, JSON matched with optional
  whitespace): **passed**.
- Course gate, l20 specs against two Rust backends with warehouse-service-rs: **190/190**.
- e2e suite (`awesome-localstack-e2e-tests` main, 4 workers) on an isolated
  `lightweight-docker-compose.yml` from `awesome-localstack` main with all Rust services
  (project `backend-rs-e2e`, gateway 127.0.0.1:20481): **827/827 in 3.4–3.5 min**. The same
  stack with the Java 3.25.2 backend: 827/827 in 4.8 min.
- `verify-event-broker.sh` from `awesome-localstack` main (lightweight + broker + chaos, the
  backend swapped in by `backend-rs-image.override.yml`, project `backend-rs-broker`, ports
  20081/20161/20474): **70 passed, 0 failed**, including the relay backlog while the broker is
  down and the DLQ path.

Fixes these runs found, all in the image above:

- `LocalDateTime` fields accept a trailing `Z` (Jackson's lenient deserializer drops it);
  the e2e coupon and gift-card expiry tests sent `toISOString()` values.
- Background stock-command dispatches run at most 4 at once, as Java's `app-scheduler` pool.
  Unbounded, a burst of commits exhausted warehouse-service's three-connection pool.
- Server spans are named `http <method> <route template>` once routing matched.
- Traffic capture: without Logbook at `TRACE` (`server`, `aitesters`), a body refused before
  binding is recorded empty; stored JSON bodies read back with fractions as doubles
  (`readTree`).

Measurements against the Java services are in `docs/java-vs-rust.md`.

## 11. Notes from the survey

- **Contact with running environments.** While the contract was being written, survey
  agents sent requests to the user's running `awesome-light` stack (backend 3.25.1 on
  127.0.0.1:19001). Most were reads (GETs, GraphQL queries, psql SELECTs through
  `docker exec`). Some changed state:
  - sign-ins as the seed `client` and `admin`, which created refresh tokens;
  - a signup and deletion of user `surveyrtbf<timestamp>`, with right-to-be-forgotten
    called twice;
  - admin product 509 created, added to `client`'s cart, removed and deleted, which
    queued warehouse stock commands;
  - an empty-cart GraphQL checkout (rejected);
  - Ollama generate, chat and tool calls;
  - traffic-log rows, including two `porttest-<uuid>` sessions.
  
  Four anonymous GETs also went to production (`/traffic/info`, `/traffic/logs` and one
  log detail). All later verification uses disposable stacks only.
- **Local checkout is behind.** The local `awesome-localstack` `main` still pins backend
  3.25.1; `origin/main` pins 3.25.2. Baselines must come from an archive of `origin/main`.
