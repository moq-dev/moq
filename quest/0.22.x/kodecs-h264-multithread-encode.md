# [S] Encode H.264 on multiple threads with kodecs-h264

## Goal

`moq-video`'s `kodecs-h264` encoder configures `kodecs_h264::encode::Config::threads` from picture size and frame rate, capped by `std::thread::available_parallelism()`, once `kodecs-h264` `0.6.0` is published, and updates its slow-encode warning to reflect what remains to try.

Non-goals: adding a public thread-count setting to `moq-video`'s encoder config, or changing the `openh264` backend.

## Plan

Context: `Cargo.toml:123` currently depends on `kodecs-h264 = { version = "0.5.1", default-features = false }`, and `KodecsH264::new` (`rs/moq-video/src/encode/backend/kodecs_h264.rs:48-50`) leaves the encoder single-threaded. Upstream [moq-dev/kodecs#483](https://github.com/moq-dev/kodecs/pull/483) added `pub threads: NonZeroUsize` (default 1, byte-identical output across thread counts) to `kodecs_h264::encode::Config`, queued for `kodecs-h264` `0.6.0` in [moq-dev/kodecs#471](https://github.com/moq-dev/kodecs/pull/471).

Settled decision (maintainer): choose the thread count from picture size times frame rate, capped by `std::thread::available_parallelism()` (for example 1 thread for 720p30 and 2 for 1080p30, scaling up for larger or higher-rate streams), rather than unconditionally using `available_parallelism()`, because a publisher may run several encoders concurrently.

- Bump `kodecs-h264` to `0.6.0` in `Cargo.toml` (and update `Cargo.lock`).
- Add a pure helper in `rs/moq-video/src/encode/backend/kodecs_h264.rs` that computes `NonZeroUsize` threads from `(width, height, framerate, available_parallelism)` based on pixel rate (pixels per second) capped by `available_parallelism`, falling back to 1 if `available_parallelism()` fails, and assign `codec.threads` in `KodecsH264::new` (`rs/moq-video/src/encode/backend/kodecs_h264.rs:48-50`).
- Update the slow-encode warning in `KodecsH264::encode_timed` (`rs/moq-video/src/encode/backend/kodecs_h264.rs:94-103`) to log the active `threads` count and keep the actionable suggestions (smaller size, hardware encoder, or `openh264` feature).
- Keep this separate from [#13290](https://github.com/moq-dev/moq/issues/13290), which wires decoder `reorder` / `max_level` in `rs/moq-video/src/decode/backend/kodecs_h264.rs`.
- **Tests** (`rs/moq-video/src/encode/backend/kodecs_h264/test.rs`):
  - Unit tests covering chosen thread counts across picture sizes, frame rates, and `available_parallelism` caps (including 720p30 -> 1, 1080p30 -> 2, higher sizes/rates scaling up and clamping at available parallelism).
  - Test that encoding the same frame sequence with 1 thread and with N > 1 threads produces byte-identical access units.
  - Update `falling_behind_real_time_warns_once` (`rs/moq-video/src/encode/backend/kodecs_h264/test.rs:78-126`) for the updated warning fields and message.

Public API: none. Wire: none.

## Waiting

- moq-dev/kodecs: publish `kodecs-h264` `0.6.0` via [moq-dev/kodecs#471](https://github.com/moq-dev/kodecs/pull/471) (carrying merged [moq-dev/kodecs#483](https://github.com/moq-dev/kodecs/pull/483))

## Closes

- [#13308](https://github.com/moq-dev/moq/issues/13308)

## Related

- [#13290](https://github.com/moq-dev/moq/issues/13290) - separate decoder-side `kodecs-h264` reorder-depth work once `0.6.0` publishes
