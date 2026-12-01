# Public REST HTTP contract (backend v3.25.2) — porting survey

Source: the v3.25.2 snapshot, package root `src/main/java/com/awesome/testing` (paths below are relative to it
unless they start with `src/main/resources`). Out of scope here: `/internal/v1/**`, GraphQL, gRPC, WebSocket/STOMP,
the traffic feed and Ollama. These are referenced only where they change the REST behaviour.

**Provenance tags used in this section**

- *(src)*: read from source code. This is the default when no tag is given.
- *(live-3.25.1)*: observed earlier in this session by probing the local stack's backend container
  (`slawekradzyminski/backend:3.25.1`, profile `local`, direct port, no gateway). Version 3.25.1 is one patch
  behind 3.25.2. Every live fact was cross-checked against the 3.25.2 source, and no conflict was found.
- *(live-prod)*: a few anonymous GETs against `https://awesome.byst.re` (v3.25.2, profiles `docker,server`),
  made only for the traffic-log detail bug.
- `scratchpad/apidocs.json` is the `/v3/api-docs` document fetched from the 3.25.1 local stack *(live-3.25.1)*.

---

## 1. Cross-cutting behaviour

### 1.1 Profiles that change the wire format

| Setting | `local` | `docker` (+`server` = production awesome.byst.re) | `aitesters` (staging) |
|---|---|---|---|
| `spring.jackson.serialization.indent-output` | true | true | **false** |
| `server.error.include-message` / `include-binding-errors` | always / always | never / never | never / never |
| `app.traffic.legacy-public-access` | false | **true** (server profile) | false |
| `app.traffic.obfuscate-emails` | false | true (server) | true |
| `security.jwt.refresh-token.legacy-uuid-format` | false | true (server) | false |
| local email outbox endpoints | active | inactive (404 / removed from docs) | active, requires `X-Local-Outbox-Key` |
| `password-reset.expose-token-in-response` | true | false | false |
| rate limiting `security.rate-limit.enabled` | env `SECURITY_RATE_LIMIT_ENABLED`, default **false** in every profile | | |

Files: `src/main/resources/application*.yml`.

**Pretty-printing.** With `indent-output: true` Jackson uses its DefaultPrettyPrinter. Objects print as
`{\n  "k" : v\n}`, with a two-space indent and a space on both sides of the colon. Arrays of scalars print inline
(`[ "a", "b" ]`), and an empty array prints as `[ ]` *(live-3.25.1)*. A byte-exact port must reproduce this
printer, including ` : ` and `[ ]`. The aitesters profile emits compact JSON.

### 1.2 Jackson configuration

Spring Boot 4.1.2 with **Jackson 3** (`tools.jackson`) *(src: pom.xml, StrictRequestJsonConfig)*.

- **Naming:** camelCase field names, exactly as declared. There is no naming strategy.
- **Property order:** field declaration order, not alphabetical *(live-3.25.1, consistent with every DTO)*.
- **Null handling:** nulls are **included by default**; there is no global NON_NULL. The exceptions are the
  per-field `@JsonInclude(NON_NULL)` fields listed in §3. For example, `LoginResponseDto` without MFA prints
  `"challengeToken": null, "challengeExpiresAt": null` *(live-3.25.1)*.
- **Dates:** written as ISO strings, not timestamps (the Jackson 3 default).
  - `LocalDateTime` has no offset and uses ISO_LOCAL_DATE_TIME. The fraction is printed with the **minimum
    number of digits** (trailing zeros stripped), for example `"2026-11-29T18:30:45.14525"`. A zero fraction is
    omitted. Values have microsecond precision from PostgreSQL. *(live-3.25.1)*
  - `Instant` uses ISO_INSTANT with a `Z` suffix and a fraction in groups of 0/3/6/9 digits, for example
    `"2026-11-29T18:29:32.637877Z"` *(live-3.25.1)*.
  - `OrderDto.reservationExpiresAt` is a **String** formatted as `uuuu-MM-dd'T'HH:mm:ss.SSS'Z'`, UTC, truncated
    to milliseconds (`dto/order/UtcMillis.java`).
- **BigDecimal:** written as a JSON number via `toString()` (WRITE_BIGDECIMAL_AS_PLAIN is not set), so the
  scale is preserved: a price stored as `numeric(10,2)` prints `9.99` and `10.00`. A computed zero prints `0`,
  as in `"totalPrice" : 0` for an empty cart *(live-3.25.1)*.
- **Enums:** serialized as `name()`, upper case, for example `ROLE_CLIENT` and `PENDING`.
- **Strict request binding** (`config/StrictRequestJsonConfig.java`): this applies only to the MVC request
  converter.
  - An integer target rejects floats (`1.5`) and strings (`"10"`).
  - A text target rejects integers, floats and booleans.
  - A BigDecimal still accepts `"12.50"`.
  - A violation becomes HttpMessageNotReadableException, which produces a 400 field error (§1.5).
  - Unknown properties are ignored (Spring Boot default FAIL_ON_UNKNOWN_PROPERTIES=false).
- **Map ordering in error bodies:** the validation map is a `LinkedHashMap` in priority-sorted order (§1.5).

### 1.3 Error body shapes (`SwaggerConfig.DESCRIPTION` documents three)

1. **ErrorDto:** `{"message": "..."}`. Used by CustomException, auth, routing, media type and DB outage.
2. **Validation map (ValidationErrorsDto):** `{"<field>": "<message>", ...}`, one message per field.
3. **Argument error:** `{"error": "..."}`, a single key. Used for an unreadable body, a path or query parameter
   type mismatch, and IllegalArgumentException.

There are two further shapes that are **not** documented:

4. **Security/filter body**, written by hand by `utils/ErrorResponseDefinition.sendErrorResponse` with
   `Content-Type: application/json;charset=UTF-8`. It is a Java text block, **not** run through Jackson, and
   **always** in this exact layout, independent of indent-output:
   ```
   {\n    "message": "<msg>"\n}\n
   ```
   That is a four-space indent, `": "` with no space before the colon, and a trailing newline. The message is
   **not JSON-escaped**. Example: `"Unauthorized"` gives Content-Length 34, and `"Internal server error"` gives
   Content-Length 43 *(live-3.25.1, matches the source)*.
5. **Spring Boot `/error` body** (BasicErrorController), produced for exceptions that reach `response.sendError`
   without an advice:
   `{"timestamp":"2026-11-29T18:28:54.343Z","status":404,"error":"Not Found","path":"/api/v1/wishlist/999999"}`.
   - The `trace` key is stripped by `GlobalExceptionHandlerController.getErrorAttributes`; this class *is* the
     ErrorAttributes bean.
   - `message` is omitted in docker/server/aitesters (include-message never).
   - The body is pretty-printed according to the profile.
   - Content-Type is `application/json` *(live-3.25.1)*.

### 1.4 Exception to response table

Advice classes are in `controller/exception/`. The resolution order is:

1. Controller-scoped advices (HIGHEST_PRECEDENCE).
2. `GlobalExceptionHandlerController` (unordered, therefore LOWEST).
3. `RequestFormatExceptionHandler` and `RoutingExceptionHandler` (both LOWEST).
4. Spring's ResponseStatusExceptionResolver.
5. DefaultHandlerExceptionResolver (`sendError`, giving the `/error` body).
6. Anything still unresolved propagates as a ServletException out of the DispatcherServlet into
   **JwtTokenFilter's catch-all**, which produces 500 or 503 (§1.6).

| Exception | Status | Body | Where |
|---|---|---|---|
| `CustomException(msg, status)` | status | ErrorDto `{"message":msg}` | Global |
| `MethodArgumentNotValidException` (`@Valid` body) | 400 | validation map (§1.5) | Global |
| `MethodArgumentTypeMismatchException` (path/query conversion) | 400 | `{"error": ArgumentMismatchMessages}`. Enum: `Unknown <param> '<value>'. Allowed values: A, B, C`. Number: `Invalid <param> '<value>': must be a whole number`. Other unknown types: `Invalid <param> '<value>'`. Value truncated to 100 chars plus `...` | Global |
| same, from `AdminGiftCardController` only | 400 | **ErrorDto** `{"message":"Unknown status 'X'. Allowed values: ..."}` with no truncation (`GiftCardExceptionHandler`) | scoped |
| `IllegalArgumentException` | 400 | `{"error": ex.getMessage()}` | Global |
| `DataIntegrityViolationException` | 409 | `{"message":"Operation conflicts with existing data"}` | Global |
| Optimistic/PessimisticLockingFailure | 409 | `{"message":"Resource was changed concurrently, please retry"}` | Global |
| same, from `CartItemsController` | 409 | `{"message":"Cart was changed concurrently, please retry"}` | CartExceptionHandler |
| CannotCreateTransaction / DataAccessResourceFailure / JDBCConnectionException | 503 | `{"message":"Database unavailable"}` | Global |
| JpaSystemException / TransactionSystemException | 503 if `DatabaseUnavailable.isCause` (SQLState 08xxx, Hikari timeout, etc.), otherwise **rethrown**, ending in the JwtTokenFilter 500 | | Global |
| `MaxUploadSizeExceededException` (more than 2MB multipart) | 413 | `{"message":"Uploaded file is too large"}` | Global |
| `AccessDeniedException` (from `@PreAuthorize`) | 403 | ErrorDto `{"message":"Access denied"}`, Jackson-printed | Global |
| `BadCredentialsException` | 422 | `{"message":"Invalid username/password supplied"}` | Global |
| other `AuthenticationException` | 401 | `{"message":"Unauthorized"}` | Global |
| `HttpMessageNotReadableException` | 400 | `UnreadableBodyMessages` (§1.5) | RequestFormat |
| `HttpMediaTypeNotSupportedException` | 415 | `{"message":"Content type text/plain is not supported"}` (`type/subtype` with parameters dropped, or `(none)`) *(live-3.25.1)* | RequestFormat |
| `HttpMediaTypeNotAcceptableException` | 406 | `{"message":"The requested response media type is not available"}` *(live-3.25.1)* | RequestFormat |
| `NoResourceFoundException` / `NoHandlerFoundException` | 404 | `{"message":"Resource not found"}`, **only when authenticated** (§1.7) | Routing |
| `HttpRequestMethodNotSupportedException` | 405 | `{"message":"Method PATCH is not supported for this endpoint"}` plus an `Allow: POST,GET` header *(live-3.25.1)* | Routing |
| `ProductNotFoundException` from ProductController / CartItemsController | 404 | ErrorDto `{"message":"Product not found"}` | scoped |
| `ProductNotFoundException` from **Wishlist/Review** controllers | 404 | **`/error` body** (`@ResponseStatus` on the class, no advice), for example `{"timestamp":..,"status":404,"error":"Not Found","path":..}` *(live-3.25.1)* | none |
| `CartItemNotFoundException` | 404 | `{"message":"Cart item not found"}` (CartItemsController) | scoped |
| `UserNotFoundException` from UserDelete/Edit/GetSingle/RTBF controllers | 404 | `{"message":"The user doesn't exist"}` | UserExceptionHandler |
| `UserNotFoundException` elsewhere (for example `/users/me`, prompts, signin) | 404 | `/error` body (`@ResponseStatus`) | none |
| `ProductSearchValidationException` | 400 | map `{param: msg}` | ProductSearchExceptionHandler |
| `QrTextTooLongException` | 400 | `{"text":"Text is too long for a QR code"}` | QrExceptionHandler |
| `EmailController.TemplateNotAllowedException` | 400 | `{"template":"Only GENERIC emails can be sent"}` | local `@ExceptionHandler` |
| `ResponseStatusException(404)` (outbox inactive) | 404 | `/error` body | none |
| `MissingServletRequestPartException` (CSV import without a `file` part) | 400 | `/error` body (inferred from Spring defaults) | none |
| any other RuntimeException | **500** | security-filter body `{"message":"Internal server error"}` (or 503 `Database unavailable`) | JwtTokenFilter |

