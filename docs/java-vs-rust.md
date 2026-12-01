# Java vs Rust: the five services compared

> A snapshot taken at the swap. Since then the parity harness is gone
> and every Rust repo has its own unit and integration suite (backend-rs: about 580 unit tests).

Measured 2026-12-01 on one MacBook (arm64, Docker Desktop), one stack at a time on an otherwise
idle machine. Java means the releases in production before the Rust swap; Rust means the ports.

| Product | Java (release) | Rust (release) |
| --- | --- | --- |
| backend | `test-secure-backend` v3.25.2 (GraalVM native) | `backend-rs` 0674fe6 (unreleased) |
| warehouse-service | `warehouse-service` v1.8.1 (GraalVM native) | `warehouse-service-rs` v1.1.0 |
| payment-service | `payment-service` v1.4.1 (GraalVM native) | `payment-service-rs` v1.1.0 |
| notification-service | `notification-service` v1.1.1 (GraalVM native) | `notification-service-rs` v1.1.0 |
| ollama-mock | `ollama-mock` v1.0.13 (JVM, Temurin 25 JRE) | `ollama-mock-rs` v1.1.0 |

Four of the five Java services already shipped as GraalVM native images, so the gaps below are
mostly Rust against *native* Java, not against a JVM. Only ollama-mock ran on a JVM.

## 1. Codebases

Non-blank lines from the released tags (`git archive`). Rust inline `#[cfg(test)]` modules
count as test code; the backend's generated gRPC code (1,145 lines) is left out.

| Product | Main code Java → Rust | Test code Java → Rust | Test cases Java → Rust | SQL migrations |
| --- | --- | --- | --- | --- |
| backend | 28,065 → 33,965 (+21%) | 39,500 → 4,656 | 1,719 → 160 | 1,147 (identical) |
| warehouse | 10,350 → 11,724 (+13%) | 9,671 → 2,922 | 459 → 99 | 323 (identical) |
| payment | 4,022 → 6,582 (+64%) | 5,574 → 4,416 | 295 → 181 | 104 → 105 |
| notification | 6,199 → 8,378 (+35%) | 5,779 → 3,485 | 260 → 128 | 100 → 101 |
| ollama-mock | 1,603 → 2,135 (+33%) | 1,348 → 2,001 | 73 → 121 | – |
| **Total** | **50,239 → 62,784 (+25%)** | **61,872 → 17,480 (−72%)** | **2,806 → 689** | |

Test cases count `@Test`/`@ParameterizedTest`/`@RepeatedTest`/`@TestFactory` in Java and
`#[test]`/`#[tokio::test]`/`#[sqlx::test]` in Rust (parameterised cases count once).

- **Rust is about a quarter more code.** Spring generates a lot from annotations (Jackson
  binding, Bean Validation, JPA repositories, the security chain, springdoc). The ports write
  those behaviours out by hand, including Jackson's exact error texts and number formats.
- **Rust has far fewer unit tests.** The ports were checked against the Java service rather than
  by porting its test suite:
  - backend-rs has a side-by-side parity harness of 1,825 cases. It replays requests against the
    Java image and diffs the answers over seven profiles, about 5,070 checks per run.
  - The sidecar ports each have their own parity tooling.
  - The shared e2e suite (827 tests), the course gate (l20, 190 tests) and the Java repos' smoke
    scripts run against both.

  The ports are therefore strongly tied to Java's observable behaviour, but have little
  behaviour-level unit coverage of their own. That gap matters once Java is retired and the
  parity oracle goes away.
- **Dependencies:**

  | Product | Java: direct `pom.xml` dependencies | Rust: direct crates (+ dev) | Rust: `Cargo.lock` packages |
  | --- | --- | --- | --- |
  | backend | 44 | 45 (+1) | 395 |
  | warehouse | 27 | 23 (+3) | 300 |
  | payment | 26 | 25 (+5) | 301 |
  | notification | 28 | 30 (+4) | 344 |
  | ollama-mock | 6 | 10 (+3) | 93 |

  The Java transitive count was not resolved. For scale, the JVM ollama-mock jar bundles 67
  library jars.

