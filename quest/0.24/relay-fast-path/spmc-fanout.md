# [L] Spike: writer-side single-TrackLog failover and lock-free SPMC fanout

## Goal

Implement and evaluate as a spike replacing per-route `TrackState` copies and per-viewer `resume::Reader` stitching in `moq-net` with one lock-free append-only `TrackLog` per `(Identity, track)` whose upstream writer switches at `contiguous_frontier()` and feeds flat per-worker live cursors directly with zero `TrackState` mutex acquisitions and zero cross-core futex wakes on the live edge. After implementation, evaluate measured before/after results on both 1-reader fronts and multi-reader fanout (CPU, lock contention, heap, and complexity) to decide whether it is a net improvement worth landing and deleting `Backend::Routed`, `Inner::Resume`, `resume::Reader`, `Recover`, and `copies.lent` while preserving `moq-net`'s public API, bounded `Fetch`/fill support, and all published wire protocols.

Non-goals: merging blindly without a post-implementation improvement verdict; changing wire protocols or public API; removing bounded `Fetch`/fill support; eliminating session/transport framing overhead (owned by [Unboxed egress](/quest/0.24/relay-fast-path/unboxed-egress.md) and [Slab-pooled kuic](/quest/0.24/relay-fast-path/quic-engine.md)).

## Plan

