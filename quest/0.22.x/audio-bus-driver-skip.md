# [M] Add bus::Driver::skip(frames) in moq-audio for O(1) timeline jumps

## Goal

Add an explicit additive `pub fn skip(&mut self, frames: u64)` on `moq_audio::bus::Driver` that advances the bus timeline by `frames` in O(1) time and memory without allocating `frames * channels` buffers or publishing silent blocks, so clock-driven callers (such as `moq-dev/studio` after host sleep/suspend or a long scheduler stall) can jump across discontinuities without OOMing or drifting the audio timeline behind video.

Non-goals: handling large jumps implicitly inside `Driver::advance`, changing `Driver::advance`'s signature or behavior for normal periods, or adding FFI bindings here (tracked in [ffi-surfaces-and-aec.md](/quest/0.24/mobile-sdk/ffi-surfaces-and-aec.md)).

## Plan

Decided 2026-12-25 (maintainer, `/quest-import` of [moq-dev/moq#14076](https://github.com/moq-dev/moq/issues/14076)): ✅ add explicit additive `bus::Driver::skip(frames: u64)` in `moq-audio` (rejected: handling large jumps implicitly inside `advance`).

Verified state on `main`:
- `rs/moq-audio/src/bus.rs:171-200, 217-281`: `Dry` tracks underrun spells; `Queue` has three variants: `Live(Box<ring::Consumer>)`, `Positioned(VecDeque<f32>)`, and `Stretched(Box<Stretching>)` (whose `origin` and `start` track bus position relative to the 32-bit ring clock).
- `rs/moq-audio/src/bus.rs:285-336, 832-910`: each `Source` holds two `Lane`s with `delay: VecDeque<f32>` (bounded by `MAX_DELAY`), and `Source::closed()` retains a closed source until its delay lines finish playing out.
- `rs/moq-audio/src/bus.rs:722-805`: `Driver::advance(&mut self, frames: usize)` allocates `samples = frames * channels` in taps, mixes, and mix-minuses, publishes blocks to each output history, retains non-closed sources, increments `*position`, and publishes the new position to `self.inner.advanced`.

Implementation guidance:
- Add `pub fn skip(&mut self, frames: u64)` on `moq_audio::bus::Driver` (`rs/moq-audio/src/bus.rs`), returning immediately when `frames == 0`.
- Specify and implement exact O(1) (bounded by already-buffered samples, never by `frames`) semantics under `mixer.lock()`:
  - **Live channels (`Queue::Live`)**: discard up to `frames` worth of queued samples from the ring consumer (draining the ring if `frames` exceeds what is queued) without allocating a `frames`-sized buffer.
  - **Positioned channels (`Queue::Positioned`)**: drain up to `frames * channels` samples from the front of the `VecDeque` (clearing it when `frames * channels >= queue.len()`).
  - **Stretched channels (`Queue::Stretched`)**: advance `position` past the skipped range, discarding any ring audio that falls before `new_position` and re-anchoring `stretching.origin` / `stretching.start` cleanly so the 32-bit ring clock never wraps or drifts on arbitrarily large `u64` jumps.
  - **Underrun accounting (`Dry`)**: skipping is a timeline jump, not an audio dropout; do NOT increment `dry.underruns`, and when a skip empties a `started` channel, mark the spell as already running (`dry.spell = true`, or otherwise suppress the first short read) until the next real audio is written/read so the first `advance()` before the writer catches up does not record a spurious underrun.
  - **Delay lines (`Lane.delay`) and closed sources**: advance each lane's delay line by `frames` frames (draining up to `frames * channels` samples and zero-filling/clearing when `frames` exceeds the held delay; freeing empty/silent delay lines), then run `sources.retain(|_, source| !source.closed())` so closed sources whose delay lines were skipped past are dropped immediately.
  - **Outputs and reader visibility**: publish NO silent blocks to mixes, mix-minuses, or taps (and allocate no output buffers), so downstream `Reader`s naturally observe the `block.position` jump on the next `advance()` call.
  - **Position and `advanced` waiters**: update `*position` (checked/saturating cleanly against overflow) and publish the new `position` to `self.inner.advanced` after releasing `mixer` so `Driver::position()` and any waiters on `advanced` wake with the new position.
- **Verification**:
  - Add unit tests covering `skip(0)`, small skips, huge skips (e.g. 1 hour+ at 48 kHz) proving O(1) memory/no allocation, underrun non-counting, closed-source delay-line drainage, `advanced` waiter wakeups, and downstream reader `block.position` jump visibility.
  - Add a differential test comparing `skip(N)` followed by `advance(k)` against chunked `advance(...)` over the same `N` frames (checking subsequent mixed audio, delay-line output, stretched-channel alignment, and closed-source retention across `Live`, `Positioned`, and `Stretched` channels).

Public API: additive (`moq_audio::bus::Driver::skip(&mut self, frames: u64)`). Wire: none.

## Closes

- [#14076](https://github.com/moq-dev/moq/issues/14076)

## Related

- [Expose zero-copy GPU surfaces and moq-audio AEC/bus in moq-ffi](/quest/0.24/mobile-sdk/ffi-surfaces-and-aec.md) - future FFI exposure of `moq-audio` bus APIs
