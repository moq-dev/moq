# Fuzzing moq-rtmp

Coverage-guided fuzzing of the RTMP gateway's own glue around `kodecs-rtmp`, which fuzzes
its handshake, chunk stream, AMF0, and session state machines itself:

- `rtmp_publish`: a hostile encoder's side of a connection, handshake included, against
  `Request::handshake` and `Publish::accept` on kio's simulated clock. Its audio and video
  messages are re-wrapped as FLV tags into moq-mux's importer, and script data is counted
  and dropped, until it hangs up.
- `rtmp_tags`: FLV bytes split back into tags by `TagReader`, as the play path forwards an
  export to a player.
- `rtmp_receive`: the ingest rate limiter's token bucket, driven by cap changes, elapsed
  time, and reads.

```bash
cargo install --locked cargo-fuzz
just rs fuzz rtmp_publish
```

Extra arguments pass through to libFuzzer, so `just rs fuzz rtmp_publish -- -max_total_time=300`
bounds a run. Nightly's weekly `fuzz` suite runs `rtmp_publish` for fifteen minutes and the others
for five, resumes from the previous run's minimized corpus, and uploads failure inputs as
workflow artifacts.

## How it fits together

The target bodies are not in the shims in `fuzz/fuzz_targets/moq-rtmp/`; they are in
`moq-rtmp`'s `fuzz` module (`src/fuzz.rs`, and `src/receive.rs` for the bucket), so
`just check` replays them on the pinned stable toolchain under moq-mux's heap bound.

`just rs fuzz` regenerates `fuzz/seeds/<target>/` from `moq_rtmp::fuzz::seeds()` before
each run: the publishers pinned in [`publishers/`](publishers/README.md) (an ffmpeg
capture and a scripted enhanced-RTMP client) for `rtmp_publish`, framed tags for `rtmp_tags`, and a fast and a
slow cap for `rtmp_receive`. See [moq-mux's README](../../moq-mux/fuzz/README.md) for the
corpus layout and calling `cargo fuzz` directly.

## Input framing

- `rtmp_publish`: a split byte, then the encoder's bytes, written in reads of up to
  `split * 16` bytes a millisecond apart, or all at once when it is zero.
- `rtmp_tags`: a selector byte whose upper seven bits size the reads. An even selector
  feeds the rest as an FLV stream; an odd one reads it as messages (a tag type, a
  big-endian `u32` timestamp, a big-endian `u16` length, the body) and frames them.
- `rtmp_receive`: five-byte operations, an operation byte and a big-endian `u32`. The low
  two bits pick a new cap (its burst `1 << (op >> 2)` microseconds), elapsed time, or a read.

## What the targets assert

Beyond "does not panic" and moq-mux's bound on heap traffic per input byte:

- `rtmp_tags` reads back exactly the messages it framed, whatever the read sizes, and
  never more body bytes than it was given.
- `rtmp_receive` never holds credit beyond the burst, and the wait it asks for earns the
  read target exactly: no sooner, and not a nanosecond later than needed.

## When something fails

Fix the bug, then commit the input under `regressions/<target>/`, which
`fuzz::tests::regressions` replays as part of the normal test suite.
