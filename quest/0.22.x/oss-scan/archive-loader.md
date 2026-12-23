# [M] Read archives through one bounded loader

## Goal

A replay's store reads, listings, and held objects stay within one budget, however many viewers or times ask, and `Config::cache` means what it says.

## Plan

From the 2026-12-15 security scan (ANT-2026-PQN1VQF5, QTYL71IH, MPYP6J9W, 2OKA8R4X), in `rs/moq-archive/src/consumer`:

- Build the cache with one shard. Today the capacity is split across up to 32, so on an 8-core host a 64 MiB cache refuses objects over about 2 MiB, or 2 s of 8 Mbps video.
- Send every read through one loader with a fixed number in flight. Waiting fills queue there by object, so any number of fills for one object wait on one read. Nothing here limits how many wait: each stands for a range a reader asked for, which [subscribe-range-limit](/quest/0.22.0/oss-scan/subscribe-range-limit.md) bounds per client session, so a waiting fill must hold no object or buffer.
- A fill leaves the queue as soon as no reader wants it, in `look_up` and `search` as in every other read.
- Opening the archive and each `refresh` read objects too, with no fill waiting. Those reads go ahead of waiting fills, so a busy replay can't delay the live feed, and a read stops only once no fill, open, or refresh needs it.
- Test replacing a range repeatedly while the store stalls, and a refresh while fills are queued.
- One prune confirmation in flight per track, shared by every failed read.
- `decode` (`layout.rs`) gives each entry its own buffer when an object holds several, so a cached group pins only itself.
- A transient listing failure retries at the next refresh instead of ending the replay.

Public API: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-PQN1VQF5.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-QTYL71IH.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-MPYP6J9W.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-2OKA8R4X.
```

## Related

- [Archive store benchmarks](/quest/m4/archive-store-bench.md) - should count GETs for a large object
