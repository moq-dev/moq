# Fuzzing moq-srt

Coverage-guided fuzzing of what an SRT caller sends the gateway: the stream id it names its
resource with before anything authenticates it, then the MPEG-TS payloads it publishes,
through every ingest mode.

```bash
cargo install --locked cargo-fuzz
just rs fuzz srt
```

Extra arguments pass through to libFuzzer, so `just rs fuzz srt -- -max_total_time=300`
bounds a run. Nightly's weekly `fuzz` suite runs it for fifteen minutes, resumes from the previous
run's minimized corpus, and uploads failure inputs as workflow artifacts.

## How it fits together

The target body is not in the shim in `fuzz/fuzz_targets/moq-srt/`; it is in `moq-srt`'s
`fuzz` module (`src/fuzz.rs`), so `just check` replays it on the pinned stable toolchain.
`moq_srt::fuzz::srt` runs under `moq_mux::fuzz::run`, which bounds the heap an input allocates; the shim
and the crate's test binary both register moq-mux's counting allocator, so `just check`
enforces the bound on every seed and regression too. `just rs fuzz` regenerates `fuzz/seeds/srt/` from
`moq_srt::fuzz::seeds()` before each run: moq-mux's TS captures and a two-program
multiplex through each mode, named by plain and access-control stream ids. See
[moq-mux's README](../../moq-mux/fuzz/README.md) for the corpus layout and calling
`cargo fuzz` directly.

kodecs-srt parses the SRT packets and handshake and fuzzes them upstream, and moq-mux's
`ts` target covers the demuxer alone; this target covers what moq-srt adds on top: the
stream id, passthrough, republishing a changed source, and splitting programs.

## What the target asserts

A selector byte picks passthrough, one program refusing a multiplex, a numbered program,
or every program, and whether the listener has a default resource; then the stream id, then
each payload with its send time. Beyond "does not panic":

- A stream id names a non-empty resource or none.
- Each broadcast the ingest announces, while publishing or as finishing flushes it, has its
  catalog out, so a viewer it reaches can read it.
- The heap stays within `moq_mux::fuzz::run`'s bound.

## When something fails

Fix the bug, then commit the input under `regressions/srt/`, which
`fuzz::tests::regressions` replays as part of the normal test suite.
