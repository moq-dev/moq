# [M] Drop oversized kuic datagrams without walking the queue

## Goal

A path change or a packet too small for the queued datagrams costs only what it drops, however many are queued.

## Plan

From the 2026-12-15 security scan (ANT-2026-9Q877GBV).

- `drop_oversized` walks the whole queue on every migration and fallback (`streams/schedule.rs`). Index datagrams by size; `Schedule::frames` already counts sizes.
- `write_frames` (`streams/state.rs`) pops and restores every datagram that doesn't fit. Use the same index to take the next one that fits.

Benchmark it over queue length and datagram size. Public API: none. Wire: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-9Q877GBV.
```

## Related

- [Slab-pooled QUIC streams and O(1) scheduler in kuic](/quest/0.23.x/relay-fast-path/kuic-slab-streams.md) - would replace this scheduler
