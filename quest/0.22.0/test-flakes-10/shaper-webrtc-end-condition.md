# [S] Finish WebRTC shaper test promptly under audio queue drops

## Goal

`a_webrtc_session_crosses_the_shaper_both_ways` in `rs/moq-shaper/tests/webrtc.rs` finishes promptly regardless of how many unresent Opus audio frames the overflowing queue drops, instead of stalling until the 30 s deadline, while still proving media crossed the shaper both ways.

## Plan

`rs/moq-shaper/tests/webrtc.rs:93-105` currently gates loop exit on `landed(audio, AUDIO_FRAMES)` and `landed(video, VIDEO_FRAMES)` requiring `got >= frames * 9 / 10`. Because H.264 is resent on NACK while Opus audio is not, any run where the overflowing queue drops more than 10% of the 50 audio frames can never reach `45` and hangs until the 30 s deadline. Meanwhile, the report assertions at `rs/moq-shaper/tests/webrtc.rs:128-137` already verify `bytes >= MEDIA_BYTES`, `delayed > 0`, `throttled > 0`, and `overflowed > 0` in both directions because `Counters::bytes` (`rs/moq-shaper/src/lib.rs:442-444,990`) counts datagrams received by the shaper before queue drops.

1. **Fix the exit condition (`rs/moq-shaper/tests/webrtc.rs:93-105`)**:
   - Replace the `>= frames * 9 / 10` threshold with checking that `writes.done()`, each peer received some frames (`> 0`) of each media kind (`audio` and `video`), and the 200 ms settle window (`now > writes.last.saturating_add(Duration::from_millis(200))`) has elapsed.
   - Keep the existing `bytes >= MEDIA_BYTES`, `delayed > 0`, `throttled > 0`, and `overflowed > 0` report assertions (`rs/moq-shaper/tests/webrtc.rs:128-137`) to verify all media crossed the shaper in both directions.
2. **Add a deterministic high-audio-loss test case (`rs/moq-shaper/tests/webrtc.rs`)**:
   - Add a test case exercising deterministic >10% audio loss through the shaper so the old 9/10 gate would hang, proving the test finishes promptly while still verifying bidirectional media delivery and shaper counters.
3. **Verify**: run `cargo nextest run -p moq-shaper` and `just check`.

Public API: none. Wire: none.

## Closes

- [#14135](https://github.com/moq-dev/moq/issues/14135)
