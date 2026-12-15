# [S] Hide moq-uring ablation toggles and moq-json test-only max_group_bytes from public APIs

## Goal

Remove internal benchmark and test-only knobs from public production APIs: gate `moq-uring` `udp::Config::{gro, multishot}` behind `#[cfg(feature = "_ablation")]` (matching `kongest`, while keeping `udp::Config::gso` public for the relay's `--quic-gso` operator flag), unexport `moq-json` `snapshot::Config::max_group_bytes` / `with_max_group_bytes` (making it internal/feature-gated like `stream` and `window`), and drop public `maxGroupBytes` from `@moq/json` `Snapshot.Config`.

Non-goals: removing the underlying ablation benchmarks or unit tests (both keep internal/feature-gated access), or hiding `moq_uring::udp::Config::gso` (wired to operator `--quic-gso` / `MOQ_QUIC_GSO` in `rs/moq-relay/src/uring.rs:247`).

## Plan

Decided 2026-12-15 (maintainer, `/quest-plan` opt-in behaviors audit):
- ✅ Gate `moq-uring` `udp::Config::{gro, multishot}` behind `_ablation` (keeping `gso` public for `rs/moq-relay/src/uring.rs:247`) and unexport `moq-json` `max_group_bytes` + JS `maxGroupBytes` in `0.23` (rejected: keeping `max_group_bytes` public; keeping ablation toggles public).

Steps:
- `rs/moq-uring/Cargo.toml` & `rs/moq-uring/src/udp.rs`: add a `_ablation` Cargo feature (matching `rs/kongest/Cargo.toml`) and gate `udp::Config::{gro, multishot}` behind `#[cfg(feature = "_ablation")]` so default production builds always run the production path without exposing ablation toggles. Keep `udp::Config::gso` public because `rs/moq-relay/src/uring.rs:247` wires it from the operator's `quic.gso` / `MOQ_QUIC_GSO` flag. Update `rs/moq-uring/benches/` and tests (`local_addr.rs`, `ecn.rs`) that disable `gro`/`multishot` to enable `_ablation`.
- `rs/moq-json/src/snapshot/encoder.rs`: remove public `max_group_bytes` / `with_max_group_bytes` from default builds, keeping a feature-gated setter (e.g. behind `bench` or a test-only feature) for external consumers `rs/moq-stats/src/produce.rs` and `rs/moq-json/benches/table.rs`.
- `js/json/src/snapshot/encoder.ts`: remove public `maxGroupBytes` from `Snapshot.Config` (keep an internal/test hook if needed by `js/json` tests) and update `js/json/api/index.api.md`.
- Mark PR with `!` and document removals under `## Impact` for `MIGRATE.md`.

Public API: breaking field/method removals in `moq-uring`, `moq-json`, and `@moq/json`. Wire: none.
