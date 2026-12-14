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
- `KIO_SIM_PROBE=1` failed every integration test that sets the mock
  transport's `latency` (`fetch_fanout`, `claim_refused_exact_route`) and the
  session driver [#10485](https://github.com/moq-dev/moq/issues/10485) reports.
  The probe was right that the driver progressed, but the progress was a
  publish on a poll that changed nothing: `lock().take()` on an empty
  `kio::Shared<Option<_>>` error slot (now a plain `kio::Lock`), an owner-only
  `TaskSet` draining its always-empty queue through the guard, and
  `end_datagrams` dropping an unawaited `applied` producer. Those suites pass
  under the probe now. Still failing under `KIO_SIM_PROBE=1` at `fifo`:
  `rs/moq-relay/tests/integration/cluster_drain.rs` (two of three cases).
  `route_stream::Running::poll` calls `Routed::goaway` on every poll, and
  `relay::Router::goaway` restates every claim the peer gave each time,
  publishing `Node::moved` again. A local experiment returning early once
  `draining` is set (not landed) cleared that event, but the cases then failed
  on another. Also failing: the `goaway`, `drain`, `goaway_cluster`, and
  `session_close` integration cases and
  `ietf::session::tests::a_request_stream_goaway_leaves_the_session_up`. Trace
  each with a backtrace in `kio::clock::sim::event` while probing.
- Known finding: `a_group_fetched_as_written_is_asked_upstream_once`
  (`rs/moq-net/tests/integration/fetch_fanout.rs`) fails under
  `KIO_SIM_SCHEDULE=random` (seeds 1, 2, 4, 5): a round counts one upstream
  request fewer than groups fetched, so a fetch was answered without its own
  bounded SUBSCRIBE or the count lags the stream's arrival. Root-cause which
  (found on the cold-relay double-ask fix).

Public API: none. Wire: none.

Decided 2026-12-12 (maintainer, `/quest-plan` on prioritizing verification, refined after round-1 review):
- ✅ Run in `0.22.0` ahead of [sim-metamorphic-cache](/quest/0.22.0/sim-metamorphic-cache.md) and [cluster-fault-schedules](/quest/0.22.0/cluster-fault-schedules.md), in parallel with [sim-assertions](/quest/0.22.0/sim-assertions.md), so live `KIO_SIM_PROBE=1` and random-schedule failures are cleared immediately without forcing cross-`nextest`-process aggregation before `just rs sweep` has any `sim_sometimes!` sites (rejected: gating this quest on `sim-assertions`; leaving it behind `sim-metamorphic-cache`).

## Closes

- [#10485](https://github.com/moq-dev/moq/issues/10485)

## Related

- [Add sim_always! and sim_sometimes! assertions with Replay aggregation to kio](/quest/0.22.0/sim-assertions.md) - parallel foundation for `Replay`-based reachability sweeps
