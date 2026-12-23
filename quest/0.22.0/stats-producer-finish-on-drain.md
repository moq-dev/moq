# [M] Finish a draining relay's stats producer once its accepted sessions leave

## Goal

When a draining relay's last accepted session leaves, publish a final stats frame and end the relay's own stats broadcast cleanly via a new additive `moq_stats::Producer::finish()` method, so a stats collector reading `<stats.prefix>/node/<node>` over a dialed cluster link receives its final counters and releases the link instead of holding the drain to `drain_timeout` and counting the link as forced.

Non-goals:
- Changing the general drain rule that holds dialed links until nothing reads through them (`a_dialed_link_still_read_at_the_deadline_is_forced` in `rs/moq-relay/tests/integration/drain_dialed.rs:300`).
- Ending or suppressing other nodes' stats broadcasts read through this relay.
- Carrying the old relay's stats over the handoff link introduced by [moq-dev/moq#13393](https://github.com/moq-dev/moq/pull/13393).

## Plan

Imported 2026-12-23 from [moq-dev/moq#13399](https://github.com/moq-dev/moq/issues/13399).

Decided 2026-12-23 (maintainer, Wave 17):
- ✅ Add an additive public `moq_stats::Producer::finish()` method that collects, publishes final counters bypassing the one-group-per-interval gate (`rs/moq-stats/src/produce.rs:711`), and ends the stats broadcast cleanly even when embedders hold clones via `Relay::stats()` (`rs/moq-relay/src/relay.rs:556`), and call it once a draining relay's last accepted session leaves (checking both client and cluster triggers as `Observer::wait_accepted` in `rs/moq-relay/src/shutdown.rs:351` does) (rejected: dropping `Cluster`'s `stats_producer` clone, which fails whenever an embedder holds a clone from `Relay::stats()`; exempting stats tracks from `Session::poll_idle` or relaxing the general dialed-link drain rule; carrying the old relay's stats over the handoff link).

### Implementation

1. **`moq-stats` (`rs/moq-stats/src/produce.rs`)**:
   - Add an idempotent public `Producer::finish(&self)` method (no-op when disabled or already finished) backed by shared state between `Producer` and `Publisher` that wakes the publisher's `kio::Waiter` immediately instead of waiting for the next `ticker` tick.
   - When `finish()` fires while running, run one final `Drain::collect()`, flush any pending `outcomes`, run `Drain::publish(...)` in final-flush mode, finish open groups and tracks, and transition `Publisher` to `Run::Done` so the node broadcast (and any root views) ends cleanly even if callers still hold `Producer` clones.
   - When `finish()` fires before `Publisher` is first polled (`Run::Idle`), mark it finished so `Running::start` (`rs/moq-stats/src/produce.rs:335`) announces nothing, matching the dropped-`Keepalive` behavior.
   - In `Snapshot::update` (`rs/moq-stats/src/produce.rs:707-715`), bypass the `self.opened.is_some_and(|opened| stamp.group <= opened)` one-group-per-interval gate during the final flush so mid-interval counter updates are published rather than dropped, while keeping group timestamps strictly monotonic past `self.largest` when opening a final keyframe group.

2. **`moq-relay` (`rs/moq-relay/src/shutdown.rs`, `rs/moq-relay/src/relay.rs`, `rs/moq-relay/src/cluster.rs`)**:
   - Once the relay's final drain is active and no accepted sessions remain (checking both external/client and cluster triggers/observers as `Observer::wait_accepted` in `rs/moq-relay/src/shutdown.rs:351` does, so a two-phase `Config::cluster_shutdown` relay does not finish stats while the external drain runs ahead of the cluster drain or while accepted sessions remain on either side), call `stats_producer.finish()`.
   - Because `finish()` is terminal and dialed links themselves hold `Admission` guards (`rs/moq-relay/src/shutdown.rs:328-336`), accept that calling `finish()` on the first transition to zero accepted sessions during the final drain (including a drain that starts with zero accepted sessions) means any late session accepted in a gap afterward receives an immediate GOAWAY as usual without reopening the ended stats broadcast.
   - Keep `Observer::drain_link` / `Observer::drain_dialed` / `Observer::close_idle` (`rs/moq-relay/src/shutdown.rs:568`) enforcing the general idle-link drain rule untouched.

3. **Verification**:
   - Unit test in `rs/moq-stats/src/produce.rs`: keep an extra `Producer` clone alive, publish an initial interval, record counter updates mid-interval, call `Producer::finish()`, and verify a subscriber receives the final counter values immediately and sees the broadcast end cleanly.
   - Integration test beside `a_dialed_link_still_read_at_the_deadline_is_forced` (`rs/moq-relay/tests/integration/drain_dialed.rs:300`): a neighbour stats collector reading the draining relay's `totals.json` over a relay-dialed cluster link receives the final counters and the relay exits well before `drain_timeout` with `drained.forced == 0` (including while a `Relay::stats()` clone is held).
   - Companion integration test exercising the same scenario through an embedder-dialed link (`drain_dialed`).
   - Run `just check` and `just api-diff --deny --changed=origin/main` to confirm `Producer::finish` is strictly additive.

Public API: additive `moq_stats::Producer::finish(&self)` in `rs/moq-stats`. Wire: none.

## Closes

- [#13399](https://github.com/moq-dev/moq/issues/13399)

## Related

- [moq-dev/moq#13393](https://github.com/moq-dev/moq/pull/13393) - refactored `rs/moq-relay/src/shutdown.rs` (`Observer::close_idle`) and added the handoff link
