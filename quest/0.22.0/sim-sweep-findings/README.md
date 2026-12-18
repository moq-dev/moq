# [S] Clear the workspace simulation sweep findings

## Goal

Once every subsystem simulation finding in this epic lands, the full workspace `just rs sweep` passes under fresh random and PCT seeds with `KIO_SIM_PROBE=1`, unblocking the metamorphic cache and cluster fault schedule oracles.

## Plan

The initial 11 child quests in this epic stemmed from [moq-dev/moq#11648](https://github.com/moq-dev/moq/pull/11648) (`sim-adversarial-sweep.md`), where the maintainer chose to land the widened Nightly sweep failing loudly and track each remaining subsystem failure in parallel rather than quarantining tests. PR #11648 already resolved the earlier `cluster_drain`, `goaway`, `drain`, `goaway_cluster`, `session_close`, `a_request_stream_goaway_leaves_the_session_up`, and `fetch_fanout` failures in its own validation, and two additional uncovered `moq-net` failures from [moq-dev/moq#12338](https://github.com/moq-dev/moq/issues/12338) (found while validating [moq-dev/moq#12312](https://github.com/moq-dev/moq/pull/12312)) join this epic as parallel children.

Shared replay recipe for every child quest:
- Prefix `just rs test --workspace --exclude moq-gst --features moq-net/async,moq-relay/test-support -E "test(<name>)"` with `KIO_SIM_PROBE=1 KIO_SIM_SCHEDULE=random KIO_SIM_SEED=1` (or the schedule and seed noted in the child; `run_seeded` cases supply their own seed).
- Keep every test enabled, minimize each failing schedule, retain a regression test for the violated invariant, and verify under both `random` and `pct` schedules with `KIO_SIM_PROBE=1`.

Final verification task (runs after all child quests finish):
- Run the full `just rs sweep` with fresh `random` and `pct` seeds (`KIO_SIM_PROBE=1`) and confirm zero failures in both passes.
- Update `/quest/0.22.0/sim-metamorphic-cache.md` and `/quest/0.22.0/cluster-fault-schedules.md` to clear any `#12057` waits added by PR #11648 (do not edit those two files before PR #11648 merges).

Fresh workspace sweep on 2026-12-18 (6,184 tests per pass, probe enabled):
- Random failed 34 tests and PCT failed 36. Keep both oracle waits until both passes are green.
- `moq-net` integration: 32 lost wakeups per pass in `cross_identity`. Replay `a_demoted_publisher_returns_once_its_rival_withdraws` with random seed `14136104003387599871`. PCT (`pct:3:1000`) seed `4761305685206603212` also selected C instead of B in `a_local_follower_returns_once_the_replacement_leaves`.
- `moq-relay`: `stats_end_with_the_driver` saw a wake from another thread on both schedules (random `18021509258820415379`, PCT `14611524031756134028`). Both simulated drills `bursts_cross_a_cluster` and `bursts_cross_a_flapping_peer` saw the same diagnostic on PCT (`11148177031583218359` and `16356620803399162977`). Seeds cannot control host thread timing.
- `moq-relay` integration: `quic_sim::concurrent_groups_carry_bulk_transfers_losslessly` reported a lost wakeup in the group publisher child pushed at `rs/moq-net/src/lite/publisher.rs:5727` (random `2427050527938544249`).

The fresh findings are split into three child quests before the epic can close:
- `/quest/0.22.0/sim-sweep-findings/net-cross-identity-wakes.md`
- `/quest/0.22.0/sim-sweep-findings/relay-wake-diagnostics.md`
- `/quest/0.22.0/sim-sweep-findings/relay-concurrent-group-wake.md`

Public API: none. Wire: none.

## Closes

- [#12057](https://github.com/moq-dev/moq/issues/12057)
- [#12338](https://github.com/moq-dev/moq/issues/12338)
