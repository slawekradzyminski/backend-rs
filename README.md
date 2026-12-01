# backend-rs

The Awesome Testing backend: the REST API, GraphQL, gRPC inventory service, live traffic feed and
Ollama proxy behind the awesome-localstack stack, over one PostgreSQL schema. It is published as
the `slawekradzyminski/backend-rs` image.

- `docs/behaviour.md`: the behaviour clients rely on, the compatibility names that stay, and
  the intentional course behaviour.
- `AGENTS.md`: conventions and the checks to run.

## Run

```bash
# A PostgreSQL 16 database; profiles and env vars as in docs/behaviour.md.
SPRING_PROFILES_ACTIVE=local \
SPRING_DATASOURCE_URL=jdbc:postgresql://localhost:20432/testdb \
cargo run --release
```

The binary listens on `server.port` (4001 with every profile) and ignores command arguments
(older Compose files pass `-Xmx384m`). The image (`docker build -t backend-rs:local .`) runs as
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
