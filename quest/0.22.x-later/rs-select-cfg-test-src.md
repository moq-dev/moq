# [S] Classify cfg(test)-only files under src/ as test targets in sh/rs/select.sh

## Goal

`sh/rs/select.sh` classifies `rs/<crate>/src/` files reached solely through `#[cfg(test)]` `mod` declarations as test-only changes for that crate (failing safe to library selection when unsure), avoiding reverse-dependent rebuilds and test runs on test-only edits.

Non-goals: filename-based regex heuristics (which risk under-selecting files compiled under `test-support` or `fuzz` features).

## Plan

Imported 2026-12-06 from [moq-dev/moq#10890](https://github.com/moq-dev/moq/issues/10890) (follow-up to [moq-dev/moq#10872](https://github.com/moq-dev/moq/pull/10872)).

Verified on `main`: `sh/rs/select.sh:73-85` only classifies `rs/<crate>/(benches|tests|examples)/.*` as crate-local `targets`, seeding all reverse dependents for any file under `rs/<crate>/src/`, including `#[cfg(test)]` test modules split out of `moq-net`.

Steps:
- Walk `mod` declarations from each crate's non-test root (`src/lib.rs`, `src/main.rs`, `src/bin/*.rs`) to identify files reachable ONLY via `#[cfg(test)]` or `#[cfg(all(test, ...))]` edges (and never via `include!`, non-test `#[path]`, or non-test features like `test-support`/`fuzz`), defaulting conservatively to library-seed whenever uncertain.
- Add unit tests in `sh/rs/select.test.py` proving: (a) a pure `#[cfg(test)]` module under `src/` selects only that crate's own tests, and (b) a file also included under a non-test feature or unknown macro still selects reverse dependents.

Public API: none. Wire: none.

## Closes

- [#10890](https://github.com/moq-dev/moq/issues/10890)

## Related

- [Keep proof-only edits from rebuilding Rust dependents in the merge queue](/quest/m4/rs-select-non-build-paths.md) - also edits `sh/rs/select.sh` and `sh/rs/select.test.py`
