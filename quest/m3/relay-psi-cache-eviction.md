# [L] Evict relay cache on pool growth and Linux memory PSI instead of a 5 s timer

## Goal

`moq-relay`'s headroom governor reacts to pool growth and Linux memory pressure (PSI) rather than a 5 s polling timer, and prompts unpinned cached groups to evict promptly when the target shrinks even while publishers are idle, while keeping pinned live edges protected and falling back cleanly where PSI is unavailable (such as non-Linux hosts).

Pressure eviction never takes history a consumer still needs: an in-process consumer (a segmenter, a recorder) can pin cached groups on the relay it runs in, bounded by the track's retention. Each track keeps a minimum history that pressure never evicts. Without these, a deployment with such consumers has to leave the governor off (`headroom = "none"`).

## Plan

Decided 2026-12-02 (maintainer, `/quest-import` of [moq-dev/moq#10371](https://github.com/moq-dev/moq/issues/10371)): ✅ place in `m3` with pool-growth step wakes, Linux PSI triggers, prompt unpinned eviction on target shrink, and a non-Linux / no-PSI fallback (rejected: deferring to `m4`).

Decided 2026-12-02 (maintainer, amending [#10371](https://github.com/moq-dev/moq/issues/10371#issuecomment-7361542754) and [following up](https://github.com/moq-dev/moq/issues/10371#issuecomment-7362129154)): ✅ in-process consumers pin the history they still need, bounded by the track's retention (below), the pin holds on the relay that origin-serves the broadcast (narrowed 2026-12-04, below), and pressure never evicts a track below a minimum history (rejected: evict anyway and leave the 404 or gap to the consumer; a fixed byte floor). This replaces the import's non-goal of a consumer-pinning API.

Decided 2026-12-04 (maintainer, [review of moq-dev/moq#10391](https://github.com/moq-dev/moq/pull/10391#issuecomment-7405601197)): ✅ this quest ships pins and floors on the relay that took the pin, with pin tests on the origin-serving relay only; the cross-relay pin (a cluster pin message) and closing [#10371](https://github.com/moq-dev/moq/issues/10371) move to a cluster pin wire quest (filed in [moq-dev/moq#10580](https://github.com/moq-dev/moq/pull/10580)), so the pin handle, floor, and PSI work land without waiting for the wire phase (rejected: making this quest depend on the wire quest landing first).

Today `rs/moq-relay/src/cache.rs` samples `MemAvailable` and cgroup limits on a 5 s `GOVERNOR_INTERVAL` timer, and `Pool::resize` (`rs/moq-net/src/model/cache.rs`) only lowers the byte target so idle publishers do not release cached bytes until writes happen.

Steps:
- Wake the headroom governor when the pool's charged bytes grow by a fixed, bounded step, re-reading cgroup `memory.current` and host `MemAvailable`.
- On Linux, arm PSI triggers on cgroup `memory.pressure` and `/proc/pressure/memory` for memory growth outside the pool (keeping the existing fallback where PSI is unavailable or unsupported).
- When `Pool::resize` shrinks the target below charged bytes, promptly evict unpinned cached groups even while publishers are idle, keeping pinned live edges protected.
- Consumer pin: a consumer inside the relay process (a segmenter pinning each segment's groups while a playlist it served still lists it; a recorder pinning groups it has not yet written) takes a handle that unpins on drop, and pressure eviction skips what it pins. A pin lapses on its own after the track's retention, so a stalled consumer cannot hold memory indefinitely. Retention is the pool's LRU window (`Pool::expiry()`: `[cache] duration`, or `DEFAULT_EXPIRY` (30 s) when unset), clamped by the track's `max_age` only when that is set; every bound below uses this one value. Pinned bytes count in `moq_relay_cache_pinned_bytes`, not as evictable, and a finite relay-wide pin budget (a `[cache]` setting) caps consumer pins alone, so the overshoot they add is bounded: a pin past the budget is refused, and when the target shrinks below protected usage the governor evicts everything evictable and treats the target as best-effort until pins lapse. The pin budget does not bound live edges or floors (below), which stay per-session bounds as live edges are today.
- A pin protects only the relay that took it. Carrying it to the relay that origin-serves the broadcast is that wire quest's work; keep the pin handle's shape such that a cluster message can later hold the same pin on a peer.
- History floor: cached history stays capped at the track's retention, and pressure never evicts a track below about min(5 s, retention). The floor counts as pinned in the metric, not evictable, but is charged like live edges to the publisher session's budget (`session::Limits::live_edges`) on the relay that origin-serves the broadcast, never to the consumer pin budget: a full pin budget refuses new consumer pins but never a new track's floor. Floor accounting never costs a live edge: a session past its own budget first releases its own floors' protection (making those groups evictable, not evicting them), and only then sheds its live edges in delivery's priority order, never another session's. Floors stay bounded when `live_edges` is `none` (unbounded): such a session's floors are protected only while the pool's protected bytes (live edges, floors, and consumer pins) fit its byte target, and past that its floors are released first; an unbounded target never pressure-evicts, so it needs no floor bound. A track ingested over a peer session holds no floor, since an edge can refetch from the origin. This quest picks the exact values, likely as a `[cache]` setting beside `headroom`.
- Update stale doc comments in `rs/moq-relay/src/cache.rs` describing the 5 s polling and write-only debt repayment, and add paused-clock tests verifying prompt idle eviction, step-triggered resizes, a pin surviving pressure until its bound lapses, the floor surviving pressure, a new track's floor admitted while consumer pins fill the pin budget, a target shrink with outstanding pins, a session with `live_edges` `none` whose floors would push protected bytes past the target losing floor protection while its live edges stay, and a session whose floors push it past its `live_edges` budget releasing floor protection while every live edge, including a lower-priority track's, survives.
- Test pins on the relay that origin-serves the broadcast: under pressure, a consumer's pinned groups and the floor still serve a subscriber after the cache evicted everything evictable.

Public API: a consumer pin handle in `moq-net`'s cache, and possibly `[cache]` floor and pin-budget settings in `moq-relay`'s config. Wire: none.

## Waiting

- Maintainer: The governor's growth wake needs a hook in `moq-net`: [moq-dev/moq#10871](https://github.com/moq-dev/moq/pull/10871) adds `cache::Pool::charged()` (gross bytes ever charged) and `cache::PoolWeak::poll_charged(waiter, at)` (async `charged(at)`), which resolves once that total reaches `at`, or `None` once the pool drops. Keep this shape?
  - Keep `charged` and `poll_charged` (Recommended) - additive, and waiting on the weak handle lets the governor stop with the pool, as it does now
  - Narrower `PoolWeak::poll_grown(step)` - one call, but bakes the governor's step semantics into `moq-net`
- Maintainer: Shape of the consumer pin handle in `moq-net` (for segmenters and recorders, later carried by [the cluster pin quest](/quest/m3/cluster-pin.md)).
  - `track::Consumer::pin(groups: Range<u64>) -> Option<cache::Pin>` (Recommended) - one handle per segment's groups, unpins on drop, lapses after the track's retention, `None` when the pin budget is full; a (broadcast, track, range) is what a cluster message can carry
  - `group::Consumer::pin() -> Option<cache::Pin>` per group - finer, but a segment needs one handle per group and a cluster message per group
- Maintainer: Config for pins and floors in `moq-relay`'s `[cache]`.
  - `cache.pins` pin budget (a `Size`, default "1%" of memory), floor fixed at min(5 s, retention) with no setting (Recommended) - one new knob; the floor is charged to `live_edges`, which already bounds it per session
  - `cache.pins` plus a `cache.floor` duration (default "5s") - lets an operator trade floor memory for history, at one more knob
- Maintainer: Scope: [moq-dev/moq#10871](https://github.com/moq-dev/moq/pull/10871) lands the governor wakes and prompt shrink eviction; the pin handle and history floor wait on the two decisions above.
  - Land the governor work now and move pins and floors to a new quest (Recommended) - the governor stands alone, and pins plus floors touch the live-edge accounting enough to review on their own
  - Keep everything in this PR - one review, but the governor waits on the API decisions
- Maintainer (PC): Prove the PSI path on a Linux host (kernel 6.5+ for unprivileged triggers): run `quest gate cargo nextest run -p moq-relay -E 'test(/cache::/)'`, then start `moq-relay` with `RUST_LOG=moq_relay::cache=trace` and check the `cache governor enabled` line lists `memory.pressure` paths, and that `cache governor sample` lines follow when the relay's cgroup is squeezed (such as under `systemd-run --user --scope -p MemoryHigh=<below its usage>`).

## Related

- [Cache capacity under subscriber rejoins with stats enabled](https://github.com/moq-dev/moq/pull/10369) - regression coverage for `0.22.0`
- [Tiered RAM-governed live-group cache and warm-start head](/quest/m3/unbounded-groups/dynamic-tail.md) - will unpin already-read live-group bytes (Tiers 1-3) on reflyable copies while keeping Tier 0, origin floors, and consumer pins protected
- [Idle expiry evicts instead of failing Old](/quest/m3/idle-expiry-evicted.md) - keeps `Pool::expiry()` as pure cache eviction without clamping `max_age`
- [Cache fair share across tenants](/quest/m4/cache-fairness.md) - cross-tenant eviction policy
- [Cluster pin](/quest/m3/cluster-pin.md) - carries a pin to the relay that origin-serves the broadcast; owns [#10371](https://github.com/moq-dev/moq/issues/10371)
