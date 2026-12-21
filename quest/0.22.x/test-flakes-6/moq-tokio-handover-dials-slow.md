# [S] Speed up moq-tokio handover dials klaw liveness exploration

## Goal

Measure `moq-tokio`'s `connection::handover::dials` `klaw` exploration and bring it well under `nextest`'s 60 s slow threshold under full-CI load, keeping all liveness properties, state coverage, and the existing `nextest` threshold.

## Plan

Imported 2026-12-20 from [#12645](https://github.com/moq-dev/moq/issues/12645).

Observed: `connection::handover::dials` (`rs/moq-tokio/src/connection/handover.rs`, calling `check(Restart::Redial, true)`) ran in 61.321 s during full local `just ci` on x86_64 Linux, crossing `nextest`'s 60 s slow threshold.

Steps:
- Measure `just rs test -p moq-tokio --lib -E "test(connection::handover::dials)"` both isolated and under full-suite load, inspecting `klaw` exploration stats (reachable states, transitions, and liveness/SCC cost).
- Identify what drives the search cost in `Connection` (`rs/moq-tokio/src/connection/handover.rs`) and `moq_net::reconnect::model::Model::new(Restart::Redial, true)` (such as redundant unnormalized fields, symmetry, or per-step allocations) and cut the cost structurally without dropping `HandoverCompletes` / `RestartCompletes`, `witnesses`, or coverage.
- Keep `nextest`'s slow threshold unchanged and record before/after timings in PR validation.

Public API: none. Wire: none.

## Closes

- [#12645](https://github.com/moq-dev/moq/issues/12645)
