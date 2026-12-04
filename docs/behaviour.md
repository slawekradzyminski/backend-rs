# Behaviour clients rely on

The backend serves the Awesome Testing frontend, the AI Testers API course, the e2e reference
suite and the warehouse, payment, notification, delivery and llm services. This page lists the behaviour
those consumers depend on and the decisions behind it. The code and its tests are the detailed
reference; the e2e suite and the course gate check it from the outside before every release.

## Compatibility names

Some names come from the stack's history and stay because deployments, dashboards and clients
use them. Do not rename them:

- **Environment variables**: `SPRING_PROFILES_ACTIVE`, `SPRING_PROFILES_INCLUDE`,
  `SPRING_DATASOURCE_*` (a `jdbc:postgresql://` URL), `SPRING_ARTEMIS_*`, `SPRING_FLYWAY_*`,
  `SPRING_GRPC_SERVER_*`, `SPRING_GRAPHQL_*`, `SPRING_SERVLET_MULTIPART_*`. Every other setting
  is the upper-case, underscore-separated name of its property (`APP_TRAFFIC_EXCLUDED_PATHS`).
  One variable per setting; values are taken literally.
- **Profiles**: `local`, `docker`, `server` (production on top of `docker`), `aitesters`
  (staging), plus `graphql`, `grpc` and `demo`. Later profiles override earlier ones; the
  environment overrides every profile.
- **Database**: the schema history lives in `flyway_schema_history` with Flyway's checksums,
  so existing databases start without a re-migration. `migrations/` is applied byte for byte:
  never edit a script, add a new version.
- **Actuator**: `/actuator/health`, `/actuator/prometheus` and the
  `application/vnd.spring-boot.actuator.v3+json` media type. Metric names, labels and help
  texts stay stable for any scraper, although production runs no metrics stack (a heartbeat
  and a watchdog watch it instead).
- **Wire formats**: JSON field names and order, error bodies, status codes, date formats
  (local date-times without offset, trailing zero fractions dropped), decimals with their
  scale (`40.00`), the GraphQL error texts and classifications, the gRPC status descriptions.
- **Image**: port 4001 (gRPC 9091), uid 10001 in `/app`, writable `/app/logs`, the binary as
  PID 1, `bash` for the Compose `/dev/tcp` healthcheck. A `-Xmx...` command argument from older
  Compose files is accepted and ignored.

## Profile differences on the wire

| Setting | `local` | `docker` / `server` | `aitesters` |
| --- | --- | --- | --- |
| Error `message` in `/error` bodies | never | never | never |
| Legacy public traffic access (`app.traffic.legacy-public-access`) | off | on under `server` | off |
| Email obfuscation in traffic (`app.traffic.obfuscate-emails`) | off | on under `server` | on |
| Refresh tokens (`security.jwt.refresh-token.legacy-uuid-format`) | base64url | UUIDs under `server` | base64url |
| Local email outbox endpoints | on | off (404, not documented) | on, needs `X-Local-Outbox-Key` |
| Reset token in the response | yes | no | no |
| Rate limiting (`SECURITY_RATE_LIMIT_ENABLED`) | off by default everywhere | | |

JSON is compact in every profile.

## Intentional course behaviour

The course teaches testers to find and report bugs. One of its reported bugs is kept on
purpose:

- **A valid JWT whose user no longer exists** (for example after a repeated
  right-to-be-forgotten) gets `500 {"message":"Internal server error"}` on every request,
  GraphQL included. The course fixtures tolerate it; do not fix it.

Other behaviour the course and the e2e suite observe:

- A request with a stale Bearer token gets 401 even on public endpoints such as sign-in:
  authentication runs before the body is read.
- The inventory list and detail answer an invalid threshold with
  `{"error":"lowStockThreshold must be at least 1"}` (the argument-error shape).
- Product-not-found on the wishlist and review endpoints uses the `/error` body, not
  `ErrorDto`.
- Ollama chat messages carry two derived booleans after their fields.
- The anonymous traffic endpoints stay open: `/api/v1/traffic/info`, the logs list and
  detail, and the anonymous `/topic/traffic` feed when legacy public access is on.

Behaviour the course once reported as bugs and that is now correct: traffic-log detail
answers 200, the OpenAPI document declares the 2FA and inventory error responses, a GraphQL
call whose fields all failed is classified `ERROR`, malformed GraphQL JSON is 400, and deleting
a product a cart references is `409 Product is referenced by existing data`.

## Design decisions

