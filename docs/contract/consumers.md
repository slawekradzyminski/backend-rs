# Consumers of the backend and what they assert (draft section)

Scope: everything outside `test-secure-backend` that observes the backend over the wire and
would notice if the Rust port behaves differently. Survey method: files only (git `show`
of remote branches where the local checkout is behind). No stack was contacted. The only
command run was `npx playwright test --list` in `ai-testers-api/l20` with dummy env vars
(it lists, it sends no requests) to confirm the test count.

Repositories and revisions read:

| Repo | Path | Revision read | Note |
| --- | --- | --- | --- |
| ai-testers-api (course) | `/Users/slawek/IdeaProjects/ai-testers-api` | `master` = `origin/master` = `641551c` | The gate freezes `--ref HEAD` of this checkout, i.e. `641551c`. Working tree has an unrelated `M AGENTS.md` (not committed, excluded by `git archive`). |
| ai-testers-api `graphql` branch | same | `origin/graphql` = `e27c04f` | Adds the four GraphQL-era bug reports and ~3,800 lines of GraphQL specs to l20. **Not run by the gate** (gate uses master), but it is course material and the source of four of the eight "known" bugs. |
| awesome-localstack | `/Users/slawek/IdeaProjects/awesome-localstack` | working tree `2d8774d` + uncommitted security-lab files; `origin/main` = `8860e74` | Local `main` is behind: `origin/main` pins backend **3.25.2** (`sha256:bc90224a…`) in `docker-compose.compatibility.yml` and `docker-compose.grpc.yml`; the local working tree still pins 3.25.1 (`sha256:767f972f…`) everywhere. |
| awesome-localstack-e2e-tests | `/Users/slawek/IdeaProjects/awesome-localstack-e2e-tests` | local `7a5ff6d`, `origin/main` = `6039863` (2 commits ahead: CI workflow + README only) | Test code identical between the two. |
| Java snapshot | `.../scratchpad/java` | 3.25.2 source | Used only to check whether each "intentional bug" still exists. |

---

## 0. Headline answers

1. **Do the tests validate responses against the OpenAPI document? No.** Nothing in l20
   (master or graphql branch) or in the e2e suite loads a JSON-schema/OpenAPI validator
   (no ajv/zod/openapi-response-validator; `grep -iE "ajv|zod|jsonschema|components\.schemas"`
   finds only the two document checks below). The bug reports explicitly say *"do not
   validate errors against the incorrect OpenAPI schema"*. So the Rust `/v3/api-docs` does
   **not** have to be schema-equivalent for any test to pass. What tests do read from the
   document is small and listed in §1.6 and §3.5. (Byte-for-byte equivalence is still the
   sensible goal for human consumers / Swagger UI / generated clients, as warehouse-rs did:
   it served the captured Java document. But no automated consumer enforces it.)
2. **Intentional-bug list, checked against the 3.25.2 Java source** (details in §1.4):

