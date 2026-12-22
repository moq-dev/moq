# Fuzzing moq-rtsp

Coverage-guided fuzzing of what an RTSP camera sends the ingest. Two targets:

- `rtsp`: the RTP and RTCP on each interleaved channel after PLAY, which the client
  depacketizes, times, and publishes.
- `rtsp_describe`: the same, behind a DESCRIBE SDP body and SETUP and PLAY response headers
  the input writes too, so a camera's hostile presentation reaches retina's SDP handling and
  the client's track selection.

```bash
cargo install --locked cargo-fuzz
just rs fuzz rtsp
just rs fuzz rtsp_describe
```

Extra arguments pass through to libFuzzer, so `just rs fuzz rtsp -- -max_total_time=300`
bounds a run. Nightly's weekly `fuzz` suite runs each for fifteen minutes, resumes from the previous
run's minimized corpus, and uploads failure inputs as workflow artifacts.

## How it fits together

The target body is not in the shim in `fuzz/fuzz_targets/moq-rtsp/`; it is in `moq-rtsp`'s
`fuzz` module (`src/fuzz.rs`, and `src/client/fuzz.rs` for the client's private settings),
so `just check` replays it on the pinned stable toolchain. Each input binds the crate's
scripted camera (`fake`, behind `test-support`) on loopback and pulls it with the real
client, on host time. `just rs fuzz` regenerates `fuzz/seeds/rtsp/` from
`moq_rtsp::fuzz::seeds()` before each run: a session per presentation that starts on a
keyframe, and for `rtsp_describe` the scripted camera's own responses ahead of it. See [moq-mux's README](../../moq-mux/fuzz/README.md) for the corpus layout and
calling `cargo fuzz` directly.

## What the target asserts

The framing is documented on `moq_rtsp::fuzz::rtsp` and `moq_rtsp::fuzz::rtsp_describe`.
Beyond "does not panic":

- The pull ends once the camera hangs up, or, for `rtsp_describe`, once its one-second
  timeout passes on a response that leaves the client waiting.
- Every rendition the catalog lists is a track the broadcast publishes.

## Left out

retina's RTSP message parser is reached only through the response headers. The status lines,
each `CSeq`, and DESCRIBE's `Content-Base`, `Content-Type`, and `Content-Length` stay the
scripted camera's, though SETUP and PLAY may carry any further headers the input writes. retina
fuzzes its message parsing and its H.264 and H.265 depacketizers upstream; its AAC
depacketizer is reached here.

## When something fails

Fix the bug, then commit the input under `regressions/<target>/`, which
`fuzz::tests::regressions` replays as part of the normal test suite.
