# [L] Make async unconditional and drop the no-async feature matrix

## Goal

Make async support unconditional across `kio`, `kixel-net`, `moq-net`, `moq-mux`, `moq-hls`, `moq-json`, `moq-stats`, `hang`, and `moq-auth`, deleting the opt-in `async` Cargo feature, ~2,325 `#[cfg(feature = "async")]` guards (2,190 in `moq-net` alone), dead `#[cfg(not(feature = "async"))]` shims, and the `just rs no-async` / `.github/workflows/queue-build.yml` `rs::no-async` CI lane.

Non-goals: removing `poll_*` methods where callers (explicit-time drivers, `moq-uring`, `kio` channels, sans-IO state machines) genuinely drive them via `kio::Waiter`; removing `kio`'s `sim`/`manual`/`runtime` features; removing `#[kio::machine]` where state machines still use it.

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan` codebase pruning): ✅ make both `async` and `unsafe` unconditional in `0.23` and drop the `no-async` CI lane (split from [Make unsafe unconditional](/quest/0.23/drop-unsafe-feature.md) so the smaller `unsafe` cut runs in parallel; rejected: keeping the `unsafe` opt-out; keeping both matrices). Every workspace binary and every downstream consumer (`moq.pro`, `kixel.ai`, `studio`, `obs`, `code`) already enables `async`, and `no-async` regularly bitrots on `main` (e.g. [moq-dev/moq#13763](https://github.com/moq-dev/moq/issues/13763), fixed in [moq-dev/moq#13765](https://github.com/moq-dev/moq/pull/13765)).

Steps:

1. Remove the `async` feature from `Cargo.toml` across `kio` (`0.8`), `kixel-net`, `moq-net`, `moq-mux`, `moq-hls`, `moq-json`, `moq-stats`, `hang`, and `moq-auth`, promoting their async-gated dependencies (`futures`, `slab`, `kio-macros`, etc.) to unconditional normal dependencies and removing `features = ["async"]` from all workspace consumers.
2. Delete all `#[cfg(feature = "async")]` / `#[cfg(not(feature = "async"))]` attributes and fallback private re-declarations (e.g. `rs/moq-net/src/lib.rs:120-137`) across the 9 crates. Keep `#[kio::wrapper]` where both `poll_*` and `async fn` are public API; inline or simplify single-purpose wrappers where no caller uses the `poll_*` twin.
3. Delete the `no-async` and `coroutines` recipes and scripts (`rs/justfile:179-182,329,366-389`, `sh/rs/coroutines.sh`), remove `rs::no-async` from `.github/workflows/queue-build.yml:166`, `sh/gh/queue.test.ts`, `sh/rs/select.sh`, and `sh/rs/select.test.py`, update `sh/rs/cross-lint.sh:75-81` (drop `async`/`default-async` modes on `wasm32-wasip1`), `sh/rs/net-features.sh:29` (drop `--features async`), `sh/rs/net-tree.sh` (drop poll-only/`async` checks, or delete `net-tree.sh` if [Make unsafe unconditional](/quest/0.23/drop-unsafe-feature.md) already removed the storage checks), `sh/gh/nightly.sh:140` (drop `moq-net/async`), and `sh/gh/nightly.test.py:48,137` (drop `coroutines` assertions).
4. Update `rs/AGENTS.md:20` (replace the `#[cfg_attr(feature = "async", kio::wrapper)]` and `just rs coroutines` rule with unconditional `#[kio::wrapper]` where both `poll_*` and `async fn` are exposed) and drop `no-async` notes from `rs/moq-net/src/lib.rs` and crate READMEs.
5. Coordinate with `kio` `0.8` (`groups.rust.kio`), regenerate `Cargo.lock`, `rs/workspace-hack`, and `rs/Cargo.nix`, list the removed `async` Cargo features in PR `## Impact`, and run `just check`, `just rs wasm`, `just gh test`, and `just api-diff`.

Public API: breaking removal of the `async` Cargo feature across `kio` (`0.8`), `kixel-net`, `moq-net`, `moq-mux`, `moq-hls`, `moq-json`, `moq-stats`, `hang`, and `moq-auth` (callers passing `features = ["async"]` drop the feature flag; async APIs are always enabled). Wire: none.

## Related

- [Make unsafe unconditional in kio, kixel-net, and moq-net](/quest/0.23/drop-unsafe-feature.md) - sibling `0.23` feature-matrix removal
- [Move wire protocols and sessions out of moq-net into moq-wire](/quest/0.23/moq-wire-crate.md) - also updates `moq-net` features and `sh/rs/select.sh`
- [Delete deprecated kio::log and crossbeam-epoch](/quest/0.23/delete-kio-log.md) - sibling `kio 0.8` cleanup
- [#13763](https://github.com/moq-dev/moq/issues/13763) - prior `no-async` lint breakage on `main`