### 1.5 Validation and unreadable-body messages

**`ValidationMessages.byField`.**
- Errors are sorted by rank, then by message text (String compare).
- The first message per key wins (`putIfAbsent`).
- Ranks: **0** = NotNull / NotBlank / NotEmpty / VisibleText; **2** = Size / Length / MinLengthUnlessBlank / Min /
  Max / DecimalMin / DecimalMax / Digits / Positive* / Negative* / MaxUtf8Bytes; **1** = everything else
  (Pattern, Email, HttpUrl, AssertTrue).
- The key is the field name. For a global (object) error the key is the object name.
- The output map's key order follows the sorted error order, not field order. Example:
  `{"productId":"must not be null","quantity":"must not be null"}` *(live-3.25.1)*.
- Default Jakarta messages (English) apply where none is given: `must not be null`, `must not be blank`,
  `must not be empty`, `size must be between {min} and {max}`, `must be greater than or equal to {value}`,
  `must match "{regexp}"`, `must be a well-formed email address`.

**`UnreadableBodyMessages.forException`**, for HttpMessageNotReadableException:
- The cause is a `MismatchedInputException` and the JSON path is non-empty: `{path: expected}`. The path joins
  property names with `.` and indexes with `[i]`, for example `items[0].quantity`.
- The cause is a `MismatchedInputException`, the path is empty and the expected type is known:
  `{"error":"Request body must be one of: PENDING, ..."}`. This is the case for
  `PUT /orders/{id}/status` with a bad enum.
- There is no cause and the message starts with "Required request body is missing":
  `{"error":"Request body is required"}`.
- Otherwise: `{"error":"Malformed JSON request body"}`.
- Expected texts by type:
  - Enum: `Must be one of: A, B`.
  - int / long / short / BigInteger: `Must be a whole number`.
  - BigDecimal / double / float: `Must be a number`.
  - boolean: `Must be true or false`.
  - String: `Must be a string`.
  - UUID: `Must be a valid UUID`.
  - Temporal: `Must be a valid ISO-8601 date-time`.
  - array / Collection: `Must be an array`.
  - anything else: `Invalid value`.
- Live examples *(live-3.25.1)*: `{"username":1}` to signin gives `{"username":"Must be a string"}`; `{bad` gives
  `{"error":"Malformed JSON request body"}`; an empty body gives `{"error":"Request body is required"}`.

**Pagination errors.** `PageRequest.of` with page < 0 or size < 1 throws IllegalArgumentException, which gives
400 `{"error":"Page index must not be less than zero"}` or `{"error":"Page size must not be less than one"}`.
These texts are Spring Data's. This applies to the endpoints that do **not** clamp: `GET /orders`,
`GET /orders/admin` and `GET /traffic/logs` (page only; size is clamped). The other paged endpoints clamp.

### 1.6 Security filter chain (`security/WebSecurityConfig.java`, `JwtTokenFilter.java`)

**General settings.** CSRF is disabled. Sessions are STATELESS. `@EnableMethodSecurity` is on. ASYNC and ERROR
dispatches are permitAll. BCrypt strength is 12.

**Public endpoints (permitAll).** The `ALLOWED_ENDPOINTS` list:
- `/api/v1/users/signin`, `/signin/2fa`, `/signup`, `/refresh`, `/password/forgot`, `/password/reset`
- `/v3/api-docs`, `/v3/api-docs.yaml`, `/v3/api-docs/**`
- `/swagger-ui/**`, `/swagger-resources/**`, `/webjars/**`
- `/actuator/health`, `/actuator/health/**`, `/actuator/info`, `/actuator/prometheus`
- `/api/v1/ws-traffic/**`

Also public: GET `/api/v1/graphiql`, `/internal/**` (which has its own token filter) and, **when
legacy-public-access is on**, `/api/v1/traffic/**`.

**URL rules, evaluated before the body is read (catalog X-23).**
- `/actuator/**` (other than the public ones above) requires ROLE_ADMIN.
- `/api/v1/admin/**` requires ADMIN.
- ADMIN is also required for: POST `/products`, PUT/DELETE `/products/{id}`, PUT `/orders/{id}/status`,
  GET `/orders/admin` and DELETE `/users/{username}`.
- PUT `/users/chat-system-prompt` and PUT `/users/tool-system-prompt` require only authentication.
- PUT `/users/{username}` uses `adminOrSelf`: the principal is admin, or its username equals the path variable.
- Everything else requires authentication.

**Entry points.**
- Unauthenticated: 401 security body `{"message": "Unauthorized"}`.
- Access denied at the URL rule: 403 security body `{"message": "Access denied"}`.
- `@PreAuthorize` denial inside MVC: AccessDeniedException, handled by the global advice, so 403 is
  **Jackson-printed** as `{"message" : "Access denied"}` (pretty) instead of the text block. These are different
  bytes for the same JSON.

**JwtTokenFilter.**
- A token is taken only from `Authorization: Bearer <t>`. Any other scheme is ignored and the request is treated
  as anonymous.
- The **whole downstream chain runs inside its try**:
  - Invalid signature, malformed or expired token, or a `ver` claim that differs from the user's
    `tokenVersion` (bumped by logout and password reset): 401 security body
    `{"message": "Invalid or expired token"}`. This applies **even on public endpoints** (signin, signup,
    etc.), which is why their docs list a 401 with "omit stale Authorization headers".
  - Any other `CustomException` thrown downstream that was not handled by MVC: security body with that status.
    In practice MVC handles CustomException, so this is mainly filter-level.
  - Any other Exception: if `DatabaseUnavailable.isCause`, then 503 `{"message": "Database unavailable"}`;
    otherwise **500 `{"message": "Internal server error"}`**.
- `getAuthentication` calls `MyUserDetails.loadUserByUsername`. If the user no longer exists this throws
  `UsernameNotFoundException`. That is an AuthenticationException but **not** a CustomException, so it falls into
  the catch-all and gives **500** (§5.2).
- Tokens are RS256 with claims `sub`, `auth` (a list of `{"authority":"ROLE_X"}`), `ver`, `iat` and `exp`, a
  `kid` header (RFC 7638 thumbprint), and a 1h validity (`security.jwt.token.expire-length` = 3600000).

**CORS** (`corsConfigurationSource`):
- Origin patterns come from `APP_CORS_ALLOWED_ORIGIN_PATTERNS`, default
  `http://localhost:8081,http://127.0.0.1:8081,http://host.docker.internal:8081`.
- Methods: GET, POST, PUT, PATCH, DELETE, OPTIONS.
- Allowed headers: Authorization, Content-Type, X-Requested-With, X-Client-Session-Id, Accept, Cache-Control,
  Last-Event-ID, x-requested-with, Idempotency-Key, If-Match, If-None-Match, X-Request-Id, traceparent.
- Exposed headers: Content-Type, X-Client-Session-Id, X-Requested-With, Cache-Control, Last-Event-ID, ETag,
  Idempotent-Replayed, Content-Disposition, X-Request-Id.
- Credentials true; max-age 3600; applies to `/**` except `/internal/**`, which gets no CORS.
- A preflight from an allowed origin gets 200 with an empty body *(live-3.25.1)*.
- A disallowed Origin gets **403 with the plain-text body `Invalid CORS request`** and no Content-Type
  *(live-3.25.1, Spring default)*.

**Security headers** (Spring Security defaults; there is no `headers()` customisation), on every response
*(live-3.25.1 and live-prod)*:
```
X-Content-Type-Options: nosniff
X-XSS-Protection: 0
Cache-Control: no-cache, no-store, max-age=0, must-revalidate
Pragma: no-cache
Expires: 0
X-Frame-Options: DENY
Vary: Origin / Vary: Access-Control-Request-Method / Vary: Access-Control-Request-Headers
X-Request-Id: <id>
```
- HSTS is written only on HTTPS requests (Spring default).
- `X-Request-Id` comes from `correlation/CorrelationFilter`. A valid incoming `X-Request-Id`
  (`[A-Za-z0-9._-]{1,128}`) is echoed back; otherwise a new id is generated. A UUID was observed locally
  *(live-3.25.1)*, and a 32-hex value behind production's gateway *(live-prod)*.
- The course tests assert `expectNoStoreCaching`, so keep Cache-Control exactly as above.
- Observed *(live-3.25.1)*: 400 responses that came from body or parameter errors carried `Connection: close`
  (Tomcat behaviour). This is not part of the contract.

### 1.7 Unknown paths, 405 and auth ordering

- An unknown path **with a valid token** gives 404 `{"message" : "Resource not found"}`. Without a token it gives
  **401** `{"message": "Unauthorized"}`, because `anyRequest().authenticated()` runs before routing
  *(live-3.25.1)*.
- A wrong method on a known path (authenticated) gives 405 plus `Allow`. Anonymous, it gives 401 first.
- An empty-body 404 is returned for `DELETE /products/{id}` with an unknown id and for
  `GET /traffic/logs/{correlationId}` with an unknown id. Both have no Content-Type and no body *(live-3.25.1)*.

### 1.8 Rate limiting (`security/ratelimit/*`, `service/webhook/WebhookRateLimitGuard.java`)

