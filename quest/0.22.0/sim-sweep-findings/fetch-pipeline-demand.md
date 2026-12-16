# [S] Pipeline the first bounded subscription with late track discovery

## Goal

Ensure pending bounded-fetch demand is not missed by a late track registration while track info is unanswered, so both `fetch_pipeline` cases pass under random and PCT schedules with `KIO_SIM_PROBE=1`.

## Plan

Found by [moq-dev/moq#11648](https://github.com/moq-dev/moq/pull/11648). Both tests in `rs/moq-net/tests/integration/fetch_pipeline.rs` time out waiting for `SUBSCRIBE` under `KIO_SIM_PROBE=1`:
- `the_first_fetch_goes_out_with_the_info_request` (`fetch_pipeline.rs:143`, `random` seed `17703208038733032113`).
- `a_refused_info_fails_the_fetch_sent_with_it` (`fetch_pipeline.rs:171`, `random` seed `8637893864476434273`).

Steps:
- Trace pending bounded-fetch demand at each hop while the track info request is still unanswered, checking whether a late registration misses already-queued demand.
- Fix the missed handoff while preserving staged payload delivery and the refused-info failure outcome.
- Retain a deterministic regression and verify both cases pass under `random` and `pct` schedules with `KIO_SIM_PROBE=1`.

Public API: none. Wire: none.

## Closes

- [#12050](https://github.com/moq-dev/moq/issues/12050)
