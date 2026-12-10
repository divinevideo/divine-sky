# Coding-Box Rules for divinevideo/divine-sky

## Repository Layout

`divine-sky` is a Rust workspace implementing the ATProto bridge, AppView, indexer, feed generator, handle gateway, labeler, moderation adapter, and video worker services backed by PostgreSQL (`diesel`).

- `crates/divine-atbridge/`: ATProto bridge service.
- `crates/divine-appview/` and `crates/divine-appview-indexer/`: AppView API and event indexer.
- `crates/divine-bridge-db/` and `crates/divine-bridge-types/`: Diesel database schema, queries, and shared protocol types.
- `crates/divine-feedgen/`, `crates/divine-handle-gateway/`, `crates/divine-labeler/`, `crates/divine-localnet-admin/`, `crates/divine-moderation-adapter/`, `crates/divine-video-worker/`: supporting ATProto services and workers.
- `migrations/`: Diesel PostgreSQL migrations.
- `scripts/`: workspace verification and coverage helper scripts (`scripts/test-workspace.sh`).

## Toolchain and Offline Environment

- Rust workspace using `Cargo.lock` and native PostgreSQL client headers (`libpq-dev` and `pkg-config` are preinstalled in the Rust stack image).
- Phase-1 baseline seeding runs `cargo fetch --locked` into `/opt/cargo-home`.
- Phase-2 coder turns and declared checks run offline (`enableInternet: false`, `CARGO_NET_OFFLINE=true`) with an ephemeral loopback PostgreSQL instance exposed via `DATABASE_URL`, `TEST_DATABASE_URL`, `PGHOST`, `PGPORT`, `PGUSER`, and `PGDATABASE`.
- Always pass `--offline` to Cargo commands inside Coding-Box so Cargo resolves crates strictly from the seeded cache.
- Do not invoke `cargo llvm-cov`, `scripts/check-coverage-thresholds.sh` (which runs `git fetch`), or Docker build commands inside Coding-Box checks; they require network access or extra tooling outside the offline container.

## Verification Order and Fail-Fast Expectations

Declared checks run in fastest-first order and stop at the first failure:

1. `check`: `cargo check --workspace --offline` verifies compilation across all 11 workspace crates.
2. `test`: `cargo test --workspace --offline` runs the full workspace test suite against the ephemeral PostgreSQL database.

While iterating, narrow to the affected crate (`cargo test -p divine-atbridge --offline`), then run the full declared check sequence before finishing.

## Protected Files and Change Boundaries

- Never edit protected config, migration, or script files (`Cargo.toml`, `Cargo.lock`, `.coverage-thresholds.json`, `migrations/**`, `scripts/test-workspace.sh`, `scripts/check-coverage-thresholds.sh`) to weaken or silence a check; explain any necessary edit in the pull request summary.
- Adding new unit or integration tests inside crate `src/` modules or new test files is encouraged and is not blocked by `protectedTestPaths`.
- Keep changes scoped to the issue and avoid editing `.github/workflows/**`, `.coding-box.json`, Dockerfiles, or deployment manifests unless explicitly requested.
- Follow Conventional Commit titles (`feat:`, `fix:`, `chore:`, `refactor:`, `test:`, `docs:`) because `.github/workflows/semantic_pr.yml` enforces semantic pull request titles in CI.
