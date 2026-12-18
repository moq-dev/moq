# Fuzzing moq-rtsp

Coverage-guided fuzzing of what an RTSP camera sends the ingest after PLAY: the RTP and RTCP
on each interleaved channel, which the client depacketizes, times, and publishes.

```bash
cargo install --locked cargo-fuzz
just rs fuzz rtsp
```

Extra arguments pass through to libFuzzer, so `just rs fuzz rtsp -- -max_total_time=300`
bounds a run. The Weekly workflow runs it for fifteen minutes, resumes from the previous
run's minimized corpus, and uploads failure inputs as workflow artifacts.

## How it fits together

The target body is not in the shim in `fuzz/fuzz_targets/moq-rtsp/`; it is in `moq-rtsp`'s
`fuzz` module (`src/fuzz.rs`, and `src/client/fuzz.rs` for the client's private settings),
so `just check` replays it on the pinned stable toolchain. Each input binds the crate's
scripted camera (`fake`, behind `test-support`) on loopback and pulls it with the real
client, on host time. `just rs fuzz` regenerates `fuzz/seeds/rtsp/` from
`moq_rtsp::fuzz::seeds()` before each run: a session per presentation that starts on a
keyframe. See [moq-mux's README](../../moq-mux/fuzz/README.md) for the corpus layout and
calling `cargo fuzz` directly.

## What the target asserts

The framing is documented on `moq_rtsp::fuzz::rtsp`. Beyond "does not panic":

- The pull ends once the camera hangs up.
- Every rendition the catalog lists is a track the broadcast publishes.

## Left out

The RTSP responses and the DESCRIBE body come from the scripted camera, so retina's RTSP
message parser and its SDP handling are not mutated here. retina fuzzes its message parsing
and its H.264 and H.265 depacketizers upstream; its AAC depacketizer is reached here. A
camera's hostile SDP is the gap, tracked in
[#12389](https://github.com/moq-dev/moq/issues/12389).

## When something fails

Fix the bug, then commit the input under `regressions/rtsp/`, which
`fuzz::tests::regressions` replays as part of the normal test suite.
