# backend-rs

A Rust port of the Awesome Testing backend (`test-secure-backend`, Java 25 / Spring Boot 4.1,
tag `v3.25.2`). It aims to be a drop-in replacement for the `slawekradzyminski/backend` image:
same paths, status codes, headers, JSON bytes, database schema and Flyway history.

- `PORTING.md`: index, slice plan and verification results.
- `docs/contract/`: the observable contract of the Java backend.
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
python3 scripts/parity/run.py                # side by side with the Java 3.25.2 image
```
