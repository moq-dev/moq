# [L] Gateway and GStreamer tests stop waiting on real time

## Goal

Every `rs/moq-srt`, `rs/moq-rtsp`, `rs/moq-rtmp`, `rs/moq-webrtc` and `rs/moq-gst` test passes under strict `vango test`, except the seven the epic lists as running FFmpeg, which stay unchanged. On 2026-12-22, 87 failed on Linux.

## Plan

Follow the [epic's rules](/quest/0.22.0/strict-tests/README.md).

- **`moq-rtsp`** (24 failures, `src/client/test.rs`) and **`moq-srt`** (27, mostly `src/server/test.rs`, then `src/srt/test.rs`): both ends are ours. Run them on one `Manual` clock, await the packet, state change or close, and advance through keepalive, latency and retransmission timers.
- **`moq-rtmp`** (4, `src/server.rs` and `src/dial.rs`) and **`moq-webrtc`** (5 besides FFmpeg, in `src/tests.rs`, `src/tests/wire.rs`, `src/pacing_test.rs` and `src/server/whip.rs`): the same. The pacing tests should read the manual clock rather than measure elapsed time.
- **`moq-gst`** (25 in `src/source/imp/session_tests.rs`, 1 in `tests/element.rs`): the tests call a `block()` helper that sleeps, and synced sinks wait on GStreamer's system clock. Give each pipeline a `gst_check::TestClock`, as some of these tests already do, and replace `block()` with a pad probe, bus message or signal sent over a channel. Session timers run on the crate's `RUNTIME`, so tests need a way to give it a manual clock. Advance that clock past `TEST_HEALTHY` in the reconnect tests, and process the `TestClock`'s pending waits as `rendered` does, or a synced sink never finishes.
- **macOS**: 15 `tests/element.rs` cases and some in `src/sink/imp.rs` also fail there.

Public API: none. Wire: none.

## Related

- [RTSP replay clock](/quest/0.22.0/rtsp-replay-clock.md) - changes the clock some `moq-rtsp` tests cover
