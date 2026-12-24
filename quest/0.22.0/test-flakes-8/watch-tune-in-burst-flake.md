# [S] Fix intermittent failure in moq-watch a_wide_delay_observes_the_whole_tune_in_burst

## Goal

`media::tests::a_wide_delay_observes_the_whole_tune_in_burst` in `rs/moq-watch/src/media.rs` deterministically observes the 61-frame tune-in burst and queues its first picture without flaking (`playback ended before a picture: Ok(Ok(()))`), and any underlying race it exposes in `moq-watch` or its decode path is fixed.

Non-goals: masking the flake with retries, sleeps, timeouts, or looser assertions; reproducing the flake by loading the host CPU; changing public APIs or wire behavior.

## Plan

Imported 2026-12-23 from [moq-dev/moq#13295](https://github.com/moq-dev/moq/issues/13295).

### Observed failure and code context

- On `71e95944b7697fd1473867840b174e992f67d5c0` (and unchanged on `main` at `rs/moq-watch/src/media.rs:2989-3103`), `media::tests::a_wide_delay_observes_the_whole_tune_in_burst` failed once during a full `just check` on x86_64 Linux at `rs/moq-watch/src/media.rs:3076`:
  `playback ended before a picture: Ok(Ok(()))`
  while 201 isolated reruns passed (including 200/200 with `biased` polling `ended` first, ruling out unbiased `select!` picking `ended` over a simultaneous wake when a picture is already queued).
- The test calls `tokio::time::pause()`, encodes 61 frames (`0..=60`, timestamps `0..=1980 ms`, keyframe only on frame 0) into one finished group on a `hang::container::track_info` (`max_age = 30 s`) track, opens a real OS-thread `moq_video::decode::Sink` (OpenH264 via `rs/moq-video/src/decode/sink.rs` and `rs/moq-video/src/worker.rs`), spawns `Video::run(track, decoder)` (`rs/moq-watch/src/video/decode.rs:241-600`), waits for `schedule.due(last) == Some(landed + delay)`, and then waits for `media.video` to become non-empty.
- In `Video::play` (`rs/moq-watch/src/video/decode.rs:459-600`), `decode` inserts pictures into `self.frames` (`media.video`) at line `508` and never empties a non-empty queue (`pop_front` at line `490` only trims when `len >= MAX_FRAMES` before inserting). The only clear of `self.frames` is in `receive` at line `446` when `buffer.generation != before` (`Read::Gap` at line `425`, or keyframe eviction in `rs/moq-watch/src/buffer.rs:94-116`), and `decode` exits `Ok(())` only at lines `525` or `577` once `pending` is empty, `oldest` is `None`, `ended` is `true`, `generation` is `None`, and `closed` is `true`.
- Comments at `rs/moq-watch/src/media.rs:3004-3005` and `3071-3072` note that opening and driving the real OpenH264 decoder thread while Tokio's clock is paused can auto-advance paused time.

### Approach

1. **Reproduce deterministically by injecting delays, never by loading the host CPU**:
   - Inject controlled delays or synchronization gates into the decoder path (`Decoder::decode`, `Decoder::flush`, `Sink::open`, and/or `receive`/`decode` poll ordering) to reproduce the exact interleaving where `Video::run` returns `Ok(())` with `media.video` empty.
   - Check specifically whether paused-clock auto-advance triggers a `Read::Gap` / staleness skip, whether `Video::play`'s `receive`/`decode` tasks can finish cleanly without placing a picture, or whether `Openh264` (`rs/moq-video/src/decode/backend/openh264.rs`) drops or withholds output under that ordering.
2. **Fix the root cause**:
   - If the failure comes from a real race or bug in `Video::play`, `Buffer`, `moq_mux::container::Consumer`, or `moq_video::decode::Sink` / `Openh264`, fix it and add a deterministic unit regression test using a controlled `Decoder` (matching `Buffered` in `rs/moq-watch/src/video/decode.rs:647` and `Passthrough` in `rs/moq-watch/src/media.rs:1767`).
   - Remove the paused-clock vs off-runtime OS-thread race from `a_wide_delay_observes_the_whole_tune_in_burst`: drive paused-clock scheduling invariants against a deterministic `Decoder` (keeping any real OpenH264 decode smoke check off `tokio::time::pause()` or fully synchronized so host thread latency can never perturb paused-time state).
3. **Verification**:
   - Confirm the injected-delay reproducer fails before the fix and passes reliably after.
   - Run `quest gate cargo test -p moq-watch --features openh264 a_wide_delay_observes_the_whole_tune_in_burst` and full `just check`.

Public API: none. Wire: none.

## Closes

- [#13295](https://github.com/moq-dev/moq/issues/13295)
