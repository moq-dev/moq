# Fuzzing hang

Coverage-guided fuzzing of the hang catalog a subscriber decodes from any publisher.

```bash
cargo install --locked cargo-fuzz
just rs fuzz hang
```

Extra arguments pass through to libFuzzer, so `just rs fuzz hang -- -max_total_time=300`
bounds a run. Nightly's weekly `fuzz` suite runs it for five minutes, resumes from the previous run's
minimized corpus, and uploads failure inputs as workflow artifacts.

## How it fits together

The target body is not in the shim in `fuzz/fuzz_targets/hang/`; it is in `hang`'s `fuzz`
module (`src/fuzz.rs`), so `just check` replays it on the pinned stable toolchain.
`just rs fuzz` regenerates `fuzz/seeds/hang/` from `hang::fuzz::seeds()` before each run:
the catalog fixtures `js/hang` shares, every parity case it decodes included. See
[moq-mux's README](../../moq-mux/fuzz/README.md) for the corpus layout and calling
`cargo fuzz` directly.

## What the target asserts

The input is catalog JSON. Beyond "does not panic", a catalog that decodes encodes to text
that decodes to the same catalog, less the entries it skipped for a newer draft, and
encodes to the same text again: a relay or player that rewrites a catalog never changes
what it says. `moq-mux`'s `catalog` target covers reading the catalog track itself.

## When something fails

Fix the bug, then commit the input under `regressions/hang/`, which
`fuzz::tests::regressions` replays as part of the normal test suite. An input `js/hang`
decodes differently also goes into `../fixtures/catalog-parity.json`, which both replay.
