# Non-REST protocols, internal API, background work (backend v3.25.2)

Source: `java/` snapshot of tag v3.25.2. Paths below are relative to
`src/main/java/com/awesome/testing/` unless they start with `src/`, `docs/` or a repo name.

Evidence markers:
- **[src]** read in source or docs.
- **[live 3.25.1]** seen on the user's local `awesome-light` stack (backend 3.25.1, profile `local`) before the
  coordinator banned live requests. No 3.25.x commit touches the code paths involved, so these are taken
  as valid for 3.25.2. The scratchpad files `tools.sse`, `defs.json` and `logs.json` are those captures.
  `tl.json` and `ptl.json` were not written by this survey.

Cross-cutting facts a port must copy:

- **Pretty-printed JSON in production.** `application-docker.yml` sets `spring.jackson.serialization.indent-output: true`,
  and production runs `SPRING_PROFILES_ACTIVE=docker,server` (`awesome-localstack/docker-compose.server.yml:22`).
  Every MVC JSON body (REST, GraphQL, traffic logs, internal API, event feed, SSE chunks) is pretty-printed in Jackson's
  style: two-space indent, `"key" : value` with a space before the colon, arrays inline as `[ 1, 2 ]`, empty arrays as `[ ]`.
  The `local` profile does the same. `aitesters` sets `indent-output: false`.
  Hand-written filter bodies (`utils/ErrorResponseDefinition.sendErrorResponse`) use a fixed different template:
  `{\n    "message": "%s"\n}\n` (4-space indent, no space before the colon, trailing newline), with
  `Content-Type: application/json;charset=UTF-8`.
- Some serializers ignore the profile and always write compact JSON: `DomainEventPayloads` (event `data`),
  `EventMessages` (broker body), `WebhookPayloads` (webhook body), `StockLedgerClient`'s own `JsonMapper`
  (requests to warehouse).
- **Nulls are serialized.** No global `default-property-inclusion` is set, so null fields appear as `null` unless a
  class says otherwise.
- **`LocalDateTime.toString()`** is used for many "server-local" timestamps (GraphQL, gRPC). Java drops zero seconds
  and nanos (`2026-01-01T10:00`, `2026-01-01T10:00:05`, `...T10:00:05.123`, `...T10:00:05.123456`). A Rust
  `chrono::NaiveDateTime` `%Y-%m-%dT%H:%M:%S%.f` is not identical. Copy the Java rule: print `HH:mm`, add `:ss` only
  when seconds or nanos are non-zero, and print nanos as 3, 6 or 9 digits.
- **`UUID.nameUUIDFromBytes`** (MD5 name-based, v3 *without* a namespace) is used for deterministic ids:
  the payment email request id is `nameUUIDFromBytes("payment-result:" + requestId)` (`internal/service/InternalPaymentService.email`)
  and the notification event id is `nameUUIDFromBytes("notification.requested:" + requestId)`
  (`service/notification/NotificationFeedRecorder.eventIdFor`). In Rust, take `md5(bytes)`, set the version nibble to 3
  and the variant to IETF. `Uuid::new_v3(ns, ..)` prepends a namespace and gives a different id.

---

## 1. GraphQL

### 1.1 Transport and wiring

| Item | Value | Source |
|---|---|---|
| Endpoint | `POST /api/v1/graphql` (Spring GraphQL WebMvc). A GET is answered `405` [live 3.25.1] | `src/main/resources/application.yml` `spring.graphql.http.path` |
| GraphiQL | `GET /api/v1/graphiql` (public). Answers `307` to `?path=/api/v1/graphql`. The editor loads its JS from `esm.sh` | yml `spring.graphql.graphiql`; `security/WebSecurityConfig` permits `GET /api/v1/graphiql`; [live 3.25.1] 307 |
| Schema | `classpath:graphql-preview/**/`, one file: `src/main/resources/graphql-preview/commerce.graphqls` | yml |
| Subscriptions / WebSocket GraphQL | none | |
| Introspection | on (Spring default). It requires auth like any other query. `{__schema{queryType{name}}}` returns `{"data":{"__schema":{"queryType":{"name":"Query"}}}}` [live 3.25.1] | |
| Auth | The servlet JWT chain. No `Authorization` header gives `401 {"message":"Unauthorized"}` (entry point). An invalid or expired token gives `401 {"message":"Invalid or expired token"}` (`JwtTokenFilter`). GraphQL never sees the request | `security/WebSecurityConfig`, `security/JwtTokenFilter` |
| Body limit | `GraphQlRequestLimitFilter` (order `HIGHEST_PRECEDENCE+20`, servlet path `/api/v1/graphql` only) reads at most 65537 bytes. More than 65536 gives `413`, `Content-Type: application/json`, compact body `{"errors":[{"message":"GraphQL request exceeds 64 KiB"}]}` | `graphql/GraphQlRequestLimitFilter.java` |
| Batching | A body whose first non-blank char is `[` gives `400` `{"errors":[{"message":"GraphQL HTTP batching is not supported"}]}`. The live response carried `Content-Type: application/json;charset=ISO-8859-1` (`getWriter()` before any charset was set). A Rust port should send exactly that header for parity | same; [live 3.25.1] |
| Depth limit | `MaxQueryDepthInstrumentation(20)`. Over the limit: HTTP 200 `{"errors":[{"message":"maximum query depth exceeded 24 > 20","extensions":{"classification":"ExecutionAborted"}}]}` (no `data`, no `locations`) | `graphql/CommerceGraphQlConfig.java`; [live 3.25.1] |
| Complexity limit | 1000. A field scores `1 + multiplier*childComplexity`. The multiplier is `clamp(arg,1,101)` of `limit` for `products`, or of `size` for `carts`/`orders`/`inventory`/`inventoryMovements` (default 20), else 1. A leaf scores 1. Over the limit: `maximum query complexity exceeded 1102 > 1000`, classification `ExecutionAborted` | same; [live 3.25.1] |
| Timeouts | `@Transactional(timeout = 5)` on the query and mutation services. `checkout`, `createProduct`, `updateProduct`, `adjustInventory` and `inventoryMovements` run with `NOT_SUPPORTED` (no tx) because they call warehouse-service | `graphql/Commerce*Service.java` |
| Logbook | `/api/v1/graphql` is excluded (`logbook.predicate.exclude`) | yml |
| HTTP traffic capture | `TrafficLoggingFilter` skips `/api/v1/graphql`. `GraphQlTrafficFilter` records a summary instead (section 3.6) | |

### 1.2 Media types and HTTP status (Spring GraphQL 2.x behaviour, [live 3.25.1])

- Requests with `Content-Type: text/plain` are accepted and executed (200).
- With `Accept: */*` or `application/json` the response is `Content-Type: application/json` and always **200**,
  including validation or syntax errors.
- With `Accept: application/graphql-response+json` the response carries that content type. A request that fails before
  execution (validation, syntax) gives **400**, per the GraphQL-over-HTTP spec.
- `{}` (no `query`) gives `400` through Boot's `/error` page:
  `{ "timestamp" : "...Z", "status" : 400, "error" : "Bad Request", "path" : "/api/v1/graphql" }` (pretty).
  Under `local`, `include-message: always` would add `message`.
- **Malformed JSON** (`{"query":`) with a valid token gives
  `400 {"error" : "Malformed JSON request body"}` (pretty) from `controller/exception/RequestFormatExceptionHandler`
  (`HttpMessageNotReadableException` → `UnreadableBodyMessages`) [live 3.25.1]. The test
  `src/test/.../graphql/CommerceGraphQlTest.malformedJsonRetainsBadRequestStatusForBothResponseMediaTypes` asserts 400 for
  both Accept types and both roles.

### 1.3 Why the course reports "malformed JSON → 401"