## 2. Build and CI

Median wall time of successful GitHub Actions runs (last 8 runs per repo):

| Product | CI (verify) Java → Rust | Publish image Java → Rust |
| --- | --- | --- |
| backend | 3.6 min → no CI yet (local only) | 11.9 min → – |
| warehouse | 10.0 → 5.2 min | 7.8 → – |
| payment | 7.7 → 5.3 min | 1.7 → 10.6 min |
| notification | 9.5 → 5.3 min | 2.1 → 10.9 min |
| ollama-mock | 1.9 → 2.9 min | 5.3 → 6.0 min |

Publish times are single samples. The two short Java publishes (payment, notification) look
like re-tags rather than full native builds.

## 3. Images and binaries

| Product | Image on disk Java → Rust | Pull size (compressed) | Binary Java → Rust | Base image |
| --- | --- | --- | --- | --- |
| backend | 578 → 98 MB | 142 → 23.5 MB | 323 → 29.8 MB | trixie-slim → distroless `cc-debian13` |
| warehouse | 444 → 73 MB | 110 → 16.9 MB | 226 → 11.9 MB | trixie-slim → distroless (nonroot) |
| payment | 435 → 69 MB | 108 → 15.6 MB | 220 → 10.4 MB | trixie-slim → distroless (nonroot) |
| notification | 436 → 73 MB | 108 → 16.9 MB | 220 → 13.0 MB | trixie-slim → distroless (nonroot) |
| ollama-mock | 497 → 58 MB | 140 → 12.2 MB | 38 MB jar + 191 MB JRE → 2.6 MB | Temurin 25 JRE (Ubuntu 22.04) → distroless |
| **Total** | **2,390 → 371 MB (−84%)** | **608 → 85 MB (−86%)** | | |

- The Rust images have no shell and run as non-root (uid 65532; the backend uses 10001).
- They have 22–23 layers against Java's 4. The extra layers are thin distroless layers.

## 4. Running the e2e suite (same machine, same suite, 4 workers)

Each stack ran the `awesome-localstack-e2e-tests` main branch (827 tests) behind the same nginx
gateway.
- **All-Rust stack:** `lightweight-docker-compose.yml` from `awesome-localstack` main.
- **All-Java stack:** the release-train-#118 compose with the Java sidecars, plus the Java
  backend 3.25.2.

| | All-Java | All-Rust |
| --- | --- | --- |
| Result | 825/827 (2 tax-checkout UI tests fail against the old Java sidecars) | 827/827 |
| Wall time | 4.4 min | 3.4 min |

Backend alone, with the Rust sidecars on both sides: 827/827 in 4.8 min (Java 3.25.2) against
3.5 min (backend-rs). The API project's test time drops by 32% (681 s → 460 s).

**Where the remaining time goes:**
- The suite is now bound by its own waits. Test time divided by 4 workers equals the wall
  time, so the workers are never idle.
- 21 tests of 5 s or more take 24% of all test time. They wait on simulated delays: delayed card
  settlement, provider timeouts, webhook retries and the journeys.

### Memory (working set: cgroup usage minus inactive file cache, MB)

| Product | Idle after start Java → Rust | Average under e2e | Peak under e2e |
| --- | --- | --- | --- |
| backend | 156 → 10 | 128 → 18 | 163 → 21 |
| warehouse | 82 → 6 | 78 → 8 | 87 → 10 |
| payment | 58 → 5 | 54 → 6 | 63 → 7 |
| notification | 66 → 4 | 63 → 5 | 76 → 6 |
| ollama-mock | 199 → 2 | 232 → 2 | 240 → 4 |
| **Five services** | **561 → 27** | **555 → 39 (−93%)** | |

Postgres is the same in both (about 200 MB average, with its data on tmpfs). The Rust stack
is now about 85% Postgres by memory.

### CPU time consumed during the e2e run (CPU-seconds)

| Product | Java | Rust |
| --- | --- | --- |
| backend | 634 | 426 (−33%) |
| warehouse | 6.3 | 2.0 |
| payment | 2.2 | 0.7 |
| notification | 2.3 | 1.0 |
| ollama-mock | 1.3 | 0.0 |

