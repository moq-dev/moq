# [S] Make moq-mux::json::Consumer constructible in the default no-async build

## Goal

`moq-mux::json::Consumer` is constructible via poll-based tasks in the default no-`async` build with zero compiler warnings (`cargo check --locked -p moq-mux --lib`), its `async` constructors delegate to those poll paths while preserving pipelined snapshot subscription without extra round-trips or a `T: 'static` bound, and `sh/rs/coroutines.sh` fails on warnings in the checked crate.

Non-goals: breaking existing `async` `Consumer::from_track` or `Entry::subscribe` signatures or behavior, adding coroutines to the no-`async` build, or changing wire/catalog formats.

## Plan

Imported 2026-12-15 from [moq-dev/moq#12038](https://github.com/moq-dev/moq/issues/12038) (found in the [December cost audit](https://github.com/moq-dev/moq/pull/11833), where `cargo check --locked -p moq-mux --lib` emitted dead-code warnings on private `Inner` variants because both `Consumer::from_track` and `Entry::subscribe` are `#[cfg(feature = "async")]`).

Decided 2026-12-14 ([maintainer](https://github.com/moq-dev/moq/pull/11833#issuecomment-7714902447)): ✅ support poll-based construction in the default build mirroring `catalog::Subscribing` / `kio::Task` (rejected: gating `Consumer` behind `async`). Placed in `0.22.0` because it fixes compiler dead-code warnings in the default `moq-mux` library build and enforces `-D warnings` in `sh/rs/coroutines.sh`.

Approach:

1. **Poll-based JSON consumer construction (`rs/moq-mux/src/json.rs`)**:
   - Add poll-based constructors/tasks for both direct track construction and catalog `Entry` subscription in the default build, mirroring `Subscribing` in `rs/moq-mux/src/catalog/consumer.rs` via `kio::Task`.
   - Preserve distinct snapshot vs stream behavior: direct snapshot construction returns immediately without waiting, while catalog subscription follows the broadcast binding and pipelines `moq_json::snapshot::Consumer::new` inside the opener without an extra `TRACK_INFO` round-trip and without adding a `T: 'static` bound.
   - Replace the local `Opening` helper in `Entry::subscribe` and delegate both `#[cfg(feature = "async")]` constructors (`Consumer::from_track` and `Entry::subscribe`) to the poll-based paths.
2. **Deny warnings in `sh/rs/coroutines.sh`**:
   - Pass `-D warnings` to the final crate compile in `sh/rs/coroutines.sh` (line 35) so the poll-only check catches dead code and warnings even when workspace dev-dependencies enable `async`.
   - Verify every crate checked by `just rs coroutines` compiles cleanly with `-D warnings`.
3. **Verify**:
   - Check standalone default (`--no-default-features` / default) and `--features async` builds of `moq-mux` with warnings denied.
   - Run `just rs coroutines` and check `just api-diff` for clean additive public API.
   - From a consuming crate/test, exercise both snapshot and stream construction with and without `async`, including pending subscription wakeups and cancellation.

Public API: additive poll-based construction API/tasks on `moq_mux::json` (matching `moq_mux::catalog::Subscribing`). Wire: none.

## Closes

- [#12038](https://github.com/moq-dev/moq/issues/12038)
