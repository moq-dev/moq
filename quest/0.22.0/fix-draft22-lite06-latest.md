# [M] Fix latest reader getting older group past a draft-22 to lite-06 relay

## Goal

Ensure a `Range::from(Start::LATEST)` subscription sharing a consumer with a retained bounded `0..=1` subscriber on a finished track across a `moq-transport-22` -> `moq-lite-06` relay delivers only the latest group (`3`), with Rust and `js/net` parity and regression coverage.

## Plan

Found as a follow-up to [moq-dev/moq#14614](https://github.com/moq-dev/moq/pull/14614) (`06150b3`). This is distinct from closed `#14422` (which dropped the live-edge reader before an independent history read) and distinct from merged [moq-dev/moq#14550](https://github.com/moq-dev/moq/pull/14550) (which fixed proven-empty FETCH-tail accounting). `rs/moq-net/tests/integration/history_after_live.rs:260-296` (`a_wider_reader_beside_an_empty_bounded_one_gets_the_track`) currently tests only an empty `0..FIRST` bounded range (`keys(0..FIRST)`), not a non-empty bounded `0..=1` range held alive beside `LATEST`.

Reproduction (using `Chain` in `rs/moq-net/tests/integration/history_after_live.rs` over `["moq-transport-22", "moq-lite-06"]`):

1. Publish a finished track with 4 groups (`0` through `3`).
2. Subscribe to a bounded range covering groups `0` and `1`, drain it, and keep that subscriber alive.
3. From the same consumer, read `Range::from(Start::LATEST)`, then `Range::ALL`.
- Expected: `LATEST` delivers only group `3`; `ALL` delivers all four (`0..=3`).
- Observed on `#14614`: `LATEST` delivered groups `1` and `3`, then `ALL` delivered `0..=3`.

Steps:

1. **Re-verify on current `main`**: recent fixes ([moq-dev/moq#14550](https://github.com/moq-dev/moq/pull/14550), [moq-dev/moq#14592](https://github.com/moq-dev/moq/pull/14592), [moq-dev/moq#14646](https://github.com/moq-dev/moq/pull/14646)) have landed since `#14614`. Reproduce the exact 4-group `["moq-transport-22", "moq-lite-06"]` case on `main` first. If already fixed, identify the fixing commit and still land the missing regression tests in Rust and `js/net`.
2. **Trace and fix root cause**: if it reproduces, capture per-hop traces of requested bounds, settled bounds, final/announced group, retained copy/feed state, and delivered group keys across the `moq-transport-22` -> `moq-lite-06` relay boundary to identify why the retained `0..=1` reader leaks group `1` into `Start::LATEST`, and fix it in `rs/moq-net`.
3. **Rust / JS parity**: check `js/net` against the same reproduction and mirror any fix needed in `js/net` per `AGENTS.md`.
4. **Regression coverage and validation**: add deterministic regression tests in both `rs/moq-net/tests/integration/history_after_live.rs` and `js/net/src/history_after_live.test.ts` covering the retained bounded `0..=1` subscriber + `LATEST` + `ALL` scenario across controls (direct, single hops, `moq-transport-22 -> moq-lite-06`, reverse chain, without retained bounded reader, and separate consumers). Run `just rs fast moq-net history_after_live`, `just js fast net history_after_live`, and `just test interop --all` if wire behavior changes.

Public API: none. Wire: none.

## Closes

- [#14629](https://github.com/moq-dev/moq/issues/14629)
