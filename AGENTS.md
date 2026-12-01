# backend-rs contributor guide

The Awesome Testing backend in Rust. `docs/behaviour.md` lists what consumers rely on: paths,
status codes, headers, JSON field names and order, number and date formats, error texts, the
database schema and its Flyway history, broker messages, and the compatibility names that stay.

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

- The tests are the behaviour baseline: unit tests next to the code, integration tests in
  `tests/` (in process, against a real Postgres). A behaviour change comes with the test that
  shows it. The awesome-localstack e2e suite and course gate cover what consumers observe.
- Use the toolchain pinned in `rust-toolchain.toml` (rustup). Homebrew's `rust` formula
  shadows rustup and ignores that file; on macOS run cargo with
  `PATH=/opt/homebrew/opt/rustup/bin:$PATH`.
- Integration tests start a disposable `postgres:16.14-bookworm` container (pinned by digest)
  through `docker` (or use `TEST_DATABASE_URL`). Without Docker they are skipped with a message.
- Silence a lint with `#[expect(lint, reason = "...")]`; `#[allow]` only for generated code.
- When the Dockerfile, migrations or runtime config change, also build the image and run
  `scripts/smoke/native-smoke.sh <image>` (the image smoke test; CI runs it too).

## Neighbouring repositories

- Never modify `../test-secure-backend`, `../awesome-localstack`, `../ai-testers-api` or
  `../awesome-localstack-e2e-tests`.

## Environments: hard rules

- Never send requests to, or `docker exec` into, the user's running stacks: containers named
  `awesome-light-*`, `awesome-*` not created by you, host ports 8081, 4001-4007, 11434, 14001-14002, 5432,
  19001-19005. Never contact production (`awesome.byst.re`, `aitesters.byst.re`).
- Everything you start uses its own Compose project name or container name prefix `backend-rs-`
  and host ports in 20000-20999. Stop and remove what you start when you are done.
- Docker Desktop has a 16 GB VM shared with other work: build at most one heavy image at a time.

## Behaviour contract

- A strange status or format is often what consumers depend on: check the e2e suite and the
  course before changing one, and record a deliberate change in `docs/behaviour.md` together
  with a test.
- Course bugs: the only one kept on purpose is the 500 `{"message":"Internal server error"}`
  for a valid JWT whose user no longer exists.
- Public anonymous traffic endpoints stay open.
- `migrations/` holds the Flyway scripts (V1..V29 and `beforeMigrate.sql`). Never edit an
  applied one; checksums are validated against `flyway_schema_history`.
- Clients send unset fields as explicit `null`; accept that wherever a field is optional.
- Keep `docs/behaviour.md` in step with the code.

## Commits

- One commit per logical change. Never push, create a remote, or publish an image unless the
  user asks for it.
- End each commit message with
  `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.
