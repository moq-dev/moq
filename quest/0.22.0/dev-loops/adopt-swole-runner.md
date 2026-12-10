# [S] Adopt swole fast linker in moq

## Goal

Evaluate and adopt fast linking (`rust-lld` vs `mold`) in `moq` once `kixel-ai/swole` merges Cargo-configured `rustflags` instead of refusing them, keeping `mbx` cache keys identical between local dev and CI, preserving UniFFI ELF metadata symbols for `moq-ffi`, and keeping release/Nix builds on the standard linker.

Non-goals: duplicating generic Rust runner, linker, or polyglot check machinery inside `moq`; changing merge-queue policy; rolling out `swole test` (promoted to [swole-test-rollout](/quest/0.22.0/swole-test-rollout.md)) or `quest.toml` polyglot task caching (promoted to [quest-task-cache](/quest/0.22.0/quest-task-cache.md)).

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` 100x faster):

- ✅ Grow `kixel-ai/swole` into the shared fast runner across `moq`, `moq.pro`, `studio`, `hang.live`, `kixel.quest`, `rind`, and `rust2` (fast-linker `mold`/`lld` support alongside `RUSTFLAGS`, `swole test`, diff-scoped polyglot repo lints over `mbx-cache`, and incremental Bun/TS checks), then adopt it here rather than maintaining custom orchestration in `moq` (rejected: splitting between `swole` and `quest`; creating a new shared repo; keeping `swole` Rust-only and fixing `sh/dispatch.sh` only inside `moq`).

Superseded 2026-11-28 in `kixel-ai/swole` (maintainer, `/quest-plan`, recorded in swole's `quest/m0/fast-linker.md`), the newest decision: ✅ the shared polyglot check/lint/JS runner over `mbx-cache` moved from `swole` to `kixel-ai/quest`, which already owns `quest run` (since renamed to `quest test`) and `quest fmt`; its content-addressed task dispatcher is [kixel-ai/quest's CI epic](https://github.com/kixel-ai/quest/blob/main/quest/m0/ci/README.md) (rejected: adding a polyglot runner to `swole`). `swole` also dropped Git-diff benchmark selection ([kixel-ai/swole#58](https://github.com/kixel-ai/swole/pull/58) closed, [kixel-ai/swole#63](https://github.com/kixel-ai/swole/pull/63)) for content-addressed result reuse ([kixel-ai/swole#65](https://github.com/kixel-ai/swole/pull/65)), so nothing in `swole` is diff-scoped. `swole` keeps the fast linker ([kixel-ai/swole#61](https://github.com/kixel-ai/swole/pull/61)) and `swole test` ([kixel-ai/swole#56](https://github.com/kixel-ai/swole/pull/56)).

The `swole test` rollout and `quest.toml` polyglot task-caching items originally bundled here were split and promoted to `0.22.x` ([swole-test-rollout](/quest/0.22.0/swole-test-rollout.md) and [quest-task-cache](/quest/0.22.0/quest-task-cache.md)), leaving this quest focused on the fast linker:

- **Fast linker (`mold` / `lld`)**: After [kixel-ai/swole#61](https://github.com/kixel-ai/swole/pull/61), `swole` merges `.cargo/config.toml` `rustflags` and auto-selects bundled `rust-lld` only where `rustc` does not already default to it and no linker is configured, so first measure whether `rust-lld` (already the default on `x86_64-unknown-linux-gnu` since `rustc` 1.90) is enough before adding `mold` to `flake.nix` and configuring it, keeping `mbx` cache keys identical between local dev and CI. Verify UniFFI ELF metadata symbols remain intact for `moq-ffi` and release/Nix builds stay on the standard linker.
- Measure before and after warm incremental `moq-net` / `moq-wire` edit-to-link wall and CPU times.

Public API: none. Wire: none.

## Waiting

- kixel-ai/swole: merge fast-linker `rustflags` merging ([kixel-ai/swole#61](https://github.com/kixel-ai/swole/pull/61)); check the PR and the `swole` input in `flake.lock`

## Related

- [Roll out swole test for content-addressed Rust ELF test caching](/quest/0.22.0/swole-test-rollout.md) - promoted `swole test` rollout split from this quest
- [Adopt quest.toml content-addressed task graph for non-Rust checks](/quest/0.22.0/quest-task-cache.md) - promoted `quest.toml` polyglot caching rollout split from this quest
- [Single cdylib FFI dev build and consolidated Rust integration test binaries](/quest/0.22.0/dev-loops/ffi-and-test-linking.md) - reduces link count before `mold`/`lld` speeds up each link
- [Incremental JS/TS builds, parallel local checks, and cached TypeDoc API checks](/quest/0.22.0/dev-loops/js-incremental.md) - immediate `moq`-side JS speedup that feeds into `kixel-ai/quest`'s shared cached checks
