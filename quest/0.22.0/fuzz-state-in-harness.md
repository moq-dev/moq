# [S] Keep fuzz corpora and seeds in the fuzz/ harness

## Goal

Generated fuzz state (corpus, seeds, artifacts) lives under the root `fuzz/` package at cargo-fuzz's defaults (`fuzz/corpus/<target>`, `fuzz/seeds/<target>`), while `rs/<crate>/fuzz/` keeps only the README and the committed `regressions/` its tests replay.

## Plan

Recommended by the `/quest-review` tiebreaker on [moq-dev/moq#11315](https://github.com/moq-dev/moq/pull/11315), which moved the shims to `fuzz/fuzz_targets/<crate>/` but kept corpora and seeds per crate so Nightly's corpus caches survive.

- `sh/rs/fuzz.sh` passes `fuzz/corpus/$target` and `fuzz/seeds/$target`; the crate (from the shim's directory) only picks the `fuzz-seeds` example's manifest.
- Nightly's "Locate corpus" step goes away: the cache path becomes `fuzz/corpus/${{ matrix.target }}`, and its renamed-crate caveat with it.
- Replace the eight `rs/<crate>/fuzz/.gitignore` files with `corpus` and `seeds` in `fuzz/.gitignore`; update the READMEs and `sh/gh/nightly.test.py`'s `FuzzTest` fixture.

## Waiting

- Maintainer: Move fuzz corpora and seeds into `fuzz/`? It removes the shim-to-crate corpus lookup duplicated in `sh/rs/fuzz.sh` and Nightly, and eight `.gitignore` files, but the cache path change restarts every Nightly corpus once.
  - Move them (Recommended) - one place for generated state; corpora regrow from regenerated seeds within a few weekly runs
  - Keep them per crate - no corpus reset; the duplicated lookup stays
