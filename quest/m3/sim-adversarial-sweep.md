# [M] moq's sim suites run under adversarial schedules

## Goal

moq's tests that run in `kio::clock::sim` also run under `KIO_SIM_SCHEDULE`
(`random` and `pct`) with `KIO_SIM_PROBE=1`, the lost-wakeup probe. Each
finding is fixed at its root or planned as a quest.

## Plan

Decided 2026-11-27 (maintainer, /quest-plan on kio's follow-ups).

- ✅ m4 (rejected: drop it).
- ✅ The sweep runs on every PR if each pass stays within a few seconds,
  otherwise post-merge, with the measured cost in the PR (rejected: always
  post-merge).
- Pattern: `just rs sweep`, which Nightly runs over kio's own suite, and the
  module docs in `rs/kio/src/clock/sim.rs`
  ([kixel-ai/kio#10](https://github.com/kixel-ai/kio/pull/10)). Widen that
  recipe rather than adding another.
- Scope: 107 files name `kio::clock::sim` (moq-net 77, moq-relay 10,
  moq-tokio 9, moq-net-tests 5, a few others), and `#[kio::test]` runs every
  test it marks in the sim too, so the sweep covers far more than those files.
- `just rs sweep` calls `just rs test` directly, bypassing `sh/rs/select.sh`,
  which adds `moq-relay/test-support` and other required features. Carry
  those feature picks into the widened sweep, or it silently skips gated
  modules such as `moq-relay`'s `drain` integration tests; check that they
  appear in the sweep's test list (found re-reviewing [moq-dev/moq#9761](https://github.com/moq-dev/moq/pull/9761)).
- From kio#26's report: the probe counts progress only through kio state (a
  channel, a wake), and it rejects wakes from other threads, so a test that
  hands work to a host thread fails the probe rather than finding a bug. Keep
  such tests on one thread.
- `KIO_SIM_PROBE=1` fails every integration test that sets the mock
  transport's `latency` (`fetch_fanout::a_cold_relay_asks_upstream_once_for_an_older_group`,
  `claim_refused_exact_route`), blaming a task spawned through
  `tests/integration/support/schedule.rs`, even at the `fifo` schedule. Find
  whether the mock's delivery timer progresses without a wake or the probe
  misreads it before sweeping those suites (found on
  [moq-dev/moq#10102](https://github.com/moq-dev/moq/pull/10102)).
  [#10485](https://github.com/moq-dev/moq/issues/10485) reports the same probe
  failure in the session driver that `moq_tokio::Client::dial` spawns
  (`rs/moq-tokio/src/client.rs`, `moq_net::clock::run(driver)`) for a dial
  through `moq_relay::sim::Net`, whose `memory::Config::latency` is always
  10 ms (`rs/moq-relay/src/sim.rs`). A smaller repro than the downstream
  simulation it came from: `rs/moq-relay/tests/integration/cluster_drain.rs`
  (which uses `Net::new()`) under `KIO_SIM_PROBE=1`. Start at the landing
  sleep in `rs/moq-net/src/transport/memory.rs`. Settle whether it is a real
  lost wakeup (a session stalls until an unrelated wake) or the probe misreading
  that timer, and fix the root either way (folded here 2026-12-03, maintainer,
  `/quest-import`; rejected: a separate quest).
- Known finding: `a_group_fetched_as_written_is_asked_upstream_once`
  (`rs/moq-net/tests/integration/fetch_fanout.rs`) fails under
  `KIO_SIM_SCHEDULE=random` (seeds 1, 2, 4, 5): a round counts one upstream
  request fewer than groups fetched, so a fetch was answered without its own
  bounded SUBSCRIBE or the count lags the stream's arrival. Root-cause which
  (found on the cold-relay double-ask fix).

Public API: none. Wire: none.

## Closes

- [#10485](https://github.com/moq-dev/moq/issues/10485)
