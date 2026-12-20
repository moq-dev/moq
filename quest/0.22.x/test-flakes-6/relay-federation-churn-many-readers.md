# [S] Fix moq-relay federation churn_many_readers deterministic seed failure

## Goal

Eliminate the deterministic `viewer0 read nothing` failure in `moq-relay`'s `federation::churn::churn_many_readers` on both reported simulation seeds (`2044378211076093401` and `10849876564467951292`) and pin the underlying invariant with a regression test.

Non-goals: raising `WINDOW`, adding retries, or weakening `settle`'s progress assertions in `rs/moq-relay/tests/integration/federation/churn.rs`.

## Plan

Imported 2026-12-17 from [moq-dev/moq#12362](https://github.com/moq-dev/moq/issues/12362) (observed in `just ci` on [PR #12350](https://github.com/moq-dev/moq/pull/12350) and [PR #12169](https://github.com/moq-dev/moq/pull/12169), reproducing deterministically on `main`). Follows the [epic rules](/quest/0.22.x/test-flakes-6/README.md).

Deterministic repros:
- `KIO_SIM_SEED=2044378211076093401 KIO_SIM_SCHEDULE=fifo KIO_SIM_PROBE=0 cargo nextest run -p moq-relay --features test-support --test integration churn_many_readers` -> panics at `rs/moq-relay/tests/integration/federation/churn.rs:262`: `1 broadcasts, 8 readers, Uplink cycle 1: viewer0 read nothing`.
- `KIO_SIM_SEED=10849876564467951292 KIO_SIM_SCHEDULE=fifo KIO_SIM_PROBE=0 cargo nextest run -p moq-relay --features test-support --test integration churn_many_readers` -> panics identically on `1 broadcasts, 8 readers, Uplink cycle 2: viewer0 read nothing`.

Approach:
- Reproduce both seeds deterministically under `kio`'s simulator and trace why `viewer0` stops receiving groups after an uplink outage/redial cycle (`federation/churn.rs:221-268`) while the mesh is expected to settle within `WINDOW = 2s`.
- Fix the root cause in `moq-relay` / `moq-net` federation route recovery or test synchronization (without raising `WINDOW` or adding retries) and verify whether it also violates a route/resubscription invariant in `moq-net`.
- Pin the root-cause invariant with a focused deterministic regression test and confirm both reported seeds plus a sweep of additional seeds pass cleanly.

Public API: none. Wire: none.

## Closes

- [#12362](https://github.com/moq-dev/moq/issues/12362)
