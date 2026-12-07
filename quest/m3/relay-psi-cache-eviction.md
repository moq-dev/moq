# [L] Consumer pins and a history floor that relay cache pressure never evicts

## Goal

Pressure eviction in `moq-relay`'s cache never takes history a consumer still needs: an in-process consumer (a segmenter, a recorder) can pin cached groups on the relay it runs in, bounded by the track's retention, and each track keeps a minimum history that pressure never evicts. Without these, a deployment with such consumers has to leave the headroom governor off (`headroom = "none"`).

## Plan

Decided 2026-12-02 (maintainer, amending [moq-dev/moq#10371](https://github.com/moq-dev/moq/issues/10371#issuecomment-7361542754) and [following up](https://github.com/moq-dev/moq/issues/10371#issuecomment-7362129154)): ✅ in-process consumers pin the history they still need, bounded by the track's retention (below), the pin holds on the relay that origin-serves the broadcast (narrowed 2026-12-04, below), and pressure never evicts a track below a minimum history (rejected: evict anyway and leave the 404 or gap to the consumer; a fixed byte floor). This replaces the import's non-goal of a consumer-pinning API.

Decided 2026-12-04 (maintainer, [review of moq-dev/moq#10391](https://github.com/moq-dev/moq/pull/10391#issuecomment-7405601197)): ✅ this quest ships pins and floors on the relay that took the pin, with pin tests on the origin-serving relay only; the cross-relay pin (a cluster pin message) and closing [#10371](https://github.com/moq-dev/moq/issues/10371) move to [the cluster pin quest](/quest/m3/cluster-pin.md), so the pin handle and floor land without waiting for the wire phase (rejected: making this quest depend on the wire quest landing first).

Decided 2026-12-06 (maintainer, [on moq-dev/moq#10871](https://github.com/moq-dev/moq/pull/10871#issuecomment-7469000886)):

- ✅ [moq-dev/moq#10871](https://github.com/moq-dev/moq/pull/10871) lands the event-driven headroom governor (pool-growth step wakes, Linux PSI triggers, the 5 s timer wherever no trigger arms on the relay's own cgroup) and prompt shrink eviction alone, and this quest is rewritten down to pins and the history floor (rejected: keeping everything in that PR, which held the governor on these API decisions).
- ✅ The pin handle is `track::Consumer::pin(groups: Range<u64>) -> Option<cache::Pin>`: one handle per segment's groups, unpinning on drop, lapsing after the track's retention, and `None` when the pin budget is full; a (broadcast, track, range) is what a cluster message can carry (rejected: `group::Consumer::pin() -> Option<cache::Pin>` per group, which needs one handle and one cluster message per group).
- ✅ One new `[cache]` knob, `cache.pins`, a `Size` pin budget defaulting to "1%" of memory; the floor is fixed at min(5 s, retention) with no setting, charged to `live_edges`, which already bounds it per session (rejected: also a `cache.floor` duration, one more knob).
- ✅ The Linux proof of the PSI wake stays a maintainer step (below) and does not hold that PR.

Today, after [moq-dev/moq#10871](https://github.com/moq-dev/moq/pull/10871), `rs/moq-relay/src/cache.rs`'s governor wakes on pool growth and Linux PSI, and `Pool::resize` below usage evicts stale whole groups across every registered track (`rs/moq-net/src/model/cache.rs`), never shedding records, frames being read, flights, or live edges.

Steps:
- Consumer pin: a consumer inside the relay process (a segmenter pinning each segment's groups while a playlist it served still lists it; a recorder pinning groups it has not yet written) takes a `cache::Pin`, and pressure eviction (shrink and write debt) skips what it pins. A pin lapses on its own after the track's retention, so a stalled consumer cannot hold memory indefinitely. Retention is the pool's LRU window (`Pool::expiry()`: `[cache] duration`, or `DEFAULT_EXPIRY` (30 s) when unset), clamped by the track's `max_age` only when that is set; every bound below uses this one value. Pinned bytes count in `moq_relay_cache_pinned_bytes`, not as evictable, and `cache.pins` caps consumer pins alone, so the overshoot they add is bounded: a pin past the budget is refused, and when the target shrinks below protected usage the governor evicts everything evictable and treats the target as best-effort until pins lapse. The pin budget does not bound live edges or floors (below), which stay per-session bounds as live edges are today.
- A pin protects only the relay that took it. Carrying it to the relay that origin-serves the broadcast is [the cluster pin quest](/quest/m3/cluster-pin.md)'s work; the (broadcast, track, range) shape lets a cluster message later hold the same pin on a peer.
- History floor: cached history stays capped at the track's retention, and pressure never evicts a track below min(5 s, retention). The floor counts as pinned in the metric, not evictable, but is charged like live edges to the publisher session's budget (`session::Limits::live_edges`) on the relay that origin-serves the broadcast, never to the consumer pin budget: a full pin budget refuses new consumer pins but never a new track's floor. Floor accounting never costs a live edge: a session past its own budget first releases its own floors' protection (making those groups evictable, not evicting them), and only then sheds its live edges in delivery's priority order, never another session's. Floors stay bounded when `live_edges` is `none` (unbounded): such a session's floors are protected only while the pool's protected bytes (live edges, floors, and consumer pins) fit its byte target, and past that its floors are released first; an unbounded target never pressure-evicts, so it needs no floor bound. A track ingested over a peer session holds no floor, since an edge can refetch from the origin.
- Paused-clock tests: a pin surviving pressure until its bound lapses, a pin past `cache.pins` refused, the floor surviving pressure, a new track's floor admitted while consumer pins fill the pin budget, a target shrink with outstanding pins, a session with `live_edges` `none` whose floors would push protected bytes past the target losing floor protection while its live edges stay, and a session whose floors push it past its `live_edges` budget releasing floor protection while every live edge, including a lower-priority track's, survives.
- Test pins on the relay that origin-serves the broadcast: under pressure, a consumer's pinned groups and the floor still serve a subscriber after the cache evicted everything evictable.
- Document `cache.pins` in `doc/bin/relay/config.md`.

Public API: `track::Consumer::pin` and `cache::Pin` in `moq-net`, and `cache.pins` in `moq-relay`'s config. Wire: none.

## Waiting

- Maintainer (PC): Prove the relay cache governor's PSI wake from [moq-dev/moq#10871](https://github.com/moq-dev/moq/pull/10871) on a Linux host (kernel 6.5+ for unprivileged triggers): run `quest gate cargo nextest run -p moq-relay -E 'test(/cache::/)'`, then start `moq-relay` with `RUST_LOG=moq_relay::cache=trace`. Check that the `cache governor enabled` line lists `memory.pressure` paths, and that `cache governor sample` lines follow when the relay's cgroup is squeezed (such as under `systemd-run --user --scope -p MemoryHigh=<below its usage>`). If either fails, fix `rs/moq-relay/src/cache/psi.rs` first.

## Related

- [Cache capacity under subscriber rejoins with stats enabled](https://github.com/moq-dev/moq/pull/10369) - regression coverage for `0.22.0`
- [Tiered RAM-governed live-group cache and warm-start head](/quest/m3/unbounded-groups/dynamic-tail.md) - will unpin already-read live-group bytes (Tiers 1-3) on reflyable copies while keeping Tier 0, origin floors, and consumer pins protected
- [Idle expiry evicts instead of failing Old](/quest/m3/idle-expiry-evicted.md) - keeps `Pool::expiry()` as pure cache eviction without clamping `max_age`
- [Cache fair share across tenants](/quest/m4/cache-fairness.md) - cross-tenant eviction policy
- [Cluster pin](/quest/m3/cluster-pin.md) - carries a pin to the relay that origin-serves the broadcast; owns [#10371](https://github.com/moq-dev/moq/issues/10371)
