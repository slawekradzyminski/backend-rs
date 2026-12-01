# Plan: awesome-localstack on Rust, Java retired, Rust as the test baseline

Status 2026-12-01: the four sidecars run on Rust in production since 2026-11-30. backend-rs
passes the parity harness against Java 3.25.2, the e2e suite (827/827), the course gate
(l20 190/190), the Java smoke script and the broker check (`PORTING.md` §10).

Two tracks:
- **A, migration:** awesome-localstack moves to the Rust backend, then the Java repos retire.
- **B, test parity:** the Rust repos get test suites of their own, so Rust becomes the baseline
  and Java stops being the reference.

Track B's first step must land before track A archives anything. It freezes Java's answers
while the Java image is still in use.

## Track A: migration

| Step | What | Done when |
| --- | --- | --- |
| A1 | **Release backend-rs 1.0.0** (Docker Hub, multi-arch) | The image is pullable by digest |
| A2 | **Local trial:** the lightweight stack with `deploy/awesome-localstack.override.yml`; then the full stack (`docker-compose.yml`: broker, monitoring, tracing), the compatibility compose (course gate) and the gRPC and chaos overlays | Every profile comes up healthy; e2e, the course gate and `verify-event-broker.sh` pass on each; dashboards checked |
| A3 | **Dashboards and alerts:** Grafana panels built on JVM meters (heap, GC, threads) go empty on Rust; replace them with `process_*` meters and the HTTP, Hikari-equivalent and outbox meters backend-rs publishes; review Prometheus alert rules that use JVM metrics | No empty panel and no dead alert rule |
| A4 | **awesome-localstack PR:** pin `slawekradzyminski/backend-rs:1.0.0@sha256:…` in every compose file; adapt the contract scripts that assume Java (the Java security check, the backend upgrade script, release-image checks); docs-site pages that describe the backend's runtime | The repo's CI (compose profile runs and contract scripts) passes; keep a one-line override back to the Java image for rollback |
| A5 | **Production, aitesters first** (`aitesters` profile, lower traffic), then awesome (`docker,server`) through the Ansible backend-upgrade playbook | Schema and Flyway history are shared, hand-over is tested both ways (slice 1), and JWT, refresh-token and MFA secrets are compatible, so rollback is an image swap; watch errors, latency and memory for a few days per site |
| A6 | **Retire Java:** archive `test-secure-backend`, `warehouse-service`, `payment-service`, `notification-service` and `ollama-mock` on GitHub (read-only, reversible); keep their Docker Hub images (old releases pin them by digest); update the README, docs-site and course references (`COMPAT_BACKEND_IMAGE`, the e2e suite's README) | No live compose file or doc points at a Java image |

Open decisions for A4 and A6:
- **Image names:** keep the `-rs` image names, or publish the Rust images under the old names
  (`slawekradzyminski/backend`, …) after A6?
- **Course behaviour:** the Java repos documented the course's intentional bugs. Their
  description moves to the Rust repos (backend-rs already keeps the stale-JWT 500).

## Track B: test parity (Rust becomes the baseline)

Today the Rust repos lean on Java as the oracle:

| Repo | Java tests | Rust tests | Main safety net today |
| --- | --- | --- | --- |
| backend | 1,719 (service 609, endpoints 526, traffic 106, config 72, security 68, internal 65, …) | 161 | parity harness: 1,825 cases, about 5,070 checks over seven profiles, against the Java image |
| warehouse | 459 (endpoints 125, fulfilment 73, stock 61, tracking 30, …) | 99 | parity tooling against the Java image |
| payment | 295 (endpoints 103, events 41, notification 32, …) | 181 | parity tooling against the Java image |
| notification | 260 (webhook 109, email 41, events 31, …) | 128 | parity tooling against the Java image |
| ollama-mock | 73 | 121 | its own tests |

No Rust repo measures coverage yet.

| Step | What | Done when |
| --- | --- | --- |
| B1 | **Freeze the oracle into golden tests** (before A6). Record each parity case's normalised Java answer (status, headers that matter, body by value, db rows) as fixtures under `tests/golden/`. A Rust integration test replays the cases against the Rust router on a disposable Postgres and compares, with no Java image. Fixtures change only through `UPDATE_GOLDEN=1` and a reviewed diff. Same for each sidecar's parity tooling | `cargo test` covers every parity case with no Java image; backend first (largest), then warehouse, notification, payment |
| B2 | **Behaviour unit tests where the logic lives**, ported from the Java test classes by behaviour, not by structure. Pure logic first: money, tax, coupons, loyalty and gift-card arithmetic; validation and Jackson-compatible errors; JWT, refresh families, TOTP and secret encryption; the traffic sanitizer; rate limiting; outbox and relay retries; webhook signing and retries; the stock dispatcher; GraphQL limits; the firewall | A generated matrix maps each Java test class to a Rust test, a golden case, or "not applicable" (Spring plumbing), with no unmapped rows |
| B3 | **Coverage** with `cargo-llvm-cov` in CI, reported per module | A floor per repo, raised as B2 lands |
| B4 | **Switch the reference:** the parity harness becomes an optional tool; CI gates on golden tests, unit tests and coverage; a behaviour change is a reviewed golden diff, not a diff against Java | `PORTING.md` and each AGENTS.md describe Rust as the baseline |

Order and rough size:
- **B1 for backend-rs:** about a day; the harness already normalises and compares.
- **B1 for the sidecars:** half a day each.
- **B2 per repo:** warehouse (largest gap) first, then backend, notification and payment.
