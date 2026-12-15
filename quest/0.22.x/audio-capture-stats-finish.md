# [S] Add encode stats and clean finish to moq-audio capture publications

## Goal

`moq-audio`'s capture `Publication` exposes `Publication::finish(&self)` to end a capture track cleanly (so subscribers read a clean end rather than a drop/reset error on stop or device switch) and `Publication::stats(&self) -> encode::Stats` returning a minimal `#[non_exhaustive]` cumulative counter snapshot (`buffers`, `frames`, `bytes`, `dropped_samples`, plus optional latest timing) matching `decode::Consumer::stats()` and `playback::Sink::stats()`.

Non-goals: adding a `stats_changed()` watch channel or per-buffer `Timing` stream (rejected from [#11934](https://github.com/moq-dev/moq/pull/11934)), changing `moq-video` in this PR, or changing wire/catalog formats.

## Plan

Decided 2026-12-14 (maintainer, `/quest-import` of [#11956](https://github.com/moq-dev/moq/issues/11956)): ✅ `Publication::finish()` + minimal `#[non_exhaustive]` `encode::Stats` (`buffers`, `frames`, `bytes`, `dropped_samples`, optional latest timing) scoped to `moq-audio` and mirroring `decode::Consumer::stats()` / `playback::Sink::stats()` (rejected: PR [#11934](https://github.com/moq-dev/moq/pull/11934)'s per-buffer `Timing` + `stats_changed()` watch channel; splitting `finish()` out inline).

Guidance:

1. **Clean finish (`Publication::finish(&self)` in `rs/moq-audio/src/encode/capture.rs`)**:
   - Add a finish signal from `Publication` to `Driver::drive` (e.g. a field on the existing control/mute channel or an `AtomicBool` + notify / `kio::Producer`) so calling `publication.finish()` stops reading capture buffers cleanly, flushes/finishes the encoder/track via `producer.set_active(false, now)` + `producer.finish()`, transitions `Publication::state()` to `Status::Ended`, and causes `Driver::run()` to return `Ok(())`.
   - Ensure calling `finish()` is idempotent (including across cloned `Publication` handles and after the driver has already exited or failed) and does not close the shared capture device or affect sibling consumers.
   - Dropping `Driver` without calling `finish()` keeps its existing cancellation semantics (`Status::Cancelled`, unfinished track drop).
2. **Minimal `encode::Stats` (`rs/moq-audio/src/encode/capture.rs`, re-exported from `rs/moq-audio/src/encode/mod.rs`)**:
   - Define `#[derive(Clone, Debug, Default, PartialEq)] #[non_exhaustive] pub struct Stats` (matching `decode::Stats` at `rs/moq-audio/src/decode/consumer.rs:100-113`, intentionally omitting `Copy` so future additive fields never trigger a `struct_no_longer_copy` break) with cumulative counters:
     - `pub buffers: u64`: capture buffers processed
     - `pub frames: u64`: encoded packets written to the track
     - `pub bytes: u64`: encoded payload bytes written
     - `pub dropped_samples: u64`: samples dropped before encoding (e.g. capture overflow / lost remainder)
     - Optional latest capture-to-encode timing snapshot (mirroring `decode::Stats::arrival: Option<...>`), unset until the first encoded packet.
   - Expose `pub fn stats(&self) -> Stats` on `Publication` (pull-based snapshot, no `stats_changed()` watch channel), updating counters from `Driver` without taking locks on the real-time audio capture callback thread.
3. **Tests**:
   - Add unit tests in `rs/moq-audio/src/encode/capture.rs` (and integration tests if present) verifying:
     - `Publication::finish()` ends the track cleanly (`Status::Ended`, `Driver::run()` returns `Ok(())`, subscriber reads clean EOF instead of an error, and a sibling consumer on the same shared capture keeps running).
     - Idempotent `finish()` before first buffer, mid-stream, and after driver exit.
     - `Publication::stats()` accurately accumulates `buffers`, `frames`, `bytes`, `dropped_samples`, and updates latest timing; muted capture pauses encoding (`frames`/`bytes` stop advancing while muted).
   - Run `just api-diff --deny rust`.

Public API: additive `encode::Stats`, `Publication::stats(&self)`, and `Publication::finish(&self)` in `moq-audio`. Wire: none.

## Closes

- [#11956](https://github.com/moq-dev/moq/issues/11956)
