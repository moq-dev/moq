# [L] Evict relay cache on pool growth and Linux memory PSI instead of a 5 s timer

## Goal

`moq-relay`'s headroom governor reacts to pool growth and Linux memory pressure (PSI) rather than a 5 s polling timer, and prompts unpinned cached groups to evict promptly when the target shrinks even while publishers are idle, while keeping pinned live edges protected and falling back cleanly where PSI is unavailable (such as non-Linux hosts).

Pressure eviction never takes history a consumer still needs: an in-process consumer (a segmenter, a recorder) can pin cached groups, bounded by the track's retention, and that pin holds on the relay that origin-serves the broadcast. Each track keeps a minimum history that pressure never evicts. Without these, a deployment with such consumers has to leave the governor off (`headroom = "0"`).

## Plan

Decided 2026-12-02 (maintainer, `/quest-import` of [moq-dev/moq#10371](https://github.com/moq-dev/moq/issues/10371)): ✅ place in `m3` with pool-growth step wakes, Linux PSI triggers, prompt unpinned eviction on target shrink, and a non-Linux / no-PSI fallback (rejected: deferring to `m4`).

Decided 2026-12-02 (maintainer, amending [#10371](https://github.com/moq-dev/moq/issues/10371#issuecomment-7361542754) and [following up](https://github.com/moq-dev/moq/issues/10371#issuecomment-7362129154)): ✅ in-process consumers pin the history they still need, bounded by `[cache] duration` (capped by `max_age`), the pin holds on the relay that origin-serves the broadcast, and pressure never evicts a track below a minimum history (rejected: evict anyway and leave the 404 or gap to the consumer; a fixed byte floor). This replaces the import's non-goal of a consumer-pinning API.

Today `rs/moq-relay/src/cache.rs` samples `MemAvailable` and cgroup limits on a 5 s `GOVERNOR_INTERVAL` timer, and `Pool::resize` (`rs/moq-net/src/model/cache.rs`) only lowers the byte target so idle publishers do not release cached bytes until writes happen.

Steps:
- Wake the headroom governor when the pool's charged bytes grow by a fixed, bounded step, re-reading cgroup `memory.current` and host `MemAvailable`.
- On Linux, arm PSI triggers on cgroup `memory.pressure` and `/proc/pressure/memory` for memory growth outside the pool (keeping the existing fallback where PSI is unavailable or unsupported).
- When `Pool::resize` shrinks the target below charged bytes, promptly evict unpinned cached groups even while publishers are idle, keeping pinned live edges protected.
- Consumer pin: a consumer inside the relay process (a segmenter pinning each segment's groups while a playlist it served still lists it; a recorder pinning groups it has not yet written) takes a handle that unpins on drop, and pressure eviction skips what it pins. A pin lapses on its own after `[cache] duration` (capped by the track's `max_age`), so a stalled consumer cannot hold memory indefinitely. Pinned bytes count in `moq_relay_cache_pinned_bytes`, not as evictable.
- Pin at the origin: a pin taken on any relay in the cluster protects the pinned groups on the relay that origin-serves the broadcast, under the same bound, so a peer can always refetch them. Whether the pin travels upstream over the cluster or the origin relay keeps that bounded history itself is this quest's call.
- History floor: cached history stays capped at about min(`duration`, `max_age`), and pressure never evicts a track below about min(5 s, `max_age`). The floor counts as pinned, not evictable, and is charged like live edges so a session's budget (`session::Limits::live_edges`) bounds what its tracks' floors hold. This quest picks the exact values, likely as a `[cache]` setting beside `headroom`.
- Update stale doc comments in `rs/moq-relay/src/cache.rs` describing the 5 s polling and write-only debt repayment, and add paused-clock tests verifying prompt idle eviction, step-triggered resizes, a pin surviving pressure until its bound lapses, and the floor surviving pressure.
- Test across two relays under pressure, one origin-serving the broadcast and one fetching over the cluster: a consumer pins groups on either one, and a subscriber on the other still gets them after both caches evicted everything evictable.

Public API: a consumer pin handle in `moq-net`'s cache, and possibly a `[cache]` floor setting in `moq-relay`'s config. Wire: none unless the pin travels over the cluster, which this quest decides.

## Related

- [Fix --stats-enabled breaking --cache-capacity eviction under subscriber rejoins](/quest/m2/relay-stats-cache-eviction.md) - production cache eviction fix before `0.22.0`
- [Cache fair share across tenants](/quest/m4/cache-fairness.md) - cross-tenant eviction policy

## Closes

- [#10371](https://github.com/moq-dev/moq/issues/10371)
