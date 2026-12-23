# [L] Lock-free SPMC fanout ring and live-edge fast path

## Goal

Steady-state live relay subscribers receive groups and frames through a lock-free SPMC append-only log and per-worker dense subscriber slab with zero `TrackState` mutex acquisitions, zero cross-core futex wakes, and zero `Cursor::probe`, `Misses::judge`, `resume::Reader`, or `Record` overhead on the live edge. Viewers that seek, hold non-live ranges, fall behind into backfill, or encounter a route switch cleanly deopt to `resume::Subscriber` and re-promote once caught up, preserving all lite-07 drop, skip, and failover invariants.

Non-goals: changing wire protocols or public API; eliminating session/transport framing overhead (owned by [Unboxed egress](/quest/0.24/relay-fast-path/unboxed-egress.md) and [Slab-pooled kuic](/quest/0.24/relay-fast-path/quic-engine.md)).

## Plan

Decided 2026-12-22 (maintainer, 0.22 release audit): ✅ closed the standalone `relay-fast-path-spike` PR ([moq-dev/moq#13172](https://github.com/moq-dev/moq/pull/13172)) rather than running a separate speculative spike during `0.22`. When `0.24` opens, start this quest with a small before/after benchmark prototype verifying the target wins below before committing to the full rewrite.

Core design:

- **Lock-free SPMC publish log with coalesced notifications**: Publishers append immutable group/frame descriptors to a single-producer multi-consumer lock-free log (a track-level ring of its own, with front eviction) and mark at most one coalesced pending notification per `(worker, track)` (bounding notification state by active tracks rather than publisher frame rate). Each worker wakes once and drains the shared log from its per-track cursor; because the ring itself does not park readers, the worker must clear or rearm the pending notification bit and recheck the committed log cursor (with `SeqCst` / matching release-acquire synchronization against the publisher's append-then-notify) before parking so a concurrent append can never leave a final frame stranded unread. If front eviction overtakes a lagging reader, that reader switches to the general path rather than blocking the publisher or dropping silently.
- **Per-worker live-subscriber slab**: Each relay worker (`tokio-workers` and `io-uring-workers`, plus a single-shard fallback on the shared runtime) maintains a dense slab of live-edge subscribers per track. Advancing monotonically along a single healthy route touches no mutex, allocates no `Record`/`RangeMap`/`RangeSet`, and keeps per-viewer memory near ~100 B instead of ~10 KiB.
- **Exact deopt and promotion boundary**:
  - Any viewer that joins with backfill, adds non-live ranges, falls behind its max-age budget, encounters a group skip/drop, or hits a route switch transitions atomically to the general `resume::Subscriber` / `TrackRun` state machine with exact delivery accounting (no duplicate delivery, no lost `SUBSCRIBE_DROP`).
  - Once a deopted viewer's cursor reaches the live edge on one healthy route with no pending fills/drops, it can re-promote to the fast-path slab.
  - Check fast-path delivery, deopt, re-promotion, and the append-then-notify vs clear-then-recheck-before-park interleaving with `klaw`. Prove no duplicate group, missing drop/skip, stranded final frame, lost track end, or lost wake. Run the Rust subscription checks (`accounting_model`, `relay_model`, `tail_model`, and `fold_model`) and `verify-resume` while it remains in the tree.

Acceptance:

- Before/after `just bench-profile instructions`, `just bench-profile lock`, `just bench-profile heap`, and `just bench-fanout` across `chat`, `fanout`, `video`, and `video-heavy` at 1, 4, and 16 workers, plus `just test interop --all` and the model checks above.
- Target: origin + futex cost drops from ~88k to 102k instructions/frame to ~0.5k to 2k on `chat`/`fanout`, lock wait drops to near zero at 16 workers, per-viewer origin heap drops by ~8 to 10 KiB, and `video-heavy` does not regress.

Public API: none. Wire: none.

## Related

- [Track lock passes](/quest/0.24/relay-track-lock.md) - earlier pull-path lock reduction
