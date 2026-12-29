# Fuzzing moq-json

Coverage-guided fuzzing of the JSON track decoders a subscriber runs on any publisher's
frames: snapshot (RFC 7396 merge patches), window, and stream.

```bash
cargo install --locked cargo-fuzz
just rs fuzz json
```

Extra arguments pass through to libFuzzer, so `just rs fuzz json -- -max_total_time=300`
bounds a run. The Weekly workflow runs it for five minutes, resumes from the previous run's
minimized corpus, and uploads failure inputs as workflow artifacts.

## How it fits together

The target body is not in the shim in `fuzz/fuzz_targets/moq-json/`; it is in `moq-json`'s
`fuzz` module (`src/fuzz.rs`), so `just check` replays it on the pinned stable toolchain.
`just rs fuzz` regenerates `fuzz/seeds/json/` from `moq_json::fuzz::seeds()` before each run:
what each encoder writes, and a late joiner's first group. See
[moq-mux's README](../../moq-mux/fuzz/README.md) for the corpus layout and calling
`cargo fuzz` directly.

## Input framing

A selector byte whose remainder modulo 4 picks the snapshot, window, or stream decoder, or
a snapshot with a 256-byte size limit, then the frames, separated by NUL, which JSON text
never contains. An empty frame starts a new group.

## What the target asserts

Beyond "does not panic":

- A snapshot decodes to what a reference RFC 7396 merge of its frames gives.
- A window's checkpoints, pushes and skips tile its range contiguously, a pop never removes more than it
  reported, and the range only moves forward.
- A value the stream encoder accepts decodes back the same.

## When something fails

Fix the bug, then commit the input under `regressions/json/`, which
`fuzz::tests::regressions` replays as part of the normal test suite. An input `js/json`
decodes differently also becomes a case both test suites replay.
