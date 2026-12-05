# Fuzzing moq-loc

Coverage-guided fuzzing of the LOC frame decoder a subscriber runs on every frame.

```bash
cargo install --locked cargo-fuzz
just rs fuzz loc
```

Extra arguments pass through to libFuzzer, so `just rs fuzz loc -- -max_total_time=300`
bounds a run. The Nightly workflow runs it for five minutes, resumes from the previous
run's minimized corpus, and uploads failure inputs as workflow artifacts.

The target body is in `moq-loc`'s `fuzz` module (`src/fuzz.rs`), so `just check` replays
it on stable, and `just rs fuzz` regenerates `seeds/` from `moq_loc::fuzz::seeds()` before
each run. See [moq-mux's README](../../moq-mux/fuzz/README.md) for the corpus layout and
calling `cargo fuzz` directly.

## What the target asserts

The input is one frame. Beyond "does not panic", a frame that decodes encodes to one that
decodes to the same timestamp, timescale, and payload.

## When something fails

Fix the bug, then commit the input under `regressions/loc/`, which
`fuzz::tests::regressions` replays as part of the normal test suite.
