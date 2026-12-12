# [S] Keep fuzz corpora and seeds in the fuzz/ harness

## Goal

Generated fuzz state (corpus, seeds, artifacts) lives under the root `fuzz/` package at cargo-fuzz's defaults (`fuzz/corpus/<target>`, `fuzz/seeds/<target>`), while `rs/<crate>/fuzz/` keeps only the README and the committed `regressions/` its tests replay.

## Plan

Recommended by the `/quest-review` tiebreaker on [moq-dev/moq#11315](https://github.com/moq-dev/moq/pull/11315), which moved the shims to `fuzz/fuzz_targets/<crate>/` but kept corpora and seeds per crate so Nightly's corpus caches survive.

- Decided 2026-12-11 (maintainer, `/quest-run`): ✅ move fuzz corpora and seeds into `fuzz/`, accepting a one-time Nightly corpus reset (rejected: keep them per crate). Call out the reset in the PR; corpora regrow from regenerated seeds.
- `sh/rs/fuzz.sh` passes `fuzz/corpus/$target` and `fuzz/seeds/$target`; the crate (from the shim's directory) only picks the `fuzz-seeds` example's manifest.
- Nightly's "Locate corpus" step goes away: the cache path becomes `fuzz/corpus/${{ matrix.target }}`, and its renamed-crate caveat with it.
- Replace the eight `rs/<crate>/fuzz/.gitignore` files with `corpus` and `seeds` in `fuzz/.gitignore`; update the READMEs and `sh/gh/nightly.test.py`'s `FuzzTest` fixture.