**Defaults.** Disabled by default (`SECURITY_RATE_LIMIT_ENABLED=false` everywhere). The awesome-localstack
`docker-compose.compatibility.yml` enables it with large capacities. When disabled, `RateLimitOpenApiCustomizer`
**removes every 429 response** from the OpenAPI document.

**Algorithm.** A fixed window per key, in a Caffeine cache (max 10000 entries, expire-after-access 1h). The cache
key is `endpoint|keyType|key.trim().lower()`. The first request starts the window. A request is blocked when the
count after incrementing is greater than capacity, so capacity N allows N requests and the (N+1)th gets 429. The
window resets when `start + window <= now`.

**Response.** 429 ErrorDto (CustomException, Jackson-printed)
`{"message":"Too many requests. Please try again later."}`. There is **no Retry-After or rate-limit header**.

**Client IP.** `request.getRemoteAddr()`, or the first `X-Forwarded-For` entry if
`security.rate-limit.trust-forwarded-headers`. If neither gives a value, the key is `"unknown"`.

| Check (endpoint key) | keyType: policy (capacity / window default) | Called |
|---|---|---|
| signup `/api/v1/users/signup` | ip: 10 / 1h | before signup |
| signin `/api/v1/users/signin` | ip 20/5m; then if username non-blank: username 10/15m and ip_username (`ip|user`) 5/5m | before authentication |
| MFA sign-in `/api/v1/users/signin/2fa` | ip 10/5m; challenge (SHA-256 hex of the token) 5/5m | after body validation |
| MFA management `/api/v1/users/2fa` | username 20/15m | setup / confirm / recovery-codes / disable |
| forgot `/api/v1/users/password/forgot` | ip 10/15m; identifier 3/30m | |
| reset `/api/v1/users/password/reset` | ip 10/15m | |
| refresh `/api/v1/users/refresh` | ip 60/15m | |
| email `/api/v1/email` | username, or ip if anonymous: 30/15m | |
| QR `/api/v1/qr/create` | username/ip 60/15m | |
| gift cards `/api/v1/gift-cards` | username/ip 30/15m (shared by GET `/gift-cards/{code}` and PUT `/cart/gift-card`) | |
| webhook test `/api/v1/webhooks/test` | username 10/15m | |
| webhook redeliver `/api/v1/webhooks/redeliver` | username 20/15m | |

Each check runs **after** `@Valid` body validation (the guard is called inside the controller method), so an
invalid body gives 400 without consuming the bucket.

### 1.9 Pagination shape (`dto/order/PageDto.java`), which is not Spring's Page JSON

```json
{"content":[...],"pageNumber":0,"pageSize":20,"totalElements":1,"totalPages":1}
```
Product search uses its own record with the same five fields plus `facets` (§2.4).

---

## 2. Endpoint catalogue

**Legend.**
- Auth: `anon` = permitAll; `user` = any authenticated user; `ADMIN` = ROLE_ADMIN (URL rule and/or
  `@PreAuthorize`); `self|ADMIN` = the caller's own username or an admin.
- Every authenticated endpoint also returns 401 (security body) for a missing token and 401
  "Invalid or expired token" for a bad one.
- Every endpoint can also return the deleted-user 500 (§5.2) and the 503 database-outage response.
- "VE" means a validation map; "AE" means `{"error":..}`; "E" means ErrorDto.

### 2.1 Users and auth (`controller/users/*`)

| # | Method and path | Auth | Request | Success | Errors |
|---|---|---|---|---|---|
| 1 | POST `/api/v1/users/signup` | anon | UserRegisterDto | **201, empty body, no Content-Type** *(live-3.25.1)* | 400 VE; 400 E `Username is already in use` or `Email is already in use` (checked in that order, case-insensitive identity); 429; 401 stale token |
| 2 | POST `/api/v1/users/signin` | anon | LoginDto | 200 LoginResponseDto. With MFA enabled: token and refreshToken null, `mfaRequired:true`, plus challengeToken and challengeExpiresAt | 400 VE; 422 E `Invalid username/password supplied` (also when the password is longer than 72 UTF-8 bytes); 401 E `Unauthorized` (other AuthenticationException, for example a disabled account); 429 |
| 3 | POST `/api/v1/users/signin/2fa` | anon | MfaChallengeRequestDto | 200 LoginResponseDto (tokens set, `mfaRequired:false`) | 400 VE; 401 E `Invalid or expired MFA challenge` (unknown, consumed or expired token); 401 E `Invalid authenticator or recovery code` (each failure counts; after `max-challenge-attempts`=5 the challenge is consumed); 409 E `Two-factor authentication is not enabled`; 429 |
| 4 | POST `/api/v1/users/refresh` | anon | `{"refreshToken": NotBlank}` | 200 `{"token","refreshToken"}`, with the refresh token rotated | 400 VE (`refreshToken: must not be blank`); 401 E `Invalid refresh token` (replaying a consumed token revokes the whole family; noRollbackFor); 429 |
| 5 | POST `/api/v1/users/logout` | user | none | 200 empty | revokes all refresh tokens and increments tokenVersion (all access tokens become invalid) |
| 6 | GET `/api/v1/users/me` | user | none | 200 UserResponseDto (email unmasked) | 404 `/error` body if the user vanished (unreachable in practice: the 500 happens first) |
| 7 | GET `/api/v1/users` | user | none | 200 `[UserResponseDto]` (findAll order). The email is masked as `a***@domain` (first char + `***` + from the last `@`, or `***` when `@` is at index ≤0) unless the viewer is admin or the account itself | |
| 8 | GET `/api/v1/users/{username}` | user | none | 200 UserResponseDto, masked as above | 404 E `The user doesn't exist` |
| 9 | PUT `/api/v1/users/{username}` | self or ADMIN (URL rule) plus `@PreAuthorize("hasRole(ADMIN) ? @userService.exists(#username) : #username == principal.username")` | UserEditDto | 200 UserResponseDto (from, unmasked). Null fields are unchanged; the email is canonicalised to lower case | 403 security body (URL rule) for someone else's username; admin with an unknown user gets 404 E `The user doesn't exist` (`exists()` throws inside the SpEL); 400 VE; 400 E `Email is already in use`; 409 E `Operation conflicts with existing data` (race) |
| 10 | DELETE `/api/v1/users/{username}` | ADMIN | none | 204 | 404 E `The user doesn't exist` |
| 11 | DELETE `/api/v1/users/{username}/right-to-be-forgotten` | `@PreAuthorize("@userService.exists(#username) and (hasRole(ADMIN) or #username == principal.username)")` | none | 204, empty body | 404 E `The user doesn't exist` (exists is evaluated **first**, so a non-admin learns whether any username exists); 403 E (Jackson) `Access denied`; **repeat with the same JWT gives 500** (§5.2) |
| 12 | GET `/api/v1/users/chat-system-prompt` | user | none | 200 `{"chatSystemPrompt": str}`. Null or blank stored value gives the default prompt (`UserService.DEFAULT_CHAT_SYSTEM_PROMPT.strip()`) | |
| 13 | PUT `/api/v1/users/chat-system-prompt` | user | `{"chatSystemPrompt": String, Size max 5000 "Chat system prompt must be at most 5000 characters"}` | 200, the effective prompt (null or blank resets to the default) | 400 VE |
| 14 | GET `/api/v1/users/tool-system-prompt` | user | none | 200 `{"toolSystemPrompt"}` | |
| 15 | PUT `/api/v1/users/tool-system-prompt` | user | `{"toolSystemPrompt"}`, max 5000 "Tool system prompt must be at most 5000 characters" | 200 | 400 VE |
| 16 | GET `/api/v1/users/me/email-events` | user | none | 200 `[EmailEventDto]` (latest) | |
| 17 | POST `/api/v1/users/password/forgot` | anon | `{"identifier": NotBlank "Identifier is required"}` | **202** `{"message":"If the account exists, password reset instructions have been sent.","token":null}` (token is the raw token only when expose-token-in-response is true and the account exists) | 400 VE; 429 |
| 18 | POST `/api/v1/users/password/reset` | anon | ResetPasswordRequestDto | 200 empty | 400 VE; 400 E `Passwords do not match` (checked first), `Invalid password reset token`, `Password reset token has expired`, `Password reset token was already used`; 429 |
| 19 | GET `/api/v1/users/2fa/status` | user | none | 200 `{"enabled":bool,"unusedRecoveryCodes":long}` (0 when disabled) | |
| 20 | POST `/api/v1/users/2fa/setup` | user | none | 200 `{"secret","otpAuthUri","qrCodeDataUri":"data:image/png;base64,...","expiresAt":Instant}` (setup TTL 15m) | 404 E `The user doesn't exist`; 409 E `Two-factor authentication is already enabled`; 429 |
| 21 | POST `/api/v1/users/2fa/confirm` | user | `{"code": NotBlank, Pattern \d{6} "Authenticator code must contain exactly 6 digits"}` | 200 `{"recoveryCodes":[8 strings]}`; revokes refresh tokens | 400 VE; 409 E `Start two-factor setup first` or `Two-factor authentication is already enabled`; 410 E `Two-factor setup has expired`; 401 E `Invalid authenticator or recovery code`; 404; 429 |
| 22 | POST `/api/v1/users/2fa/recovery-codes` | user | MfaProtectedActionRequestDto | 200 `{"recoveryCodes":[...]}` | 400 VE; 422 E `Invalid username/password supplied` (password checked before MFA state); 409 E `Two-factor authentication is not enabled`; 401 E invalid factor (TOTP only here); 404; 429 |
| 23 | POST `/api/v1/users/2fa/disable` | user | MfaProtectedActionRequestDto | 200 empty; revokes refresh tokens | as #22. Here the factor may be TOTP (6 digits) or a recovery code |
| 24 | GET `/api/v1/admin/users/identity-issues` | ADMIN | none | 200 `[{"id","username","email","issues":[IdentityIssue]}]` | |

**Request DTOs.** All messages are verbatim from `dto/user`, `dto/mfa` and `dto/password`.

`UserRegisterDto`, with fields in this order:

| Field | Constraints and messages |
|---|---|
| `username` | NotNull "Username is required"; VisibleText "Username is required"; Size min 4 "Minimum username length: 4 characters"; Size max 255 "Maximum username length: 255 characters"; Pattern `UserIdentity.USERNAME_CHARACTERS` with `USERNAME_CHARACTERS_MESSAGE` (OpenAPI pattern `^[A-Za-z0-9._-]{4,255}$`; read `service/identity/UserIdentity` for the exact regex and message) |
| `email` | NotBlank "Email is required"; Email "Email should be valid" |
| `password` | NotNull "Password is required"; VisibleText "Password is required"; MinLengthUnlessBlank 8 "Minimum password length: 8 characters"; MaxUtf8Bytes 72 "Maximum password length: 72 bytes" |
| `firstName` | NotNull "firstName is required"; VisibleText "firstName is required"; Size min 4 "Minimum firstName length: 4 characters"; Size max 255 "Maximum firstName length: 255 characters" |
| `lastName` | the same rules with "lastName" in each message |
| `roles` | `@JsonIgnore`. Signup always creates ROLE_CLIENT |

Other request DTOs:

- **`LoginDto`**: `username` and `password` each have NotEmpty "Username is required" / "Password is required";
  Size min 4 "Minimum username length: 4 characters" (password: "Minimum password length: 4 characters"); Size
  max 255 "Maximum ... length: 255 characters".
- **`MfaChallengeRequestDto`**: `challengeToken` NotBlank and Size max 255; `code` NotBlank and Size 6..32.
  Default messages apply, for example `{"challengeToken":"must not be blank","code":"must not be blank"}` for `{}`.
- **`MfaProtectedActionRequestDto`**: `password` NotBlank and Size max 255; `code` NotBlank and Size 6..32.
- **`UserEditDto`**:
  - `email`: Email "Email should be valid" and NotBlank "Email is required". It is required, even though nulls
    are otherwise "unchanged".
  - `firstName`: VisibleText "firstName must not be blank"; Size min 4 / max 255 with the messages above. Null
    is allowed.
  - `lastName`: the same as firstName.
- **`ResetPasswordRequestDto`**: `token` NotBlank "Token is required"; `newPassword` NotBlank "Password is
  required", MinLengthUnlessBlank 8 and MaxUtf8Bytes 72 (messages as above); `confirmPassword` NotBlank
  "Password confirmation is required".

**Custom validators** (`dto/validation`):
- `VisibleText` fails if no code point is visible. Whitespace, space chars, U+115F/1160/3164/FFA0/2800 and
  Cc/Cf/Cn/Co/Cs do not count as visible. Null passes. `allowEmpty` lets `""` pass.
- `MinLengthUnlessBlank`: null or blank passes; otherwise the UTF-16 length must be ≥ min.
- `MaxUtf8Bytes`: the UTF-8 byte length must be ≤ max.
- `HttpUrl`: null or empty passes. Otherwise the value must contain no whitespace or ISO control characters,
  must parse as a `java.net.URI` with scheme http or https (case-insensitive), and must have a host or a raw
  authority that does not start with `:` or `@`.

**Response DTOs:**
- `LoginResponseDto`: `token, refreshToken, username, email, firstName, lastName, roles[], mfaRequired,
  challengeToken, challengeExpiresAt`. All are always present (nulls included).
- `UserResponseDto`: `id, username, email, roles[], firstName, lastName`.
- `EmailEventDto`: `type (EmailTemplate), status (QUEUED|SENT_TO_SMTP_SINK|FAILED), recipientMasked, createdAt,
  updatedAt (Instant), failureReason`.

### 2.2 Products, catalog and inventory

| # | Method and path | Auth | Request / params | Success | Errors |
|---|---|---|---|---|---|
| 25 | GET `/api/v1/products` | user | none | 200 `[ProductDto]` | |
| 26 | GET `/api/v1/products/{id}` | user | header `If-None-Match` (optional) | 200 ProductDto with an **`ETag: "<version>"`** header. If If-None-Match lists the version (weak `W/"3"` is allowed) or `*`, the response is **304** with ETag and an empty body | 400 AE `Invalid id 'abc': must be a whole number` *(live-3.25.1)*; 404 E `Product not found` |
| 27 | POST `/api/v1/products` | ADMIN | ProductCreateDto | **201** ProductDto | 400 VE; 403 |
| 28 | PUT `/api/v1/products/{id}` | ADMIN | ProductUpdateDto; header `If-Match` (optional; blank or `*` means unconditional) | 200 ProductDto plus the new ETag | 400 E `If-Match must be a quoted product version such as "3"` (unparseable If-Match); 412 E `Product was modified by someone else; reload it and try again`; 404 E `Product not found`; 400 VE; 503 E `Inventory service unavailable` (stockQuantity change; warehouse) |
| 29 | DELETE `/api/v1/products/{id}` | ADMIN | none | 204 | **404 with an empty body** (unknown id); **409 E `Product is referenced by existing data`** (FK from cart or order; §5.3); 400 AE (bad id) |
| 30 | GET `/api/v1/products/search` | user | q, category (repeatable), minPrice, maxPrice, minRating, inStock, sort, page, size. All are bound as strings and parsed by `service/search/ProductSearchCriteria` | 200 ProductSearchResultDto | 400 map keyed by parameter (§2.4) |
| 31 | GET `/api/v1/admin/products/export` | ADMIN | none | 200 `text/csv;charset=UTF-8`; `Content-Disposition: attachment; filename="products-YYYYMMDD.csv"` (date from the commerce clock) | |
| 32 | POST `/api/v1/admin/products/import` | ADMIN | multipart part `file`; query `dryRun` (default false) | 200 ImportReportDto when the errors list is empty, otherwise **400 with the same ImportReportDto** | 400 E `CSV file is empty` / `Malformed CSV: <detail>` (detail is `Unexpected quote on line N`, `Unexpected character after closing quote on line N` or `Unterminated quoted field starting before line N`) / `CSV import supports at most N rows` / `CSV file must be UTF-8 encoded` / `Could not read the uploaded file`; 413 E `CSV file must not exceed 1 MB` (more than 1MB) or `Uploaded file is too large` (more than 2MB, Spring); 409 E `Product not found: <id>`; 503; 415 (not multipart) |
| 33 | GET `/api/v1/admin/inventory` | ADMIN | page=0 (negative is treated as 0); size=20 (clamped to 1..100); search, category, status (StockStatus), lowStockThreshold=5 | 200 `PageDto<InventoryItemDto>` sorted by id asc | 400 AE `lowStockThreshold must be at least 1`; 400 AE bad enum `Unknown status 'X'. Allowed values: IN_STOCK, LOW_STOCK, OUT_OF_STOCK` |
| 34 | GET `/api/v1/admin/inventory/{productId}` | ADMIN | lowStockThreshold=5 | 200 InventoryItemDto | 404 E `Product not found`; 400 AE |
| 35 | POST `/api/v1/admin/inventory/{productId}/adjustments` | ADMIN | InventoryAdjustmentDto | **201** InventoryMovementDto. Repeating the same requestId with the same product, delta and reason returns the original movement with 201 | 400 VE (for delta 0: `{"deltaNonZero":"delta must not be zero"}` via `@AssertTrue isDeltaNonZero()`); 400 E `Inventory delta must not be zero` / `Inventory requestId is required` (service guards); 404 E `Product not found`; 409 E with the warehouse's rejection message (for example `Insufficient stock`, `requestId already used with different payload`, or the fallback `Inventory adjustment conflicts with current state`); 503 E `Inventory service unavailable` |
| 36 | GET `/api/v1/admin/inventory/{productId}/movements` | ADMIN | page=0 (negative treated as 0); size=20 (1..100) | 200 `PageDto<InventoryMovementDto>`, newest first. An empty page when warehouse has no stock item yet (404 from the ledger) | 404; 409 E (ledger message); 503 |

**Constraints and DTO shapes:**

- **ProductCreateDto**:
  - `name`: NotBlank "Product name is required"; Size 3..100 "Product name must be between 3 and 100 characters".
  - `description`: NotBlank "Product description is required"; Size max 1000 "Description cannot exceed 1000
    characters".
  - `price`: NotNull "Price is required"; DecimalMin 0.01 "Price must be greater than 0"; Digits 8,2 "Price must
    have at most 8 digits and 2 decimals".
  - `stockQuantity`: NotNull "Stock quantity is required"; Min 0 "Stock quantity cannot be negative".
  - `category`: NotBlank "Category is required"; Size max 255 "Category must be at most 255 characters".
  - `imageUrl`: HttpUrl "Image URL must be a valid URL or empty"; Size max 255 "Image URL must be at most 255
    characters".
- **ProductUpdateDto**: every field is optional (null means unchanged).
  - `name`: VisibleText "Product name is required" plus Size 3..100.
  - `category`: VisibleText(allowEmpty) "Category must not be blank". `""` means unchanged (course contract,
    `ProductService` line 203).
  - The other fields carry the same rules as in create.
- **ProductDto**: `id, name, description, price, stockQuantity, category, imageUrl, createdAt, updatedAt`
  (LocalDateTime).
- **ImportReportDto**: `dryRun, applied, totalRows, created, updated, unchanged, errors:[{row, field, message}]`.
- **InventoryAdjustmentDto**: `delta` NotNull; `reason` NotBlank and Size max 500; `requestId` UUID NotNull.
  All use default messages. The OpenAPI schema also shows a read-only `deltaNonZero` boolean.
- **InventoryItemDto**: `productId, name, category, availableQuantity, stockStatus, lastChangedAt`.
  - stockStatus is OUT_OF_STOCK when the quantity is 0, LOW_STOCK when quantity ≤ threshold, otherwise IN_STOCK.
- **InventoryMovementDto**: `id, productId, orderId, type, delta, quantityAfter, actor, reason, requestId,
  createdAt`.

### 2.3 Cart, coupons, gift cards, loyalty, tax and currency

