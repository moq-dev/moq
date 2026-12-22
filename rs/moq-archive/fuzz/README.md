# Fuzzing moq-archive

Coverage-guided fuzzing of what a consumer decodes from the store: object tables, `end`
markers, and the key segments it lists.

```bash
cargo install --locked cargo-fuzz
just rs fuzz archive
```

Extra arguments pass through to libFuzzer, so `just rs fuzz archive -- -max_total_time=300`
bounds a run. Nightly's weekly `fuzz` suite runs it for five minutes, resumes from the previous
run's minimized corpus, and uploads failure inputs as workflow artifacts.

The target body is in `moq-archive`'s `fuzz` module (`src/fuzz.rs`), because the layout is
private, and so `just check` replays it on stable. `just rs fuzz` regenerates `fuzz/seeds/<target>/` from
`moq_archive::fuzz::seeds()` before each run. See
[moq-mux's README](../../moq-mux/fuzz/README.md) for the corpus layout and calling
`cargo fuzz` directly.

## Input framing

A selector byte, modulo 4, decodes the rest as an object of an untimed track (0), an object
of a timed track (1), an `end` marker (2), or a key segment (3).

## What the target asserts

Beyond "does not panic":

- An object that decodes encodes to one that decodes back the same, and its key, resume
  position, and weight are defined.
- An `end` marker that decodes encodes to one that decodes back the same.
- A key segment that parses as an object key or a track directory is the one that key or
  track encodes to, so no two segments name the same thing.

`refused/archive/` holds inputs out of the format's range, IDs past `ID_MAX` in an object or
`end` marker, which `fuzz::tests::refused` checks the target turns down.

## When something fails

Fix the bug, then commit the input under `regressions/archive/`, which
`fuzz::tests::regressions` replays as part of the normal test suite.