This was a real bug, fixed in **3.10.0**, by `test-secure-backend` commit 0c3fb8c "Fix GraphQL error reporting and product
deletion conflicts (#73)" (2026-10-20).

Before the fix, a parse failure on the async GraphQL handler went to a container error dispatch (`/error`).
`JwtTokenFilter` is a `OncePerRequestFilter` and does not run on ERROR dispatches, so the error dispatch was
anonymous. Spring Security's `AuthorizationFilter` then rejected it, and the entry point wrote
`401 {"message":"Unauthorized"}` in place of the 400.

The fix is `auth.dispatcherTypeMatchers(DispatcherType.ASYNC, DispatcherType.ERROR).permitAll()` in `WebSecurityConfig`.
Its comment reads "Preserve transport errors on container error dispatch".

Without a token the response is still `401 {"message":"Unauthorized"}` (no body parsing happens), and that is correct.
A Rust port should return 400 for an authenticated malformed body. It should not recreate the 401: the course bug is
historical and the l20 tests do not assert it. The owner keeps "GraphQL partial error / malformed JSON 401" on the
course-bug list, so confirm with the owner before shipping.

### 1.4 Operations, resolvers, authorization

Controllers: `graphql/CommerceQueryController`, `graphql/CommerceMutationController`.
Services: `graphql/CommerceQueryService`, `graphql/CommerceOrderQueryService`, `graphql/CommerceMutationService`.
All services carry `@PreAuthorize("isAuthenticated()")`.

`CommerceAccess.owner(u)` rules:
- `null` or the caller's own name returns the caller.
- Otherwise a non-admin gets `AccessDeniedException` → `FORBIDDEN`.
- An admin with a blank name gets `IllegalArgumentException` → `BAD_REQUEST`.
- Otherwise the requested username is returned.

| Field | Args (defaults) | Auth | Behaviour |
|---|---|---|---|
| `products` | `offset:Int!=0, limit:Int!=20, category, inStockOnly` | any | `offset<0` or `limit∉[1,100]` → BAD_REQUEST. Field-selection aware: without `items` no rows are read; `total` is counted only if selected (else 0). Pager `OffsetPageRequest`, spec `ProductSpecifications.catalog` |
| `product` | `id:ID!` | any | `ProductService.getProductById`. Missing → NOT_FOUND "Product not found". A non-numeric id fails `Long` coercion → BAD_REQUEST "Invalid query arguments or mutation input" [live 3.25.1] |
| `cart` | `username` | owner rule | `Cart.from(owner, cartItemRepository.findByUsername)` |
| `carts` | `page=0,size=20` | ADMIN | Owners of nonempty carts, ordered by username, then batch-loaded |
| `orders` | `username,status,page=0,size=20` | user: own; admin: all when `username` is null | Sort `id ASC`. Selection-aware like products; `items/items` triggers `findOrdersWithItemsByIds` |
| `order` | `id` | admin: any; user: own (others → NOT_FOUND "Order not found") | |
| `inventory` | `page,size,search,category,status,lowStockThreshold=10` | ADMIN | `InventoryService.list` |
| `inventoryItem` | `productId, lowStockThreshold=10` | ADMIN | |
| `inventoryMovements` | `productId,page,size` | ADMIN | Read from warehouse-service (`StockLedgerClient.movements`). Sort `id asc` is passed but the ledger orders newest first |
| `addCartItem` | `productId,quantity,username` | owner rule | Validated `CartItemDto`, returns the cart |
| `updateCartItem` | same | owner rule | `quantity` 0 removes the item |
| `removeCartItem`, `clearCart` | | owner rule | |
| `checkout` | `address:AddressInput!` | caller's cart | `OrderService.createOrder`; empty cart → BAD_REQUEST "Cart is empty" [live 3.25.1] |
| `cancelOrder` | `id` | own, or admin | `OrderService.cancelOrder(id, user, isAdmin)` |
| `updateOrderStatus`, `createProduct`, `updateProduct`, `deleteProduct`, `adjustInventory` | | ADMIN | `deleteProduct` returns a Boolean (false when missing). `adjustInventory` takes the actor from the principal and is idempotent per (product, requestId) |

Every mutation root field runs in its own transaction. A request is not atomic.

View rules (`graphql/CommerceViews`):
- `money()` returns `"0"` for any zero; otherwise `setScale(max(scale,2))`, written as a plain string (`"12.50"`, `"999.99"`).
- IDs are `ID` strings (`"1"`).
- `createdAt`/`updatedAt` use `LocalDateTime.toString()`.
- `reservationExpiresAt` uses `UtcMillis.format` (`uuuu-MM-dd'T'HH:mm:ss.SSS'Z'`) or `null`.
- `Order.summary` (orders without `items`) returns `items: []`.

### 1.5 Error format and partial results

`DataFetcherExceptionResolverAdapter` in `CommerceGraphQlConfig.classify`:

| Exception | `classification` (ErrorType) | `extensions.code` | message |
|---|---|---|---|
| `ProductNotFoundException` | NOT_FOUND | NOT_FOUND | "Product not found" |
| `CartItemNotFoundException` | NOT_FOUND | NOT_FOUND | "Cart item not found" |
| `AccessDeniedException` | FORBIDDEN | FORBIDDEN | "Access denied" |
| `ConstraintViolationException`, `BindException`, `IllegalArgumentException` | BAD_REQUEST | BAD_REQUEST | "Invalid query arguments or mutation input" |
| `DataIntegrityViolationException` | BAD_REQUEST | CONFLICT | "Operation conflicts with existing data" |
| `CustomException` 400 / 403 / 404 / 409 / 503 | BAD_REQUEST / FORBIDDEN / NOT_FOUND / BAD_REQUEST / INTERNAL_ERROR | BAD_REQUEST / FORBIDDEN / NOT_FOUND / CONFLICT / UNAVAILABLE | ex message ("Access denied" for 403) |
| anything else | Spring default: `INTERNAL_ERROR`, message `INTERNAL_ERROR for <uuid>` | — | |

Observed shape (pretty, `errors` comes before `data`, resolver errors carry `"locations" : [ ]`) [live 3.25.1]:

```json
{
  "errors" : [ {
    "message" : "Product not found",
    "locations" : [ ],
    "path" : [ "product" ],
    "extensions" : {
      "code" : "NOT_FOUND",
      "classification" : "NOT_FOUND"
    }
  }, {
    "message" : "Access denied",
    "locations" : [ ],
    "path" : [ "carts" ],
    "extensions" : { "code" : "FORBIDDEN", "classification" : "FORBIDDEN" }
  } ],
  "data" : { "product" : null, "cart" : { "totalItems" : 0, "totalPrice" : "0" }, "carts" : null }
}
```

Key order inside `extensions` is `code` then `classification`. The failed root is `null` and sibling roots still resolve
(partial result). The `path` uses response keys, so aliases appear.

Engine errors (graphql-java) have no `code` and carry camel-case classifications:
- Syntax: `{"message":"Invalid syntax with offending token '}' at line 1 column 15","locations":[{"line":1,"column":15}],"extensions":{"classification":"InvalidSyntax"}}`
- Validation: `"Validation error (FieldUndefined@[nope]) : Field 'nope' in type 'Query' is undefined"`, classification `ValidationError`, with `locations`
- Variables: `"Variable 'id' has an invalid value: Variable 'id' has coerced Null value for NonNull type 'ID!'"`, `ValidationError`, `locations` of the variable definition

Reproducing the graphql-java message texts exactly is the hard part of a port (async-graphql words them differently).
Tests in the course or the e2e suite may assert them; check before a port.

---

## 2. gRPC

| Item | Value | Source |
|---|---|---|
| Server | Spring Boot 4.1 native gRPC server (`spring-boot-starter-grpc-server`, `grpc-services`). **Always enabled** in `application.yml` (the docs saying "optional grpc profile" are stale; `application-grpc.yml` only repeats `enabled: true`) | `src/main/resources/application.yml`, `application-grpc.yml`, `pom.xml` |
| Address / port | `${GRPC_HOST:127.0.0.1}:${GRPC_PORT:9091}`, plaintext HTTP/2. Production: `GRPC_HOST=0.0.0.0`, published only on `127.0.0.1:9091` (aitesters `127.0.0.1:9092`) | yml; `awesome-localstack/docker-compose.server.yml:24-26,81,569-571,625` |
| Inbound max message | 64KB → `RESOURCE_EXHAUSTED` | yml |
| Reflection | `spring.grpc.server.reflection.enabled: false` (fixed at native build time). When enabled (tests), it still needs an admin token | `src/test/.../grpc/InventoryGrpcReflectionTest` |
| Health | `grpc.health.v1.Health` is registered (Boot default with grpc-services). It goes through the same global auth interceptor: without a token `UNAUTHENTICATED`, with an admin token `SERVING` | `src/test/.../grpc/InventoryGrpcTest:56,319-331` |
| Proto | `src/main/proto/awesome/inventory/v1/inventory.proto`, package `awesome.inventory.v1`, service `InventoryService`: `GetStock`, `ListInventory`, `AdjustStock`, `ListStockMovements` (unary only) | |

**Auth** (`grpc/InventoryGrpcAuthentication`, `@GlobalServerInterceptor`, applies to *every* service including health and reflection):

| Condition | Status | Description |
|---|---|---|
| `authorization` metadata missing or not starting `Bearer ` | `UNAUTHENTICATED` | "Bearer access token required" |
| Token invalid (`CustomException`, `AuthenticationException`, `JwtException`, `IllegalArgumentException`) | `UNAUTHENTICATED` | "Invalid or expired access token" |
| Not `ROLE_ADMIN` | `PERMISSION_DENIED` | "Administrator role required" |

On rejection the call closes with empty trailers. The identity is held in a gRPC `Context` key.

**Handler rules** (`grpc/InventoryGrpcService`):
- `product_id <= 0` → INVALID_ARGUMENT.
- Thresholds default to 10 when absent; an explicit 0 is passed through, and `InventoryService` rejects it → INVALID_ARGUMENT.
- Pagination: `page` default 0, `size` default 20 when absent; `page<0` or `size∉[1,100]` → INVALID_ARGUMENT "Invalid pagination".
- `status` present with `STOCK_STATUS_UNSPECIFIED` → INVALID_ARGUMENT.
- `request_id` must be a canonical UUID (round-trip `toString` equalsIgnoreCase); an invalid adjustment → INVALID_ARGUMENT.
- A call cancelled before dispatch → CANCELLED "Call cancelled".

Status mapping:

| Cause | Status | Description |
|---|---|---|
| `StatusRuntimeException` | its own status | |
| `IllegalArgumentException`, `ConstraintViolationException`, `CustomException` 400 | INVALID_ARGUMENT | "Invalid inventory request" |
| `CustomException` 404 | NOT_FOUND | "Product not found" |
| `CustomException` 409 | FAILED_PRECONDITION | "Inventory adjustment conflicts with current state" |
| `CustomException` 503 | UNAVAILABLE | `<message>` (e.g. "Inventory service unavailable") |
| anything else | INTERNAL | "Inventory operation failed" |

Views (`grpc/InventoryGrpcViews`): optional fields are set only when non-null; `last_changed_at` and `created_at` use
`LocalDateTime.toString()`; `type` is the enum name string; `total` is int64.

**Traffic** (`traffic/protocol/GrpcTrafficInterceptor`, `HIGHEST_PRECEDENCE`, `InventoryService` only):
- Recorded only with valid `x-client-session-id` metadata.
- Adds an `x-correlation-id` **trailer**.
- Stores method `GRPC`, path `/awesome.inventory.v1.InventoryService/<Method>`, `status = grpc code number`,
  operation = bare method name, outcome `SUCCESS`/`ERROR`, codes `[<CODE_NAME>]`; a deadline gives `DEADLINE_EXCEEDED`.
- The owner is the authenticated admin, or null.

---

## 3. WebSocket traffic feed, traffic recording, traffic-log API

### 3.1 Transport

- **STOMP over SockJS** (`traffic/WebSocketConfig`): `@EnableWebSocketMessageBroker`, endpoint `/api/v1/ws-traffic`
  with `.withSockJS()`. A client uses SockJS URLs such as `/api/v1/ws-traffic/info` and
  `/api/v1/ws-traffic/{server}/{session}/websocket` (raw WebSocket under the SockJS path).
- Allowed origins: `app.cors.allowed-origin-patterns`.
- Simple in-memory broker on `/topic`, app prefix `/app` (no `@MessageMapping` handlers exist).
- Limits: message 128 KiB, send buffer 512 KiB, send time 20 s. Inbound and outbound channel pools are `2×CPU` threads.
- HTTP security permits `/api/v1/ws-traffic/**`; auth happens on the STOMP frames.
- A Rust port needs a SockJS server: the info endpoint, the websocket transport, and possibly xhr-streaming/polling
  fallbacks if the frontend's SockJS client uses them. A plain-WS STOMP port breaks the frontend's `sockjs-client`.

### 3.2 STOMP auth (`traffic/TrafficWebSocketAuthorizationInterceptor`)

- **CONNECT** reads the native header `Authorization: Bearer <jwt>`.
  - Missing: allowed anonymous only when `app.traffic.legacy-public-access=true`, otherwise
    `AccessDeniedException` (STOMP ERROR frame).
  - Present: validated (throws on invalid), the user is set, and the native header `X-Client-Session-Id` must match
    `[A-Za-z0-9_-]{16,128}` after trim (else IllegalArgumentException). The id is stored in session attributes as
    `trafficClientSessionId`.
- **SUBSCRIBE**
  - With legacy public access, `/topic/traffic` is allowed for anyone.
  - Otherwise the session needs a user and a session id, the destination must equal `/topic/traffic/<sessionId>`,
    and the session must be bound to this user (`TrafficSessionOwners.bind`: first user wins, Caffeine cache 10k / 1h
    plus the `traffic_session_owners` table). Any failure is AccessDenied.

### 3.3 Topics and publishing (`traffic/TrafficPublisher`, `@Scheduled(fixedDelay=500)`)

The publisher drains up to `event-queue-capacity` (1000) events per tick:
- With legacy public access, every event goes to `/topic/traffic`.
- An event with a `clientSessionId` also goes to `/topic/traffic/<id>` when the owner matches the session's bound user.
  An event without an owner (anonymous) is sent only if the session is bound. An event with an owner is sent if the
  session is unbound or bound to the same user.

Message body: `dto/traffic/TrafficEventDto`, serialized by the STOMP Jackson converter (field order follows the
declaration; `ownerUsername` is `@JsonIgnore`; `protocolDetails` is NON_NULL):

```json
{"protocolDetails":{"protocol":"GRAPHQL","operation":"query cart","outcome":"SUCCESS","codes":[],"correlationId":"<uuid>"},
 "clientSessionId":"...","method":"GET","path":"/api/v1/products","status":200,"durationMs":12,"timestamp":"2026-11-29T18:28:34.536986Z"}
```

`protocolDetails` appears only for GraphQL and gRPC events. Whether the broker's converter pretty-prints depends on
whether it uses the app ObjectMapper; this was not verified. `timestamp` is an Instant in ISO form with
microseconds as captured.

`TrafficEventDto` imports `com.fasterxml.jackson.annotation`. Jackson 3 keeps that annotations package, so the
annotations take effect.

### 3.4 HTTP capture pipeline

`traffic/TrafficLoggingFilter` (order `HIGHEST_PRECEDENCE+1`, right after `CorrelationFilter`) wraps every request
except `/api/v1/graphql` and calls `HttpTrafficRecorder.capture`.

`traffic/TrafficCapturePolicy` decides what is captured:
- Never `/internal/**`.
- Never the excluded paths `/api/v1/traffic/logs[/...]`, `/api/v1/users/2fa[/...]`, `/api/v1/users/signin/2fa`,
  `/v3/api-docs*`.
- Only when the matched handler is a `@RestController` method with `@Operation` or a class with `@Tag`. In practice:
  documented public REST endpoints only; actuator, error pages and 404s are not recorded.

Session id: the `X-Client-Session-Id` header (valid) first, then a `clientSessionId` cookie (valid), else null.
The owner is the `TrafficOwner` request attribute (set by `JwtTokenFilter` and by sign-in after its credentials were
verified).

Response bodies are not captured:
- for paths starting `/api/v1/ollama/generate` or `/api/v1/ollama/chat`;
- when `Accept` lists `text/event-stream`, `image/*` or `application/octet-stream`.

In those cases the stored body is `[omitted for media type <base type or application/octet-stream>]`.

Row: `correlationId = random UUID` (unrelated to `X-Request-Id`). Path, query, headers and both bodies are sanitized.
Body length is capped at `max-body-length` 4000 chars *after* masking; `originalLength` is the masked length.
Headers are stored as a JSON map `name → [values]`, in request header order.

Persistence: `traffic/TrafficLogBuffer`. `ArrayBlockingQueue(1000)`, overflow is dropped with metric
`traffic.persistence.dropped`. `@Scheduled(fixedDelayString=app.traffic.persistence-flush-interval=100ms)` flushes
batches of 100 via `saveAll`; a failed batch is discarded (`traffic.persistence.failed`) and the session is then bound
to its owner. Before writing, fields are bounded: path 1024, query 2000, method 16, content types 255, and
`\0`→`␀` (U+2400). Reads call `flushForRead()` first so a read sees its own preceding writes.

Event queue: `BoundedTrafficQueue` (1000), with metrics `traffic.events.dropped` and `traffic.events.pending`.

### 3.5 Masking rules (`traffic/TrafficDataSanitizer`, `RULES_VERSION = 1`)

- Mask token `***`. Secrets are always masked; emails are masked only with `app.traffic.obfuscate-emails`
  (true in docker and aitesters).
- **Secret name**: lowercased and trimmed, it matches
  `.*(password|passwd|pwd|passphrase|secret|token|code|signature|apikey|api_key|api-key|accesskey|access_key|privatekey|private_key|cvc|cvv|cardnumber|card_number|otpauthuri|qrcodedatauri|authorization|cookie|otp)s?$`
  and does not end with `zipcode|postalcode|countrycode|couponcode|currencycode|statuscode|errorcode|tokentype`.
  A bare `code` is public under `/api/v1/coupons`, `/api/v1/admin/coupons`, `/api/v1/cart/coupon`,
  `/api/v1/currencies`, `/api/v1/admin/currencies`.
- **JSON bodies**: a regex over members, so it works on truncated or invalid JSON:
  `"name"\s*:\s*(string|number|true|false|null|[scalar array])`.
  Secret values become `"***"`, arrays become `["***"]`, and `null` stays.
- **Non-JSON bodies** (not starting `{` or `[`) and query strings: form parameters `(^|[&;?])name=value`. The name is
  URL-decoded before the check; empty values stay.
- **Headers**: names in `authorization, proxy-authorization, cookie, set-cookie, x-local-outbox-key,
  x-payment-signature, x-service-token, x-webhook-signature, x-api-key`, or any secret-named header, have every value
  replaced with `***`.
- **Email regex**: `(?i)\b[a-z0-9._%+-]+@[a-z0-9.-]+\.[a-z]{2,}\b`.
- **Path**: `^(/api/v1/(?:admin/)?gift-cards/)([^/?]+)` → `$1***`.
- `traffic/TrafficHistoryMasker` (an ApplicationRunner) re-masks stored rows in batches of 500 when
  `traffic_masking_state.rules_version < 1`.

### 3.6 GraphQL capture (`traffic/protocol/GraphQlTrafficFilter` + `GraphQlTrafficInterceptor`)

The filter runs at order `HIGHEST_PRECEDENCE+10`, on `/api/v1/graphql`, only with a valid `X-Client-Session-Id`
header. It sets the **response header `X-Correlation-Id: <trace uuid>`**.

The interceptor computes:
- **operation**: `"<query|mutation> <root fields>"`. Root fields come from a fixed allow-list (the 20 schema fields
  plus `__schema`, `__type`, `__typename`), deduplicated, sorted and capped at 8, joined by `,`.
  `unresolved` when the operation cannot be selected; `invalid` when the document does not parse.
- **outcome**:
  - `SUCCESS` when there are no errors.
  - `ERROR` when `data` is null or empty, or every root is null and errored.
  - `PARTIAL_ERROR` otherwise.
  - A status ≥400 with SUCCESS is rewritten to ERROR with codes `TRANSPORT_ERROR`. An async timeout gives `TIMEOUT`.
- **codes**: `extensions.code` or `classification`, uppercased. Values outside the allow-list
  (BAD_REQUEST, FORBIDDEN, UNAUTHORIZED, NOT_FOUND, CONFLICT, INTERNAL_ERROR, VALIDATIONERROR, INVALIDSYNTAX,
  EXECUTIONABORTED) become `GRAPHQL_ERROR`; then distinct, sorted, at most 8.

`ProtocolTrafficRecorder.complete` stores:
- method `GRAPHQL` (or `GRPC`), path `/api/v1/graphql`, the real status;
- `requestHeaders "{}"`, `requestBody "{}"` (lengths 2), content types `application/json`, `responseHeaders "{}"`;
- `responseBody` = compact JSON of `ProtocolDetails{protocol,operation,outcome,codes,correlationId}`;
- `correlationId` = the trace id.

It also queues a `TrafficEventDto` with `protocolDetails`.

### 3.7 Traffic REST read API (`controller/TrafficController`)

| Endpoint | Behaviour |
|---|---|
| `GET /api/v1/traffic/info` (header `X-Client-Session-Id`) | `{"webSocketEndpoint":"/api/v1/ws-traffic","topic":"/topic/traffic/<id>" (or "/topic/traffic" when legacy and no header),"description":"Connect to the WebSocket endpoint and subscribe to the topic to receive real-time HTTP traffic events"}` |
| `GET /api/v1/traffic/logs?page=0&size=10&method&status&pathContains&text&from&to` | `PageDto{content,pageNumber,pageSize,totalElements,totalPages}` of `TrafficLogEntryDto`, sorted `timestamp DESC, id DESC`. Size is clamped to `[1, max-page-size=100]`. `from`/`to` are `Instant.parse` (invalid → IllegalArgumentException → 400 `{"error":...}` via the global handler). `method` matches case-insensitively, `pathContains` is a case-insensitive LIKE, `text` is a LIKE over path, session, query and both bodies |
| `GET /api/v1/traffic/logs/{correlationId}` | 200 entry, or `404` with an **empty body** |

Session header rule (`resolveSession`):
- With legacy access, a blank or missing header means null (no session filter).
- Otherwise the header is required and validated (`IllegalArgumentException("A valid X-Client-Session-Id header is required")` → 400).
- An authenticated user without legacy access also needs the header.

Visibility (`traffic/TrafficLogService`):
- An authenticated reader sees rows where `owner = reader`, plus `owner IS NULL` rows when the session header names a
  session bound to the reader.
- An anonymous reader is allowed only with legacy access. They read every row (no header) or the given session's rows,
  unfiltered by owner. Without legacy access an anonymous call never gets here (security requires auth).
- Detail with legacy access: `findByCorrelationIdAndClientSessionId` or `findByCorrelationId`.

Security: `/api/v1/traffic/**` is `permitAll` only when `app.traffic.legacy-public-access=true`. That flag is set by the
**`server` profile** (`application-server.yml`), i.e. production `awesome.byst.re`, and is not set for aitesters.
These anonymous endpoints must stay open in the port (owner decision 2026-11-13).

`TrafficLogEntryDto` fields, in order:
`correlationId, timestamp(Instant), clientSessionId, method, path, queryString, status, durationMs, requestHeaders(object), requestContentType, requestBody, requestBodyTruncated, requestBodyOriginalLength, requestBodyStoredLength, responseHeaders, responseContentType, responseBody, responseBodyTruncated, responseBodyOriginalLength, responseBodyStoredLength`.

- Bodies (`TrafficLogMapper.parseBody`): parsed into a JSON node when the content type is JSON-compatible or `+json`
  and the text parses; otherwise a string; a null body becomes `""`.
- Headers: an unparseable or blank value becomes `{}`.

A real list capture is in scratchpad `logs.json` [live 3.25.1]. Its masked Authorization header is
`"Authorization": ["***"]`.

### 3.8 The "traffic-log detail 500" course bug

The report is `ai-testers-api/l15|l20/bug-reports/traffic-log-detail-returns-500.md`: an anonymous detail read with a
session header returned `500 {"message":"Internal server error"}`.

The cause was the payload columns stored as PostgreSQL **large objects** (`@Lob`, oid). Reading them through
`findByCorrelationId…` outside a transaction failed ("Large Objects may not be used in auto-commit mode").
Migration **V6__store_traffic_payloads_as_text.sql** (3.9.0) changed them to `text`.

`src/test/.../endpoints/traffic/TrafficLegacyCompatibilityTest.anonymousCallersWithASessionHeaderReadThatSessionOnlyFollowingTheCourseBugReportSteps`
says so and asserts 200. The bug cannot occur in 3.25.2, and a Rust port should answer 200.

### 3.9 Retention

`traffic/TrafficLogRetentionService`, `@Scheduled(fixedDelayString=app.traffic.cleanup-interval=PT24H)` (no initial
delay, so it runs at start-up):
- deletes `traffic_log` rows with `timestamp < now - app.traffic.retention (P1D)`;
- deletes unused session-owner bindings bound before the cutoff, and evicts the cache if any were deleted.

---

## 4. Ollama proxy

`controller/OllamaController`, `service/ollama/*`, `config/OllamaConfig`, `config/OllamaProperties`.

| Endpoint | Request DTO | Upstream | Response |
|---|---|---|---|
| `POST /api/v1/ollama/generate` (produces `text/event-stream`) | `StreamedRequestDto{model*,prompt*,options:Map,think=false}` | `POST {ollama.base-url}/api/generate` body `GenerateRequestDto{model,prompt,stream:true,options,think}` | SSE of `GenerateResponseDto{model,created_at,response,thinking,done,context:Long[],total_duration}` |
| `POST /api/v1/ollama/chat` (SSE) | `ChatRequestDto{model*,messages*(@Valid),options,tools=[],stream=true,keepAlive=10000,think=false}` | `POST /api/chat`. Body is the augmented ChatRequestDto as Jackson writes it, including `keepAlive` (camelCase!) and the leaked boolean getters (below) | SSE of `ChatResponseDto{model,created_at,message,done}` |
| `POST /api/v1/ollama/chat/tools` (SSE) | ChatRequestDto; `tools` must be non-empty | repeated `POST /api/chat` | SSE (see below) |
| `GET /api/v1/ollama/chat/tools/definitions` | — | — | JSON `[OllamaToolDefinitionDto]` (`defs.json`) |

- Upstream URL: `ollama.base-url`. Defaults: `http://localhost:11434` (base and local), `http://ollama:11434` (docker),
  `http://ollama-mock:11434` (aitesters).
- Client: Reactor Netty `WebClient` with connect timeout 5 s, response timeout 5 min, read and write idle timeouts
  5 min each.
- Correlation headers go out through `CorrelationExchangeFilter`: `X-Request-Id`, plus a child `traceparent` when
  tracing is off.
- Auth: JWT required (security `anyRequest().authenticated()`).
- Rate limits `ollama-user` and `ollama-ip` (20 / 5 min) apply when `security.rate-limit.enabled`.
- Logbook excludes `/api/v1/ollama/generate` and `/api/v1/ollama/chat/**`.
- `PromptInjector` (`service/prompt/PromptInjector`) builds the history sent upstream:
  - A leading system message that equals the user's stored chat prompt is stripped, and then one that equals the tool
    prompt (only for `/chat/tools`).
  - One system message is prepended: the chat prompt, or the tool prompt, or `chat.strip()+"\n\n"+tool.strip()`.

**SSE wire format** [live 3.25.1, `tools.sse`]: each chunk is serialized by the app ObjectMapper, which is
**pretty-printed** in docker and local. Spring prefixes every line with `data:` (no space), and events are separated by
a blank line:

```
data:{
data:  "model" : "qwen3.5:2b",
data:  "created_at" : "2026-11-29T18:29:33.241492593Z",
data:  "response" : "Keep",
data:  "thinking" : null,
data:  "done" : false,
data:  "context" : null,
data:  "total_duration" : null
data:}

```

No `event:` or `id:` fields, and no heartbeat. In aitesters (indent off) each event is a single `data:{...}` line.

**`ChatMessageDto` leaks two validation getters** into JSON:
`"contentOrThinkingOrToolCallPresent" : true|false` and `"toolNamePresentForToolRole" : true`.
They come from the `@AssertTrue` methods `isContentOrThinkingOrToolCallPresent()` and `isToolNamePresentForToolRole()`.
Both appear in client SSE and in the upstream request. The message field order is
`role, content, thinking, tool_calls, tool_name, contentOrThinkingOrToolCallPresent, toolNamePresentForToolRole`.
`tool_calls` defaults to `[]`.

**Errors**:
- Bean validation → `400` field map, e.g. `{"messages":"At least one message is required","model":"must not be blank"}`.
- Unreadable JSON (`OllamaExceptionHandler`, controller-scoped) → `400 {"status":400,"message":"Invalid JSON format: <Jackson message>","timestamp":"<Instant>"}`.
- Upstream non-2xx before streaming (`WebClientResponseException`) → the same status, `Content-Type: application/json`,
  upstream body verbatim, e.g. `404 {"error":"model 'nope' not found"}`.
- `/chat/tools` without tools → `400 {"error" : "At least one tool definition is required"}`
  (IllegalArgumentException → global handler).
- Exceeding `ollama.max-tool-call-iterations` (8) → IllegalStateException mid-stream (the stream is already 200).
- `principal.getUsername()` in `/chat` would NPE if the principal is null, but security prevents that.

**Function calling** (`service/ollama/OllamaFunctionCallingService`), per iteration:
1. Post the full history with `tools` to `/api/chat` and stream every upstream chunk to the client.
   - Once a chunk with non-empty `tool_calls` has been seen, the upstream `done:true` chunk is re-emitted as
     `done:false` (a copy with model, created_at, message).
2. After the upstream completes, take the **last** chunk message with tool_calls, append it to the history, and run
   each call through `OllamaToolRegistry`.
   - For each result, emit a synthetic chunk `{model, created_at: Instant.now().toString(), message: <tool msg>, done:false}`.
   - Recurse.
3. With no tool calls, append the last message and finish.

The client stream ends with the upstream's terminal `done:true` chunk, which has `"message" : null`.

- **Tool-call ids** are passed through from upstream (the mock sends `toolcall-<uuid>`). The backend generates none,
  and tool result messages carry no id, only `tool_name`.
- Tool `content` is the JSON string of the result written with the **app ObjectMapper**, so it is pretty-printed in
  docker, e.g. `"{\n  \"page\" : 0,\n  \"products\" : [ ],\n  \"size\" : 25,\n  \"total\" : 0\n}"`.

Tools (`OllamaToolDefinitionCatalog`, `function/*`):
- `list_products(limit=25, offset=0, category, inStockOnly)`
  - Repairs leaked markup in `category`: `x</parameter><parameter=inStockOnly>true`.
  - A category containing `<` or `>` is an error.
  - Returns `ProductListDto` JSON.
- `get_product_snapshot(productId | name)`
  - Takes `productId` or `name` (oneOf required).
  - Returns a `ProductDto`.
- Errors in either tool become `{"error":"..."}` tool content: "Product not found", argument messages, or
  "Internal error while ...".

---

## 5. Internal API (`/internal/v1`), event feed, broker

### 5.1 Auth and routing

`internal/InternalApiConfig`, `internal/security/*`:
- `ServiceTokenFilter` is registered as a servlet filter just before Spring Security, on `/internal` and `/internal/*`.
  Spring Security then `permitAll`s internal paths, and CORS is disabled for them.
- The header is `X-Service-Token`. There is one token per caller:
  - `internal.service-tokens.warehouse` (alias `warehouse.service-token`, env `WAREHOUSE_SERVICE_TOKEN`)
  - `PAYMENT_SERVICE_TOKEN`
  - `NOTIFICATION_SERVICE_TOKEN`
- Tokens are compared as SHA-256 digests in constant time, and every accepted caller is compared (no early exit).
- Decision:
  - None of the path's callers has a token → `404 {"message": "Not found"}` (filter template body).
  - Token missing or matching none → `401 {"message": "Invalid service token"}`.
- First full-regex match wins:

| Path regex | Callers |
|---|---|
| `/internal/v1/orders/\d+/payment` | PAYMENT |
| `/internal/v1/orders/\d+` | WAREHOUSE, PAYMENT |
| `/internal/v1/jwks\.json` | all three |
| `/internal/v1/events` | all three |
| `/internal/v1/webhooks/export` | NOTIFICATION |
| `/internal/v1/inventory/(levels\|export)` | WAREHOUSE |
| `/internal/v1/orders/by-reservation/[^/]+` | WAREHOUSE |
| everything else | WAREHOUSE |

Other exclusions: internal paths are absent from springdoc, traffic capture and Logbook (`/internal/**`).
Error bodies use the normal handlers: `CustomException` → `{"message"}`, validation → a field map.

### 5.2 Endpoints and shapes

| Method + path | Input | Output | Errors |
|---|---|---|---|
| `GET /internal/v1/jwks.json` | — | `{"keys":[{"kty":"RSA","use":"sig","alg":"RS256","kid":<RFC7638 thumbprint, b64url>,"n","e"}]}` (`security/JwtTokenProvider.jwks`). The key comes from `JWT_SIGNING_KEY` (base64 PKCS#8, ≥2048-bit) or is ephemeral per start | |
| `GET /internal/v1/products?ids=1,2` | optional ids | `[InternalProductDto{id,name,category,price,stockQuantity}]`, sorted by id; all products when `ids` is absent | |
| `POST /internal/v1/inventory/levels` | `{"levels":[{productId≥1,quantity≥0,ledgerVersion≥1}]}` (≤1000) | `{"applied":n,"ignored":m}`. Applied in (productId, ledgerVersion) order; only `ledgerVersion > stock_ledger_version`; 0→>0 fires back-in-stock (`service/stock/StockProjection`) | 400 validation |
| `GET /internal/v1/inventory/export?afterProductId&limit=500` | | `{"items":[{productId,quantity}],"nextAfterProductId":<last id or null when the page is not full>}` | 400 `limit must be between 1 and 500`, `afterProductId must not be negative` |
| `GET /internal/v1/orders/by-reservation/{uuid}` | | `{"orderId":n}`. First inserts a tombstone into `stock_reservation_claims` (V26), each step in its own commit. 404 is final; on a hit the tombstone is deleted | 404 "Order not found"; non-UUID → 400 type mismatch |
| `GET /internal/v1/orders/{id}` | | `InternalOrderDto` | 404 "Order not found" |
| `GET /internal/v1/orders?ids=..` | ≤100 | `[InternalOrderDto]` sorted by id; unknown ids skipped | 400 "At most 100 ids are allowed" |
| `GET /internal/v1/orders?status=PAID&fulfilment=NONE&page=0&size=20` | | `PageDto<InternalOrderDto>`, oldest first; size clamped 1..100, page ≥0 | |
| `PUT /internal/v1/orders/{id}/fulfilment` | `{"state":FulfilmentState}` ("state is required") | `InternalOrderDto`. One forward step: NONE→AWAITING_PICK→PICKED→PACKED→SHIPPED→DELIVERED. SHIPPED and DELIVERED also set the order status and publish shipment events (`OrderService.applyFulfilmentState`) | 409 |
| `POST /internal/v1/orders/{id}/warehouse-cancel` | | `InternalOrderDto` | 409 |
| `POST /internal/v1/orders/{id}/refunds` | `{requestId:UUID, amount≥0.01 (8.2), reference≤255}` | `InternalOrderDto`. Order locked; a replayed requestId with the same order and amount returns the order unchanged. Only DELIVERED orders. A full refund releases the coupon redemption. Publishes `refund.booked` `{amount, requestId}` (`internal/service/InternalRefundService`) | 404; 409 "requestId already used with a different refund", "Only delivered orders can be refunded; order is X", "Refund of A exceeds the refundable amount of B" |
| `POST /internal/v1/orders/{id}/payment` (consumes JSON) | raw body + `X-Payment-Signature: t=<epoch>,v1=<hex>[,v1=...]` | `{"orderId":n,"orderStatus":"PAID"\|...}` | see below |
| `POST /internal/v1/notifications` | `{requestId*, username*, template*, properties≤20}` | `202` with an empty body. Templates allowed: ORDER_SHIPPED, ORDER_DELIVERED, RETURN_UPDATED, SHIPMENT_OUT_FOR_DELIVERY, SHIPMENT_DELIVERY_FAILED (else 400 with the long message). Renderer validation of properties; unknown user → 404 "User not found"; a replayed requestId (already in `email_events.request_id`) is a no-op. Publishes `CustomerNotificationRequestedEvent` | |
| `GET /internal/v1/events?after&limit&types` | | `EventFeedDto` (5.3) | 400 |
| `GET /internal/v1/webhooks/export` | | `{"subscriptions":[{id,username,url,events,secret(decrypted),active,description,createdAt,updatedAt,consecutiveFailures}],"inboxes":[{token,username,createdAt}]}` ordered by id (`dto/webhook/WebhookExportDto`) | |

`InternalOrderDto` (`internal/dto/InternalOrderDto`), in order:
- `id, username, status, fulfilmentState` (null → NONE)
- `subtotalAmount` (null → total), `discountAmount` (null → 0), `totalAmount`, `couponCode`,
  `refundedAmount` (null → 0), `amountDue` (`OrderAmounts.amountDue`)
- `shippingAddress{street,city,state,zipCode,country}`
- `items[{productId,productName,category,quantity,unitPrice}]`
- `createdAt`, `updatedAt` (LocalDateTime, Jackson ISO form)
- `reservationExpiresAt` (NON_NULL, UtcMillis)

BigDecimals are written as JSON numbers at their stored scale (e.g. `40.00`).

**Payment result** (`internal/controller/InternalPaymentController`, `internal/service/InternalPaymentService`,
`internal/security/PaymentSignatureVerifier`):

Signature check:
- HMAC-SHA256 over `t + "." + rawBody`, keyed with `PAYMENT_WEBHOOK_SECRET` (UTF-8).
- Hex, constant-time compare, any `v1` may match; a duplicate `t` fails.
- Skew ≤ 300 s.
- A blank secret rejects everything.
- Failure → `401 {"message":"Invalid payment signature"}` (via CustomException).

After the signature:
- Parse and validate `PaymentResultDto{requestId*,paymentId*,status*:CAPTURED|FAILED,amount* ≥0.00 (8.2), currency ^[A-Z]{3}$, failureCode ≤64}`.
  - Malformed → `400 {"body":"Malformed payment result"}`.
  - Violations → a `TreeMap` field→message (sorted keys).
- FAILED without a `failureCode` → 400 "failureCode is required for FAILED payments".
- Unknown order → 404.

Replay: the same requestId with the same order, payment and status returns the first answer; a mismatch → 409
"requestId already used with a different payment result".

CAPTURED:
- The same paymentId already captured is a 200 no-op.
- Another capture, a non-PENDING order, or a reused paymentId → 409 "Order is not payable".
- `amount != amountDue` → `422` "Payment amount X does not match the amount due Y" (2dp HALF_UP).
- Otherwise PAID; record `order_payments` (currency default `USD`); publish `order.paid {paymentId}`; email
  PAYMENT_RECEIVED `{orderId, amount, currency}`.

FAILED:
- Record the payment once per paymentId.
- If PENDING: publish `payment.failed {paymentId, failureCode}` and email PAYMENT_FAILED `{orderId, failureCode}`.
- The order status is unchanged.

A `payment_notifications` row stores the answer for replay.

### 5.3 Domain event feed (outbox)

`event/*`, `repository/event/DomainEventRepository`. Tables: V16 `domain_events`, V24 `span_id`, V27 `published_at`,
V29 `feed_position` plus the feed head row.

- **Recording** (`DomainEventRecorder`): a synchronous `@EventListener` at `HIGHEST_PRECEDENCE`, so the insert is in
  the business transaction. Columns:
  - `event_id`, `type` (wire name), `order_id`, `username`
  - `occurred_at` (truncated to ms), `recorded_at`
  - `payload = DomainEventPayloads.data(data)`: top-level keys sorted (TreeMap), BigDecimal plain, compact. Nested
    maps are not re-sorted; `properties` is put as a TreeMap by its producer.
  - `request_id`, `trace_id`, `span_id` from the MDC (null for scheduled work)
- **Positions** (`FeedPositions.assignCommitted`, its own tx, before every read):
  - Lock head row 1.
  - For unpositioned rows in sequence order (batches of 500), `pos = max(last+1, sequence)`.
  - This makes the feed commit-ordered: a late commit gets a position above everything already served.
- **Read** (`EventFeedService.read`, `GET /internal/v1/events`):
  - `after` defaults to 0. A non-integer or negative value → 400 "after must be a non-negative integer".
  - `limit` defaults to 100, range 1..200, else 400 "limit must be between 1 and 200".
  - `types` is comma-separated wire names; an unknown one → 400 "Unknown event type 'x'"; blank means all.
  - Rows with `feed_position > after`, ordered by position, `limit+1` fetched.
  - Response (`dto/event/EventFeedDto`, order `events, nextCursor, hasMore`):
    - `nextCursor` = the last served position, or `after` when the page is empty.
    - `hasMore` = more than `limit` rows existed.
  - Each event (`FeedEventDto`, `@JsonInclude(ALWAYS)`, order
    `sequence,id,type,occurredAt,orderId,username,data,requestId,traceId,spanId`):
    - **`sequence` in the feed is the feed_position**, not the insert sequence.
    - `occurredAt` = `ISO_INSTANT` (ms; Java ISO_INSTANT drops `.000`, so `2026-11-29T10:00:00Z` when the millis are 0).
    - `data` = `@JsonRawValue` of the stored compact payload, embedded raw inside an otherwise pretty-printed body under
      docker. Byte-exact decimals (`40.00`) matter: notification-service-rs relies on them.
- **Retention**: `DomainEventRetentionJob`, every PT1H with an initial delay of PT5M. Deletes `recorded_at < now - P30D`.

Event types (`event/CommerceEventType`). Every `CommerceEvents.publish` call puts `orderId`, `status` and `totalAmount`
into `data`, plus any extras:

| Wire name | Webhook-visible | data (keys sorted on the wire) | Publisher |
|---|---|---|---|
| `order.created` | yes | orderId,status,totalAmount | `OrderService:337` |
| `order.paid` | yes | +paymentId (internal) or base (status change) | `InternalPaymentService`, `OrderService:445,625` |
| `order.cancelled` | yes | +reason ∈ CUSTOMER\|ADMIN\|RESERVATION_EXPIRED\|WAREHOUSE\|ACCOUNT_ERASURE | `OrderService:671` |
| `shipment.shipped` / `shipment.delivered` | yes | base | `OrderService:445,625` |
| `refund.booked` | yes | +amount,+requestId | `InternalRefundService` |
| `payment.failed` | yes | +paymentId,+failureCode | `InternalPaymentService` |
| `order.reservation-expired` | yes | exactly orderId,expiredAt,totalAmount | `OrderService:585` |
| `card-refund.requested` | no (internal) | exactly requestId,orderId,amount,reason | `service/payment/CardRefunds:60` |
| `notification.requested` | no | exactly requestId,template,recipientEmail,recipientName("First Last" or username),properties(sorted map). orderId null. Event id = nameUUID("notification.requested:"+requestId) or random | `NotificationFeedRecorder` (only `notifications.delivery=feed`) |
| `stock.restore-requested` | no | exactly orderId,actor,lines[{productId,quantity}] | `OrderService:673`, together with order.cancelled when the order held stock |

Tombstones: two kinds.
- `stock_reservation_claims`: the by-reservation lookup above.
- Warehouse's RELEASED tombstone for a release that overtakes its reserve (warehouse side; see `AbandonedReservations`).

### 5.4 Broker (Artemis), external, not embedded

- The `ActiveMQConnectionFactory` is built from `spring.artemis.broker-url` (docker: `tcp://activemq:61616`,
  `admin/admin`, pool max 10). See `config/BrokerConfig` (`@Profile("!test")`; unit tests use Boot's embedded broker).
- Creating the factory does not connect.
- The JMS health contributor is disabled.
- Protocol: **Artemis core (JMS 3, jakarta)**.

**Event relay** (`event/broker/EventRelay`, `EventMessages`). Active only with `events.transport=broker`
(`EVENTS_TRANSPORT`; production = broker, default = feed). The feed is always served.

- Schedule: `@Scheduled(fixedDelay=events.broker.relay-interval PT1S, initialDelay PT5S)`, synchronized.
- Each run handles up to 20 batches of 100 `published_at IS NULL` rows in sequence order:
  1. A read-only tx loads the batch.
  2. A transacted JMS session sends to `session.createTopic(address)` (multicast address `awesome.commerce.events`)
     and commits.
  3. A second tx sets `published_at`.
- Rows with `recorded_at` older than `events.broker.max-age` (PT24H) are marked published without being sent
  (WARN logged).
- Duplicate-ID rejection (`ActiveMQExceptionType.DUPLICATE_ID_REJECTED`, AMQ222059) of a batch commit triggers a resend
  one event per transaction. An event rejected alone is marked published (counter `events.relay.duplicates`).
  The awesome-localstack contract doc still says "retries until the id leaves the cache"; the code here is newer.
- A broker or DB failure gives exponential backoff 1, 2, 4 … 30 s, logged once per outage.
- Metrics: `events.relay.pending|published|skipped|failures|duplicates`.

Message (`EventMessages.toMessage`):

| Part | Value |
|---|---|
| Body | `TextMessage`, compact JSON of `FeedEventDto` via a fresh default `JsonMapper`. **`sequence` = insert sequence** (not feed position) |
| `type` (string) | wire name |
| `eventId` (string) | UUID |
| `sequence` (long) | insert sequence |
| `orderId` (long) | only when non-null |
| `JMSXGroupID` (string) | `order-<orderId>` or `event-<eventId>` |
| `_AMQ_DUPL_ID` (string) | eventId, unless `events.broker.duplicate-detection=false` |
| `JMSCorrelationID` | the event's requestId, when present |
| `traceparent` (string) | from `tracing.currentTraceparent()` inside the `publish <type>` span resumed from the stored `00-<traceId>-<spanId>-01` |

Topology: from `awesome-localstack/docs/EVENT_BROKER_CONTRACT.md`, declared in the broker config, not by the backend.
- Address `awesome.commerce.events` (MULTICAST).
- Consumer queues `awesome.commerce.events.{warehouse-service,payment-service,notification-service}`, read by FQQN
  `<address>::<address>.<service>`.
- DLA `commerce.events.DLA` with `DLQ.<queue>` filtered on `_AMQ_ORIG_QUEUE`.
- Max 5 delivery attempts, redelivery 1 s ×2.
- No expiry.

**Email queue**:
- `EmailJmsTemplate` sends to destination `activemq.destination=email`, a **queue**: `convertAndSend(String)` with
  default pub-sub off.
- Body: `JsonTextMessageConverter`, `TextMessage` of `EmailDto{to,subject,message,template,properties}` via the **app
  ObjectMapper** (pretty under docker).
- String property `_awesome_ = "com.awesome.testing.dto.email.EmailDto"`.
- Session transacted. No correlation or traceparent property.
- The consumer is `jms-email-consumer` or notification-service. With `app.email.transport=local-outbox` (aitesters,
  local) no broker is touched.

Sibling consumers. Both sibling ports speak AMQP 1.0 to the same Artemis acceptor:

| Service | Calls to backend (all with `X-Service-Token`, `X-Request-Id`, child `traceparent`) | Broker |
|---|---|---|
| warehouse-service-rs (`PORTING.md` §4, §6) | `GET orders/{id}`, `GET orders?status&fulfilment&page&size`, `GET orders?ids=`, `PUT orders/{id}/fulfilment`, `POST orders/{id}/warehouse-cancel`, `POST orders/{id}/refunds`, `GET products[?ids]`, `POST inventory/levels`, `GET inventory/export?afterProductId&limit=500`, `GET orders/by-reservation/{id}`, `POST notifications`, `GET jwks.json`, `GET events?after&limit=100&types=order.cancelled,stock.restore-requested`. Its timeouts: 2 s connect, 10 s read | AMQP 1.0 (`fe2o3-amqp`) on `<address>::<address>.warehouse-service`. Settles failures as `modified{delivery-failed}` |
| payment-service-rs (`src/backend.rs`) | `GET orders/{id}`, `POST orders/{id}/payment` (signed raw body), `GET jwks.json`, `GET events` (card-refund.requested) | AMQP 1.0, payment-service queue |
| notification-service-rs (`PORTING.md`) | `GET jwks.json`, `GET events?after&limit=100&types=…`, one-time `GET webhooks/export` | AMQP 1.0 for events and for the `email` queue (`_awesome_` property) |

The backend in turn calls warehouse-service `/internal/v1/stock/**` with `Authorization: Bearer <BACKEND_SERVICE_TOKEN>`
(section 7.3). The backend never calls payment or notification.

All consumer JWT verification uses the backend JWKS. RS256 only, with `kid` required.

---

## 6. Webhooks delivery (`service/webhook/*`, `docs/WEBHOOKS.md`)

- **Enabled switch**: `webhooks.enabled` (`WEBHOOKS_ENABLED`). Production sets it **false**: the notification-service
  owns webhooks, and the backend endpoints stay mapped but record no deliveries. With the switch off,
  `test`/`redeliver` → 409 "Webhook delivery is disabled on this backend".
- **Fan-out**: `WebhookEventListener`, `@TransactionalEventListener(AFTER_COMMIT, fallbackExecution)`, webhook-visible
  types only. Delivery rows are written in their own tx (`WebhookDeliveryLog.recordEvent`), one per active subscription
  of the order owner listing the type. They are then dispatched on the `WebhookDispatcher` pool
  (`ThreadPoolExecutor(2,4,60s, queue 200)`); when full, they wait for the retry job.
- **Body** (`WebhookPayloads`): compact `{"id":<eventId>,"type":<wire>,"createdAt":ISO_INSTANT(ms-truncated),"data":<TreeMap>}`
  with BigDecimal plain. Ping: type `webhook.ping`, data `{message:"Webhook test from Awesome Testing", subscriptionId}`
  (sorted).
- **Headers**: `Content-Type: application/json`, `User-Agent: AwesomeTesting-Webhooks/1.0`, `X-Webhook-Id: <delivery id>`,
  `X-Webhook-Event`, `X-Webhook-Signature: t=<epoch>,v1=<hex HMAC-SHA256(secret incl. "whsec_", t+"."+body)>`,
  `X-Request-Id` (stored), `traceparent` (stored trace, new parent per attempt).
- **Secrets**: `whsec_` + base64url(32 random bytes, no padding). Encrypted at rest with the MFA `TextEncryptor`
  (`security/mfa/MfaSecurityConfig`, `VersionedMfaTextEncryptor`, which also reads the retired `Encryptors.delux` format).
  A Rust port must decrypt the same format; that is out of this section's scope and must be checked against those classes.
- **HTTP**: a hand-written HTTP/1.1 socket client (`WebhookHttpSender`) that connects to the pre-vetted IPs and sends
  `Host`/SNI.
  - 5 s timeout. No redirects (3xx = failure).
  - Response headers ≤ 8 KiB, at most 5 informational responses, body read ≤ 4 KiB, snippet 500 chars.
- **SSRF**: `WebhookUrlPolicy` and `WebhookAddressRules` (see the docs table) apply at create, update and every attempt.
- **Retry**: `WebhookRetryJob`, `@Scheduled(fixedDelay=PT30S, initialDelay=PT30S)`, batch 20.
  - Backoff `initial(PT1M) × 2^(attempts-1)` (shift capped at 20); FAILED after 8 attempts.
  - Lease = timeout×2 + 30 s.
  - The subscription's consecutive-failure count disables it at 20 (`disabledReason`).
- **Inbox**: `inbox://<token>`. Deliveries are stored, not sent: body ≤ 16 KiB, cut on a UTF-8 boundary; the last 50
  are kept; status 200 is recorded.

---

## 7. Scheduled jobs and background workers

The scheduler is `ThreadPoolTaskScheduler` with pool size 4, prefix `app-scheduler-`, bean names `taskScheduler` and
`emailTaskScheduler` (`config/AsyncConfig`). No job is profile-gated. Each job checks a property at runtime: the native
image keeps one bean graph.

| Job | Schedule | Gate | What it does | Source |
|---|---|---|---|---|
| Traffic publisher | fixedDelay 500 ms | — | Drains the event queue to STOMP topics | `traffic/TrafficPublisher` |
| Traffic flush | fixedDelay `app.traffic.persistence-flush-interval` 100 ms | — | Writes traffic rows in batches of 100 | `traffic/TrafficLogBuffer` |
| Traffic retention | fixedDelay PT24H (runs at start) | — | Deletes rows older than P1D and stale session bindings | `traffic/TrafficLogRetentionService` |
| Traffic history masker | once at start (ApplicationRunner) | rules version | Re-masks old rows | `traffic/TrafficHistoryMasker` |
| Email retry | fixedDelay PT1M, init PT1M | `app.email.retry.enabled` | Claims ≤20 due `email_events` (FAILED with attempts<5 and next_attempt due, or QUEUED older than 20 min), resets them to QUEUED and re-sends under the stored request id and traceparent. Backoff `min(2^(n-1) min, 1 h)`, 5 attempts | `service/email/EmailRetryJob`, `EmailEventService` |
| Email delayed send | one-shot at now + random **10 s–10 min** (`RandomDelayGenerator`, not under the `test` profile) | — | `jmsTemplate.convertAndSend("email", EmailDto)`. On success the event becomes `SENT_TO_SMTP_SINK`, otherwise FAILED with backoff | `service/EmailService` |
| Reservation expiry | fixedDelay PT15S, init PT15S | `orders.reservation.expiry-job.enabled` | ≤50 PENDING orders with `reservation_expires_at <= now`; each runs `OrderService.expireIfDue` (SKIP LOCKED) and publishes order.cancelled(RESERVATION_EXPIRED), order.reservation-expired and stock.restore-requested | `service/reservation/ReservationExpiryJob` |
| Stock command dispatcher | fixedDelay PT5S, init PT5S, plus `dispatchSoon()` after commits | `warehouse.stock-commands.enabled` | Sends `stock_command_outbox` rows: INITIAL_STOCK → `PUT /internal/v1/stock/items/{id}` `{initialQuantity,actor,requestId}`, then applies the returned level; DELETE → `DELETE …/items/{id}`. Claims 50 rows with `FOR UPDATE SKIP LOCKED` and a 1 min lease, at most 10 rounds; a failure retries after PT5S; `last_error` ≤500 chars | `service/stock/StockCommandDispatcher` |
| Abandoned reservation release | one background thread, queue 100 | `warehouse.abandoned-reservations.async` | `POST /internal/v1/stock/reservations/{id}/release` after a reserve with an unknown outcome | `service/stock/AbandonedReservations` |
| Webhook retry | fixedDelay PT30S, init PT30S | `webhooks.retry.enabled` and `webhooks.enabled` | See section 6 | `service/webhook/WebhookRetryJob` |
| Domain event retention | fixedDelay PT1H, init PT5M | `events.retention-job.enabled` | Deletes events older than P30D | `event/DomainEventRetentionJob` |
| Event relay | fixedDelay PT1S, init PT5S | `events.transport=broker` | Section 5.4 | `event/broker/EventRelay` |

### 7.1 Notification routing (`notifications.delivery`, production = `feed`)

- **`email`** (default): `CommerceNotificationListener` (AFTER_COMMIT, REQUIRES_NEW) renders with
  `CustomerEmailRenderer` and calls `EmailService.sendEmail(.., requestId)`.
- **`feed`**: `NotificationFeedRecorder` (synchronous, in the business tx) records `notification.requested`.
  Back-in-stock also goes to the feed.
- Account emails (password reset and similar) always go out by email.
- Back-in-stock: `StockReplenishedEvent` (0 → >0) emails the wishlist watchers with `notifyWhenAvailable`, with
  properties `{productId, productName}`, and sets `last_notified_at`.

### 7.2 Payment, tender, refunds

These services publish only through the events above. For the internal endpoints they serve, see 5.2.

- **Card refund request**: `service/payment/CardRefunds` publishes `card-refund.requested`, triggered by
  `OrderCancelledListener` and `RefundBookedListener` with refund-leg splitting (`CardFirstRefundSplitter`; gift card
  and loyalty legs are handled locally).
- **payment-service**: consumes the card refund request from the feed or the broker.
- **Tender / gift cards / loyalty**: everything stays inside the backend (`service/tender/*`), with no outbound
  protocol.

### 7.3 Stock ledger client (`service/stock/StockLedgerClient`)

| Item | Value |
|---|---|
| HTTP client | JDK `HttpClient`, HTTP/1.1, no redirects |
| Base URL | `warehouse.url` (`http://warehouse-service:4003`) |
| Timeouts | connect PT2S, read PT5S |
| Headers | `Authorization: Bearer <BACKEND_SERVICE_TOKEN>` (omitted when blank, with a WARN), `X-Request-Id`, `traceparent` (`tracing.outgoingTraceparent`), `Accept: application/json` |
| Request bodies | compact JSON |
| Transactions | Refuses to run inside a DB transaction (`IllegalStateException`) |

Calls:

| Call | Request | Response |
|---|---|---|
| `POST /internal/v1/stock/reservations` | `{reservationId,username,lines[{productId,quantity}]}` | `{reservationId,lines[{productId,quantityAfter,ledgerVersion}]}` |
| `POST /internal/v1/stock/reservations/{id}/confirm` | `{orderId}` | |
| `POST /internal/v1/stock/reservations/{id}/release` | | |
| `POST /internal/v1/stock/adjustments` | `{productId,delta,reason,requestId,actor}` | `LedgerMovementDto` (+`ledgerVersion`) |
| `PUT /internal/v1/stock/items/{id}` | | `{productId,quantity,ledgerVersion}` |
| `DELETE /internal/v1/stock/items/{id}` | | |
| `GET /internal/v1/stock/movements?productId&page&size` | | Spring page; total from `totalElements` or `page.totalElements` |

Status handling:
- 2xx: the parsed body (blank → `{}`).
- 404 and 409: `StockLedgerRejection(status, message, productId)`.
- Anything else, a timeout or a parse error: `503 {"message":"Inventory service unavailable"}`.

---

## 8. Correlation, tracing, logging, actuator

### 8.1 Correlation (`correlation/*`)

- **`CorrelationFilter`** (`HIGHEST_PRECEDENCE`, runs on async and error dispatches too):
  - Keeps `X-Request-Id` if it matches `[A-Za-z0-9._-]{1,128}`, else generates a UUIDv4.
  - Keeps the trace id of a valid `traceparent` (`00-<32hex>-<16hex>-<2hex>`, non-zero ids, lowercase only), else
    generates 32 random hex chars.
  - Always creates a new 16-hex span id.
  - Writes the MDC `requestId`, `traceId`, `spanId`.
  - **Echoes `X-Request-Id` on every response** (exposed via CORS).
- Outbound `traceparent`: `00-<trace>-<new span>-01`. The flag is always `01` with tracing off.
- `ServerSpanCorrelationFilter` (+2): with tracing on, replaces the MDC ids with the server span's.
- GraphQL traffic adds `X-Correlation-Id` (a traffic id, not the request id). gRPC adds the `x-correlation-id`
  trailer.
- Tracing (`docs/TRACING.md`, `TracingConfiguration`, `TracingSampler`):
  - Off unless `TRACING_ENABLED`.
  - OTLP/HTTP to `TRACING_OTLP_ENDPOINT` (default `http://jaeger:4318/v1/traces`), service.name `backend`, W3C only,
    no baggage.
  - Parent-based sampler; INTERNAL roots (scheduled ticks) are dropped.
  - Spans: `http <method> <route>`, Ollama `http post` client, `publish <type>`, `send email`, `deliver webhook`,
    `send stock command`.

### 8.2 Logging

- Pattern (base): `%d{yyyy-MM-dd HH:mm:ss} [%thread] %-5level [%X{traceId:-},%X{requestId:-}] %logger{36} - %msg%n`.
  docker and local use `%d{HH:mm:ss.SSS}` on the console.
- File: `logs/application.log`.
- Production sets `LOGGING_STRUCTURED_FORMAT_CONSOLE=ecs`: ECS JSON with `requestId`, `traceId` and `spanId` as
  top-level fields.
- Levels: `com.awesome.testing` DEBUG; Logbook INFO (docker: TRACE, overridden to INFO by server).
- **Logbook** (`config/LogbookConfig`, `PrettyPrintingHttpLogFormatter`):
  - JSON style, chunk size 1000.
  - Excludes swagger, api-docs, actuator, favicon, ollama generate/chat, 2fa, `/internal/**` and graphql.
  - Obfuscates the headers `authorization`, `x-secret`, `x-service-token`, `cookie` and the JSON body fields
    `password, newPassword, confirmPassword, token, refreshToken, accessToken, challengeToken, code, secret, otpAuthUri, qrCodeDataUri, recoveryCodes`.

### 8.3 Actuator

- Exposure: `*` (base, docker, local). aitesters and production set
  `MANAGEMENT_ENDPOINTS_WEB_EXPOSURE_INCLUDE=health,info,prometheus`.
- Public: `/actuator/health`, `/actuator/health/**`, `/actuator/info`, `/actuator/prometheus`. All other `/actuator/**`
  requires ADMIN (`WebSecurityConfig`).
- Health has the liveness and readiness groups (k8s probes are enabled in containers).
  [live 3.25.1] `GET /actuator/health` → `{"groups":["liveness","readiness"],"status":"UP"}` (compact; actuator uses
  its own mapper).
- `management.health.jms.enabled=false`, so DB is the main contributor.
- Custom meters: `traffic.events.dropped|pending`, `traffic.persistence.dropped|failed|pending`, `events.relay.*`, and
  webhook and stock-command metrics in their classes.

---

## 9. Risks and surprises for a Rust port

1. **Artemis core protocol**: there is no Rust client. Publishing needs AMQP 1.0 with exact equivalents:
   - `_AMQ_DUPL_ID` and `JMSXGroupID` as application properties (AMQP group-id maps to JMSXGroupID; check the Artemis
     conversion);
   - a String vs Long property type for `sequence` and `orderId`;
   - `JMSCorrelationID` as the AMQP correlation-id;
   - a TextMessage body (an `amqp-value` string, which Artemis converts for core consumers);
   - a transacted multi-message send (AMQP transactions via a coordinator link);
   - duplicate-rejection detection on commit (AMQ222059 surfaces as an AMQP rejected/transaction error, not a typed
     exception);
   - multicast address semantics (`topic` vs FQQN).

   The email queue (`email`, anycast) needs the `_awesome_` property plus the pretty-printed body. The consumers are
   already AMQP (sibling ports) and Java core (jms-email-consumer). Test both directions.
2. **SockJS + STOMP** server for `/api/v1/ws-traffic`, with STOMP CONNECT-header auth, ERROR frames on AccessDenied,
   and 500 ms batching. No mature Rust SockJS crate exists.
3. **graphql-java message parity**: classifications (`ValidationError`, `InvalidSyntax`, `ExecutionAborted`), the
   exact texts of complexity, depth, validation and variable errors, `locations: []` on resolver errors, `errors`
   before `data`, the extensions key order, and the 200 vs 400 split by Accept type. async-graphql differs in all of
   these.
4. **Jackson quirks on the wire**:
   - pretty-printing in production (`" : "` style), also inside SSE data lines (multi-line `data:`);
   - leaked `@AssertTrue` getters in Ollama messages;
   - `keepAlive` camelCase sent to Ollama;
   - `LocalDateTime.toString` trimming;
   - BigDecimal scale preserved as JSON numbers (`40.00`);
   - `ISO_INSTANT` dropping `.000`;
   - the filter error-body template with 4-space indent and a trailing newline;
   - the ISO-8859-1 charset on GraphQL filter errors;
   - empty-body 404 on traffic detail.
5. **Two different `sequence` meanings**: the feed serves `feed_position`, the broker body and property carry the
   insert `sequence`. Both are part of the contract.
6. **Deterministic ids** via `UUID.nameUUIDFromBytes` (MD5 v3 without a namespace).
7. **gRPC health and reflection are behind the admin-JWT interceptor**. In tonic, add the auth layer to
   `tonic-health` as well, or health checks will differ.
8. Feed reads run a **write transaction** (`FeedPositions.assignCommitted`, a head-row lock) on every GET. Copy it, or
   commit-ordering guarantees are lost (finding F1).
9. Webhook secrets and MFA secrets use a custom versioned `TextEncryptor` (including the retired
   `Encryptors.delux` format). Its byte format must be reproduced to read existing rows; check
   `security/mfa/VersionedMfaTextEncryptor`.
10. Internal 404/401 bodies come from a servlet filter (the 4-space template), while controller errors are
    pretty-printed Jackson. Both shapes appear on `/internal/**`.
11. `traffic_log` capture depends on the "Swagger-documented `@RestController`" rule. A Rust port needs an explicit
    allow-list of routes to capture.
12. The course bugs (GraphQL malformed→401, traffic detail 500) are **already fixed** in 3.25.2. Do not port them back.
