# [L] State-bounded route outbox sync and no Overrun cascades

## Goal

Replace `kixel-net`'s uncoalesced `Outbox` FIFO message log with state-bounded route/claim synchronization (`O(live table)` pending state per peer) and stop closing sessions with `RouteClose::Overrun` on route/claim churn, so transient backpressure on a relay-to-relay Announce Stream dampens into a compact delta when flushing resumes instead of triggering a mesh-wide withdrawal and reconnect cascade.

Non-goals: breaking public API changes (keep `stats::RouteClose::Overrun` intact during `phase = "additive"`), wire format changes to `moq-lite-07`, or matching on `SessionError::Timeout` in `moq_net::Reconnect`.

## Plan

Decided 2026-12-12 (maintainer, `/quest-import` of [moq-dev/moq#11407](https://github.com/moq-dev/moq/issues/11407)): ✅ fix both root causes in `0.22.0` — make `kixel-net`'s `Outbox` state-bounded and stop `RouteClose::Overrun` disconnects on route/claim churn here, and promote [Prioritized send-buffer admission and priority-ordered unblock in kuic](/quest/0.22.0/quic-prioritized-send-admission.md) from `m4` so grouped media cannot starve ungrouped control writes (rejected: Outbox fix only without `kuic` headroom; exempting `Role::Routing` from `Overrun` without bounding `Outbox`; closing without planning; matching on `SessionError::Timeout` in `moq_net::Reconnect`, which violates `AGENTS.md`'s no-error-matching rule).

Root cause verified on `main`:

- `rs/kixel-net/src/route/node.rs` (`Outbox`, `State::flush`, `Stream::poll_overrun`) eagerly appends every `Router::drain()` diff to each peer's `VecDeque<Msg>`. Memory grows as `churn_rate × backpressure_duration` rather than `O(live table)`. `poll_overrun` (`queued > 2 * held + 1024`) only exists as a band-aid for that unbounded FIFO log.
- PR [moq-dev/moq#11221](https://github.com/moq-dev/moq/pull/11221) (`dd4ff9afa2`) fixed `0.22.1`'s premature budget shrink during withdrawals via `shrink_at`/`target_limit`, but also weighted `Msg::Claims` by `1 + changes.len()`, so two uncoalesced route/claim flaps while `writer.poll_flush()` is `Poll::Pending` still blow past `2 * held + 1024`.
- `rs/moq-net/src/lite/subscriber/route_stream.rs` (`Running::poll_send`) trips `RouteClose::Overrun` immediately on the first `Poll::Pending` flush while `queued > limit`, with zero grace window and identically for `Role::Routing` mesh links and external viewers. Killing a `Role::Routing` link amplifies load instead of shedding it: it pushes `Msg::Dead` + route switches + full `Msg::Claims` snapshots into all neighboring peers' outboxes and reconnects ~0.5–1s later (`Backoff::healthy = 1s`), producing a self-sustaining cascade (886 `overrun` closes, 0 `stalled` closes, 12x announce rate across 23 relays in `0.22.1`).

Implementation guidance:

- **State-bounded `Outbox` (`rs/kixel-net/src/route/node.rs`, and `rs/kixel-net/src/route/relay.rs` if pull-on-send diffing is cleaner than in-place compaction)**:
  - Keep per-peer pending route/claim state strictly `O(live table)` rather than `O(churn_rate × stall_time)`.
  - For `Role::Routing` peers (`Msg::Route`, `Msg::Claims`, `Msg::Dead`, `Msg::Drain`, `Msg::Synced`): coalesce/supersede pending `Route` offers and `Claims` per `origin` (keeping the latest `Change` per `Broadcast`, advancing `floor` to the latest `Rev`, cancelling `Live`+`Ended`/`Lost` for claims not yet written to the wire, and dropping superseded `Claims` when an origin is withdrawn). Preserve wire ordering invariants: `Route { offer: Some(_) }` before `Claims`, `Dead` never reordered across routes naming the dead hop, `floor` monotonicity, `Synced` boundary, and cross-origin arrival-before-departure (such as `me` <-> `me_marked` moves). Keep pending `Dead`/`Drain` bounded to live mesh hops/nodes.
  - For `Role::Scoped` and `Role::Endpoint` peers (`Msg::Announce`, `Msg::Edited`, `Msg::Synced`): coalesce pending `Msg::Announce` changes per `Broadcast` (matching `OriginConsumerState` and [JS announced coalescing](/quest/0.22.0/js-announced-coalesce.md)), preserving `Edited` and `Synced` barriers so prefix edits apply at the exact `ANNOUNCE_OK` marker.
- **Overrun policy (`rs/moq-net/src/lite/subscriber/route_stream.rs`, `rs/kixel-net/src/route/node.rs`)**:
  - Stop closing sessions with `RouteClose::Overrun` for route/claim churn; rely on `STALL` (10s of zero written progress) to close dead peers.
  - Keep non-coalescable peer-driven backlogs bounded by design: if a peer floods `ANNOUNCE_REQUEST` edits without reading its stream, bound pending `Edited`/`Synced` barriers (for example by pausing further request reads or tripping `Overrun` only on non-coalescable edit backlog) so untrusted peers still cannot grow memory unboundedly.
  - Keep `stats::RouteClose::Overrun` in the public enum without breaking changes.
- **Verification**:
  - Unit tests in `rs/kixel-net/src/route/node/tests.rs` proving heavy churn (repeated `Live`/`Ended`/`Lost` cycles and route flaps) on an unread `Role::Routing` and `Role::Scoped` stream keeps queued state `O(live table)` and emits a compact, valid wire sequence preserving `Route`-before-`Claims`, `Dead` barriers, `floor` monotonicity, `Edited`/`Synced` barriers, and cross-origin arrival-before-departure (`me` <-> `me_marked`), plus a test that peer `ANNOUNCE_REQUEST` floods stay bounded.
  - Integration test in `rs/moq-net` proving a transiently backpressured `Role::Routing` link under high announce churn stays open (`0` `RouteClose::Overrun` closes), drains a compact delta once unblocked, and converges without cascading, while a truly silent peer still closes with `RouteClose::Stalled`.
  - Check `js/net` (`js/net/src/lite/answer.ts`) for any uncoalesced outbound announce queue parity gap and file a follow-up quest if needed.

Public API: none (keep `stats::RouteClose::Overrun` intact in `phase = "additive"`). Wire: none.

## Closes

- [#11407](https://github.com/moq-dev/moq/issues/11407)

## Related

- [Prioritized send-buffer admission and priority-ordered unblock in kuic](/quest/0.22.0/quic-prioritized-send-admission.md) - sibling root fix preventing grouped media streams from starving ungrouped control writes on `send_window` and `max_data`
- [JS announced coalescing](/quest/0.22.0/js-announced-coalesce.md) - analogous per-path coalescing for `@moq/net`'s route consumer
