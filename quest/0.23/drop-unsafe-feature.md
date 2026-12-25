# [S] Make unsafe unconditional in kio, kixel-net, and moq-net

## Goal

Remove the `unsafe` Cargo feature flag and all `#[cfg(not(feature = "unsafe"))]` fallback implementations from `kio` (`0.8`), `kixel-net`, and `moq-net`, making the default high-performance implementation unconditional and deleting duplicated safe-mode wrappers (`SendCell` dynamic boxing, `Driver` trait-object cell, `model/frame/safe.rs`, `kixel-net/src/path/mod.rs` fallback, and `kio` safe-log/replay gates).

Non-goals: removing Verus or Kani safety proofs on the `unsafe` code; introducing new `unsafe` blocks beyond what `default = ["unsafe"]` already compiles today.

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan` codebase pruning): ✅ make both `async` and `unsafe` unconditional in `0.23` (rejected: keeping the `unsafe` Cargo opt-out; keeping both matrices). Split from [Make async unconditional](/quest/0.23/drop-no-async-feature.md) so this smaller cut lands independently in parallel.

Steps:

1. Remove `default = ["unsafe"]` and the `unsafe` feature from `rs/kio/Cargo.toml`, `rs/kixel-net/Cargo.toml`, and `rs/moq-net/Cargo.toml`, plus any `default-features = false` / `unsafe` feature plumbing across workspace manifests and CI: delete `sh/rs/net-features.sh` and the `net-features` recipe (`rs/justfile:328,362-363`, `sh/gh/nightly.test.py:47`), drop the `--no-default-features` vs `--features=unsafe` storage loop from `rs/justfile:370-375` (`coroutines`, if still present) and `sh/rs/net-tree.sh` (or delete `net-tree.sh` if [Make async unconditional](/quest/0.23/drop-no-async-feature.md) already dropped the poll-only checks).
2. Delete `#![cfg_attr(not(feature = "unsafe"), forbid(unsafe_code))]` and every `#[cfg(not(feature = "unsafe"))]` branch across:
   - `rs/moq-net/src/util/cell.rs` (drop `SendCell`'s `Box<dyn BorrowMut<T> + Send + Sync>` safe fallback), `rs/moq-net/src/driver.rs`, `rs/moq-net/src/model/frame.rs`, `rs/moq-net/src/model/frame/publish.rs`, `rs/moq-net/src/model/frame/safe.rs`, `rs/moq-net/src/model/group.rs:113`, and `rs/moq-net/src/lite/publisher.rs:4650`.
   - `rs/kixel-net/src/path/mod.rs:409-411`.
   - `rs/kio/src/channel.rs`, `rs/kio/src/clock/sim.rs`, `rs/kio/tests/replay*.rs` (and `rs/kio/src/log/safe.rs` if [Delete deprecated kio::log](/quest/0.23/delete-kio-log.md) has not already deleted `kio::log`).
3. Verify `wasm32-wasip1` / `wasm32-unknown-unknown` builds still compile cleanly (preserving any `#[cfg(target_arch = "wasm32")]` or Linux-only replay guards that actually depend on platform rather than `feature = "unsafe"`).
4. Regenerate `Cargo.lock`, `rs/workspace-hack`, and `rs/Cargo.nix`, record the removed `unsafe` Cargo features in PR `## Impact`, and run `just check`, `just rs verify`, and `just api-diff`.

Public API: breaking removal of the `unsafe` Cargo feature in `kio` (`0.8`), `kixel-net`, and `moq-net` (callers passing `features = ["unsafe"]` or opting out via `default-features = false` drop the feature). Wire: none.

## Related

- [Make async unconditional and drop the no-async feature matrix](/quest/0.23/drop-no-async-feature.md) - sibling `0.23` feature-matrix removal
- [Delete deprecated kio::log and crossbeam-epoch](/quest/0.23/delete-kio-log.md) - deletes `rs/kio/src/log/` and `crossbeam-epoch` in `kio 0.8`
