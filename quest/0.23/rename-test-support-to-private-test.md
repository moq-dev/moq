# [S] Rename public test-support Cargo feature to _test across all workspace crates

## Goal

Every workspace crate that exposes test-only helpers (`moq-net`, `moq-tokio`, `moq-webrtc`, `moq-auth`, `moq-relay`, `moq-rtsp`, `kixel-net`) gates them behind the private `_test` Cargo feature (matching `moq-watch`'s existing `_test` convention) instead of a public `test-support` feature, so test-only internals (`reconnect::model`, `Producer::evict`, `Peer::for_test`, `sim`, etc.) stop leaking into semver `just api-diff` checks and docs.rs public API promises.

Non-goals: changing runtime behavior in normal builds or removing test helpers needed by workspace integration tests and benchmarks.

## Plan

Decided 2026-12-28 (maintainer, `0.23` audit & roadmap plan): ✅ rename public `test-support` -> `_test` across all 7 workspace crates (`moq-net`, `moq-tokio`, `moq-webrtc`, `moq-auth`, `moq-relay`, `moq-rtsp`, `kixel-net`) so test harnesses are explicitly private under the `_` feature convention and excluded from semver API promises (rejected: keeping `test-support` public and paying semver stability for test internals).

Steps:

1. **Rename `test-support` -> `_test` in Cargo manifests and source `cfg` gates**:
   - Rename feature `test-support` to `_test` across `rs/moq-net`, `rs/moq-tokio`, `rs/moq-webrtc`, `rs/moq-auth`, `rs/moq-relay`, `rs/moq-rtsp`, and `rs/kixel-net` (`Cargo.toml`, `#[cfg(feature = "...")]`, and `[dev-dependencies]` across the workspace, `bench/`, and `test/`).
   - Verify no published crate's normal `[dependencies]` or non-`_` features enable `_test` (only `[dev-dependencies]`, benches, and explicit test binaries).
   - Remove `test-support` from `[package.metadata.docs.rs]` where listed and check `sh/api-diff/`, `sh/rs/select.sh`, `rs/justfile`, and `rs/manual.just` for any `test-support` references.
2. **Coordinate with private cross-crate feature check**:
   - Ensure `_test` stays strictly dev/test-only so [retire-private-cross-crate-features](/quest/0.23/retire-private-cross-crate-features.md)'s `cargo metadata` check passes with zero exemptions needed for `_test`.
3. **Regenerate and verify**:
   - Regenerate `Cargo.lock`, `rs/workspace-hack/Cargo.toml`, and `rs/Cargo.nix`.
   - Run `just check`, `just rs features`, and `just api-diff`. Mark the PR title with `!` and note the `test-support` -> `_test` rename under `## Impact` for `MIGRATE.md`.

Public API: breaking removal of the public `test-support` Cargo feature across `moq-net`, `moq-tokio`, `moq-webrtc`, `moq-auth`, `moq-relay`, `moq-rtsp`, and `kixel-net` (replaced by private `_test`). Wire: none.

## Related

- [Retire private features that cross crate boundaries](/quest/0.23/retire-private-cross-crate-features.md) - enforces that no published crate enables another's `_` feature in normal builds
