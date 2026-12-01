# backend-rs contributor guide

A Rust port of `test-secure-backend` (Java 25 / Spring Boot), tag `v3.25.2`. `PORTING.md` is
the index and the slice plan; `docs/contract/*.md` hold the observable contract. The port
reproduces what consumers observe: paths, status codes, headers, JSON field names and order,
number and date formats, error texts, database schema and Flyway history, broker messages.

## Communication language

Use English for everything in this repository: responses, plans, docs, code comments, test
names and commit messages, unless the user asks otherwise for a specific artifact.

## Verification

Run all three checks after every code change, before reporting work as done and before every
commit. CI runs the same commands and fails on any of them.

```bash
cargo fmt --all
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
```

- Behaviour baseline: `python3 scripts/parity/run.py --golden --seed` replays every parity case
  against Rust alone and compares it with its recorded answer in `tests/golden/` (CI's `golden`
  job; build `cargo build --bin backend-rs --example grpc_probe` first and pass
  `RUST_BINARY=target/debug/backend-rs`). A difference is a behaviour change: fix the code, or,
  when the change is intended, re-record (`--record` against the Java image, or edit the recorded
  answer) and review the diff of `tests/golden/` in the same commit.
- Use the toolchain pinned in `rust-toolchain.toml` (rustup). Homebrew's `rust` formula
  shadows rustup and ignores that file; on macOS run cargo with
  `PATH=/opt/homebrew/opt/rustup/bin:$PATH`.
- Integration tests start a disposable `postgres:16.14-bookworm` container (pinned by digest) through `docker` (or use
  `TEST_DATABASE_URL`). Without Docker they are skipped with a message.
- Silence a lint with `#[expect(lint, reason = "...")]`; `#[allow]` only for generated code.
- When the Dockerfile, migrations or runtime config change, also build the image and run
  `scripts/smoke/native-smoke.sh <image>` (the Java repo's v3.25.2 smoke test; CI runs it too).

## Reading the Java original

- Read v3.25.2, not the local working tree (it is behind):
  `git -C ../test-secure-backend show v3.25.2:<path>`, or an extracted copy made with
  `git -C ../test-secure-backend archive v3.25.2 | tar -x -C <scratch dir>`.
- Never modify `../test-secure-backend`, `../awesome-localstack`, `../ai-testers-api` or
  `../awesome-localstack-e2e-tests`.
- Reference image for side-by-side comparison: `slawekradzyminski/backend@sha256:bc90224a5839...`
  (local image id `bc90224a5839`, revision 58470cf = v3.25.2).

## Environments: hard rules

- Never send requests to, or `docker exec` into, the user's running stacks: containers named
  `awesome-light-*`, `awesome-*` not created by you, host ports 8081, 4001-4005, 11434, 5432,
  19001-19005. Never contact production (`awesome.byst.re`, `aitesters.byst.re`).
- Everything you start uses its own Compose project name or container name prefix `backend-rs-`
  and host ports in 20000-20999. Stop and remove what you start when you are done.
- Docker Desktop has a 16 GB VM shared with other work: build at most one heavy image at a time.

## Behaviour contract

- When Java looks wrong, compare with the Java image before changing anything: a strange
  status or format is often what consumers depend on. Record every intentional difference in
  `PORTING.md` section 9 together with a test.
- Course bugs: follow production 3.25.2 (owner decision). The only one still live is the
  500 `{"message":"Internal server error"}` for a valid JWT whose user no longer exists.
- Public anonymous traffic endpoints stay open as Java has them.
- `migrations/` holds the Java Flyway scripts byte for byte (V1..V29 and `beforeMigrate.sql`).
  Never edit them; checksums are validated against `flyway_schema_history`.
- Java/Jackson clients send unset fields as explicit `null`; accept that wherever Java does.
- Keep `PORTING.md` in step with the code: mark slices done, record results.

## Commits

- One commit per slice (or a few, if a slice is large), on `master`, local only. Never push,
  create a remote, or publish an image.
- End each commit message with
  `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.
