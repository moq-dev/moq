# Fuzzing moq-msf

Coverage-guided fuzzing of the MSF catalog a subscriber reads from any publisher, in
either draft.

```bash
cargo install --locked cargo-fuzz
just rs fuzz msf
```

Extra arguments pass through to libFuzzer, so `just rs fuzz msf -- -max_total_time=300`
bounds a run. The Weekly workflow runs it for five minutes, resumes from the previous run's
minimized corpus, and uploads failure inputs as workflow artifacts.

## How it fits together

The target body is not in the shim in `fuzz/fuzz_targets/moq-msf/`; it is in `moq-msf`'s
`fuzz` module (`src/fuzz.rs`), so `just check` replays it on the pinned stable toolchain.
`just rs fuzz` regenerates `fuzz/seeds/msf/` from `moq_msf::fuzz::seeds()` before each run:
catalogs in both drafts with every track field, and `fixtures/catalog-names.json`. See
[moq-mux's README](../../moq-mux/fuzz/README.md) for the corpus layout and calling
`cargo fuzz` directly.

## What the target asserts

The input is catalog text. Beyond "does not panic", a catalog that parses serializes to
the newest draft, which parses back to the same catalog and serializes to the same text:
a relay or player that rewrites a catalog never changes what it says, except that
`maxGroupDuration` rounds up to a whole millisecond. `moq-mux`'s `catalog` target covers
reading the catalog track itself.

## When something fails

Fix the bug, then commit the input under `regressions/msf/`, which
`fuzz::tests::regressions` replays as part of the normal test suite. A catalog
JavaScript accepts, refuses, or converts differently also goes into
`../fixtures/catalog-parity.json`, which `moq-mux` (`catalog/msf/consumer/test/parity.rs`)
and `js/watch/src/msf.test.ts` both replay, from the wire to the hang catalog. It is not a
seed: many of its cases are refused, and every seed must be accepted.
