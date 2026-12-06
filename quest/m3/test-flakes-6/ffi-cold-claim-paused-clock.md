# [XS] moq-ffi: cold-claim tests must not use start_paused against moq-ffi-worker

## Goal

`moq-ffi`'s cold-claim and sibling-resolution tests in `rs/moq-ffi/src/test.rs`
never auto-advance a paused Tokio test clock past their 10 s timeout while
awaiting cross-thread wakes from `moq-ffi`'s global worker runtime, so
`datagrams_and_serve_do_not_settle_a_cold_claim` and its sibling tests pass
reliably under load.

Non-goals: raising `TIMEOUT` or adding retries.

## Plan

Auto-planned per [questline](/quest/README.md) from merge-queue flake
[moq-dev/moq#10800](https://github.com/moq-dev/moq/issues/10800) (culprit:
[moq-dev/moq#10737](https://github.com/moq-dev/moq/pull/10737), failed on
[run 47665143400](https://github.com/moq-dev/moq/actions/runs/47665143400)).

Guidance:

- Root cause verified in `rs/moq-ffi/src/test.rs:11780-11870`: the test runs
  under `#[tokio::test(start_paused = true)]` while `MoqOriginProducer::new`
  runs its `moq_net::origin::Driver` on `moq-ffi`'s separate multi-thread
  `RUNTIME` (`moq-ffi-worker`, `rs/moq-ffi/src/ffi.rs:93-118`), bouncing wakes
  through `spawn_blocking`. Whenever both tasks on the test runtime park before
  the cross-thread wake arrives, Tokio sees zero runnable tasks and immediately
  auto-advances paused time by `TIMEOUT` (10 s) in microseconds, tripping
  `proxy resolves: Elapsed`.
- Three adjacent tests in `rs/moq-ffi/src/test.rs` share the exact same bug
  (`#[tokio::test(start_paused = true)]` awaiting `moq-ffi-worker` via
  `memory_pair` without ever advancing or inspecting paused time):
  - `raw_reads_follow_a_cold_claim_onto_its_job_and_stay` (line 11708)
  - `datagrams_and_serve_do_not_settle_a_cold_claim` (line 11780)
  - `routed_json_snapshot_starts_demand_at_construction` (line 11874)
  - `sibling_resolution_does_not_pin_stale_siblings_on_parent` (line 11909)
- Check the rest of `rs/moq-ffi/src/test.rs` for any other `start_paused = true`
  tests awaiting `moq-ffi-worker`, and switch those that do not drive paused
  time to plain `#[tokio::test]` (matching `subscribe_meta_reads_headers` at
  line 11614, which passes under `KIO_DENY_HOST_TIMERS=1` because the watchdog
  never fires).

Public API: none. Wire: none.

## Closes

- [#10800](https://github.com/moq-dev/moq/issues/10800)