The backend's CPU is almost all BCrypt: the suite signs up and signs in thousands of users.

### Start-up

| Metric | Java | Rust |
| --- | --- | --- |
| Time to healthy in the compose stack | backend 12 s, sidecars 17 s | backend 12 s, sidecars 17 s |
| First `/v3/api-docs` answer | 17.4–17.6 s | 17.2 s |

Both are bound by the compose health-check interval (5 s) and the dependency chain, so they don't
measure the processes themselves. Both kinds start in well under a second.

One cold-start problem showed only on Java. In 2 of 3 runs that started the whole Java stack at
once, the Java warehouse-service's first `/v3/api-docs` took more than 60 s, so the suite's
stack-health check failed and 822 tests did not run. It never happened with the Rust services.

## 5. Throughput and latency

`ab` from the same machine through the gateway, 16 concurrent clients (8 for sign-in and
generate), after a warm-up. "CPU/req" is the service container's CPU time per request.

| Endpoint (service) | Java req/s | Rust req/s | p99 Java → Rust | CPU/req Java → Rust |
| --- | --- | --- | --- | --- |
| `GET /api/v1/products` (backend) | 3,691 | 7,120 | 11 → 4 ms | 1.92 → 0.61 ms |
| `GET /api/v1/products/1` (backend) | 5,387 | 7,576 | 7 → 3 ms | 1.36 → 0.54 ms |
| `POST /api/v1/users/signin` (backend, BCrypt) | 29.4 | 42.8 | 291 → 184 ms | 258 → 178 ms |
| `GET /api/v1/admin/suppliers` (warehouse) | 4,186 | 6,733 | 27 → 3 ms | 0.90 → 0.45 ms |
| `GET /api/v1/admin/payments` (payment) | 3,111 | 5,095 | 23 → 5 ms | 1.05 → 0.38 ms |
| `GET /api/v1/webhooks` (notification) | 6,003 | 7,791 | 7 → 3 ms | 0.72 → 0.22 ms |
| `POST /api/v1/ollama/generate` (backend → mock) | 2.7 | 3.8 | 2,934 → 2,159 ms | backend 30.3 → 5.7 ms |

How to read these numbers:
- **Rust's req/s figures are lower bounds.** Around 7,000–8,000 req/s the load generator and
  nginx on the same machine are the limit. CPU/req is the cleaner comparison: Rust uses 2–3×
  less CPU per request, and its tail latency is flatter.
- **Generate is the mock's simulated streaming delay,** about 2.9 s for the Java mock against
  2.1 s for the Rust one. `ab` reports most of these requests as "failed" only because the
  response length varies (timestamps); every one answered 200.
- **Memory stayed flat under the benchmarks.** After them, Rust held 27/11/9/7 MB (backend,
  warehouse, payment, notification) against Java's 200–250/82/62/73 MB.

## 6. Behaviour and verification of backend-rs

| Check | Result |
| --- | --- |
| Parity harness against the Java 3.25.2 image | `local` and `local+server` clean (the four documented allowances remain); the last seven-profile run was 5061/5070 before the final traffic fixes |
| e2e suite | 827/827 |
| Course gate l20 | 190/190 |
| `native-smoke.sh` (v3.25.2) | passed |
| `verify-docker.sh` (adapted) | passed |

The deliberate differences are listed in `PORTING.md` §9. Consumers see values, not Jackson's
layout: Rust writes compact JSON in every profile.

## 7. Summary

| | Java | Rust |
| --- | --- | --- |
| Code to maintain | 50k lines + 62k test lines | 63k lines + 17k test lines + parity harnesses |
| Images to pull | 608 MB | 85 MB |
| Memory for the five services | about 555 MB | about 39 MB |
| CPU per request | baseline | 2–3× less |
| e2e wall time | 4.4 min | 3.4 min |

The costs on the Rust side:
- **More hand-written code** in place of framework conventions.
- **Thinner unit-test suites.** The safety net is the parity harness against Java plus the
  shared e2e suite and course gate.
- **No backend CI or release pipeline yet.**