- **JWT**: RS256 only, with a base64 PKCS#8 key from `JWT_SIGNING_KEY` (a throwaway key per
  start when it is blank and not required). The `kid` is the RFC 7638 thumbprint; the JWK set
  is served only at `/internal/v1/jwks.json` behind the service token.
- **Refresh tokens** are grouped in families (7 days); replaying a used token revokes the
  family, and the revocation commits before the 401.
- **MFA secrets** are stored as `v2:` AES-256-GCM with a PBKDF2-HMAC-SHA256 key; the retired
  format is still decrypted. The `otpauth://` URI keeps its query order and `%20` encoding.
- **Administrator actuator endpoints** other than health, info and prometheus are listed in
  `GET /actuator` but answer 404.
- **Validation**: when two fields fail, the 400 map lists them in declaration order; clients
  compare it as a map.
- **Broker**: the `email` queue is reached over AMQP 1.0. Commerce events reach the other services
  only through the feed (`GET /internal/v1/events`); `domain_events.published_at` (V27) is no
  longer written.
- **Webhooks** connect only to vetted addresses (no private or special ranges), without
  redirects; connection failures are reported as `Request failed: <cause>`.
- **Traffic capture** stores header names in their conventional spelling and the compact JSON
  the client received; the live feed offers the SockJS WebSocket transport (and the raw
  WebSocket), which every supported browser uses.
- **Swagger UI** lists the backend, payment, warehouse, notification and delivery
  service documents, with this deployment's `oauth2RedirectUrl` from
  `SWAGGER_UI_OAUTH2_REDIRECT_URL` (one per site). `/v3/api-docs.yaml` is still served but
  not listed.
- **Bug mode** (`APP_BUG_MODE`, off by default) plants defects for manual-testing training
  (`src/bugs.rs`; the trainer's answer key lists them). Start-up refuses it with
  `APP_DEPLOYMENT=production` or the `server` or `aitesters` profile, and logs a warning when it
  is on. Off, behaviour is unchanged.
- **delivery-service** (`DELIVERY_SERVICE_TOKEN`; blank turns it off) reads the JWK set, the
  event feed and `GET /internal/v1/orders/{id}`; it cannot call the other internal endpoints
  and never writes to this backend.
- **llm-service** (`LLM_SERVICE_TOKEN`; blank turns it off) serves `/api/v1/ollama/*` behind
  the gateway and reads through `/internal/v1/llm/*`: token introspection (this backend's
  `JwtTokenFilter` decision, so revocation and the deleted-user 500 stay exact), the effective
  system prompts, and the products its tool functions show. It sends the traffic record of each
  exchange to `POST /internal/v1/traffic/records`, which stores it as if captured here. The
  backend's own Ollama endpoints stay mapped for stacks without llm-service.

## Internal API

`/internal/v1/*` is for the stack's services only; the gateway answers 404 for `/internal/`.
Each caller sends its own token in `X-Service-Token`. A path accepts only the callers listed
for it: 404 `Not found` when none of them has a token configured, 401 `Invalid service token`
for a missing or wrong one.

| Path | Callers |
| --- | --- |
| `/internal/v1/jwks.json` | warehouse, payment, notification, delivery |
| `/internal/v1/events` (the commerce event feed) | warehouse, payment, notification, delivery |
| `/internal/v1/orders/{id}` (GET) | warehouse, payment, delivery |
| `/internal/v1/orders/{id}/payment` | payment |
| `/internal/v1/webhooks/export` | notification |
| `/internal/v1/inventory/levels`, `/inventory/export`, `/orders/by-reservation/{id}` | warehouse |
| `POST /internal/v1/llm/introspect`, `GET /internal/v1/llm/prompts`, `/llm/products`, `/llm/products/{id}`, `/llm/product-summaries` | llm |
| `POST /internal/v1/traffic/records` | llm |
| any other `/internal/v1/*` path | warehouse |

The tokens are `WAREHOUSE_SERVICE_TOKEN`, `PAYMENT_SERVICE_TOKEN`,
`NOTIFICATION_SERVICE_TOKEN`, `DELIVERY_SERVICE_TOKEN` and `LLM_SERVICE_TOKEN`. In the other
direction the backend calls warehouse-service for every stock command with
`BACKEND_SERVICE_TOKEN`.
- **Unordered lists**: `GET /api/v1/users`, a cart's items and the items inside a page of
  orders have no `ORDER BY`; clients must not depend on their order.
- **Connection pool**: at most 10 connections, opened on demand; a request waits at most 5 s
  for one, then answers 503 `Database unavailable`.
