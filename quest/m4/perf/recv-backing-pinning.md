# [S] Fix COPY_WHOLE spanning-chunk and first-frame recv64k heap pinning

## Goal

`moq-net`'s receive frame copy heuristic (`rs/moq-net/src/coding/reader.rs`) and its `backing` benchmark (`rs/moq-net/benches/backing.rs`) agree on retained heap: small frames spanning packet boundaries and first frames no longer silently pin 64 KiB receive buffers (or `COPY_WHOLE` is deleted if measurement shows it does not pay for itself).

Non-goals: changing `moq-lite` wire formats or public `moq-net` APIs.

## Plan

Tracked in [moq-dev/moq#10325](https://github.com/moq-dev/moq/issues/10325).

Two root causes currently invert `recv64k`'s retained heap relative to `backing.rs`'s doc claims:
1. `poll_read_frame` (`rs/moq-net/src/coding/reader.rs`) copies out of the receive allocation only when `take as u64 == frame.size && take <= COPY_WHOLE` (2 KiB), so any small frame spanning two packets falls into zero-copy `lease.copy_to_bytes(take)` and pins both 64 KiB buffers.
2. `rs/moq-net/benches/backing.rs` (`Cache::run`) writes each group's first frame directly via `first.write(chunk)`, bypassing `GroupRecv` / `poll_read_frame` and pinning the 64 KiB buffer directly.

Steps:
- Fix `rs/moq-net/benches/backing.rs` so first frames go through the real ingest path and update its doc comments to match measured behavior.
- Measure before/after retained heap and throughput for copying small chunks across packet boundaries (and first-frame ingest) vs removing `COPY_WHOLE`, land the winning design, and verify `quest/0.24/bench-retained-counters.md`'s validation assumption holds.

Public API: none. Wire: none.

## Related

- [Restore retained-heap benches and record worker counters on swole](/quest/0.24/bench-retained-counters.md) - relies on `backing` `retained_bytes` responding to `COPY_WHOLE`

## Closes

- [#10325](https://github.com/moq-dev/moq/issues/10325)
