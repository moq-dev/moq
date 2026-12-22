# [M] A viewer joining a track no longer wakes everyone watching it

## Goal

Relay CPU per join stops growing with the number of viewers already on the track. A join's upstream answer wakes only the viewers waiting for one.

Non-goals: changing wire protocols, public API, or which answer a join gets; announce discovery at session start (owned by [session join cost](/quest/m4/perf/session-join-cost.md)).

## Plan

Decided 2026-12-21 (maintainer, repository audit): ✅ run this and the [idle session polls](/quest/0.22.x/idle-session-polls.md) before other relay performance work, since both are small and measured (rejected: keeping the earlier order, which starts with track lock contention).

Since [moq-dev/moq#9316](https://github.com/moq-dev/moq/pull/9316) each join gets its own upstream answer. `answer_join` and `retain_joins` (`rs/moq-net/src/model/track/producer.rs`) write it through the shared track state, which wakes every reader. At 2,000 viewers a join costs 12.8 to 16.3 ms of relay CPU, against 1.1 to 2.8 ms before 0.22.0. Silencing both wakes in a throwaway build brought 19 to 22 ms down to 2.1 to 2.6 ms.

- Benchmark first: add a ramp swept over audience per track and join rate. `join_ramp` in `rs/moq-relay/benches/relay_sim.rs` gives each broadcast one viewer, so it can't show this.
- Give join answers their own channel that only waiting joiners poll, and make `retain_joins` wake nobody.
- Test that a waiting joiner always wakes for its answer, for a failed answer, and for the track ending, and that a settled reader isn't polled when another viewer joins.

Public API: none. Wire: none.

## Closes

- [#12914](https://github.com/moq-dev/moq/issues/12914)

## Related

- [Cut relay per-session join CPU](/quest/m4/perf/session-join-cost.md) - the part of a join that doesn't depend on the audience
