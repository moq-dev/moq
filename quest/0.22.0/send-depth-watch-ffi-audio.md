# [M] Bound Send proof depth for moq-watch, moq-ffi, and moq-audio

## Goal

`moq-watch`, `moq-ffi`, and `moq-audio` library and test builds compile cleanly on the flake's pinned Rust nightly under `-D recursion_depth_exceeding_limit` within the default `recursion_limit`, and `sh/rs/send-depth.sh` plus `sh/rs/select.sh` guard all three crates against future `Send`-depth regressions.

Non-goals: raising `#![recursion_limit]`; changing public APIs.

## Plan

Imported 2026-12-22 from [#13158](https://github.com/moq-dev/moq/issues/13158) (upstream [rust-lang/rust#159228](https://github.com/rust-lang/rust/issues/159228), where `recursion_depth_exceeding_limit` will become a hard error).

Decided 2026-12-22 (maintainer, `/quest-import` of [#13158](https://github.com/moq-dev/moq/issues/13158)): ✅ fix `moq-watch`, `moq-ffi`, and `moq-audio` library and test builds to pass within the default `recursion_limit` on nightly, then add all three crates to `sh/rs/send-depth.sh` and its trigger in `sh/rs/select.sh` (rejected: closing [#13158](https://github.com/moq-dev/moq/issues/13158); raising `recursion_limit`).

Verified overflow sites on `origin/main` (reproduced with the flake's pinned nightly and `-D recursion_depth_exceeding_limit`):

- `moq-watch` (`--lib`): `rs/moq-watch/src/media.rs:845` (`future: Box::pin(future)` in `video.open(Opening { ... })`), walking `Media<O>::open_video` -> `open_first` (`rs/moq-watch/src/media.rs:1036-1135`) -> `tokio::select!` -> `FuturesUnordered`.
- `moq-ffi` (`--lib` and `--lib --tests`):
  - Library: `rs/moq-ffi/src/audio.rs:767` (`#[uniffi::export]` on `MoqAudioConsumer::next` at lines `771-773`), walking `ffi::Task<ConsumerInner>::run` (`rs/moq-ffi/src/ffi.rs:976-986`) -> `Background::watch` (`rs/moq-ffi/src/ffi.rs:566-568`) -> `ffi::host` (`rs/moq-ffi/src/ffi.rs:417-440`).
  - Tests: `rs/moq-ffi/src/test.rs:214` (`spawn_parked(async move { consumer.read_frame().await })` via `MoqTrackConsumer::read_frame` at `rs/moq-ffi/src/consumer.rs:775-778` -> `ffi::Polled<TrackInner>::wait` at `rs/moq-ffi/src/ffi.rs:726-735` -> `ffi::host`), plus the originally reported `rs/moq-ffi/src/test.rs:2577` (`tokio::spawn(async move { consumer.subscribe_track(idle, None).await })` via `Background::watch`).
- `moq-audio` (`--lib --tests`): `rs/moq-audio/src/playout/tests.rs:469` (`tokio::spawn(async move { playback.run().await.unwrap().sink.finish().await; })`), walking `Playout<Recorder>::run` (`rs/moq-audio/src/playout.rs:235-924`) through nested `kio::Pending` futures (lines `903`, `426`, `492`).
- Gate files on `origin/main`:
  - `sh/rs/send-depth.sh:40-49` currently checks only `moq-net`, `moq-tokio`, `moq-relay`, and `moq-hls`.
  - `sh/rs/select.sh:360-362` triggers `just rs send-depth` only for `wants '(moq-net|moq-tokio|moq-relay|moq-hls)'`; `sh/rs/select.test.py:251-268` tests that selector rule.

Design guidance from prior `send-depth` fixes ([#6890](https://github.com/moq-dev/moq/pull/6890) and [#12487](https://github.com/moq-dev/moq/pull/12487)):

- Measure each candidate cut against the denied lint: in a cyclic type graph the trait solver stops early at goals already on its stack, so cutting the wrong edge can expose longer paths and worsen depth ([#6890](https://github.com/moq-dev/moq/pull/6890)). Keep only boundaries that demonstrably reduce depth.
- Prefer proving `Send` once at shared state or erasing an internal/boxed future boundary (`Pin<Box<dyn Future<...> + Send>>` or checked `Send` wrapper) where allocations already exist ([#12487](https://github.com/moq-dev/moq/pull/12487)) without changing public signatures.
- In `moq-ffi`, cutting once at the shared `ffi::host` / `Background::watch` / `Task::run` / `Polled::wait` boundary in `rs/moq-ffi/src/ffi.rs` may settle both the library (`audio.rs:767`) and test (`test.rs:214`, `test.rs:2577`) overflows together; verify whether all exported and test futures stay well below 128.
- In `moq-audio`, `Playout<O>::run` (`rs/moq-audio/src/playout.rs:235`) is generic over `O: Output`. Any boxing or boundary inside `Playout::run` must preserve `Send` for generic `O: Output` (so downstream callers spawning `playout.run()` over any `Send` `Output` stay `Send` and within the default limit without changing `Playout::run`'s signature).
- In `moq-watch`, bound the `open_video` / `open_first` future chain (`rs/moq-watch/src/media.rs:845,1036-1135`) and check whether `moq-watch` tests (e.g. `tokio::spawn(media(...).follow())` and `tasks.spawn` at lines `362` and `490`) also pass under `-D recursion_depth_exceeding_limit`.

Implementation steps:

1. Add `moq-watch`, `moq-ffi`, and `moq-audio` library and test `cargo check` invocations (`--lib --tests` or equivalent targets) to `sh/rs/send-depth.sh` first so `just rs send-depth` reproduces all three crates' overflows before any code fix.
2. Add the minimal verified `Send`-proof boundaries in `moq-audio`, `moq-watch`, and `moq-ffi` (measuring each cut) until `just rs send-depth` passes with zero `recursion_depth_exceeding_limit` errors across all checked crates (library and tests).
3. Update `sh/rs/select.sh:360` so `just rs send-depth` is selected whenever `moq-watch`, `moq-ffi`, or `moq-audio` (or their dependencies) change, and extend `sh/rs/select.test.py` (`test_gate_proves_send_depth_for_spawned_tasks`) to assert selection for all three crates plus the existing negative case.

Verification:

- Confirm `just rs send-depth` fails on the added crates before the fix and passes cleanly after the fix.
- Run `sh/rs/select.test.py` (via `just check` or directly) to confirm selector coverage for `moq-watch`, `moq-ffi`, and `moq-audio`.
- Run tests for all three crates (`moq-watch`, `moq-ffi`, `moq-audio`) and `just check`.

Public API: none. Wire: none.

## Closes

- [#13158](https://github.com/moq-dev/moq/issues/13158)

## Related

- [moq-dev/moq#12998](https://github.com/moq-dev/moq/pull/12998) - also edits `rs/moq-audio/src/playout.rs`, `rs/moq-audio/src/playout/tests.rs`, and `rs/moq-watch/src/media.rs`; coordinate if still open
- [moq-dev/moq#6890](https://github.com/moq-dev/moq/pull/6890) - established `Send`-depth measurement methodology and showed why cutting the wrong cyclic edge can worsen depth
- [moq-dev/moq#12487](https://github.com/moq-dev/moq/pull/12487) - prior `moq-hls` `send-depth` fix and `sh/rs/select.sh` / `select.test.py` wiring
