# [XS] moq-ffi: datagrams_and_serve_do_not_settle_a_cold_claim mixes paused clock with moq-ffi-worker

## Goal

`moq-ffi`'s `test::datagrams_and_serve_do_not_settle_a_cold_claim` (and any
other `start_paused = true` test in `rs/moq-ffi/src/test.rs` that awaits a
`moq-ffi-worker`-backed handle) never auto-advances a paused Tokio test clock
past its 10 s timeout while awaiting cross-thread wakes from `moq-ffi`'s global
worker runtime.

Non-goals: raising `TIMEOUT`, adding retries, or unpausing `memory_pair`-only
tests whose drivers all run on the test runtime.

## Plan

Auto-planned per [questline](/quest/README.md) from merge-queue flake
[moq-dev/moq#10800](https://github.com/moq-dev/moq/issues/10800) (culprit:
[moq-dev/moq#10737](https://github.com/moq-dev/moq/pull/10737), failed on
[run 47665143400](https://github.com/moq-dev/moq/actions/runs/47665143400)).

Guidance:

- Root cause verified in `rs/moq-ffi/src/test.rs:11780-11870`:
  `datagrams_and_serve_do_not_settle_a_cold_claim` runs under
  `#[tokio::test(start_paused = true)]` while constructing a separate
  `MoqOriginProducer::new` (line 11817), which spawns its
  `moq_net::origin::Driver` on `moq-ffi`'s global multi-thread `RUNTIME`
  (`moq-ffi-worker`, `rs/moq-ffi/src/ffi.rs:93-118`) and bounces wakes through
  `spawn_blocking`. Whenever both tasks on the test runtime park before the
  cross-thread wake arrives, Tokio sees zero runnable tasks and immediately
  auto-advances paused time by `TIMEOUT` (10 s) in microseconds, tripping
  `proxy resolves: Elapsed`.
- Keep the adjacent `memory_pair`-only tests (`11708`, `11874`, `11909`) paused
  since `memory_pair` runs both protocol and origin drivers on the test runtime
  and does not cross onto `moq-ffi-worker`; audit `rs/moq-ffi/src/test.rs` only
  for other `start_paused = true` tests that actually await a
  `moq-ffi-worker`-backed handle (`MoqOriginProducer::new`, etc.).
- Fix by either awaiting the `moq-ffi-worker` proxy completion without a
  paused-clock auto-advancing watchdog, or switching
  `datagrams_and_serve_do_not_settle_a_cold_claim` (which does not inspect or
  advance paused time) to plain `#[tokio::test]`. Explicit exception to the
  `test-flakes-6` paused-clock rule when switching to `#[tokio::test]`:
  `KIO_DENY_HOST_TIMERS=1` (`rs/kio/src/clock/runtime.rs:245-248`) permits
  unpaused `kio::clock::timeout` watchdogs that never fire (matching
  `subscribe_meta_reads_headers` at line 11614), because crossing onto
  `moq-ffi-worker`'s separate multi-thread runtime makes Tokio's single-runtime
  idle auto-advance unsound.

Public API: none. Wire: none.

## Closes

- [#10800](https://github.com/moq-dev/moq/issues/10800)