Decided 2026-12-22 (maintainer, 0.22 release audit): ✅ closed the standalone `relay-fast-path-spike` PR ([moq-dev/moq#13172](https://github.com/moq-dev/moq/pull/13172)) and `failover-one-track-spike` PR ([moq-dev/moq#13050](https://github.com/moq-dev/moq/pull/13050)) rather than landing speculative spikes during `0.22`.

Decided 2026-12-24 (maintainer, `/quest-plan` clean-room architecture): ✅ supersede both the former deopt-to-`resume::Subscriber` SPMC design and `quest/0.24/relay-track-lock.md` (deleted) with a spike-and-evaluate writer-side single-`TrackLog` failover + lock-free SPMC fanout pass, measuring **1-reader fronts** (a common case) alongside multi-reader fanout and evaluating after implementation whether it is a clear net improvement before landing or deleting the old path (rejected: keeping separate per-route copies with `resume::Reader` deopt; landing without post-implementation evaluation; dropping).

### Lessons from `#13050` and `#13172` (must be solved by the opening spike)

- `#13050` (`failover-one-track-spike`) proved one logical track per front cuts per-reader heap by 36 to 44% (`18,136 -> 10,240 B`) and beats `main` at 64 and 512 readers, **but regressed 1-reader fronts by +55% (+56k instructions/group)** because it still kept a separate per-route source `TrackState` and ran a second feeder copying group handles across. Because 1-reader tracks are common, **the opening spike must eliminate that double-hop feeder** by having upstream wire subscribers write straight into the front's single `TrackLog` (falling back to a secondary `TrackLog` only on rare split-horizon diamonds where a peer excludes the best upstream), and verify 1-reader front cost does not regress before committing to the full rewrite.
- `#13172` (`relay-fast-path-spike`) proved a lock-free `ring.rs` carrying live groups and skips with one coalesced wake per worker cuts relay CPU by 26 to 46% on `chat` and 24 to 43% on `fanout` (CPU `2.77 -> 1.22` cores at 16 workers, p50 latency `18 -> 11 ms`), verified under `loom` with zero `unsafe`, and noted that one-track failover removes the extra layer and route-switch exit it had to look through.

### Core design

- **One lock-free append-only `TrackLog` per `(Identity, track)`**: Upstream writers (local producer or the serving upstream wire subscriber directly, with no intermediate per-route `TrackState` copy) append immutable `GroupSlot` entries and publisher skips into one shared SPMC ring with front eviction and mark at most one coalesced pending notification per `(worker, track)` (bounding notification state by active tracks rather than frame rate). Clearing/rearming the pending bit uses atomic swap/acquire-release recheck before parking (as `#13172`'s `loom` proof validated) so no final frame or wake can strand.
- **Writer-side failover at `contiguous_frontier()`**: Because `Identity` guarantees immutable content across routes, route switches happen **once at the ingress writer** (`UpstreamFeedState::Single` -> `Switching { old, new, split_key, split_frame }`). The old upstream caps at `split_key + 1` while the new upstream subscribes from `(split_key, split_frame)` and writes into the **same `TrackLog`**. Each `(group_key, frame_idx)` slot is write-once (idempotent), so overlapping deliveries deduplicate in O(1) and downstream readers never see a route switch, duplicate frame, or copy handoff. Only split-horizon diamonds needing a distinct upstream route allocate a secondary `TrackLog` ($O(\text{routes})$, never $O(\text{viewers})$); preserve the two-relay loop-prevention invariants from `bc7e137727` ([moq-dev/moq#13076](https://github.com/moq-dev/moq/issues/13076)), keeping `a_late_echo_cannot_replace_a_draining_publisher` and `a_two_relay_loop_ends_with_its_routes` passing unchanged so peer front deduplication can never reintroduce self-loops or cut draining tails.
- **Flat per-worker live cursors + bounded history/fill boundary**: Each worker walks its dense slice of live subscribers directly over `TrackLog` with zero `TrackState` mutex acquisitions and zero `Record`/`RangeMap`/`RangeSet` allocation on steady-state live subscriptions. Readers requesting bounded history, arbitrary non-live ranges, or overtaken by ring eviction use the bounded `Fetch`/fill and range path on the same `TrackLog` without a second `resume::Reader` layer.
- **Delete the old reader-side stitching layer**: Once writer-side `TrackLog` passes the full `moq-net` suite and interop, delete `Backend::Routed`, `Inner::Resume`, `rs/moq-net/src/model/resume/`, `Recover`, and `copies.lent`.
- **Verification**: Prove single-log writer failover, idempotent overlap commits, coalesced append-then-notify vs clear-then-recheck wakes, stale/skip delivery, and cache eviction with `klaw` / `klaw::live` (covering every safety and liveness invariant from `ResumeReader.tla` and `FailoverChain.tla`, plus `accounting_model`, `relay_model`, `tail_model`, and `fold_model`, retiring `ResumeReader.tla` once `resume::Reader` is gone).

### Validation & carried `relay-track-lock` checks

- **1-reader & multi-reader spike comparison**: compare before/after on **1-reader fronts** (matching `#13050`'s single-reader `front-memory` / `bench-fanout` check), `just bench-profile instructions`, `just bench-profile lock`, `just bench-profile heap`, and `just bench-fanout` across `chat`, `fanout`, `video`, and `video-heavy` at 1, 2, 4, 8, and 16 workers (`tokio-workers` and `io-uring-workers`).
- **Carried `0.22.0` release-perf comparison (from deleted `relay-track-lock.md`)**:
  - Pin `main` and `release` and pair `chat` and `fanout` at **2, 8, and 16 workers** on Fedora (Ryzen 9 9950X) plus `just bench-relay origin/release quic` on the **64-worker shared runtime** on `azure-arm`, checking whether relay CPU per delivered frame returns to or below [release](https://github.com/moq-dev/moq/pull/11546#issuecomment-7679693069) (where `0.22.0` measured `chat` +43% and `fanout` +128 to +154% on 64 workers).
  - Also evaluate the carried setup and bounded-read wins: coalescing repeated drop, peek, and probe passes in `TrackRun::poll_track`, lazy drop/miss registration, one-time admission setup, and before/after `session_delivery_fetch_range` and `session_delivery_fetch_span` on the relay backend.
  - Recheck the sparse-key two-worker `chat` run that reported 14,999 lost groups before relying on two-worker comparisons.
- **If the spike's verdict is drop**: file a focused follow-up issue/quest restoring the targeted `relay-track-lock` contention, `TrackRun::poll_track` coalescing, and bounded-read setup pass so the `0.22.0` release-perf regression tracked in `.github/release-perf.md` never loses an owner.
- **Full correctness verification (if keeping)**: `just test interop --all` and all `klaw` subscription/failover models above.

Public API: none. Wire: none.

## Related

- [Prove moq-net resume reader invariants with klaw and retire ResumeReader.tla](/quest/0.22.0/moq-net-resume-reader.md) - superseded/retired once this quest deletes `resume::Reader` and proves `TrackLog` failover with `klaw`
- [Prove moq-net multi-hop failover and source-closure ordering with klaw and retire FailoverChain.tla](/quest/0.24/formal-invariants/moq-net-failover-chain.md) - retargets onto writer-side `TrackLog` failover if this quest lands first
- [Performance audit](/quest/0.24/audit-perf.md) - reruns the release pairing after the cut
