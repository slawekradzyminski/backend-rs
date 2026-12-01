# backend-rs

The Awesome Testing backend: the REST API, GraphQL, gRPC inventory service and live traffic feed
behind the awesome-localstack stack, over one PostgreSQL schema, plus the internal API the other
services call. It is published as the `slawekradzyminski/backend-rs` image.

## Who serves what

The gateway routes most of `/api/v1/` here. The services split out of it own their paths:

| Paths | Served by | What it reads from this backend |
| --- | --- | --- |
| `/api/v1/ollama/generate`, `/chat`, `/chat/tools`, `/chat/tools/definitions` | llm-service (port 4007) | `/internal/v1/llm/*` (token introspection, system prompts, products) and `POST /internal/v1/traffic/records` |
| `/api/v1/deliveries*`, `/api/v1/orders/{id}/delivery`, `/mfe/delivery/` | delivery-service (4006) | the JWK set, the event feed, `GET /internal/v1/orders/{id}` |
| payments | payment-service (4004) | order data, payment results, the event feed |
| shipments, tracking, returns, purchasing, stock ledger | warehouse-service (4003) | the JWK set, orders, the event feed; this backend calls it for every stock command |
| webhooks, webhook inboxes, My notifications | notification-service (4005) | the JWK set, the event feed, the one-time webhook export |

This backend still maps its own Ollama endpoints, so a stack without llm-service (or a client
that calls port 4001 directly) keeps working; in production and in the awesome-localstack
Compose profiles the gateway sends those four paths to llm-service, and the course stack's
router on 14001/14002 does the same. `docs/behaviour.md` describes the internal API.

- `docs/behaviour.md`: the behaviour clients rely on, the compatibility names that stay, and
  the intentional course behaviour.
- `AGENTS.md`: conventions and the checks to run.

## Run

```bash
# A PostgreSQL database (production runs 19; the tests use 16); profiles and env vars as in docs/behaviour.md.
SPRING_PROFILES_ACTIVE=local \
SPRING_DATASOURCE_URL=jdbc:postgresql://localhost:20432/testdb \
cargo run --release
```

The binary listens on `server.port` (4001 with every profile) and ignores command arguments
(the image sets no CMD; older Compose files may still pass JVM options such as `-Xmx512m`). The image (`docker build -t backend-rs:local .`) runs as
uid 10001 in `/app`, writes `logs/application.log` and carries bash for the Compose `/dev/tcp`
healthcheck.

## Check

```bash
cargo fmt --all
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked     # starts a disposable Postgres in Docker
```

## CI and releases

- `.github/workflows/ci.yml` (pull requests and `master`), two parallel jobs: fmt, clippy with
  `-D warnings` and tests against a disposable Postgres; the runtime image build with
  `scripts/smoke/native-smoke.sh`.
- Behaviour that other components observe is also checked outside this repository: the
  awesome-localstack e2e suite and the course gate run against every release.
- `.github/workflows/publish-image.yml` (a `vX.Y.Z` tag that matches `Cargo.toml` on
  `master`): the same checks, then a multi-arch (amd64, arm64) image pushed to Docker Hub as
  `slawekradzyminski/backend-rs:<version>` and `latest`. It needs the `DOCKERHUB_USERNAME`
  and `DOCKERHUB_TOKEN` repository secrets.
