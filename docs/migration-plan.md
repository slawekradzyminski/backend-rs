# Plan: awesome-localstack on Rust, Java retired

Status 2026-12-01: the four sidecars have run on Rust in production since 2026-11-30.
backend-rs 1.0.0 is published, and it passes:
- the e2e suite (827/827);
- the course gate (l20 190/190);
- the Java smoke script;
- the broker check (`PORTING.md` §10).

Direction (decided 2026-12-01): ship first, then clean up. The Rust repos are the products
now. They grow their own tests as they change, not by mapping Java's test classes.

## 1. Deploy backend-rs

| Step | What | Done when |
| --- | --- | --- |
| 1.1 | **awesome-localstack PR:** pin `slawekradzyminski/backend-rs:1.0.0@sha256:…` in every compose file, the same way #123 swapped the sidecars. Scope: <ul><li>no `-Xmx` or `JAVA_TOOL_OPTIONS` and no JVM blocklist mounts;</li><li>release-train reads `Cargo.toml` from backend-rs;</li><li>verify-release-images, verify-java-security and the verify role know the Rust backend;</li><li>docs pages that describe the backend's runtime</li></ul> | The repo's CI passes; e2e and l20 pass on the PR's stack |
| 1.2 | **Production, both sites**, through the backend-upgrade playbook | Smoke on both hosts, verify playbook green, no alerts for a day |

Rollback is an image swap. The schema and Flyway history are shared, and the hand-over is tested
both ways. JWT, refresh-token and MFA secrets are compatible.

## 2. Clean up

- **Retire Java:** archive these repos on GitHub (read-only, reversible):
  - `test-secure-backend`
  - `warehouse-service`
  - `payment-service`
  - `notification-service`
  - `ollama-mock`

  Keep their Docker Hub images, because old releases pin them by digest.
- **awesome-localstack:** remove what only existed for Java:
  - JVM checks in the contract scripts and the verify role;
  - JVM Grafana panels and alert rules;
  - the `consumer` leftovers.

  Update the README, docs-site, the course compatibility notes (`COMPAT_BACKEND_IMAGE`) and
  the e2e suite's README.
- **Rust repos:** docs describe each repo as a product of its own. The Java history goes to one
  "Origin" paragraph and `PORTING.md`. The parity harness is removed (1 December 2026).
- **Course behaviour:** the intentional course bugs were documented in the Java repos. That
  description moves to the Rust repos.

## 3. Tests: Rust as the baseline

- **What gates each repo:**
  - its own unit and integration tests;
  - the e2e suite (awesome-localstack-e2e-tests);
  - the course gate.
- **Unit tests:** add them where the code changes, focused on the logic, not on Spring plumbing.
  There is no mapping from Java test classes and no coverage target.
- **No mutation testing.**
- **Behaviour snapshots:**
  - None. backend-rs's golden replay (`scripts/parity`, `tests/golden`) was removed on
    1 December 2026: it pinned the Java answers byte for byte, flaked on ordering ties and slowed
    CI. Its scenarios that nothing else covered (rate limits, the email retry job, the `server`
    profile) became integration tests (`tests/rate_limits.rs`, `tests/email_retry.rs`,
    `tests/auth.rs`).
  - The sidecars get no golden tests.
- **Java parity comparisons stopped** with the harness's removal; it stays in the git history.

The Rust images keep their `-rs` names (decided 2026-12-01).
