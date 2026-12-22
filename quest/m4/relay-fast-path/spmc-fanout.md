# [L] Lock-free SPMC fanout ring and live-edge fast path

## Goal

Steady-state live relay subscribers receive groups and frames through a lock-free SPMC append-only log and one coalesced wake per worker, with zero `TrackState` mutex acquisitions, at most one cross-core wake per worker until it looks, and zero `Cursor::probe`, `Misses::judge`, `resume::Reader`, or `Record` overhead on the live edge. Skips travel on the log like groups. Viewers that seek, hold non-live ranges, fall behind into backfill, or encounter a drop or route switch cleanly deopt to `resume::Subscriber` and re-promote once caught up, preserving all lite-07 drop, skip, and failover invariants.

Non-goals: changing wire protocols or public API; eliminating session/transport framing overhead (owned by [Unboxed egress](/quest/m4/relay-fast-path/unboxed-egress.md) and [Slab-pooled kuic](/quest/m4/relay-fast-path/quic-engine.md)).

## Plan

[The spike](/quest/m4/relay-fast-path/README.md#spike-verdict) measured this at 26 to 46% fewer instructions per frame on `chat` and `fanout`. Its code is a reference, never to land: `ring.rs`, `fast.rs` and `bench/spike-loom` in `rs/moq-net/src/model/track/` and `bench/` at [`8796a78f1a`](https://github.com/moq-dev/moq/tree/8796a78f1ad94fdacd1817bf2b73fed601f8d205).

Decided 2026-12-22 (spike, `quest advise` while the maintainer was away): ✅ keep the log on the `TrackState` a plain cursor reads, and reach it through `resume` with a thin pass-through. If [one logical track per front](https://github.com/moq-dev/moq/pull/13065) lands, readers are plain cursors already: the pass-through (about 50 lines), its front mutex and its second set of records go, and a route switch no longer sends readers to the general path. Both touch the same reader files, so whichever lands second rebases (rejected: waiting for that work).

Core design:

- **Lock-free SPMC publish log with coalesced notifications**: Publishers append immutable group/frame descriptors to a single-producer multi-consumer lock-free log (a track-level ring of its own, with front eviction) and mark at most one coalesced pending notification per `(worker, track)` (bounding notification state by active tracks rather than publisher frame rate). Each worker wakes once and drains the shared log from its per-track cursor; because the ring itself does not park readers, the worker must clear or rearm the pending notification bit and recheck the committed log cursor (synchronized with the publisher's append-then-notify) before parking so a concurrent append can never leave a final frame stranded unread. If front eviction overtakes a lagging reader, that reader switches to the general path rather than blocking the publisher or dropping silently. The spike's log has no eviction: a reader stalled on its control stream pins every group since.
- **One wake per worker**: Readers on one thread share a shard. An append wakes its leader, whose next poll wakes the rest locally, before anything of its own can block. This needs no runtime plumbing, so it replaces the per-worker slab planned before. The shard is the thread a reader joined on, which the shared runtime moves readers off, so settle how it shards there.
- **Clear the pending mark with a swap, never a store**: with swaps, neither side needs a `SeqCst` fence. Without fences, a leaving leader's plain store loses a wake, which `loom` shows.
- **Skips are log entries**: sparse group keys bring one `SUBSCRIBE_SKIP` per group. Sending readers to the general path on each one cost 154k and 193k instructions per `chat` frame at 4 and 16 workers, against 110k and 125k with skips on the log. That one-round run is also the worst case for leaving: still no dearer than `main`.
- **Join, then look once more**: a skip can land between the general path's last look and the join. Join the log first, let the general path find nothing again, then read on from the log and ignore what it repeats.
- **Fold records as key ranges**: groups and skips together cover one unbroken run, so tell each reader's records once per run, not per key. Folding per key in batches of 64 was the largest model cost left, about 13.5k instructions per frame. Tell the records about skips too, or a reader asks upstream again once the cache forgets one.
- **Published wires**: the spike joins only lite-07 subscriptions with one open live range. Cover `moq-lite-05` and `06` too, or say what they cost.
- **Per-reader state**: Advancing monotonically along a single healthy route touches no mutex, allocates no `Record`/`RangeMap`/`RangeSet`, and adds little per-viewer memory. It does not remove the ~10 KiB a reader holds for the general path: the spike's RSS did not move.
- **Exact deopt and promotion boundary**:
  - Any viewer that joins with backfill, adds non-live ranges, falls behind its max-age budget, encounters a group drop, or hits a route switch transitions atomically to the general `resume::Subscriber` / `TrackRun` state machine with exact delivery accounting (no duplicate delivery, no lost `SUBSCRIBE_DROP`).
  - Once a deopted viewer's cursor reaches the live edge on one healthy route with no pending fills/drops, it can rejoin the log.
  - Check fast-path delivery, deopt, re-promotion, and the append-then-notify vs clear-then-recheck-before-park interleaving with `klaw`. Prove no duplicate group, missing drop/skip, stranded final frame, lost track end, or lost wake. Run the Rust subscription checks (`accounting_model`, `relay_model`, `tail_model`, and `fold_model`) and `verify-resume` while it remains in the tree.

Acceptance:

- Before/after `just bench-profile instructions`, `just bench-profile lock`, `just bench-profile heap`, and `just bench-fanout` across `chat`, `fanout`, `video`, and `video-heavy` at 1, 4, and 16 workers, plus `just test interop --all` and the model checks above.
- Origin + futex instructions per frame on tokio workers at or below the spike's, which were 25k at 4 workers and 32k at 16 on `chat` (from 63k and 110k on `main`), and 27k and 32k on `fanout` (from 67k and 118k), with every case above handled, lock wait near zero at 16 workers, and no `video-heavy` regression. Report what folding by range saves; about 9k (6k for each group's own stream, 3k for the ring) is the floor before [Unboxed egress](/quest/m4/relay-fast-path/unboxed-egress.md). The former 0.5k to 2k target and 8 to 10 KiB heap drop had no measurement behind them.
- Relay CPU per delivered `chat` and `fanout` frame at or below [release](https://github.com/moq-dev/moq/pull/11546#issuecomment-7679693069) at 2, 8 and 16 workers on Fedora and on the 64-worker shared runtime on `azure-arm`, moved here from [Track lock passes](/quest/0.22.x/relay-track-lock.md).
- A threaded test of the log on real atomics in the existing Miri seed lane, seen to fail on a broken variant, beside the `klaw` checks. `loom` stays on the spike's PR: the maintainer removed it from this repository on 2026-10-31.

Public API: none. Wire: none.

## Related

- [Track lock passes](/quest/0.22.x/relay-track-lock.md) - bounded reads, which the log does not serve
