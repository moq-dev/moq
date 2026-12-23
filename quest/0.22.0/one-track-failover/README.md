# One logical track per front

## Goal

Each front keeps one logical `TrackState` that the serving route feeds, and its readers are plain `track::Subscriber`s. Failover happens once per front instead of in every reader, and `resume/{reader,copy,fold,subscriber}.rs` are gone.

## Plan

Decided 2026-12-22 (maintainer, on the spike [moq-dev/moq#13050](https://github.com/moq-dev/moq/pull/13050)):

- ✅ Yes, land it in steps, and settle the feeder's cost at one reader first: [the first step](/quest/0.22.0/one-track-failover/feed-cost.md) matches `main` there or stops and asks (rejected: keeping and proving per-reader failover; tracing all 148 failing tests before deciding).
- ✅ Rust only (rejected: porting it to `js/net`). A browser usually reads a track once, below the break-even, and [the shared-.wasm cutover](/quest/0.23/rust2-wasm/retire-js-protocol-port.md) deletes the hand-written `js/net`.

The prototype stays on that PR as a reference and never lands. `rs/moq-net/src/model/resume/feed.rs` is the feeder, `track/shared.rs` the lending side, and `examples/front-memory.rs` the per-reader measurement.

What the spike measured against `e1ce0fc6b3`:

| | main | prototype |
|---|---|---|
| `resume_model.rs` regressions failing | 0 of 73 | 0 of 73 |
| `resume_model.rs` random cases failing, seed 1 | 0 of 3,000 | 7 of 3,000 |
| `moq-net` tests failing | 0 of 5,367 | 148 of 5,367 |
| Heap per reader, joined | 10,823 B | 6,928 B |
| Heap per reader, after 8 groups | 18,136 B | 10,240 B |
| Heap of a front and its first reader | 132,896 B | 165,664 B |
| Instructions per group, one front, 1 reader | 242k | 375k |
| Instructions per group, one front, 64 readers | 2.79M | 2.44M |
| Instructions per group, one front, 512 readers | 20.9M | 17.2M |
| `just bench-fanout` `session`, 1 / 64 / 512 viewers | 276k / 137k / 156k | 400k / 174k / 167k |

- Readers get cheaper, but the feeder adds a fixed cost to each front, so the prototype loses below about 20 readers. A player's own front has one.
- Sharing handles adds no frame copy and no task hop per read. The feeder wakes once per group, not per frame.
- Most of the 148 failures were not traced one by one, so an unknown requirement may still be among them.

Public API: none. Wire: none.
