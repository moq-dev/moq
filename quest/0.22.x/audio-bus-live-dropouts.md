# [M] Soft-ramp Correction::Fixed discontinuities and expose bus::Live stats in moq-audio

## Goal

Eliminate audible step-discontinuity clicks across all three `Correction::Fixed` discontinuity paths (underflows, producer-padded silence, and `Fixed` trims) in `moq-audio`'s live mixer bus, and expose lightweight read-only dropout/pad/trim/overflow health counters via additive `bus::Live::stats()` returning a `#[non_exhaustive]` `bus::Stats` struct.

Non-goals: changing `bus::Strip` or summing counters across strips, changing `Correction::Stretch` behavior, or adding FFI bindings here.

## Plan

Decided 2026-12-25 (maintainer, `/quest-import` of [moq-dev/moq#14159](https://github.com/moq-dev/moq/issues/14159)):
- ✅ **Expose health counters via additive `bus::Live::stats()` returning a `#[non_exhaustive]` `bus::Stats` struct** (rejected: summing counters on `bus::Strip`, which conflates multiple channels sharing one strip).
- ✅ **Eliminate clicks across ALL three `Correction::Fixed` discontinuity paths:** underflows, padded silence, AND `Fixed` trims at `rs/moq-audio/src/ring.rs:862-873`.

Verified state on `main`:
- `rs/moq-audio/src/bus.rs:72,492-513`: `Bus::live` creates a `ring::channel` with `LATENCY = 50 ms`, `HEADROOM = 150 ms`, `ring::Correction::Fixed { pad: true, trim: true }`, and `comfort: false`, without calling `cons.smooth()`.
- `rs/moq-audio/src/bus.rs:205-215,1237-1274`: `Played` (`underruns`, `skips`, `trimmed`, `accelerated`) is `pub(crate)` and tracks `Positioned` channels only; `bus::Live` discards `self.prod.push(...)` return values and exposes no health counters.
- `rs/moq-audio/src/ring/fade.rs:45-88` and `rs/moq-audio/src/ring.rs:760-764`: `Consumer::smooth()` already provides a 3 ms slope-continuing fade (`fade::Fade`) for underflows (`Source::Media` <-> `Source::Quiet`), but two `Correction::Fixed` discontinuity paths still click even with `smooth()` enabled:
  1. **Padded silence (`rs/moq-audio/src/ring.rs:437-445`)**: `Producer::queue` pushes raw `0.0` samples directly into the ring once `queued <= pad && queued < target`, so `Consumer` reads those zeros back as `Source::Media` with hard steps into and out of the zero block.
  2. **`Fixed` trims (`rs/moq-audio/src/ring.rs:862-873`)**: when `self.trim` is enabled and `queued >= trim && queued > latency`, `Consumer::read_frames` discards `queued - latency` frames at the end of a full read without invoking `fade.cut()`, causing an abrupt waveform jump at the start of the next read.

Implementation guidance:
- **Click-free `Correction::Fixed` transitions (`rs/moq-audio/src/ring.rs`, `rs/moq-audio/src/bus.rs`)**:
  - Enable `cons.smooth()` on `Bus::live` so underflow transitions fade smoothly over 3 ms via `ring/fade.rs`.
  - Fix producer-padded silence (`ring.rs:437-445`) so padded zeros are not read back as un-ramped `Source::Media` (e.g. tag padded regions or handle pad transitions through `Fade` so both entry into silence and exit back into media ramp cleanly).
  - Fix `Fixed` trims (`ring.rs:862-873`) so discarding `queued - latency` frames triggers `fade.cut()` for the following read (just as `Stretch` skips do at `ring.rs:832-837`), preventing a hard phase discontinuity when playback jumps ahead.
- **Additive `bus::Live::stats()` (`rs/moq-audio/src/bus.rs`, `rs/moq-audio/src/ring.rs`)**:
  - Define `#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)] #[non_exhaustive] pub struct Stats` in `moq_audio::bus` with read-only counters for live channel health (`underruns`, `overflows` / `dropped_frames`, `padded_frames`, `trimmed_frames`, matching the naming style of `Played`).
  - Record producer-side overflow/pad counts on `Live::push` (from `ring::Push::Overflow` / `Push::Padded`) and consumer-side underrun/trim counts via relaxed atomics (or ring shared counters) so `Live::stats(&self) -> Stats` is lock-free and never blocks the mixer.
- **Verification**:
  - Add unit tests driving a 440 Hz sine wave through `Bus::live` across (1) underflow and recovery, (2) producer pad (`queued <= pad`), and (3) `Fixed` trim (`queued >= trim`), asserting bounded sample-to-sample step deltas (no hard clicks) on all three paths.
  - Add unit tests asserting accurate `bus::Live::stats()` increments on underflow, overflow, pad, and trim.
  - Run `just check` and `just api-diff --deny --changed=origin/main`.

Public API: additive (`moq_audio::bus::Live::stats(&self) -> Stats` and `#[non_exhaustive] pub struct moq_audio::bus::Stats`). Wire: none.

## Closes

- [#14159](https://github.com/moq-dev/moq/issues/14159)

## Related

- [Add bus::Driver::skip(frames) in moq-audio for O(1) timeline jumps](/quest/0.22.x/audio-bus-driver-skip.md) - also modifies `rs/moq-audio/src/bus.rs`