| # | Bug (course report) | Where reported | Still in Java 3.25.2? | What a test asserts or tolerates |
| --- | --- | --- | --- | --- |
| 1 | Traffic log detail returns 500 for a listed correlation id | l15–l20 `bug-reports/traffic-log-detail-returns-500.md` | **No, fixed in 3.9.0** (graphql-branch copy of the report: "Status: resolved", 200 since 3.9.0) | l20 master asserts only the unknown-id **404 with empty body**. No test asserts the 500 or the 200. Rust: return 200 for a listed id (what Java does now). |
| 2 | Repeated right-to-be-forgotten with the deleted user's JWT returns 500 | l16–l20 `right-to-be-forgotten-repeat-returns-500.md`; graphql branch adds the same 500 for **any** request (GraphQL `cart` query) with a stale JWT | **Yes, still present** (`JwtTokenFilter` catch-all → `500 {"message":"Internal server error"}` when `MyUserDetails.loadUserByUsername` throws `UsernameNotFoundException`) | No test asserts 500. `fixtures/forgettable-user.ts` *tolerates* it (cleanup accepts anything ≠204/404, re-signs-in, treats 422 as "gone"). `fixtures/authenticated-user.ts` teardown expects 204, else 401 then a retry 204 (the 500 path would fail that teardown, so it must not occur for a *live* user). Keep: 500, `application/json;charset=UTF-8`, `{"message":"Internal server error"}` for a valid-signature JWT whose subject no longer exists. |
| 3 | 2FA OpenAPI error responses use success DTO schemas (and `/2fa/disable` has none) | l18–l20 `2fa-openapi-error-schemas-use-success-dtos.md` | **No, fixed**: `UserMfaController` now declares `ErrorDto` / `ValidationErrorsDto` content per status and `@Content` (empty) for disable 200 | Nothing asserts schemas. Runtime bodies are asserted (see §1.5 2FA). Rust: copy the current (fixed) document. |
| 4 | Inventory OpenAPI omits 400/404/409 | l20 `inventory-openapi-missing-error-responses.md` | **No, fixed**: `AdminInventoryController` documents 400/404/409/503 | Runtime bodies asserted (§1.5 inventory); document not checked. |
| 5 | GraphQL all-failed fields classified as `PARTIAL_ERROR` in traffic | graphql branch l20 `graphql-all-failed-fields-classified-as-partial-error.md` | **No, fixed** (PR #73, `0c3fb8c`): `GraphQlTrafficInterceptor.outcome` returns `ERROR` when every data entry is null and failed | No test asserts the outcome label (report says do not encode it). Rust: `ERROR` when all root fields failed, `PARTIAL_ERROR` when mixed, `SUCCESS` when no errors. |
| 6 | Authenticated malformed GraphQL JSON returns 401 | graphql branch l20 `graphql-malformed-json-returns-401.md` | **No, fixed** (PR #73): ERROR dispatch now `permitAll`; backend test `CommerceGraphQlTest.malformedJsonRetainsBadRequestStatusForBothResponseMediaTypes` asserts **400** for both Accept types | No course test asserts either status. Rust: 400 (confirm exact body from Java: produced by the Spring error dispatch, not checked here). |
| 7 | GraphQL regression setup timeouts under concurrency | graphql branch l20 `graphql-regression-setup-timeouts-under-concurrency.md` | **Not a backend bug** (test budget: 9 workers × 30 s; fixed by `test:graphql --workers=3 --timeout=60000`) | Nothing to port; only implies sign-in + fixtures must stay fast (~1 s on prod). |
| 8 | REST product deletion with a cart reference returns 500 | graphql branch l20 `product-deletion-with-cart-reference-returns-500.md` | **No, fixed** (PR #73): `ProductService.deleteProduct` maps `DataIntegrityViolationException` → `409 {"message":"Product is referenced by existing data"}` | No test asserts 500 or 409. All fixtures delete the owner user (cascading cart/orders) **before** the product, so they never hit it. Rust: 409 with that message, product unchanged. |

   Additional quirks the course records but does not test (keep as Java does):
   - **Admin `PUT /orders/{id}/status` with an unknown status enum returned 401** with a valid
     admin JWT (l20 `api-test-plan.md`, "Admin order unknown status"); this was the same
     ERROR-dispatch masking as #6 and is presumably also 400 now in 3.25.2. Not asserted.
   - **Ollama unknown model returns 200** (mock behaviour), OpenAPI documents 404. Not asserted.
   - Password reset success path not covered; course env returns `token: null`.

   Net: of the eight, only **#2 (stale-JWT 500)** is live behaviour in 3.25.2 that the
   port must reproduce; #1, #3–#6, #8 are already fixed in Java and the port must follow the
   *fixed* behaviour; #7 is not a backend behaviour. The memory note
   `intentional-teaching-bugs.md` ("keep them") predates PR #73 / 3.9.0 for most items —
   the coordinator may want to confirm with the owner that "keep" now means "keep #2 only".

---

## 1. AI Testers API course, l20 (the gated lesson)

### 1.1 Layout and config

- `l20/playwright.config.ts`: `testDir ./tests`, `fullyParallel`, `retries: CI?2:0`,
  `workers: CI?1:undefined`, `extraHTTPHeaders: { Accept: 'application/json' }` on **every**
  request (SSE and PNG requests included, unless a client overrides it). Two projects:
  - `api`: everything except `**/admin/**`, `baseURL = API_BASE_URL ?? https://awesome.byst.re`.
  - `admin-api`: `**/admin/**/*.spec.ts`, `baseURL = API_ADMIN_BASE_URL ?? https://aitesters.byst.re`.
- Env (required, `support/config.ts`, `support/admin-config.ts`): `API_LOGIN_USERNAME`,
  `API_LOGIN_PASSWORD`, `API_USER_EMAIL`, `API_ADMIN_USERNAME`, `API_ADMIN_PASSWORD`.
- Count: **190 tests in 57 files** (`npx playwright test --list`): 129 `api` + 61 `admin-api`.
  Matches `l20/api-test-plan.md` ("190 tests in 57 files").
- `fixtures/`: `authenticatedUser` (signup → signin → teardown right-to-be-forgotten),
  `forgettableUser`, `customerOrder` / `otherAuthenticatedUser`, `cartProduct` (first seeded
  product with stock ≥ 5), `enrolledMfaUser`, `authenticatedAdmin`,
  `authenticatedStagingUser`, `disposableStagingUser`, `disposableProduct`,
  `inventoryProduct` (stock 5, name = category = `inventory-<uuid>`), `disposableOrder`
  (new user, new product stock 10, cart qty 2, order).
- Generators (`generator/*.ts`):
  - username `user` + 12 lowercase alphanumerics; email `<username>@example.<cc>`;
    password = faker 14 chars + `A1`; **first/last names from 9 faker locales incl.
    zh_CN and ja** (e.g. CJK names padded to ≥4 chars with latin letters). Java `@Size`
    counts UTF-16 code units: the Rust validator must count UTF-16 units (or chars, same for
    BMP), never bytes, or CJK names fail the 4-char minimum check the other way.
  - product: name `<productName> <8 alnum>`, `price = int(1..100000)/100` (2 dp),
    `stockQuantity 0..1000`, category faker department, `imageUrl = faker.image.url()`.
  - address: zip `NN-NNN`, `street` has a random 8-char suffix.

### 1.2 Endpoints l20 touches (REST only on master)

Customer project (`api`, base 14001 in the gate):

| Method + path | Statuses asserted |
| --- | --- |
| `POST /api/v1/users/signup` | 201 (empty body), 400 dup username, 400 dup email, 400 validation |
| `POST /api/v1/users/signin` | 200, 400, 422 (also 200 with `mfaRequired:true` challenge for MFA users) |
| `POST /api/v1/users/signin/2fa` | 200, 400, 401 |
| `POST /api/v1/users/refresh` | 200, 400, 401 (unknown, reused rotated) |
| `POST /api/v1/users/logout` | 200 (empty), 401 no JWT, 401 invalid JWT |
| `POST /api/v1/users/password/forgot` | 202, 400 |
| `POST /api/v1/users/password/reset` | 400 ×2 |
| `GET /api/v1/users/me` | 200, 401 ×2 |
| `GET /api/v1/users/me/email-events` | 200 (polled), 401 |
| `GET /api/v1/users` | 200, 401 |
| `GET /api/v1/users/{username}` | 200, 401, 404 |
| `GET/PUT /api/v1/users/chat-system-prompt` | 200, 400, 401 |
| `GET/PUT /api/v1/users/tool-system-prompt` | 200, 400, 401 |
| `DELETE /api/v1/users/{username}/right-to-be-forgotten` | 204, 401, 403, 404 |
| `GET /api/v1/users/2fa/status` | 200 ×2, 401 |
| `POST /api/v1/users/2fa/setup` | 200, 401, 409 |
| `POST /api/v1/users/2fa/confirm` | 200, 400, 401 ×2, 409 ×2 |
| `POST /api/v1/users/2fa/recovery-codes` | 200, 400, 401 ×2, 409 |
| `POST /api/v1/users/2fa/disable` | 200 (empty), 400, 401 ×2, 409 |
| `GET /api/v1/products`, `GET /api/v1/products/{id}` | 200, 401, 404 |
| `GET/DELETE /api/v1/cart`, `POST /api/v1/cart/items`, `PUT/DELETE /api/v1/cart/items/{productId}` | 200/204, 400, 401, 404 |
| `POST /api/v1/orders`, `GET /api/v1/orders`, `GET /api/v1/orders/{id}`, `POST /api/v1/orders/{id}/cancel` | 201/200, 400, 401, 403, 404 |
| `POST /api/v1/ollama/generate`, `/chat`, `/chat/tools` (SSE) | 200 stream, 400, 401 |
| `GET /api/v1/ollama/chat/tools/definitions` | 200, 401 |
| `POST /api/v1/qr/create` | 200 PNG, 400, 401 |
| `POST /api/v1/email` | 200 (empty), 400, 401 |
| `GET /api/v1/traffic/info`, `GET /api/v1/traffic/logs`, `GET /api/v1/traffic/logs/{correlationId}` | 200, 200, 404 — **anonymous, no session header** |
| `GET /v3/api-docs` | 200 JSON |
| `GET /swagger-ui/index.html` | 200 HTML |

Admin project (`admin-api`, base 14002): `POST /api/v1/users/signin` (admin 200/422),
`PUT/DELETE /api/v1/users/{username}`, `POST /api/v1/products`, `PUT/DELETE
/api/v1/products/{id}`, `GET /api/v1/admin/inventory`, `GET /api/v1/admin/inventory/{productId}`,
`POST /api/v1/admin/inventory/{productId}/adjustments`, `GET
/api/v1/admin/inventory/{productId}/movements`, `GET /api/v1/orders/admin`, `GET
/api/v1/orders/{id}`, `POST /api/v1/orders/{id}/cancel`, `PUT /api/v1/orders/{id}/status`,
plus fixture use of signup/signin/cart/orders/products and `GET /api/v1/users/{u}` paths.

Not touched by l20 master: GraphQL, WebSocket `/api/v1/ws-traffic` (only its *description*
from `/traffic/info`), gRPC, `/internal/**`, `/actuator/**` (gate script uses
`/actuator/health`), SSO exchange, local email outbox, gift cards/loyalty/tax/etc.

### 1.3 Cross-cutting exact-format assertions (apply to nearly every spec)

- **Content type**: every JSON response (success and error) must contain `application/json`
  (`expectJsonResponse`). Java sends `application/json;charset=UTF-8` for filter-written
  errors (reports quote it). HTML for Swagger UI: contains `text/html`. QR: contains
  `image/png`. SSE: contains `text/event-stream`.
- **`Cache-Control` contains `no-store`** on essentially every response checked, including
  401s from the security filter, 400 validation errors, 404s, 201/204/empty 200s, PNG and SSE
  (`expectNoStoreCaching`). Java value: `no-cache, no-store, max-age=0, must-revalidate`
  (Spring Security default headers). The port must add it on **every** path including
  filter/early rejections and the SSE stream.
- **Error envelopes**:
  - generic: `{ "message": "<text>" }` exactly (`toEqual`), no extra keys.
  - Bean-validation: a flat map `{ "<field>": "<message>", ... }` exactly (`toEqual`),
    no `message` wrapper, one message per field.
  - query-param/enum errors: `{ "error": "<text>" }`.
- **No-JWT** on any protected endpoint → **401 `{"message":"Unauthorized"}`**.
  **Garbage JWT** (`Bearer` + invalid) → **401 `{"message":"Invalid or expired token"}`**.
  Insufficient role → **403 `{"message":"Access denied"}`** (and authorization happens before
  validation: e2e X-23 asserts a client posting an invalid product gets 403, not 400).
- **Empty bodies**: signup 201 `text() === ''`; logout 200 `''`; forgot-the-user 204 `''`;
  2FA disable 200 `''`; email 200 body length 0; admin user delete 204 `''`; product delete
  204 `''`; traffic unknown id 404 `''`; **admin product delete of a missing id: 404, empty
  body and NO `content-type` header at all** (`toBeUndefined()`).
- **JWT**: `/^[A-Za-z0-9-_]+\.[A-Za-z0-9-_]+\.[A-Za-z0-9-_]+$/`.
- **Refresh token**: customer project (server profile) `/^[0-9a-f-]{36}$/` (UUID).
  Admin project (local profile) accepts `/^(?:[A-Za-z0-9_-]{43}|<UUID>)$/`
  (`admin/users/signin.spec.ts`, commit `b9ce4b7` "Accept either opaque refresh-token
  format"). Profile mapping: `server` → `legacy-uuid-format` UUID; `local` → 43-char
  base64url. Rust must switch on the same profile/env (`JWT_REFRESH_TOKEN_LEGACY_UUID_FORMAT`,
  set true by `application-server.yml`).
- **Timestamps**: only `Date.parse(x)` not NaN (traffic `timestamp`, email-event
  `createdAt/updatedAt`, `challengeExpiresAt` > now, `expiresAt` within now..now+16 min).
  No exact format is enforced, but `toEqual(order)` comparisons between create/get/list
  responses require the **same string for the same instant** in every representation (e.g.
  `createdAt`/`updatedAt` from POST /orders must equal GET /orders/{id} and the list entry
  — same precision/zone formatting each time).
- **Numbers**: prices and totals are JSON **numbers** in REST (`toEqual` against JS numbers
  such as `Number((price*qty).toFixed(2))`, `totalPrice: 0`). Order `totalAmount` asserted
  as `price * quantity` (JS float product). The gate sets seeded prices to 10 to keep this
  exact; disposable products use doubling (qty 2), exact in float. Serialize decimals so
  JSON.parse yields the same double (e.g. `12.3` and `12.30` both fine).
- **IDs**: numeric `id` everywhere (`expect.any(Number)`). `Number.MAX_SAFE_INTEGER`
  (9007199254740991) used as unknown product/order id → must parse as i64 and give 404
  `Product not found` / `Order not found` (not 400). `-1` as productId → 404 `Product not found`
  (inventory). `999_999_999` missing product → 404.

### 1.4 Intentional bugs: request, observed body, asserting/tolerating file

Already summarised in §0 table. Specifics:

- **Traffic detail** — request: `GET /api/v1/traffic/info` with `X-Client-Session-Id: S`,
  list `GET /api/v1/traffic/logs?pathContains=/api/v1/traffic/info&page=0&size=20` with same
  header, then `GET /api/v1/traffic/logs/{id}`. Reported: 500 `{"message":"Internal server
  error"}`; now 200 with the entry. Asserted: only
  `tests/api/traffic/logs-correlation-id.get.spec.ts` (random UUID → 404, `no-store`, body `''`).
- **Stale-JWT 500** — request: signup, signin, `DELETE /users/{u}/right-to-be-forgotten`
  (204, empty, no-store), repeat with same JWT → `500`, `application/json;charset=UTF-8`,
  `{"message":"Internal server error"}`. Same for any protected request incl. GraphQL.
  Tolerated in `fixtures/forgettable-user.ts`; first-delete 204 asserted in
  `tests/api/users/right-to-be-forgotten.delete.spec.ts`, which then asserts signin 422
  `{"message":"Invalid username/password supplied"}`.
- **2FA OpenAPI** — `/v3/api-docs` `paths["/api/v1/users/2fa/status"].get.responses["401"]`
  used to reference `MfaStatusResponseDto`; runtime bodies `{"message":"Unauthorized"}` and
  `{"challengeToken":"must not be blank","code":"must not be blank"}` (both asserted in
  `tests/api/users/2fa/*.spec.ts`).
- **Inventory OpenAPI** — runtime bodies asserted in
  `tests/api/admin/inventory/product-id-adjustments.post.spec.ts`:
  `400 {"deltaNonZero":"delta must not be zero"}`, `404 {"message":"Product not found"}`,
  `409 {"message":"Insufficient stock"}`,
  `409 {"message":"requestId already used with different payload"}`. Report also lists
  (not asserted in l20) `400 {"error":"lowStockThreshold must be at least 1"}`.
- **GraphQL partial error** — `{"query":"{inventory{total}}"}` as customer with session header
  → 200 `{"errors":[{"message":"Access denied","path":["inventory"],"extensions":{"code":"FORBIDDEN","classification":"FORBIDDEN"}}],"data":{"inventory":null}}`;
  traffic summary `{"protocol":"GRAPHQL","operation":"query inventory","outcome":…,"codes":["FORBIDDEN"]}`.
- **GraphQL malformed JSON** — body `{"query":` with valid JWT, Accept `application/json` or
  `application/graphql-response+json` → was 401 `{"message":"Unauthorized"}`, now 400.
- **Product delete with cart ref** — create product, add to a customer cart, admin
  `DELETE /api/v1/products/{id}` → was 500 `{"message":"Internal server error"}` with the
  product still present; now 409 `{"message":"Product is referenced by existing data"}`.

### 1.5 Exact per-endpoint assertions (l20 master)

Users / auth
- signup 400 dup: `{"message":"Username is already in use"}`, `{"message":"Email is already in use"}`
  (dup email uses `API_USER_EMAIL`; in the gate `slaweczek@gmail.com`).
- signup 400 validation (username `abc`, email `invalid-email`, password `short`, names `abc`):
  exactly `{username:"Minimum username length: 4 characters", email:"Email should be valid",
  password:"Minimum password length: 8 characters", firstName:"Minimum firstName length: 4
  characters", lastName:"Minimum lastName length: 4 characters"}`.
- signin 200 `toMatchObject {username, email, firstName:"Slawek", lastName:"Slaweczek",
  roles:["ROLE_CLIENT"]}` + token/refreshToken patterns.
- signin 400 (`abc`/`abc`): `{username:"Minimum username length: 4 characters",
  password:"Minimum password length: 4 characters"}` (note **4** for signin password).
- signin 422: `{"message":"Invalid username/password supplied"}`.
- MFA user signin 200: `{username, mfaRequired:true, token:null, refreshToken:null}`,
  `challengeToken` string, `challengeExpiresAt` future. Completed: `{mfaRequired:false,
  challengeToken:null, challengeExpiresAt:null}` + JWT/UUID refresh. **Null fields must be
  present as `null`** (toMatchObject with `null`).
- admin signin: `{username:"admin", email:"awesome@testing.com", firstName:"Slawomir",
  lastName:"Radzyminski", roles:["ROLE_ADMIN"]}`; wrong password 422 same message.
- refresh 200 new JWT + **rotated** refresh (≠ old); 400 `{refreshToken:"must not be blank"}`;
  401 `{"message":"Invalid refresh token"}` for unknown and for reused rotated token and after logout.
- logout 200 `''`; then refresh with old refresh token → 401 `Invalid refresh token`.
  e2e additionally: logout revokes **access tokens of every session** (`/me` → 401
  `Invalid or expired token` for old JWTs).
- `/me` 200 `toMatchObject {username,email,firstName,lastName,roles:["ROLE_CLIENT"]}`, `id` number.
- `/users` 200 array, each `{id:number, username, email:string, roles:string[], firstName,
  lastName}`; current user present with `ROLE_CLIENT`.
- `/users/{u}` 200 own user with full email; 404 `{"message":"The user doesn't exist"}`
  (`missing-user-for-api-tests`).
- forgot 202 `{"message":"If the account exists, password reset instructions have been
  sent.","token":null}` (exact, `token` present and null; gate sets
  `PASSWORD_RESET_EXPOSE_TOKEN_IN_RESPONSE=false`); same for unknown user; 400
  `{identifier:"Identifier is required"}`.
- reset 400 exactly `{newPassword:"Minimum password length: 8 characters",
  confirmPassword:"Password confirmation is required", token:"Token is required"}`;
  unknown token 400 `message === "Invalid password reset token"`.
- email-events: after forgot, poll `GET /users/me/email-events` (≤10 s) for an element
  `type:"PASSWORD_RESET_REQUESTED"`, `status ∈ {QUEUED, SENT_TO_SMTP_SINK, FAILED}`,
  `recipientMasked === first char + "***@" + domain`, parseable `createdAt/updatedAt`,
  `failureReason` null or string. Gate stack has no SMTP/broker: the event must still be
  recorded.
- prompts: GET 200 `{chatSystemPrompt:string}` / `{toolSystemPrompt:string}`; PUT
  `{chatSystemPrompt:"..."}` 200 echoes and persists; 5001 chars → 400
  `{chatSystemPrompt:"Chat system prompt must be at most 5000 characters"}` /
  `{toolSystemPrompt:"Tool system prompt must be at most 5000 characters"}`.
- right-to-be-forgotten: 204 `''`; 401 `{"message":"Unauthorized"}`; 403 other client
  `{"message":"Access denied"}`; 404 unknown `{"message":"The user doesn't exist"}`.
- admin `PUT /users/{u}`: self-edit by client 200 and admin edit 200,
  `toMatchObject {username, email, firstName, lastName, roles:["ROLE_CLIENT"]}`; 400 exactly
  `{email:"Email should be valid", firstName:"Minimum firstName length: 4 characters",
  lastName:"Minimum lastName length: 4 characters"}`; 403 client editing other; 404 missing.
- admin `DELETE /users/{u}`: 204 `''`, 401, 403, 404 `The user doesn't exist`. Deleting a user
  cascades its orders (afterwards `GET/cancel/status` of its order → 404 `Order not found`).

2FA
- setup 200: `secret` `/^[A-Z2-7]{32}$/` (base32, 160-bit), `otpAuthUri` `otpauth://totp/…`
  with path containing the username and `secret=` query equal to `secret`,
  `qrCodeDataUri` `data:image/png;base64,` + real PNG signature, `expiresAt` in (now,
  now+16 min]. 409 when enabled `{"message":"Two-factor authentication is already enabled"}`.
- confirm: 200 → recovery codes; status then `{enabled:true, unusedRecoveryCodes:8}`;
  400 `{code:"must not be blank"}`; 401 wrong code `{"message":"Invalid authenticator or
  recovery code"}`; 409 before setup `{"message":"Start two-factor setup first"}`; 409 after
  enabled `Two-factor authentication is already enabled`.
- recovery codes: exactly 8, unique, each `/^[2-9A-HJ-NP-Z]{4}(?:-[2-9A-HJ-NP-Z]{4}){4}$/`.
  Replacement returns 8 new, none equal to old. 400 `{password:"must not be blank",
  code:"must not be blank"}`; 401 replay of the confirmation TOTP (**TOTP replay
  protection per time step**); 409 not enabled `{"message":"Two-factor authentication is not
  enabled"}`.
- **TOTP window**: tests generate codes for `max(currentStep, acceptedStep) + 1`, i.e. the
  **next** 30-s step (SHA1, 6 digits). The backend must accept at least +1 step drift and
  reject reuse of an already-accepted step.
- disable 200 `''` with password + recovery code; status `{enabled:false,
  unusedRecoveryCodes:0}`; plain signin then returns tokens. 400 both fields; 401 invalid
  recovery code; 409 not enabled.
- signin/2fa: recovery code consumes one (`unusedRecoveryCodes:7`); replay of a consumed
  challenge → 401 `{"message":"Invalid or expired MFA challenge"}`; unknown challenge same;
  invalid recovery code → 401 `Invalid authenticator or recovery code`; 400 exact map
  `{challengeToken:"must not be blank", code:"must not be blank"}`.
- `status` 200 `{enabled:false, unusedRecoveryCodes:0}` exact.
- Rate limits on (gate capacities in §2.3); MFA user bucket capacity 20 — the suite fits.

Products
- list 200 array, each with `id, name, description, price:number, stockQuantity:number,
  category, imageUrl:string, createdAt, updatedAt` (all present, string `imageUrl`).
- `GET /products/{id}` 200 `toEqual(product from the list)` — **the single-product
  representation must equal the list element exactly** (same keys, same values).
  404 `{"message":"Product not found"}`; 401.
- admin create 201 `toMatchObject {...request}` + id/createdAt/updatedAt; 400 exactly
  `{name:"Product name must be between 3 and 100 characters", description:"Product
  description is required", price:"Price must be greater than 0", stockQuantity:"Stock
  quantity cannot be negative", category:"Category is required", imageUrl:"Image URL must
  be a valid URL or empty"}`; 403 client `Access denied`.
- admin update 200 `toMatchObject {id, ...update (incl. stockQuantity), createdAt
  unchanged}` and `updatedAt` **different** from the create value (timestamp resolution
  must distinguish the two). 400 with the same invalid payload returns exactly **four**
  keys `{name, price, stockQuantity, imageUrl}` — `description:""` and `category:""` are
  *not* errors on update (Java: `emptyToNull(category)`; description `""` is applied).
  404 `Product not found`. **Partial PUT must work**: the gate seeds with `PUT
  /api/v1/products/{id}` body `{"price":10}` and fails on non-2xx.
- admin delete 204 `''`; missing → **404, no body, no Content-Type**; 403 client.

Cart
- POST items / PUT items / DELETE items/{id} 200 body exactly `{username, items:[{productId,
  quantity}], totalPrice:number, totalItems:number}` (items have **only** productId and
  quantity). `GET /cart` same shape incl. `username`. `DELETE /cart` 204, then `GET` →
  `{username, items:[], totalPrice:0, totalItems:0}`.
- PUT quantity 0 removes the line; −1 → 400 `{quantity:"Quantity cannot be negative"}`;
  POST quantity 0 → 400 with a `quantity` string; unknown product → 404 `Product not found`;
  PUT/DELETE line absent → 404 `{"message":"Cart item not found"}`.

Orders
- POST 201 `toMatchObject {id, username, totalAmount, status:"PENDING", shippingAddress
  (exact echo of street/city/state/zipCode/country), createdAt, updatedAt}`; `items` exactly
  `[{id, productId, quantity, productName, unitPrice, totalPrice}]`; cart emptied.
  400 `{street:"Street is required"}` (map may contain only that field? test reads
  `body.street` only); empty cart 400 `{"message":"Cart is empty"}`.
- GET `/orders?status=PENDING&page=0&size=10` → `{content, pageNumber, pageSize,
  totalElements, totalPages}`, content contains the created order **toEqual** (`toContainEqual`);
  `status=NOT_A_STATUS` → 400 `body.error` contains `NOT_A_STATUS`.
- GET `/orders/{id}` owner 200 `toEqual(created order)`; other customer → **404** `Order not
  found` (hidden, not 403); admin 200 `toEqual`.
- cancel 200 `toMatchObject {...order, status:"CANCELLED", updatedAt}`; repeat 400
  `{"message":"Order cannot be cancelled in current status"}`; other customer 403
  `{"message":"You cannot cancel someone else's order"}`; unknown 404 `Order not found`.
  Admin may cancel any order.
- admin list `GET /orders/admin?status=PENDING&page=0&size=1000` (size 1000 accepted) →
  contains the disposable order `toEqual`; invalid status 400 `error` contains it; 403 client.
- admin `PUT /orders/{id}/status` body `{status}` (see client) 200 SHIPPED; DELIVERED then
  CANCELLED → 400 `Order cannot be cancelled in current status`; owner client → 403 `Access
  denied`.

Inventory (admin, backed by warehouse-service)
- list `?search=<NAME upper>&category=<CAT upper>&status=LOW_STOCK&page=0&size=20` →
  `{pageNumber:0, pageSize:20, totalElements:1, totalPages:1}`, content exactly
  `[{productId, name, category, availableQuantity, stockStatus:"LOW_STOCK", lastChangedAt}]`
  (case-insensitive search/category; stock 5 is LOW_STOCK at default threshold).
- item 200 same exact shape.
- adjustment 201 exactly `{delta, reason, requestId, id, productId, orderId:null,
  type:"ADMIN_ADJUSTMENT", quantityAfter:8, actor:<admin username>, createdAt}`; identical
  retry → 201 **identical body** (idempotent on requestId); history newest first, 2 items,
  `content[0]` equals the movement.
- movements default page `{pageNumber:0, pageSize:20, totalElements:2, totalPages:1}`;
  initial: `{productId, orderId:null, type:"INITIAL_STOCK", delta:5, quantityAfter:5,
  requestId:null, createdAt}`.
- order lifecycle (disposableOrder, stock 10, qty 2): after checkout item available 8
  (**synchronous deduction**); after cancel, within 30 s (`expectEventually`): 3 movements
  newest first `ORDER_RESTORED (delta +2, quantityAfter 10, actor owner username, orderId)`,
  `ORDER_DEDUCTED (delta −2, quantityAfter 8, actor owner username)`, `INITIAL_STOCK`.
- 401/403/404 bodies as above.

Ollama (SSE via ollama-mock 1.0.13)
- model `qwen3.5:2b`. generate (`think:false`): >1 events, all `model` = request model,
  exactly one `done:true` and it is last, concatenated `response` ===
  `"Keep shipping mock services — momentum beats perfection."`, every non-done event has
  `created_at`. 400 `{model:"must not be blank", prompt:"must not be blank"}`.
- chat: concatenated `message.content` === the mock status sentence; content-bearing events
  have role `assistant`; exactly one `done`. 400 `{messages:"At least one message is required"}`.
- chat/tools: tool call id `/^toolcall-[0-9a-f-]+$/`, function `{name:"list_products",
  arguments:{category:"beauty", inStockOnly:true, limit:25}}` (exact), a `role:"tool"`
  event with `tool_name:"list_products"` whose content JSON has `page, products, size,
  total`; final assistant text === `"The beauty shelf currently offers: Hydrating Face Serum
  and Velvet Matte Lipstick. Let me know if you want pricing for either product."`;
  ≥1 done. 400 `{error:"At least one tool definition is required"}` for `tools:[]`.
  The backend executes the tool against **its own catalog** (seeded beauty products).
- definitions: names exactly `["get_product_snapshot","list_products"]` in that order,
  `type:"function"`; parameter property types `name:string, productId:integer` and
  `category:string, inStockOnly:boolean, limit:integer, offset:integer`.
- SSE parsing (`support/sse.ts`): blocks split by blank line, `data:` lines joined, each
  block one JSON object. Status 200, `text/event-stream`, `no-store`. Request carries
  `Accept: text/event-stream`? (client `streamHeaders`; playwright default Accept JSON is
  overridden there).

QR / email / traffic
- QR 200 PNG 400×400 (IHDR width/height at byte 16/20 == 400); 400 `{text:"Text is required"}`.
- email 200 empty; 400 exactly `{to:"Invalid email format", subject:"Email subject is
  required", message:"Email content is required"}`; request `template:"GENERIC"`,
  `properties` object accepted. (e2e: non-GENERIC template from a client → 400
  `{template:"Only GENERIC emails can be sent"}`.)
- `/traffic/info` 200 exactly `{webSocketEndpoint:"/api/v1/ws-traffic",
  topic:"/topic/traffic", description:"Connect to the WebSocket endpoint and subscribe to
  the topic to receive real-time HTTP traffic events"}`.
- `/traffic/logs?page=0&size=3` anonymous 200 `{pageNumber:0, pageSize:3, totalElements,
  totalPages, content[≤3]}`; each entry `correlationId, timestamp (parseable), method, path,
  status:number, durationMs:number, requestBodyTruncated:bool,
  requestBodyOriginalLength/StoredLength:number, responseBodyTruncated:bool,
  responseBodyOriginalLength/StoredLength:number`.
- Anonymous traffic requires `app.traffic.legacy-public-access=true`
  (`application-server.yml`; gate backend 14001 runs `local,server`). The memory note: the
  owner wants these open on awesome.byst.re.

### 1.6 What l20 reads from `/v3/api-docs` (`support/openapi/*.ts`)

- Status 200, content-type contains `application/json`, body JSON.
- `openapi` matches `/^3\./`; `info.title` truthy.
- `paths["/api/v1/users/signin"]` and `paths["/api/v1/users/password/forgot"]` exist.
- Security, with fallback to document-level `security` when an operation has none
  (`requiresSecurityScheme`): `get /api/v1/users/me`, `get /api/v1/users`, `get
  /api/v1/cart`, `get /api/v1/orders` must list `bearerAuth`; `post /api/v1/users/signin`,
  `post /api/v1/users/password/forgot` must **not** (neither on the operation nor via a
  global requirement). Scheme name exactly `bearerAuth`.
- Swagger UI: `GET /swagger-ui/index.html` 200 `text/html`.
- **No response-schema validation anywhere.** The gate saves `/v3/api-docs` of both backends
  as `openapi-0.json`/`openapi-1.json` (evidence only, not compared).

### 1.7 graphql branch of the course (`origin/graphql`, not gated)

Endpoint `POST /api/v1/graphql`, JSON body `{query, variables, operationName}`, Bearer JWT.
`test:graphql` = `playwright test tests/api/graphql tests/api/admin/graphql --workers=3 --timeout=60000`.
Specs: customer `add-cart-item, admin-authorization, cart, clear-cart, order, orders,
product, products, protocol, remove-cart-item, traffic, update-cart-item`; admin
`adjust-inventory, cancel-order, carts, checkout, create-product, delete-product,
inventory-item, inventory-movements, inventory, order, orders, update-order-status,
update-product`. Assertions a Rust GraphQL layer must meet:
- No/invalid JWT: **HTTP 401** before execution, `{"message":"Unauthorized"}` /
  `{"message":"Invalid or expired token"}` (REST envelope, not a GraphQL error).
- Business errors: HTTP 200, `data.<field>: null`, `errors[i].path`, `extensions.code ∈
  {FORBIDDEN, NOT_FOUND, BAD_REQUEST, CONFLICT}` (and `classification`, e.g. FORBIDDEN).
  Customer reading another owner (`cart(username:)`, `orders(username:)`) → FORBIDDEN;
  another customer's `order(id)` → NOT_FOUND; admin-only fields (`inventory`,
  `inventoryItem`, `inventoryMovements`, `carts`, product/inventory mutations) → FORBIDDEN
  for customers **before** business validation.
- Request errors with `Accept: application/json` → HTTP 200, no `data`, one error with
  `extensions.classification` `InvalidSyntax` (syntax) or `ValidationError` (unknown field,
  missing/ill-typed variable, multiple operations without/with unknown `operationName`).
  With `Accept: application/graphql-response+json` → **HTTP 400** and content-type
  `application/graphql-response+json` (GraphQL-over-HTTP spec as implemented by Spring
  GraphQL).
- Root fields (introspection `__type(name:)`): Query ⊇ `products, product, cart, carts,
  orders, order, inventory, inventoryItem, inventoryMovements`; Mutation ⊇ `addCartItem,
  updateCartItem, removeCartItem, clearCart, checkout, cancelOrder, updateOrderStatus,
  createProduct, updateProduct, deleteProduct, adjustInventory`. Introspection enabled.
- Money as **strings**: product `price` `/^\d+(\.\d+)?$/`, `12.34` round-trips, `"15.20"`
  echoes `'15.20'`; cart `totalPrice` `'0'` when empty; checkout `unitPrice` =
  `price.toFixed(2)`. (e2e: `12.5` → `'12.50'`; zero is `"0"`.) `ID` as string;
  `9223372036854775807` → NOT_FOUND, `not-an-id` → BAD_REQUEST.
- Mutations in one document run independently: first root mutation persists when the
  second fails. `deleteProduct` returns true then false on repeat. `updateProduct` keeps
  omitted and `null` fields, applies `""` for description/imageUrl. adjustInventory
  idempotent on UUID, CONFLICT on reuse/underflow/overflow, BAD_REQUEST on zero delta or
  invalid UUID.
- Traffic (`tests/api/graphql/traffic.spec.ts`): with a valid `X-Client-Session-Id`
  (UUID), response header **`X-Correlation-Id`** `/^[0-9a-f-]{36}$/`; with invalid session
  `not-a-uuid` the GraphQL call still 200 and **no** `x-correlation-id` header. Logs read
  with Bearer + session: exactly one record `{correlationId, clientSessionId, method:"GRAPHQL",
  path:"/api/v1/graphql", queryString:null, status:200, requestHeaders:{}, requestBody:{},
  responseHeaders:{}}`, `responseBody ⊇ {protocol:"GRAPHQL", correlationId,
  codes:["FORBIDDEN"]}`; the stored JSON must not contain the query text, operation/fragment
  names, alias names, variable values, the token, the username, or "Access denied".
  Session isolation: detail of a record from another session → 404. `GET /traffic/logs`
  with invalid session header → 400 `{error:"A valid X-Client-Session-Id header is
  required"}`. Session id rule (OpenAPI customizer text): trimmed, 16–128 of
  `[A-Za-z0-9_-]`.
- Gate `--graphql-preview` check (`verify_graphql_preview`): fixture user query
  `{ products(limit: 2) { items { id name price } } cart { totalItems } }` direct (14001)
  and via nginx (14081) → 200, no `errors`, `data.products` truthy, **both JSON bodies
  equal**; unauthenticated → 401 on both.

---

## 2. Compatibility gate: `scripts/verify-course-compatibility.py`

### 2.1 What it runs

- Stack: `docker compose -f docker-compose.compatibility.yml` (project `awesome-compatibility`),
  plus `-f docker-compose.grpc.yml` with `--grpc-preview`, plus `--profile graphql-preview`.
- Services: `backend` (→ `127.0.0.1:14001:4001`, `SPRING_PROFILES_ACTIVE=local,server`),
  `admin-backend` (→ `127.0.0.1:14002:4001`, `local`, plus
  `APP_TRAFFIC_OBFUSCATE_AUTHORIZATION/EMAILS/SENSITIVE_BODY_FIELDS=true`), each with its own
  tmpfs `postgres`/`admin-postgres` (postgres 16.14), one-shot `*-postgres-roles`
  (`postgres/service-roles.sh`, creates role+schema `warehouse`, `payment`, `notification`),
  its own `warehouse-service`/`admin-warehouse-service` (1.8.1, internal only), shared
  `ollama-mock` 1.0.13. graphql-preview adds `frontend` 3.15.1 and `gateway` nginx
  (`lightweight-app-gateway.conf`) on `127.0.0.1:14081`. gRPC preview publishes the
  ordinary backend's 9091 on `127.0.0.1:14991` (`GRPC_BACKEND_IMAGE=$COMPAT_BACKEND_IMAGE`,
  `SPRING_PROFILES_INCLUDE=graphql,grpc`, `GRPC_HOST=0.0.0.0`, `GRPC_PORT=9091`).
- Backend env (both): `SPRING_DATASOURCE_URL=jdbc:postgresql://postgres:5432/testdb`
  (**JDBC URL format**: Rust must parse it), `SPRING_DATASOURCE_USERNAME/PASSWORD=postgres`,
  `PASSWORD_RESET_EXPOSE_TOKEN_IN_RESPONSE=false`, `OLLAMA_BASE_URL=http://ollama-mock:11434`,
  `SECURITY_RATE_LIMIT_ENABLED=true` and the capacities SIGNUP_IP 2000, SIGNIN_IP 4000,
  SIGNIN_USERNAME 2000, SIGNIN_IP_USERNAME 1000, MFA_IP 600, MFA_CHALLENGE 80, MFA_USER 20,
  PASSWORD_FORGOT_IP 2000, PASSWORD_FORGOT_IDENTIFIER 20, PASSWORD_RESET_IP 2000, REFRESH_IP
  12000, EMAIL_USER 6000, QR_USER 12000, OLLAMA_USER 4000, OLLAMA_IP 4000;
  `WAREHOUSE_URL=http://(admin-)warehouse-service:4003`,
  `WAREHOUSE_SERVICE_TOKEN=compat-warehouse-service-token`,
  `BACKEND_SERVICE_TOKEN=compat-backend-service-token`. No JWT_SIGNING_KEY (ephemeral key),
  no payment/notification tokens, no broker (`EVENTS_TRANSPORT` default feed).
- **Container contract** the Rust image must satisfy unchanged:
  `command: ["-Xmx512m"]` (args passed to the entrypoint: ignore `-X*`/`-D*` like
  warehouse-rs), `mem_limit: 768m`, healthcheck
  `CMD bash -ec 'exec 3<>/dev/tcp/127.0.0.1/4001; printf "GET /actuator/health HTTP/1.0…"; read …; test "$status" = 200'`
  → the image needs **`bash`** (warehouse-rs copied `/bin/bash` + `libtinfo.so.6` into
  distroless) or every compose file's healthcheck must change. `GET /actuator/health` must
  return 200 over HTTP/1.0 without keep-alive. warehouse-service waits for backend
  `service_healthy` and fetches the backend JWKS (`/internal/v1/jwks.json`) at start.
- Seeding (`wait_and_seed`, per backend): poll `GET /actuator/health` ≤180 s; `POST
  /api/v1/users/signup` `{username:"slaweczek", password:"slaweczek",
  email:"slaweczek@gmail.com", firstName:"Slawek", lastName:"Slaweczek",
  roles:["ROLE_CLIENT"]}` must be **201** (extra `roles` field accepted/ignored); signin as
  `admin` / `LocalDemoAdmin123!` (seeded by the `local` profile) → `token`; `GET
  /api/v1/products` with admin token; `PUT /api/v1/products/{id}` `{"price":10}` for every
  product (must be 2xx: `urllib` raises otherwise). Then waits ≤240 s for both warehouses
  `healthy` (`docker compose ps --format json`). Then `npm ci --ignore-scripts`.
- Run: writes `compatibility.config.ts` that imports the lesson config, **fails unless every
  project baseURL ∈ {http://127.0.0.1:14001, http://127.0.0.1:14002}**, sets `retries:0,
  workers:1, trace:'off'`, JSON reporter to `$COMPAT_REPORT`. Env passed: `API_BASE_URL=…14001`,
  `API_ADMIN_BASE_URL=…14002`, `API_LOGIN_USERNAME/PASSWORD=slaweczek`,
  `API_USER_EMAIL=slaweczek@gmail.com`, `API_ADMIN_USERNAME=admin`,
  `API_ADMIN_PASSWORD=LocalDemoAdmin123!`, `CI=1`; strips caller `API_*`, `PLAYWRIGHT_*`,
  `PW_*`, `NODE_OPTIONS`, `DOTENV_*`; deletes `.env*` from the archive snapshot.
- Pass rule: exit 0, `stats.expected > 0`, and zero `unexpected`, `flaky`, **`skipped`**, runner
  errors. Source digest of lesson `.ts` checked before/after. Saves `/v3/api-docs` of both.
  `summary.json` + per-lesson `setup.log`, `run.log`, `playwright.json` under `--output`
  (must not exist). Lock `outputs/course-compatibility.lock`; refuses if the stack is already up;
  always `down --remove-orphans` at the end.

### 2.2 Env vars of the runner

| Var | Effect |
| --- | --- |
| `COMPAT_BACKEND_IMAGE` | replaces **both** `backend` and `admin-backend` images (default pinned 3.25.1 locally / 3.25.2 on origin/main) |
| `COMPAT_WAREHOUSE_IMAGE` | replaces both warehouse-services |
| `GRPC_BACKEND_IMAGE`, `GRPC_HOST_PORT` | set internally by `--grpc-preview` (requires `COMPAT_BACKEND_IMAGE`) |

### 2.3 How to run l20 only (the gate) with a Rust candidate

```bash
cd /Users/slawek/IdeaProjects/awesome-localstack
COMPAT_BACKEND_IMAGE=test-secure-backend-rs:local \
  python3 scripts/verify-course-compatibility.py \
  --course-repo ../ai-testers-api --ref HEAD --lessons l20 \
  --output outputs/course-candidate-rs-l20
# optional: --graphql-preview (needs 14081), --grpc-preview (needs 14991)
```

Expected: **190 passed, 0 failed/flaky/skipped** (129 `api` + 61 `admin-api`) at course
`641551c`. Ports: 14001, 14002 (+14081, 14991). Memory rule: run l20 only, not `--lessons all`
(warehouse-rs ran all: 19 lessons, 1320 tests). Baseline to compare: the same command with no
`COMPAT_BACKEND_IMAGE`. Make sure `awesome-localstack` is on `origin/main` (3.25.2 pins)
before the baseline run, otherwise the baseline is 3.25.1.

Gate-specific behaviours the port must reproduce: the two profile sets (`local,server` vs
`local`) and their visible differences — UUID vs 43-char refresh tokens, public vs protected
traffic routes, traffic sanitization flags, seeded admin `admin`/`LocalDemoAdmin123!` and
seeded catalog (incl. beauty products "Hydrating Face Serum", "Velvet Matte Lipstick" with
stock, and enough products with stock ≥5) in `local`; Flyway migrations on an empty tmpfs DB;
warehouse integration over `WAREHOUSE_URL` with the service tokens.

---

## 3. e2e reference suite: `awesome-localstack-e2e-tests`

### 3.1 Structure and targeting

- `api/` typed clients (no assertions), `models/`, `fixtures/` (`api`, `shopper`,
  `otherShopper`, `admin`, `warehouse`, `parcels`, `locations`…), `pages/`, `support/`
  (`expect.toHaveStatus`, `step`, polling helpers), `tests/setup/stack-health.setup.ts`,
  `tests/api/<feature>/`, `tests/ui/<feature>/`, `tests/journeys/`.
- `playwright.config.ts`: projects `stack-health` (dependency of all), `api`, `ui` (Desktop
  Chrome), `journeys` (180 s). `timeout 60 s`, `retries CI?1:0`, `workers CI?4`, optional
  `TEST_USER_AGENT`.
- `test-config.ts` env: `APP_BASE_URL` (default `http://localhost:8081`, trailing `/`
  stripped), `ADMIN_USERNAME=admin`, `ADMIN_PASSWORD=LocalDemoAdmin123!`,
  `WAREHOUSE_USERNAME/PASSWORD=warehouse`, `ASYNC_TIMEOUT_MS` (45 s), polls
  `[250,500,1000,2000]`. Loads `.env` if present.
- Everything goes **through the gateway** (one base URL). stack-health requires 200 on
  `/login` (frontend), `/v3/api-docs` (backend), `/payment/v3/api-docs`,
  `/warehouse/v3/api-docs`, `/notification/v3/api-docs`.
- Size: 827 tests (597 API, 219 UI, 6 journeys, 5 stack-health per warehouse-rs PORTING).
  CI (`.github/workflows/commerce-e2e.yml`, origin/main): lightweight profile of
  awesome-localstack `main`, four jobs `--project=api --shard=1/2|2/2`,
  `--project=ui --project=journeys --shard=1/2|2/2`, `APP_BASE_URL=http://127.0.0.1:8081`.

### 3.2 Bugs folder and fixme policy

- Policy (AGENTS.md): a product defect gets `bugs/<id>.md` and the test stays with
  `test.fixme(true, 'bugs/<file>.md')` as its first line; never weaken the assertion; remove
  the fixme when fixed.
- Current state: 13 reports, **all fixed** (backend 3.17.1 / 3.22.0, frontend 3.12.x,
  payment 1.2.1, warehouse 1.4.1); `grep fixme tests` → none. So every e2e test is expected
  to pass against the current images; any Rust failure is a regression (or a new bug report).
- Backend-relevant reports: BACKEND-01 event retention job, BACKEND-02 user delete during
  email event, GIFTCARDS-01 unknown status error body, GIFTCARDS-03 disable response
  updatedAt, GIFTCARDS-04 blank code message, INVENTORY-01 checkout right after product
  create (initial stock sent to warehouse).

### 3.3 Backend surfaces exercised

REST through `/api/v1/` (backend-owned paths only; warehouse/payment/notification paths are
routed elsewhere by nginx, §4): users (signup, signin, refresh, logout, me, users, users/{u},
right-to-be-forgotten, password forgot/reset, chat/tool system prompts), admin users
identity-issues, products (+ `/products/search` with facets/filters/sort/paging/diacritics,
`/products/{id}/reviews`, admin reviews moderation), cart (+ `/cart/items`, `/cart/coupon`,
`/cart/gift-card`, `/cart/loyalty-points`, `/cart/tax-preview`), orders (+ `/{id}/status`,
admin `/admin/orders/{id}/expire-reservation`), admin coupons, gift cards (`/gift-cards/{code}`,
admin CRUD + disable), loyalty (+ transactions), VAT rates and currencies (+ convert, admin
upserts), admin inventory movements, email, `/local/email/outbox` (backend's own outbox),
qr, ollama chat/chat-tools/definitions (SSE), traffic logs with session header, `/v3/api-docs`.
GraphQL: `tests/api/graphql/commerce-regressions.api.spec.ts` only (2 tests). Not exercised:
WebSocket, gRPC, `/internal/**` directly (but warehouse/payment/notification call the
backend's internal API and event feed during journeys, so the internal contract is
exercised end-to-end), actuator beyond gateway health.

### 3.4 Notable exact assertions on backend responses

- Unknown `/api/v1/exploration-unknown-path` → 404 `{"message":"Resource not found"}`.
- `PATCH /api/v1/orders` → 405, `Allow` header contains `GET`, body `{"message":"Method PATCH
  is not supported for this endpoint"}`.
- Other framework errors asserted: `Malformed JSON request` / `{error:"Malformed JSON request
  body"}`, `Content type text/plain is not supported`, `The requested response media type is
  not available`, `Invalid value for id`, `Invalid value for status`, `Unknown status '…'`,
  `Invalid id '…'`.
- Traffic (`accounts/security-exploration.api.spec.ts`): session `pw<uuid-hex>`; signin with
  `X-Client-Session-Id` is recorded; `GET /traffic/logs?pathContains=/users/signin&size=5`
  with Bearer + session returns it with password masked (`***`); another user with the same
  session id cannot see the owner's username.
- Users directory (X-12): client sees its own email in full (**lowercased**), others masked
  `x***@domain` (lowercase); admin sees full emails; `/users/{u}` masks for non-owner.
- Logout revokes access tokens of **all** the user's sessions; password reset revokes earlier
  access tokens (lightweight `local` profile exposes the reset token in the forgot response).
- Product created without `imageUrl` → stored and returned as `""` (or absent).
- `/v3/api-docs`: `components.schemas.AddressDto.properties.zipCode.pattern` must accept
  `00-001`, `12345`, `12345-6789` and reject `12abc`, `x12345`, `12-34` (anchored pattern).
- GraphQL (e2e): `createProduct` price `'12.5'` → `'12.50'` and read back `'12.50'`; empty cart
  `{data:{cart:{totalPrice:"0"}}}` exact; `updateOrderStatus` CANCELLED→PAID → 200,
  `data:{updateOrderStatus:null}`, error message `Cannot change order status from CANCELLED
  to PAID`, `extensions.code BAD_REQUEST`.
- ~30 more exact messages across gift cards, loyalty, VAT/currencies, coupons, reservations
  (e.g. `Gift card code must look like GC-XXXX-XXXX-XXXX`, `Only PENDING orders hold a
  reservation; order is PAID`, `USD is the base currency; its rate to USD must be 1`,
  `Points must be a whole multiple of 100`, `Country code must be an ISO 3166-1 alpha-2
  code`): obtain them with `grep -rhoE "(message|error)['\"]?: ['\"][^'\"]+" tests support`.
- Eventual consistency: stock/movements after cancel/expiry/returns arrive via
  warehouse-service in 5–15 s (`admin.waitForStock`, `waitForRestoredMovements`).

### 3.5 OpenAPI use in e2e

Only: stack-health 200 on `/v3/api-docs`, and the `AddressDto.zipCode.pattern` check above.
No schema validation.

### 3.6 Recipe used by the sibling ports (reuse for the backend)

Sources: `notification-service-rs/PORTING.md` §Verification, `warehouse-service-rs/PORTING.md`
§10/§12 and `parity/e2e-ports.override.yml`, side-session notes
(`notification-service-rs-done.md`, `warehouse-rs-handover.md`, `payment-rs-broker-finding.md`).

1. Take a **clean copy** of awesome-localstack (`git archive` of HEAD/origin/main into a temp
   dir), so uncommitted work and the user's `.env*` do not leak in. notification-rs used
   `2d8774d`; for the backend use `origin/main` (3.25.2 pins).
2. Run under **its own Compose project name** and loopback ports that do not clash with the
   user's stacks (`awesome-light`, 8081, 19001 are off limits): warehouse-rs
   `-p warehouse-rs-e2e`, gateway `127.0.0.1:15281`; notification-rs `-p notification-rs-e2e`,
   gateway 16081. Pick e.g. `-p backend-rs-e2e`, gateway `127.0.0.1:17081`.
3. Override file (shape of `warehouse-service-rs/parity/e2e-ports.override.yml`):
   ```yaml
   services:
     gateway:
       ports: !override ["127.0.0.1:17081:80"]
     ollama-mock:
       ports: !reset []            # frees host 11434
     docs:
       profiles: ["e2e-skip"]      # docs image is built locally; skip it
     backend:
       image: ${RUST_IMAGE:-test-secure-backend-rs:local}
       environment:
         PASSWORD_RESET_FRONTEND_BASE_URL: http://localhost:17081/reset
         SWAGGER_UI_OAUTH2_REDIRECT_URL: http://localhost:17081/swagger-ui/oauth2-redirect.html
         APP_CORS_ALLOWED_ORIGIN_PATTERNS: http://localhost:17081,http://127.0.0.1:17081
   ```
   (Siblings kept the image swap in a separate `rust-*.override.yml`.) If the Rust image has
   no bash, also override the backend healthcheck (siblings without bash used
   `["CMD", "/<binary>", "healthcheck"]`); note every dependent service waits on
   `backend: service_healthy`.
4. `docker compose -p backend-rs-e2e -f <copy>/lightweight-docker-compose.yml -f override.yml up -d --wait --wait-timeout 300`
   (CI also curls `/payment/v3/api-docs` and `/warehouse/v3/api-docs` through the gateway).
5. In the e2e repo: `APP_BASE_URL=http://127.0.0.1:17081 npx playwright test --workers=4`
   (≈2–3 min for 827 on the siblings). Expected **827/827**. Optional broker run: add
   `docker-compose.broker.yml` (notification-rs ran `@webhooks|@notifications|@reservations`
   154/154).
6. `docker compose -p backend-rs-e2e … down -v --remove-orphans`.
   Course gate is separate (§2.3) and uses its own fixed ports 14001/14002.
   warehouse-rs also reused awesome-localstack's own scripts with an extra file
   (`BROKER_VERIFY_EXTRA_FILES=parity/rust-warehouse.override.yml scripts/verify-event-broker.sh`).

Lightweight-profile backend specifics (what the e2e stack runs): `SPRING_PROFILES_ACTIVE=local`,
`SERVER_FORWARD_HEADERS_STRATEGY=framework`, `NOTIFICATIONS_DELIVERY=feed`,
`WEBHOOKS_ENABLED=false`, ephemeral `JWT_SIGNING_KEY`, all four service tokens and
`PAYMENT_WEBHOOK_SECRET`, `WAREHOUSE_URL`, no rate-limit env (defaults), no broker unless the
overlay is added. Stock commands before warehouse is up → 503 `Inventory service unavailable`.

---

## 4. awesome-localstack: where the backend runs and how it is routed

### 4.1 Compose files with the backend

| File / project | Service(s) | Profiles (`SPRING_PROFILES_ACTIVE` / INCLUDE) | Host exposure |
| --- | --- | --- | --- |
| `lightweight-docker-compose.yml` / `awesome-light` | `backend` | `local` | `expose 4001` only; gateway `8081:80`; ollama-mock `11434` |
| `docker-compose.yml` / full (`awesome-full-native`) | `backend` | `docker,demo`; Artemis `tcp://activemq:61616`; `OLLAMA_BASE_URL=http://ollama-dmr-adapter:11434`, `OLLAMA_MAX_TOOL_CALL_ITERATIONS` | expose 4001; gateway 8081 |
| `docker-compose.server.yml` / `awesome-server` | `backend` (awesome.byst.re) | `docker,server` + INCLUDE `graphql,grpc`, broker transport `awesome.commerce.events`, ECS logs, secure-key flags, `MANAGEMENT_ENDPOINTS_WEB_EXPOSURE_INCLUDE=health,info,prometheus`, `command ["-Xmx384m"]`, `mem_limit 640m`, healthcheck start_interval 2s | gRPC `127.0.0.1:9091:9091` |
| same | `aitesters-backend` (aitesters.byst.re) | `aitesters` + INCLUDE `graphql,grpc`, `APP_BOOTSTRAP_ADMIN_ENABLED=false`, lower rate limits, broker address `aitesters.commerce.events`, DB `aitesters` | gRPC `127.0.0.1:9092:9091` |
| `docker-compose.compatibility.yml` | `backend`, `admin-backend` | `local,server` / `local` | 14001, 14002 |
| `docker-compose.grpc.yml` (overlay) | `backend` | INCLUDE `graphql,grpc`, `GRPC_HOST/PORT/REFLECTION_ENABLED` | `127.0.0.1:${GRPC_HOST_PORT:-9091}:9091` |
| also `docker-compose.broker.yml`, `.chaos.yml`, `.tracing.yml`, `.monitoring.yml`, `.security.yml` (uncommitted), `.model-mock.yml` overlays; ansible templates for prod | — | — | — |

Env names the Rust binary must honour are the Spring ones (`SPRING_DATASOURCE_*` with JDBC
URLs incl. `?currentSchema=`, `SPRING_PROFILES_ACTIVE/INCLUDE`, `SPRING_ARTEMIS_*`,
`SERVER_FORWARD_HEADERS_STRATEGY`, `MANAGEMENT_ENDPOINTS_WEB_EXPOSURE_INCLUDE`,
`LOGGING_STRUCTURED_FORMAT_CONSOLE=ecs`) plus the app ones listed above. Every file uses the
same bash `/dev/tcp` healthcheck on `/actuator/health` and passes `-Xmx…` as `command`.
The watchdog/monitoring scripts (`scripts/verify-watchdog.py`, Prometheus) scrape
`/actuator/prometheus` (separate concern; check `prometheus/` before dropping metrics).

### 4.2 Gateway (nginx) routes to the backend

`nginx/conf.d/lightweight-app-gateway.conf` (lightweight, compat preview),
`nginx/conf.d/app-gateway.conf` (server: `server_name awesome.byst.re` → `backend:4001`,
second server `aitesters.byst.re aitesters.awesome.byst.re` → `aitesters-backend:4001`),
`edge-gateway.conf` (host nginx in front, TLS terminated, `X-Forwarded-Proto https`,
`X-Forwarded-Port 443`, WebSocket upgrade, real IP from `X-Forwarded-For`).

Backend-bound locations (both app gateways):
- `location /api/v1/ws-traffic` → backend, HTTP/1.1 with `Upgrade`/`Connection: upgrade`
  (STOMP over WebSocket/SockJS; topic `/topic/traffic`).
- `location /api/v1/` → backend (catch-all: all REST, `/api/v1/graphql`, SSE ollama,
  traffic, `/api/v1/local/email/outbox`, …). No `proxy_buffering off` is set, so SSE goes
  through nginx buffering (current behaviour the tests already pass with).
- `location /swagger-ui/` → backend; `location /v3/api-docs` (prefix: also
  `/v3/api-docs.yaml`, `/v3/api-docs/swagger-config`) → backend.
- Actuator: lightweight `location /actuator/` → backend (all of it); server gateways only
  `location = /actuator/health` → backend and `location /actuator/` → 404.
- Headers sent upstream: `Host $http_host`, `X-Real-IP`, `X-Forwarded-For`,
  `X-Forwarded-Host`, `X-Forwarded-Port`, `X-Forwarded-Proto http`, `X-Request-Id
  $corr_request_id`, `traceparent $corr_traceparent`. Gateway hides upstream `X-Request-Id`
  and adds its own (`proxy_hide_header X-Request-Id`). Backend must use forwarded headers
  (`SERVER_FORWARD_HEADERS_STRATEGY=framework`) for absolute URLs (OpenAPI `servers`,
  password-reset links, rate-limit client IP when `SECURITY_RATE_LIMIT_TRUST_FORWARDED_HEADERS`).
- Not the backend (longer prefix or regex wins over `/api/v1/`): warehouse
  `/api/v1/warehouse/`, `/api/v1/returns[/]`, `/api/v1/admin/returns[/]`,
  `/api/v1/admin/suppliers[/]`, `/api/v1/admin/purchase-orders[/]`,
  `= /api/v1/admin/inventory/reorder-suggestions`,
  `~ ^/api/v1/orders/\d+/(shipment|shipments|shipment/tracking|returns)$`, `/api/v1/tracking/`,
  `/warehouse/v3/api-docs`; payment `= /api/v1/payments`, `/api/v1/payments/`,
  `= /api/v1/admin/payments`, `~ ^/api/v1/orders/\d+/payments$`, `/payment/v3/api-docs`;
  notification `/api/v1/webhooks[/]`, `/api/v1/webhook-inboxes[/]`, `= /api/v1/admin/webhooks`,
  `/api/v1/notifications/`, `/api/v1/local/notifications/`, `/notification/v3/api-docs`.
  `/internal/` → 404 at the gateway (backend still serves it on 4001 for services).
  `= /api` and `/api/` (non-v1) → 404 `{"message":"Not found"}` from nginx.
- Swagger UI config (`swagger-config`): `urls` = "Backend" `/v3/api-docs` (primary), "Payment
  service" `/payment/v3/api-docs`, "Warehouse service" `/warehouse/v3/api-docs`, "Notification
  service" `/notification/v3/api-docs`; `oauth2-redirect-url` from
  `SWAGGER_UI_OAUTH2_REDIRECT_URL`. Since 1.0.2 the YAML document (`/v3/api-docs.yaml`, still
  served) is not listed and the backend's entry is named "Backend", like the services.
- gRPC is **not** behind nginx: native listener `9091` published on loopback only
  (`127.0.0.1:9091` awesome, `9092` aitesters, `14991` gate preview), reflection off in prod.

So the Rust backend must serve on port 4001: `/api/v1/**` (incl. `/api/v1/graphql`,
`/api/v1/ws-traffic` WebSocket, SSE), `/swagger-ui/**` (`/swagger-ui/index.html`),
`/v3/api-docs`, `/v3/api-docs.yaml`, `/v3/api-docs/swagger-config`, `/actuator/health`
(+ `/actuator/info`, `/actuator/prometheus` where exposed), `/internal/v1/**` (JWKS,
service APIs, event feed), and gRPC on `GRPC_PORT` (9091) when the `grpc` profile is included.

---

## 5. Short checklist for the port derived from consumers

- [ ] Byte-level error envelopes and messages of §1.5/§3.4; `no-store` on every response;
      `application/json` content type on JSON errors from filters.
- [ ] 401 `Unauthorized` vs `Invalid or expired token` split; stale-JWT → 500 (bug #2) kept.
- [ ] Bug fixes already in Java kept fixed (#1, #3–#6, #8).
- [ ] Profile switches: `server` (UUID refresh tokens, public traffic), `local` (seeds admin
      + catalog, 43-char refresh tokens, protected traffic, reset token exposure default).
- [ ] TOTP ±1 step with replay rejection; recovery-code alphabet/format; base32 32-char secret.
- [ ] Partial `PUT /products/{id}`; delete-missing 404 with no Content-Type.
- [ ] Same timestamp string in create/get/list; numeric money in REST, string money in GraphQL.
- [ ] SSE framing compatible with the l20 parser and ollama-mock passthrough.
- [ ] `/v3/api-docs`: `bearerAuth` on protected ops, none on signin/forgot, no global
      bearer requirement that would leak onto public ops; `AddressDto.zipCode.pattern`.
- [ ] Container: bash present (or all healthchecks changed), ignore `-Xmx…` args, honour
      Spring env names and JDBC URLs, `/actuator/health` 200 quickly.
- [ ] Gate l20: 190/190; e2e: 827/827 on an isolated project/port; optional
      `--graphql-preview` direct == proxied.
