# [M] Stop publisher give-way livelock when waiting and contender ranks disagree

## Goal

A group waiting for stream credit in `moq-net`'s publisher gives way only to a contender that strictly outranks it under the same ranking rule, so polling always settles instead of spinning on two groups swapping back and forth.

Non-goals: public API or wire changes, adding a poll-count cap that masks the loop, or fixing [moq-dev/moq#13078](https://github.com/moq-dev/moq/issues/13078) (backfill re-ask spin).

## Plan

Root cause verified on `origin/main` (`96e44f4713`):

- `TrackRun::poll_track` (`rs/moq-net/src/lite/publisher.rs:5855`) asks `TrackRun::stuck` (`:7014`) for an admission gate (`Admit::Above(waiting)`), which reads `GroupServe::rank` (`:7763`), and passes it through `poll_recv_next` (`:3661`) to `track::Subscriber::poll_recv_group_above` (`rs/moq-net/src/model/track/subscriber.rs:399`).
- `GroupServe::rank` ranks the waiting group from `TrackRun::covering` (`rs/moq-net/src/lite/publisher.rs:7029`, built from the logical reader's window on resumed tracks) lowered by `poll_policy` (`:4252`) via `group::Consumer::poll_aged` (`rs/moq-net/src/model/group.rs:5992`).
- `poll_recv_group_above` picks contenders through `Cursor::best_unread` (`rs/moq-net/src/model/track/cursor.rs:2177`), which ranks by each route copy's own window and `TrackState::is_stale`.
- When those two rankings disagree, `poll_recv_group_above` returns a contender that `GroupServe::rank` actually ranks lower than the waiting group. `TrackRun::serve` (`rs/moq-net/src/lite/publisher.rs:6995`) unconditionally calls `TrackRun::give_way` (`:7052`), returning the waiting group to the cache unread; on the next poll the roles swap and the session task livelocks.

Two verified divergence leads to fix at the source:

1. **Resumed-track window placement**: `Reader::poll_first` (`rs/moq-net/src/model/resume/reader.rs:1374`, invoked by `resume::Subscriber::poll_peek_group` at `rs/moq-net/src/model/resume/subscriber.rs:92`) filters candidates by the logical reader's window (`self.window().contains(key)` at `:1475`), but compares and returns the copy's `reserved.rank()` (`:1502`), which was computed from that route copy's window rather than the logical reader's window.
2. **Aging mismatch**: `poll_policy` (`rs/moq-net/src/lite/publisher.rs:4252`) lowers a waiting group's rank using `group::Consumer::poll_aged` (`rs/moq-net/src/model/group.rs:5992`), while `Cursor::best_unread` (`rs/moq-net/src/model/track/cursor.rs:2177`) filters each policy layer with `TrackState::is_stale`.

Implementation guidance:

- Reproduce first with a standalone test using a resumed track whose logical reader and route copy place a range differently, plus an aging-divergence variant where aging shifts a waiting group's rank.
- Compute both the waiting group's rank and the contender's rank by one shared rule before giving way, and require a strict rank increase on every swap so cycles are structurally impossible. Do not rely on caching the rank reserved at read time alone: aging and retunes (`GroupServe::poll_rank` at `rs/moq-net/src/lite/publisher.rs:7780`) move ranks while a group waits for credit, and a route copy's window can produce the wrong rank initially.
- Rust-only: `js/net/src/lite/publisher.ts` has no give-way path (`#openGroup` at `:3562` waits directly on stream credit without returning a group to the cache).
- Verification:
  - Add a standalone two-group regression test for resumed-track window divergence and a second regression for aging divergence.
  - Assert as an invariant (in `give_way` / `serve`) that a waiting group never gives way to one of equal or lower rank.
  - Extend `rs/moq-net/src/transport/open/model.rs` (e.g. `Config::Mixed` or a dedicated scenario) or add a property test covering multi-window placement and aging rank transitions so `Progress` catches any non-monotone swap.
- PR interactions:
  - Draft PR [moq-dev/moq#12829](https://github.com/moq-dev/moq/pull/12829) (`quest/0.22.0/cluster-fault-schedules.md`) surfaced this livelock on `MOQ_FAULT_SEED=13 MOQ_FAULT_CASE=1416`, though its current head has no `KNOWN` entry for this `rs/moq-tokio/src/server.rs` livelock. Reconcile `KNOWN` in `rs/moq-relay/tests/integration/fault_schedules.rs` whichever PR lands second.
  - Draft PR [moq-dev/moq#13065](https://github.com/moq-dev/moq/pull/13065) (`quest/0.22.0/failover-one-track-spike.md`) could eventually remove the resumed-reader placement cause by replacing per-copy readers, but would not fix the aging-divergence cause or the missing strict-rank check at `give_way`. Do not wait for it.

Public API: none. Wire: none.

## Closes

- [#13131](https://github.com/moq-dev/moq/issues/13131)

## Related

- [Cluster fault schedules](/quest/0.22.0/cluster-fault-schedules.md) - draft PR [moq-dev/moq#12829](https://github.com/moq-dev/moq/pull/12829) found this livelock; reconcile any `KNOWN` entry depending on landing order
- [Spike: one logical track per front instead of failover in every reader](/quest/0.22.0/failover-one-track-spike.md) - draft PR [moq-dev/moq#13065](https://github.com/moq-dev/moq/pull/13065) would remove per-copy reader divergence if adopted, not the aging mismatch; do not block on it
- [moq-dev/moq#13078](https://github.com/moq-dev/moq/issues/13078) - separate task-spin bug from re-asking a dropped backfill, out of scope here
