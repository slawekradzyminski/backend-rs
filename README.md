# backend-rs

A Rust port of the Awesome Testing backend (`test-secure-backend`, Java 25 / Spring Boot 4.1,
tag `v3.25.2`). It aims to be a drop-in replacement for the `slawekradzyminski/backend` image:
same paths, status codes, headers, JSON values, database schema and Flyway history
(deliberate differences, such as compact JSON in every profile, are listed in `PORTING.md` §9).

- `PORTING.md`: index, slice plan and verification results.
- `docs/contract/`: the observable contract of the Java backend.
- `docs/java-vs-rust.md`: size, image, memory, CPU and latency against the Java services.
- `AGENTS.md`: conventions and the checks to run.

## Run

```bash
# A PostgreSQL 16 database; configuration uses the Java backend's env vars and profiles.
SPRING_PROFILES_ACTIVE=local \
SPRING_DATASOURCE_URL=jdbc:postgresql://localhost:20432/testdb \
cargo run --release
```

The binary listens on `server.port` (4001 with every profile) and ignores JVM arguments such
as `-Xmx384m`. The image (`docker build -t backend-rs:local .`) runs as uid 10001 in `/app`,
writes `logs/application.log` and carries bash for the Compose `/dev/tcp` healthcheck.

## Check

```bash
cargo fmt --all
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked                          # starts a disposable postgres:16 in Docker
python3 scripts/parity/run.py --golden --seed  # every parity case against tests/golden (no Java)
python3 scripts/parity/run.py                # side by side with the Java 3.25.2 image
```

## CI and releases

- `.github/workflows/ci.yml` (pull requests and `master`), three parallel jobs: fmt, clippy with
  `-D warnings` and tests against a disposable Postgres; the golden replay of every parity case;
  the runtime image build with `scripts/smoke/native-smoke.sh`, the Java image's smoke test.
- `.github/workflows/publish-image.yml` (a `vX.Y.Z` tag that matches `Cargo.toml` on
  `master`): the same checks, then a multi-arch (amd64, arm64) image pushed to Docker Hub as
  `slawekradzyminski/backend-rs:<version>` and `latest`. It needs the `DOCKERHUB_USERNAME`
  and `DOCKERHUB_TOKEN` repository secrets.