| # | Method and path | Auth | Request | Success | Errors |
|---|---|---|---|---|---|
| 37 | GET `/api/v1/cart` | user | none | 200 CartDto | |
| 38 | DELETE `/api/v1/cart` | user | none | **204**; also removes the coupon and tenders | |
| 39 | POST `/api/v1/cart/items` | user | `{"productId":Long NotNull,"quantity":Integer NotNull Min(1)}` (default messages: `must not be null`, `must be greater than or equal to 1`) | 200 CartDto. Adds to the existing line's quantity | 404 E `Product not found`; 409 E `Insufficient stock for product <id>` (when the new quantity exceeds `product.stockQuantity`); 409 E `Cart was changed concurrently, please retry`; 400 VE / AE |
| 40 | PUT `/api/v1/cart/items/{productId}` | user | `{"quantity": NotNull, Min 0 "Quantity cannot be negative"}`. 0 deletes the line | 200 CartDto | 404 E `Cart item not found`; 409 stock |
| 41 | DELETE `/api/v1/cart/items/{productId}` | user | none | 200 CartDto | 404 E `Cart item not found`; 400 AE |
| 42 | PUT `/api/v1/cart/coupon` | user | `{"code": NotBlank "Coupon code is required", Size max 64 "Coupon code is too long"}` | 200 CartDto | 400 E `Cart is empty` / `Coupon is not active` / `Coupon is not valid yet` / `Coupon has expired` / `Order subtotal must be at least <min, scale 2>`; 404 E `Coupon not found`; 409 E `Coupon usage limit reached` / `Coupon already used the maximum number of times` |
| 43 | DELETE `/api/v1/cart/coupon` | user | none | 200 CartDto | |
| 44 | PUT `/api/v1/cart/gift-card` | user | `{"code": NotBlank "Gift card code is required", Size max 32 "Gift card code must be 1-32 characters"}` | 200 CartDto | 400 E `Cart is empty` / `Gift card code must look like GC-XXXX-XXXX-XXXX` / `Gift card is disabled` / `Gift card has expired`; 404 E `Gift card not found`; 409 E `Gift card has no remaining balance`; 429 |
| 45 | DELETE `/api/v1/cart/gift-card` | user | none | 200 CartDto | |
| 46 | PUT `/api/v1/cart/loyalty-points` | user | `{"points": Long NotNull "Points are required", Min 100 "Points must be at least 100", Max 100000000 "Points cannot exceed 100000000"}` | 200 CartDto | 400 E `Points must be a whole multiple of 100` / `Cart is empty`; 409 E `Insufficient loyalty points` |
| 47 | DELETE `/api/v1/cart/loyalty-points` | user | none | 200 CartDto | |
| 48 | GET `/api/v1/cart/tax-preview?country=` | user | country (code or name) | 200 `{"country","rate","taxAmount","netAmount","totalAmount"}` | 400 E `country is required`; 404 E `VAT rate not found for country: <x>` |
| 49 | GET `/api/v1/gift-cards/{code}` | user | path code (case-insensitive) | 200 `{"code","balance","status","expiresAt"}` | 400 E `Gift card code must look like GC-XXXX-XXXX-XXXX`; 404 E `Gift card not found`; 429 |
| 50 | POST `/api/v1/admin/gift-cards` | ADMIN | GiftCardCreateDto | 201 GiftCardDto | 400 VE; 400 E `expiresAt must be in the future`; 404 E `Recipient user not found` |
| 51 | GET `/api/v1/admin/gift-cards` | ADMIN | status (GiftCardStatus), page=0, size=20 (clamped), sorted by id desc | 200 `PageDto<GiftCardDto>` | 400 **E** `Unknown status 'X'. Allowed values: ACTIVE, REDEEMED, EXPIRED, DISABLED` (the scoped advice uses ErrorDto, not AE) |
| 52 | GET `/api/v1/admin/gift-cards/{code}` | ADMIN | none | 200 GiftCardDto (with transactions) | 400 / 404 E as #49 |
| 53 | POST `/api/v1/admin/gift-cards/{code}/disable` | ADMIN | none | 200 GiftCardDto | 409 E `Gift card is already disabled`; 400; 404 |
| 54 | GET `/api/v1/loyalty` | user | none | 200 `{"balance":long,"lifetimeEarned":long,"tier":"BRONZE"\|"SILVER"\|"GOLD","valueOfBalance":BigDecimal}` | |
| 55 | GET `/api/v1/loyalty/transactions` | user | page=0, size=20 (1..100), id desc | 200 `PageDto<{id,type,points,balanceAfter,orderId,createdAt}>` | |
| 56 | GET `/api/v1/admin/coupons` | ADMIN | page=0, size=20 (clamped), id desc | 200 `PageDto<CouponDto>` | |
| 57 | GET `/api/v1/admin/coupons/{id}` | ADMIN | none | 200 CouponDto | 404 E `Coupon not found` |
| 58 | POST `/api/v1/admin/coupons` | ADMIN | CouponRequestDto | 201 CouponDto | 400 VE; 400 E `Percentage coupons cannot exceed 100` / `validUntil must be after validFrom`; 409 E `Coupon code already exists` |
| 59 | PUT `/api/v1/admin/coupons/{id}` | ADMIN | CouponRequestDto | 200 CouponDto | as #58, plus 404 |
| 60 | DELETE `/api/v1/admin/coupons/{id}` | ADMIN | none | 204 | 404; 409 E `Coupon has redemptions; deactivate it instead` |
| 61 | GET `/api/v1/vat-rates` | user | none | 200 `[{"countryCode","countryName","rate","updatedAt"}]` | |
| 62 | GET `/api/v1/vat-rates/{country}` | user | code or name | 200 VatRateDto | 404 E `VAT rate not found for country: <x>` |
| 63 | PUT `/api/v1/admin/vat-rates/{countryCode}` | ADMIN | `{"countryName": NotBlank "Country name is required", Size max 64 "Country name cannot exceed 64 characters"; "rate": NotNull "Rate is required", DecimalMin 0.00 and DecimalMax 50.00 "Rate must be between 0 and 50", Digits 2,2 "Rate must have at most 2 decimals"}` | **201** if created, **200** if updated, VatRateDto | 400 E `Country code must be an ISO 3166-1 alpha-2 code`; 400 VE |
| 64 | GET `/api/v1/currencies` | user | none | 200 `[{"code","name","symbol","rateToUsd","updatedAt"}]` | |
| 65 | GET `/api/v1/currencies/convert` | user | amount, from (default USD), to | 200 `{"amount","from","to","converted","rate"}` | 400 E `amount is required` / `amount must not be negative` / `amount must be a number` / `amount must have at most 2 decimals` / `amount must not exceed <MAX>` / `<from\|to> is required` / `<from\|to> must be a 3-letter ISO 4217 code`; 404 E `Currency not found: <CODE>` |
| 66 | PUT `/api/v1/admin/currencies/{code}` | ADMIN | `{"name": NotBlank "Currency name is required", Size 64 "Currency name cannot exceed 64 characters"; "symbol": NotBlank "Currency symbol is required", Size 8 "Currency symbol cannot exceed 8 characters"; "rateToUsd": NotNull "Rate to USD is required", DecimalMin >0 "Rate to USD must be greater than 0", Digits 6,6 "Rate to USD must have at most 6 digits and 6 decimals"}` | 201 or 200 CurrencyDto | 400 E `USD is the base currency; its rate to USD must be 1`; code errors as #65 |

**Response and request shapes:**

- **CartDto**: `username, items[], totalPrice, totalItems`, followed by NON_NULL-only fields in this order:
  `couponCode, couponValid, couponMessage, discountAmount, totalAfterDiscount, giftCardCode, giftCardAmount,
  pointsRedeemed, pointsAmount, amountDue`.
  - A plain cart is `{"username","items":[{"productId","quantity"}],"totalPrice","totalItems"}` *(live-3.25.1)*.
- **CartItemDto** (response): `productId, quantity`, plus NON_NULL read-only `priceChanged, unitPrice,
  currentPrice`.
- **CouponRequestDto**:
  - `code`: NotBlank "Coupon code is required"; Pattern `^[A-Za-z0-9-]{3,32}$` "Coupon code must be 3-32
    letters, digits or hyphens".
  - `description`: Size 255 "Description cannot exceed 255 characters".
  - `type`: NotNull "Coupon type is required". Read `CouponType` for the enum values.
  - `value`: NotNull "Coupon value is required"; DecimalMin 0.01 "Coupon value must be greater than 0"; Digits 8,2
    "Coupon value must have at most 8 digits and 2 decimals".
  - `minOrderAmount`: DecimalMin 0.00 "Minimum order amount cannot be negative"; Digits 8,2 "Minimum order amount
    must have at most 8 digits and 2 decimals".
  - `validFrom` and `validUntil`: LocalDateTime.
  - `maxRedemptions`: Min 1 "Maximum redemptions must be at least 1".
  - `perUserLimit`: Min 1 "Per-user limit must be at least 1".
  - `active`: Boolean.
- **CouponDto**: `id, code, description, type, value, minOrderAmount, validFrom, validUntil, maxRedemptions,
  perUserLimit, redemptionCount, active, status (ACTIVE|INACTIVE|SCHEDULED|EXPIRED|EXHAUSTED), createdAt,
  updatedAt`.
- **GiftCardCreateDto**:
  - `amount`: NotNull "Gift card amount is required"; DecimalMin 1.00 and DecimalMax 1000.00 "Gift card amount
    must be between 1.00 and 1000.00"; Digits 4,2 "Gift card amount must have at most 2 decimals".
  - `expiresAt`: LocalDateTime, optional.
  - `recipientUsername`: Size 255 "Recipient username cannot exceed 255 characters".
  - `note`: Size 255 "Note cannot exceed 255 characters".
- **GiftCardDto**: `code, initialAmount, balance, status, expiresAt, recipientUsername, note, createdBy,
  createdAt, updatedAt`, plus NON_NULL `transactions[{type, amount, balanceAfter, orderId, actor, createdAt}]`.
- Gift card codes match `GC-XXXX-XXXX-XXXX` over the alphabet `ABCDEFGHJKMNPQRSTUVWXYZ23456789`.

### 2.4 Product search errors (`service/search/ProductSearchCriteria.java`)

The 400 body is a LinkedHashMap filled in this order: minPrice, maxPrice, minRating, inStock, page, size, q,
category, the minPrice/maxPrice range checks, minRating range, sort, then the page/size range checks.

| Key | Message |
|---|---|
| any decimal | `must be a number` |
| inStock | `must be true or false` (exactly `true` or `false`) |
| page / size | `must be an integer` |
| q | `must be at most 100 characters` (trimmed) |
| category | `must list at most 20 categories` |
| minPrice / maxPrice | `must be zero or greater` |
| minPrice | `must not be greater than maxPrice` (putIfAbsent) |
| minRating | `must be between 1 and 5` |
| sort | `must be one of <list>`, from relevance, newest, price_asc, price_desc, name_asc, rating_desc |
| page | `must be zero or greater` |
| size | `must be between 1 and 100` (default 20) |

The 200 body is:
```
{"content":[ProductSearchItemDto],"pageNumber","pageSize","totalElements","totalPages",
 "facets":{"categories":[{"value","count"}],"priceRange":{"min","max"},"inStockCount"}}
```
- `ProductSearchItemDto` = the ProductDto fields plus `averageRating` (nullable) and `reviewCount`.
- `priceRange.min` and `priceRange.max` are both null when no product matches.

