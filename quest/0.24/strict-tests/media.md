# [L] Gateway and GStreamer tests stop waiting on real time

## Goal

Every `rs/moq-srt`, `rs/moq-rtsp`, `rs/moq-rtmp`, `rs/moq-webrtc` and `rs/moq-gst` test passes under strict `vango test`, except the seven the epic lists as running FFmpeg, which stay unchanged. On 2026-12-22, 87 failed on Linux.

## Plan

Follow the [epic's rules](/quest/0.24/strict-tests/README.md).

- **`moq-rtsp`** (24 failures, `src/client/test.rs`): both ends are ours. Run them on one `Manual` clock, await the packet, state change or close, and advance through keepalive and latency timers.
- **`moq-srt`** (27 then): its SRT-to-SRT tests have since moved onto the simulated network. Recount, and expect only the ones on a QUIC listener's real port (`srt_shares_the_quic_port`, `a_backlogged_shared_port_yields` and `src/server/test/uring.rs`) to be left.
- **`moq-rtmp`** (4, `src/server.rs` and `src/dial.rs`): the same.
- **`moq-webrtc`** (5 besides FFmpeg then): the tests that signal in process have since moved onto the simulated network. Recount, and expect only ones that signal over HTTP (`src/tests.rs` and its submodules) or need a real socket to be left.
- **`moq-gst`** (`src/source/imp/session_tests.rs`, and 1 in `tests/element.rs`): the session tests wait on what their pads saw, but the relay tests still call `outlast_healthy()`, which sleeps, and session timers run on the crate's `RUNTIME` on the host clock. Give tests a way to hand it a manual clock, advance that past `TEST_HEALTHY`, and process the `TestClock`'s pending waits as `rendered` does, or a synced sink never finishes.
- **macOS**: 15 `tests/element.rs` cases and some in `src/sink/imp/test.rs` also fail there.

Public API: none. Wire: none.
