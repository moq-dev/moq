# [M] Explain and cut moq-lite-07 per-subscription heap and allocations

## Goal

The heap and allocations one moq-lite-07 subscription costs a session are
explained line by line (which structures, on which side) and cut where they are
not load-bearing, with `session_reconnect_storm`'s `retained_bytes/item` and
`alloc_count/item` and `session_high_streams`' per-update allocations reported
before and after.

Non-goals: wire changes; compressed-track encoder heap (owned by
[flate-spare-encoder-heap](/quest/0.22.x/flate-spare-encoder-heap.md)).

## Plan

Found by `session_reconnect_storm` and `session_high_streams`
(`rs/moq-net/benches/session/mod.rs`, PR
https://github.com/moq-dev/moq/pull/11339), on macOS with swole's allocation
interposer, model and `moq-relay` backends alike:

- A fresh session subscribing to N live tracks in one burst retains about
  105 KB per subscribed track (client and relay halves of the one session),
  after about 210 KB allocated in about 1,080 allocations per track; 10,000
  tracks take 0.84 s (model) to 1.18 s (relay) and about 1 GB of heap.
- A single-frame, 1 KB snapshot update allocates about 32 KB in about 222
  allocations from publisher through relay to viewer.
- On the relay backend, per-update time at 10% updating rose from about
  41 us at 1,000 tracks to 114 us at 10,000 (model: 57 us to 74 us). This was one
  unpaired run; confirm it with 5 alternating runs before treating it as a slope
  from idle subscriptions.

The in-memory transport preallocates no buffers, but every stream still costs
its shared channel state, and the bench's mock wrapper
(`rs/moq-net/tests/integration/support/mock.rs`) adds an `Arc<Line>` per
direction. Part of the measured heap is therefore harness-only. Profile one
storm call's allocations still live when it returns, by call site, with a
heap profiler (such as `heaptrack` on Linux), subtract the transport and
mock share, attribute the rest per subscription, and fix the largest
non-essential holders and growth reallocations (swole flags `realloc-moves` on
every case) one measured commit at a time.
