# [M] Log adoption across moq-net

## Goal

Every moq-net channel whose state is an append log with front eviction moves
onto the kio append-only log (`kio::log`),
where it measures as a win. Each migrated channel lands with the contended
bench or `just bench-profile lock` before and after; a channel that measures no win
stays on its mutex.

## Plan

- `TrackState` arrival order first: the baseline's hottest channel, moved
  here from the log quest on 2026-10-24 when that quest narrowed to
  `GroupState`'s frames so Front eviction could land on it in m1. It pops its
  front; its demote/evict writes and the scalar fields beside the log stay on
  the existing state.
- Waited on the spikes (decided 2026-10-14 for the log, kept here): with
  per-thread sessions every consumer of a replica is on one thread, so its
  mutex is uncontended and a lock-free multi-reader log only pays off if the
  shared model survives. On 2026-11-28 (maintainer, `/quest-plan` 100x faster),
  `relay-per-thread` was superseded by the
  [SPMC fast-path spike](/quest/m4/relay-fast-path/spike.md) (which uses a
  lock-free SPMC append log plus a per-worker live-subscriber slab instead of
  140k-instruction inter-worker `moq-lite` hops). That spike decides whether
  general `kio::log` adoption across remaining channels still pays off or is
  absorbed into [SPMC fanout](/quest/m4/relay-fast-path/spmc-fanout.md).
- Audit moq-net (and moq-relay's `critical.rs`) for other state that is
  appended at the back, read by cursor, and evicted from the front, beyond
  `GroupState` frames, which the log quest already moves. List the
  candidates with their hot path and fan-out in the PR before migrating.
- Maps and arbitrarily mutated state (`OriginState` routes, `BroadcastState`
  requests) are not log-shaped and stay put.
- Split the PR per channel if the audit finds more than a couple.

## Required

- [Spike: lock-free SPMC fanout ring and live-edge fast path](/quest/m4/relay-fast-path/spike.md) - supersedes `relay-per-thread` and decides whether general log adoption still pays off or folds into SPMC fanout
