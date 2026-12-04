# [M] Evict relay cache on pool growth and Linux memory PSI instead of a 5 s timer

## Goal

`moq-relay`'s headroom governor reacts to pool growth and Linux memory pressure (PSI) rather than a 5 s polling timer, and prompts unpinned cached groups to evict promptly when the target shrinks even while publishers are idle, while keeping pinned live edges protected and falling back cleanly where PSI is unavailable (such as non-Linux hosts).

Non-goals: adding a new consumer-pinning API or changing `moq-relay` CLI/config flags.

## Plan

Decided 2026-12-02 (maintainer, `/quest-import` of [moq-dev/moq#10371](https://github.com/moq-dev/moq/issues/10371)): ✅ place in `m3` with pool-growth step wakes, Linux PSI triggers, prompt unpinned eviction on target shrink, and a non-Linux / no-PSI fallback (rejected: deferring to `m4`).

Today `rs/moq-relay/src/cache.rs` samples `MemAvailable` and cgroup limits on a 5 s `GOVERNOR_INTERVAL` timer, and `Pool::resize` (`rs/moq-net/src/model/cache.rs`) only lowers the byte target so idle publishers do not release cached bytes until writes happen.

Steps:
- Wake the headroom governor when the pool's charged bytes grow by a fixed, bounded step, re-reading cgroup `memory.current` and host `MemAvailable`.
- On Linux, arm PSI triggers on cgroup `memory.pressure` and `/proc/pressure/memory` for memory growth outside the pool (keeping the existing fallback where PSI is unavailable or unsupported).
- When `Pool::resize` shrinks the target below charged bytes, promptly evict unpinned cached groups even while publishers are idle, keeping pinned live edges protected.
- Update stale doc comments in `rs/moq-relay/src/cache.rs` describing the 5 s polling and write-only debt repayment, and add paused-clock tests verifying prompt idle eviction and step-triggered resizes.

Public API: none. Wire: none.

## Related

- [Cache capacity under subscriber rejoins with stats enabled](https://github.com/moq-dev/moq/pull/10369) - regression coverage for `0.22.0`
- [Cache fair share across tenants](/quest/m4/cache-fairness.md) - cross-tenant eviction policy
- [Cluster pin](/quest/m3/cluster-pin.md) - carries a pin to the relay that origin-serves the broadcast; owns [#10371](https://github.com/moq-dev/moq/issues/10371)