### 2.5 Orders and checkout

| # | Method and path | Auth | Request | Success | Errors |
|---|---|---|---|---|---|
| 67 | POST `/api/v1/orders` | user | AddressDto; header `Idempotency-Key` (optional) | **201** OrderDto (PENDING; stock reserved through warehouse). A replay returns 201 plus the header **`Idempotent-Replayed: true`** | 400 E `Cart is empty`; 400 E `Idempotency-Key must be 8-64 letters, digits, hyphens or underscores`; 400 VE; 404 E `Product not found`; 409 E `Insufficient stock for product <name>`, `Cart changed during checkout; please try again`, `Idempotency-Key was already used with a different request`, `Stock reservation expired during checkout; please try again`, `Applied coupon is no longer valid: <reason>`, `Applied gift card is no longer valid: <reason>`, `Applied loyalty points are no longer available: Insufficient loyalty points`; 503 E `Inventory service unavailable` |
| 68 | GET `/api/v1/orders` | user | page=0, size=10 (**not clamped**), status (OrderStatus) | 200 `PageDto<OrderDto>` for the caller only | 400 AE `Unknown status 'X'. Allowed values: PENDING, PAID, SHIPPED, DELIVERED, CANCELLED` *(live-3.25.1; l20 asserts that `error` contains the value)*; 400 AE page/size errors (§1.5) |
| 69 | GET `/api/v1/orders/{id}` | user (admin sees any order) | none | 200 OrderDto | 404 E `Order not found` (also for another user's order); 400 AE |
| 70 | PUT `/api/v1/orders/{id}/status` | ADMIN | **a bare JSON string** such as `"SHIPPED"` (no `@Valid`) | 200 OrderDto | 400 E `Cannot change order status from <A> to <B>` (see `OrderStatus.canMoveTo`); 409 E `Order is being fulfilled by the warehouse; use the warehouse endpoints`; 404 E `Order not found`; 400 AE `Request body must be one of: PENDING, PAID, SHIPPED, DELIVERED, CANCELLED` |
| 71 | POST `/api/v1/orders/{id}/cancel` | user (admin may cancel any order) | none | 200 OrderDto (CANCELLED) | 403 E `You cannot cancel someone else's order`; 404 E `Order not found`; 400 E `Order cannot be cancelled in current status`; 409 E `Order is already being packed and cannot be cancelled` |
| 72 | GET `/api/v1/orders/admin` | ADMIN | status, page=0, size=10 (not clamped) | 200 `PageDto<OrderDto>` | 400 AE |
| 73 | POST `/api/v1/admin/orders/{id}/expire-reservation` | ADMIN | none | 200 OrderDto (cancelled) | 404 E `Order not found`; 409 E `Only PENDING orders hold a reservation; order is <STATUS>` |

**AddressDto**, all fields required:
- `street`: NotBlank "Street is required"; Size 255 "Street must be at most 255 characters".
- `city`: NotBlank "City is required"; Size 255 "City must be at most 255 characters".
- `state`: NotBlank "State is required"; Size 255 "State must be at most 255 characters".
- `zipCode`: NotBlank "Zip code is required"; Pattern `^(?:[0-9]{2}(?:-[0-9]{3})?|[0-9]{5}(?:-[0-9]{4})?)$`
  "Invalid postal/zip code format".
- `country`: NotBlank "Country is required"; Size 255 "Country must be at most 255 characters".

**OrderDto**, in field order:
- Always present: `id, username, items[{id, productId, quantity, productName, unitPrice, totalPrice}],
  totalAmount`.
- NON_NULL: `subtotalAmount, discountAmount, couponCode`.
- Always present: `status`.
- NON_NULL: `fulfilmentState, refundedAmount, taxCountry, taxRate, taxAmount, netAmount, giftCardCode,
  giftCardAmount, pointsRedeemed, pointsAmount, amountDue, reservationExpiresAt (UtcMillis string)`.
- Always present: `shippingAddress{street, city, state, zipCode, country}, createdAt, updatedAt`.
- Comments in `OrderDto` say the NON_NULL fields stay absent "keeping the course's order bodies unchanged". For
  example, fulfilmentState is omitted when warehouse never touched the order, and the refund fields are omitted
  until a refund exists.
- Enum values: OrderStatus is PENDING, PAID, SHIPPED, DELIVERED, CANCELLED. FulfilmentState is NONE,
  AWAITING_PICK, PICKED, PACKED, SHIPPED, DELIVERED, CANCELLED.

### 2.6 Reviews and wishlist

| # | Method and path | Auth | Request | Success | Errors |
|---|---|---|---|---|---|
| 74 | GET `/api/v1/products/{productId}/reviews` | user | page=0, size=10 (clamped 1..50), createdAt desc then id desc | 200 `PageDto<ReviewDto>` (approved only) | 404 **`/error` body** for an unknown product (ProductNotFoundException without an advice, *live-3.25.1*) |
| 75 | GET `/api/v1/products/{productId}/reviews/summary` | user | none | 200 `{"productId","averageRating"(null),"reviewCount","distribution":{"1":n,..."5":n}}` | 404 `/error` body |
| 76 | GET `/api/v1/products/{productId}/reviews/mine` | user | none | 200 `{"canReview","reason","review"}` | 404 `/error` body |
| 77 | POST `/api/v1/products/{productId}/reviews` | user | ReviewRequestDto | **201** ReviewDto (PENDING) | 403 E `Only customers who received this product can review it`; 409 E `You have already reviewed this product`; 400 VE; 404 |
| 78 | PUT `/api/v1/products/{productId}/reviews/mine` | user | ReviewRequestDto | 200 ReviewDto (back to pending) | 404 E `Review not found`; 400 VE |
| 79 | DELETE `/api/v1/products/{productId}/reviews/mine` | user | none | 204 | 404 E `Review not found` |
| 80 | GET `/api/v1/admin/reviews` | ADMIN | status (ReviewStatus), page=0, size=20 (1..100), createdAt asc then id asc | 200 `PageDto<ReviewDto>` | 400 AE enum |
| 81 | PUT `/api/v1/admin/reviews/{id}/moderation` | ADMIN | `{"decision": NotNull "Decision is required" (APPROVED\|REJECTED), "note": Size 500 "Note cannot exceed 500 characters"}` | 200 ReviewDto | 400 E `A note is required when rejecting a review`; 404 E `Review not found` |
| 82 | GET `/api/v1/wishlist` | user | none | 200 `[WishlistItemDto]` | |
| 83 | PUT `/api/v1/wishlist/{productId}` | user | optional body `{"notifyWhenAvailable":Boolean}` (`@RequestBody(required=false)`) | **201** if created, **200** if updated, WishlistItemDto | 404 `/error` body (unknown product; *live-3.25.1*); 409 E `Wishlist cannot contain more than <MAX_ITEMS> products` |
| 84 | DELETE `/api/v1/wishlist/{productId}` | user | none | 204 | 404 E `Product is not on the wishlist` |

**Request and response shapes:**
- **ReviewRequestDto**:
  - `rating`: NotNull "Rating is required"; Min 1 and Max 5 "Rating must be between 1 and 5".
  - `title`: NotBlank "Title is required"; Size max 120 and MinLengthUnlessBlank 3, both "Title must be between 3
    and 120 characters".
  - `body`: NotBlank "Review text is required"; Size max 2000 and MinLengthUnlessBlank 10, both "Review text must
    be between 10 and 2000 characters".
- **ReviewDto**: `id, productId, productName, username, rating, title, body, status, moderationNote, createdAt,
  updatedAt`.
- **WishlistItemDto**: `productId, productName, price, imageUrl, stockQuantity, stockStatus, notifyWhenAvailable,
  lastNotifiedAt, addedAt`.

### 2.7 Webhooks (REST management)

| # | Method and path | Auth | Request | Success | Errors |
|---|---|---|---|---|---|
| 85 | GET `/api/v1/webhooks/event-types` | user | none | 200 `[{"name","description"}]` (static `WebhookEventTypes.all()`) | |
| 86 | GET `/api/v1/webhooks` | user | none | 200 `[WebhookSubscriptionDto]` (no secret) | |
| 87 | POST `/api/v1/webhooks` | user | WebhookCreateDto | **201** WebhookSubscriptionDto **including `secret`** (`whsec_...`, shown once) | 400 VE; 400 E `Unknown event type '<t>'. Allowed: a, b` / `<type> is not offered to webhooks` / `Webhook URL rejected: <reason>` / `Webhook URL rejected: unknown inbox; create one with POST /api/v1/webhook-inboxes`; 409 E `You can have at most 5 webhook subscriptions` |
| 88 | GET `/api/v1/webhooks/{id}` | user | none | 200 | 404 E `Webhook subscription not found`; 403 E `You cannot access someone else's webhook subscription` |
| 89 | PUT `/api/v1/webhooks/{id}` | user | WebhookUpdateDto | 200 | as #87 and #88 |
| 90 | DELETE `/api/v1/webhooks/{id}` | user | none | 204 | 403 / 404 |
| 91 | POST `/api/v1/webhooks/{id}/rotate-secret` | user | none | 200 with the new `secret` | 403 / 404 |
| 92 | POST `/api/v1/webhooks/{id}/test` | user | none | **201** WebhookDeliveryDto | 409 E `Webhook subscription is disabled; enable it with PUT first` / `Webhook delivery is disabled on this backend` (WEBHOOKS_ENABLED=false); 429; 403 / 404 |
| 93 | GET `/api/v1/webhooks/{id}/deliveries` | user | status (PENDING\|DELIVERED\|FAILED), page=0 (min 0), size=20 (clamped 1..MAX); createdAt desc then id desc | 200 `PageDto<WebhookDeliveryDto>` | 400 AE enum; 403 / 404 |
| 94 | GET `/api/v1/webhooks/{id}/deliveries/{deliveryId}` | user | deliveryId UUID | 200 | 400 AE `Invalid deliveryId '<v>': must be a valid UUID`; 404 E `Webhook delivery not found` |
| 95 | POST `/api/v1/webhooks/{id}/deliveries/{deliveryId}/redeliver` | user | none | 201 WebhookDeliveryDto | 409 / 429 / 404 / 400 |
| 96 | GET `/api/v1/admin/webhooks` | ADMIN | username, page=0, size=20 (clamped), id asc | 200 `PageDto<WebhookSubscriptionDto>` | |
| 97 | POST `/api/v1/webhook-inboxes` | user | none | 201 `{"token","url":"inbox://<token>","createdAt"}` | 409 E `You can have at most 3 webhook inboxes` |
| 98 | GET `/api/v1/webhook-inboxes` | user | none | 200 `[WebhookInboxDto]` | |
| 99 | GET `/api/v1/webhook-inboxes/{token}/requests` | user | none | 200 `[{"id","receivedAt","headers":{..},"body"}]` (inbox-request-limit 50) | 404 E `Webhook inbox not found` (the docs constant in the controller says "Inbox not found (or it belongs to another user)", but the **service text** is what is returned) |
| 100 | DELETE `/api/v1/webhook-inboxes/{token}` | user | none | 204 | 404 |

**Request and response shapes:**
- **WebhookCreateDto**: `url` NotBlank "URL is required", Size 2048 "URL must be at most 2048 characters";
  `events` NotEmpty "At least one event type is required", Size max 20 "At most 20 event types are allowed";
  `description` Size 255 "Description must be at most 255 characters".
- **WebhookUpdateDto**: the same fields plus `active: Boolean`.
- **WebhookSubscriptionDto**: `id, username, url?, events[], active, consecutiveFailures, disabledReason,
  secret (NON_NULL), createdAt, updatedAt`. Check the file for `url` and `description`; the parser may have
  dropped multi-annotated fields.
- **WebhookDeliveryDto**: `id, subscriptionId, eventId, eventType, status, attempts, nextAttemptAt,
  lastStatusCode, lastError, responseSnippet, durationMs, payload (string), createdAt, deliveredAt`.

### 2.8 Email, QR, traffic and local outbox

| # | Method and path | Auth | Request | Success | Errors |
|---|---|---|---|---|---|
| 101 | POST `/api/v1/email` | user | EmailDto | 200 empty | 400 VE; 400 `{"template":"Only GENERIC emails can be sent"}` (a non-admin with a non-GENERIC template); 429 |
| 102 | POST `/api/v1/qr/create` | user | `{"text": NotBlank "Text is required"}`; consumes `application/json`; produces `image/png` | 200 PNG bytes | 400 VE; 400 `{"text":"Text is too long for a QR code"}`; 406 E (an Accept header that excludes image/png; the check happens after validation and rate limiting; an unparseable Accept gives 406); 415; 429 |
| 103 | GET `/api/v1/traffic/info` | user (anon with legacy access) | header `X-Client-Session-Id` (trimmed; `[A-Za-z0-9_-]{16,128}`) | 200 `{"webSocketEndpoint":"/api/v1/ws-traffic","topic":"/topic/traffic/<session>" or "/topic/traffic","description":"Connect to the WebSocket endpoint and subscribe to the topic to receive real-time HTTP traffic events"}` | 400 AE `A valid X-Client-Session-Id header is required` (missing or invalid; with legacy access a blank header is allowed) |
| 104 | GET `/api/v1/traffic/logs` | as #103 | page=0 (not clamped), size=10 (clamped 1..`app.traffic.max-page-size`=100), method, status (Integer), pathContains, text, from, to (ISO Instant; blank means none); sorted by timestamp desc then id desc | 200 `PageDto<TrafficLogEntryDto>`. An anonymous caller without legacy access gets an empty page | 400 AE `Invalid instant format: <v>`; 400 AE session header; 400 AE `Invalid status '<v>': must be a whole number`; 400 AE page |
| 105 | GET `/api/v1/traffic/logs/{correlationId}` | as #103 | session header | 200 TrafficLogEntryDto | **404 with an empty body**; 400 AE session |
| 106 | GET `/api/v1/local/email/outbox` | ADMIN, plus `X-Local-Outbox-Key` when required | none | 200 `[StoredEmail]` | 404 `/error` body when the outbox is inactive (`ResponseStatusException`); 403 E `Access denied` (wrong key, AccessDeniedException) |
| 107 | DELETE `/api/v1/local/email/outbox` | same | none | 200 empty | same |

**Request and response shapes:**
- **EmailDto**: `to` NotBlank "Recipient is required" and Email "Invalid email format"; `subject` NotBlank
  "Email subject is required"; `message` NotBlank "Email content is required"; `template` EmailTemplate
  (nullable; an integer is read as the ordinal, `1` is PASSWORD_RESET_REQUESTED; anything else gives
  `{"template":"Must be one of: GENERIC, ..."}`); `properties` Map<String,String> (`{"properties":"Invalid
  value"}` for a non-object, `{"properties.<key>":"Must be a string"}` for a non-string value) [observed].
- **TrafficLogEntryDto**: `correlationId, timestamp(Instant), clientSessionId, method, path, queryString, status,
  durationMs, requestHeaders{name:[values]}, requestContentType, requestBody(JSON value, or a string when not
  JSON or not parseable; "" when absent), requestBodyTruncated, requestBodyOriginalLength,
  requestBodyStoredLength, responseHeaders, responseContentType, responseBody, responseBodyTruncated,
  responseBodyOriginalLength, responseBodyStoredLength`. Authorization is masked as `"***"` *(live-3.25.1)*.

**Traffic read rules** (`traffic/TrafficLogService.java`):
- An authenticated reader sees records it owns, plus the anonymous records of a session bound to it
  (`traffic_session_owner`).
- With a session header the read is limited to that session.
- An anonymous reader under legacy access reads by session, or everything when no session header is sent.

Ollama endpoints (`/api/v1/ollama/generate`, `/chat`, `/chat/tools`, `/chat/tools/definitions`) are out of scope.
Note that their own advice returns `{"status":400,"message":"Invalid JSON format: <parser msg>","timestamp"}`
for unreadable bodies.

**Count: 107 public REST operations in scope** (24 users/auth, 12 products/catalog/inventory, 30
cart/commerce/tax/currency, 7 orders, 11 reviews/wishlist, 16 webhooks, 7 email/QR/traffic/outbox). Adding 4
Ollama operations gives 111, which matches the 111 operations in `apidocs.json` *(live-3.25.1)*, whose path list
includes the local outbox.

---

## 3. OpenAPI / springdoc

- **springdoc** `springdoc-openapi-starter-webmvc-ui` 3.2.0. The document is OpenAPI **3.1.0**
  *(apidocs.json)*.
- **Paths:**
  - `/v3/api-docs` (JSON) and `/v3/api-docs.yaml`. There are no groups.
  - Swagger UI at `/swagger-ui/index.html` (`/swagger-ui.html` redirects).
  - `swagger-ui.urls`: "Backend" `/v3/api-docs` (primary), "Payment service" `/payment/v3/api-docs`,
    "Warehouse service" `/warehouse/v3/api-docs`, "Notification service" `/notification/v3/api-docs`.
    The YAML document stays served but is not listed (1.0.2).
  - `oauth2-redirect-url` comes from `SWAGGER_UI_OAUTH2_REDIRECT_URL`.
- **Exclusions and defaults:** `packages-to-exclude: com.awesome.testing.internal`, `paths-to-exclude:
  /internal/**`, `override-with-generic-response: false` (advice-inferred responses are not added), and
  `default-produces-media-type: application/json`.
- **Info** (`config/SwaggerConfig.java`): title "JWT Authentication API", version "1.0", the description text
  block (the three error shapes), termsOfService `http://swagger.io/terms/`, and license "Apache 2.0"
  `http://springdoc.org`.
- **Security scheme:** `bearerAuth` (http, bearer, bearerFormat JWT). Operations opt in with
  `@SecurityRequirement`. Public auth endpoints carry no security (OpenApiContractTest).
- **Servers:** a single `"Generated server url"`, rebuilt from X-Forwarded-Proto, X-Forwarded-Host or Host, then
  X-Forwarded-Port (`config/SpringDocProxyConfig.java`). The default port is dropped, and a port in the Host
  header wins over X-Forwarded-Port.

**Customizers:**
- `OpenApiResponseOrderCustomizer` sorts response codes numerically.
- `RateLimitOpenApiCustomizer` removes `429` everywhere while rate limiting is disabled. This is the normal state,
  so production docs show no 429.
- `CorrelationOpenApiCustomizer` adds `components.headers.X-Request-Id` (string, pattern
  `^[A-Za-z0-9._-]{1,128}$`, maxLength 128, an example and a long description) and a `$ref` header on every
  non-ref response.
- `ApiContractOpenApiCustomizer`:
  - A nullable `$ref` property becomes `anyOf:[{$ref},{type:null}]`.
  - A nullable enum gets `null` added.
  - `pattern: "\S"` forces `minLength ≥ 1`.
  - `x-min-length-unless-blank` becomes `minLength`.
  - `/api/v1/traffic/*` operations get security `bearerAuth`, or an **empty** security list when legacy access is
    on, and the X-Client-Session-Id parameter gets `required = !legacy` plus a fixed description.
  - The outbox gets the `localOutboxKey` apiKey scheme when the key is required.
- `LocalEmailOutboxOpenApiCustomizer` removes `/api/v1/local/email/outbox` when the outbox is inactive, which is
  the case in production.
- `MinLengthUnlessBlankPropertyCustomizer`: see the item above.

**Schema quirks to reproduce** if the port serves its own document. The simplest route to parity is to serve
the Java-generated document verbatim, per profile.
- `ValidationErrorsDto` (it extends `HashMap<String,String>`) leaks `"properties":{"empty":{"type":"boolean"}}`
  next to `additionalProperties:{type:string}` *(apidocs.json)*.
- `ErrorDto` is `{"type":"object","additionalProperties":false,"properties":{"message":{type:string}},
  "required":["message"]}`.

### 3.1 The "2FA OpenAPI error schemas" and "inventory OpenAPI errors" course bugs

These are **not present in v3.25.2**.

Course bug reports: `ai-testers-api/l18–l20/bug-reports/2fa-openapi-error-schemas-use-success-dtos.md` and
`l20/bug-reports/inventory-openapi-missing-error-responses.md`, observed 2026-08-30 and 2026-09-05. They
describe the following:

- **2FA:** `GET /2fa/status` 401 referenced `MfaStatusResponseDto`; `POST /signin/2fa` 400 referenced
  `LoginResponseDto`; setup, confirm and recovery-codes errors used `MfaSetupResponseDto` /
  `MfaRecoveryCodesResponseDto`; `/2fa/disable` errors had no content schema. The mechanism behind this was
  springdoc inferring the return-type schema for `@ApiResponse` entries without explicit content.
- **Inventory:** the four operations documented only 200/201 plus 401/403 and lacked 400/404/409.

In v3.25.2, `controller/users/UserMfaController.java` declares explicit `content = @Content(schema =
ErrorDto / ValidationErrorsDto)` on every error response. The 200 responses have no content, so the success DTO
is inferred: on 200 only, with `disable` 200 explicitly `@Content` (empty). The fetched `apidocs.json`
*(live-3.25.1)* confirms the correct references:

| Operation | Responses (schema) |
|---|---|
| GET `/2fa/status` | 200 MfaStatusResponseDto, 401 ErrorDto |
| POST `/signin/2fa` | 200 LoginResponseDto, 400 ValidationErrorsDto, 401 ErrorDto (429 removed) |
| POST `/2fa/setup` | 200 MfaSetupResponseDto, 401 / 404 / 409 ErrorDto |
| POST `/2fa/confirm` | 200 MfaRecoveryCodesResponseDto, 400 VE, 401 / 404 / 409 / 410 ErrorDto |
| POST `/2fa/recovery-codes` | 200 MfaRecoveryCodesResponseDto, 400 VE, 401 / 404 / 409 / 422 ErrorDto |
| POST `/2fa/disable` | 200 (no content), 400 VE, 401 / 404 / 409 / 422 ErrorDto |

`controller/AdminInventoryController.java` now declares the following, confirmed in `apidocs.json`:

| Operation | Responses |
|---|---|
| list | 200, 400 E, 401, 403 |
| get | 200, 400 E, 401, 403, 404 E |
| adjust | 201, 400 `anyOf[ValidationErrorsDto, ErrorDto]`, 401, 403, 404, 409, 503 |
| movements | 200, 400, 401, 403, 404, 503 |

The class-level `@ApiResponse` 401 and 403 are merged into every operation.

**Remaining doc-versus-runtime inaccuracies in 3.25.2** (candidates the course could still point at):
- The inventory 400 bodies for list and get are documented as ErrorDto, but the runtime body is
  `{"error":"lowStockThreshold must be at least 1"}` (the AE shape from IllegalArgumentException).
- `GET /products/{id}` and `DELETE /cart/items/{id}` document 400 as ValidationErrorsDto. That is consistent,
  because AE is also a ValidationErrorsDto per the description.
- `/signin/2fa` 409 (MFA not enabled) is undocumented.
- The 404 `/error` bodies for wishlist and review endpoints do not match the documented ErrorDto.
- 401s from the security entry point are text-block JSON, while 403 can be either form.

**Recommendation for the Rust port:** reproduce the current (correct) document. If the course still needs the
historical bug, it can no longer be shown on 3.25.2 either.

---

## 4. Misc protocol details

- **Conditional product requests** (`controller/EntityTags.java`):
  - ETag is `"<version>"`.
  - If-None-Match is a comma-separated list; `*` or a matching (weak) tag returns 304.
  - If-Match: absent, blank or `*` means unconditional. Otherwise it must be `W/"n"` or `"n"` with n a long,
    else 400. A version mismatch gives 412.
- **Idempotency** (`POST /orders`): the `Idempotency-Key` header must match `[A-Za-z0-9_-]{8,64}`. A replay with
  the same address returns 201 plus `Idempotent-Replayed: true`. A different address gives 409.
- **Multipart limits:** max-file-size and max-request-size are 2MB (Spring gives 413 "Uploaded file is too
  large"). The service-level limit of 1MB gives 413 "CSV file must not exceed 1 MB".
- **Header size:** `server.max-http-request-header-size` is 64KB.
- **Encoding:** UTF-8 is forced (`server.servlet.encoding.force: true`). ErrorDto responses from advice carry
  `Content-Type: application/json` without a charset, while the security body carries `;charset=UTF-8`
  *(live-3.25.1)*.
- **Status codes in use:**
  - `UNPROCESSABLE_CONTENT` = 422 (bad credentials).
  - `CONTENT_TOO_LARGE` = 413.
  - `GONE` = 410 (MFA setup expired).
  - `PRECONDITION_FAILED` = 412.

---

## 5. Intentional course bugs: mechanisms and current status

### 5.1 Traffic-log detail returns 500 (l15–l20 bug report)

- **Status in 3.25.2: not reproducible.**
- On production (v3.25.2, legacy public access, anonymous), the flow from the bug report (`/traffic/info`, then
  `/traffic/logs?pathContains=...`, then `/traffic/logs/{cid}` with and without the session header) returned
  **200** with the full entry *(live-prod)*. The authenticated flow on 3.25.1 also returned 200 *(live-3.25.1)*.
- **Code path** (`controller/TrafficController.getTrafficLog` calling
  `traffic/TrafficLogService.findByCorrelationId`):
  - Anonymous and legacy: `findByCorrelationIdAndClientSessionId` or `findByCorrelationId`, then
    `TrafficLogMapper.toDto`.
  - Authenticated: `findByCorrelationId`, then a session/owner filter.
  - `traffic_log.correlation_id` is UNIQUE (V1), and the mapper swallows JSON parse errors.
- No 500 path exists in source other than the generic one: an unhandled RuntimeException propagates out of the
  DispatcherServlet and becomes the JwtTokenFilter catch-all `500 {"message": "Internal server error"}`, which is
  the exact body in the report.
- The historical cause predates 3.19.0 and was fixed.
- **For parity:** port the 200 behaviour. If the course owner wants the bug back, the shape to inject is the
  security-body 500 (§1.3 item 4) on `GET /api/v1/traffic/logs/{correlationId}` for an existing id.
  Unknown ids keep the empty 404.

### 5.2 Right-to-be-forgotten repeated call returns 500 (l16–l20)

- **Status in 3.25.2: present.** Reproduced *(live-3.25.1)*: the first call returned 204 and the second 500 with
  the body `{\n    "message": "Internal server error"\n}\n`, Content-Type `application/json;charset=UTF-8`,
  Content-Length 43.
- The mechanism is unchanged in 3.25.2 source:
  1. The first DELETE erases the user (`service/UserService.forget` ends with `userRepository.deleteByUsername`).
  2. The JWT stays cryptographically valid, because tokens are stateless for up to 1h.
  3. On the second request, `JwtTokenFilter` calls `validateToken`, which passes, and then
     `jwtTokenProvider.getAuthentication(token)` calls `MyUserDetails.loadUserByUsername`. That throws
     **`UsernameNotFoundException`** (`"User '<name>' not found"`).
  4. This exception is not a `CustomException`, so it is not caught by the `catch (CustomException)` branch. It
     lands in `catch (Exception)`. `DatabaseUnavailable.isCause` is false, so the filter returns
     `sendErrorResponse(500, "Internal server error")`.
  5. The controller and `@PreAuthorize("@userService.exists(...)")`, which would answer 404, never run.
- **The bug is not specific to RTBF:** *any* request bearing a token of a deleted user gets this 500.
  `/users/me` was confirmed *(live-3.25.1)*, and public endpoints such as `/users/signin` behave the same, because
  the filter runs whenever a Bearer token is present.
- Because the filter wraps `filterChain.doFilter`, the same 500 is also the fallback for every unresolved MVC
  exception.
- **Rust:** in the auth middleware, distinguish:
  - bad or expired signature, or a stale `ver`: 401 "Invalid or expired token";
  - a valid signature whose subject no longer exists: 500 "Internal server error", using the text-block body.
- Note that **admin** DELETE `/users/{username}` on an already deleted user returns 404 E `The user doesn't
  exist` (the admin's token is still valid).

### 5.3 Product delete while a cart references it returns 500

- **Status in 3.25.2: fixed, now 409.** `service/ProductService.deleteProduct` wraps `delete` and `flush` and
  converts `DataIntegrityViolationException` (FK `cart_items.product_id`, also order items) into
  `CustomException("Product is referenced by existing data", 409)`.
- Reproduced *(live-3.25.1)*: a product in a cart gave DELETE 409 `{"message" : "Product is referenced by
  existing data"}`; after removing the cart line, DELETE returned 204. Any DataIntegrityViolation that escaped
  elsewhere would also be 409 via the global advice.
- The historic 500 came from the FK violation surfacing at commit as an unhandled exception, which reached the
  JwtTokenFilter catch-all.
- **For parity:** port the 409. The OpenAPI document lists 409 for this operation.

### 5.4 "Malformed JSON returns 401" (listed in the owner's notes as part of the GraphQL bug group)

No REST bug exists in source; malformed JSON on REST gives 400 `{"error":"Malformed JSON request body"}`. The
401 for malformed JSON is the authorization-before-parsing order *(live-3.25.1)*:

| Request | Result |
|---|---|
| POST `/api/v1/graphql` with `{bad`, no token | 401 `{"message": "Unauthorized"}` (entry point; the body is never read) |
| same with a valid token | 400 `{"error" : "Malformed JSON request body"}` (MVC advice) |
| a public endpoint (for example POST `/users/signin`) with `{bad` and a stale or invalid Bearer token | 401 `{"message": "Invalid or expired token"}` (JwtTokenFilter rejects before parsing) |
| the same without a token | 400 |

The Rust port must apply authentication or token rejection before body parsing. GraphQL specifics belong to the
GraphQL section.

---

## 6. Porting checklist (wire-parity traps)

1. Two different JSON printers for `{"message":..}`: the text block (security filter: 401, URL-level 403, 500,
   filter 503) and Jackson (advice: all other errors, including the `@PreAuthorize` 403 and 429).
2. Indent mode depends on the profile, and the Jackson pretty printer uses ` : ` and `[ ]`.
3. Nulls are included by default; only the listed NON_NULL fields are omitted (CartDto, OrderDto, CartItemDto,
   WebhookSubscriptionDto.secret, GiftCardDto.transactions).
4. LocalDateTime uses a minimal fraction with no zone; Instant uses 3/6/9 digits and `Z`;
   `OrderDto.reservationExpiresAt` always has milliseconds.
5. `/error`-style bodies exist for wishlist and review product 404s, non-advised UserNotFoundException,
   ResponseStatusException and a missing multipart part.
6. There are two empty-body 404s (product delete, traffic detail) and one empty 201 (signup).
7. Admin gift-card enum errors are ErrorDto. Every other enum or parameter error is `{"error":...}`.
8. Authentication comes before routing (401 for unknown paths when anonymous) and before body parsing.
9. A deleted-user token gives 500 on every route.
10. The validation map ordering is priority-sorted. Choose the message per field by rank, then
    alphabetically.
11. `GET /orders` and `/orders/admin` do not clamp page or size; Spring's IllegalArgumentException text gives
    400 AE.
12. Rate limiting is off by default. When it is on, there are no headers, the counter increments before the
    check, and the check runs after validation.
