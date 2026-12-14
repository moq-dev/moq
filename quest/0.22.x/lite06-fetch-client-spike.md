# [S] Decide whether to restore client-side moq-lite-05/06 FETCH

## Goal

Resolve the [completed spike](https://github.com/moq-dev/moq/pull/11811) before shipping any client code. If approved, restore single-group recovery in Rust and JS together while preserving bounded `SUBSCRIBE` for peers that refuse `FETCH`. No public API or wire changes.

## Plan

Decided 2026-12-04 (maintainer, `/quest-plan`): ✅ place client-side `moq-lite-05/06` `FETCH` in `m3` (post-`0.22.0`) as a prototype/evaluation spike while restoring server-side `FETCH` separately in [lite06-fetch-serve](/quest/0.22.0/lite06-fetch-serve.md) (rejected: restoring client-side `FETCH` immediately alongside server-side `FETCH`; gating `0.22.0` in `m2`; deferring to `m4`; dropping without spiking).

Decided 2026-12-14 (afk, /quest-afk): keep the prototype out of production and recommend dropping the client path, pending maintainer review. Server-side serving remains independent.

### Client spike results

Since [suffix recovery](https://github.com/moq-dev/moq/pull/11535), whole groups and uncapped suffixes can use bounded `SUBSCRIBE` and skip the prefix locally. A capped miss waits on the live feed in `ServeLoop` and is refused once finished.

The temporary Rust client added 388 lines and removed 6 after formatting (382 net, plus 126 test lines). It reused `FillServeRun` for one non-flight group on an accepted copy. That avoids a second `TRACK_INFO` race. The copy still needs its metadata. `FrameIngest` reads the mandatory zigzag delta and length, discards media time and ends on FIN. No lite-07 identity, node, object records, compression or `GROUP_END` handling was needed in the client.

The remaining work is a second stream lifecycle. Open under grant and credit, flush, wait for a byte or empty FIN before accepting, then ingest until completion. Cancellation must follow readers across acceptance. Local eviction frees the copy while a peer reset preserves lent frames. Multi-group requests still need `RangeFills`. In JS, keeping legacy `fetchGroup` on its existing copy and adding single-group dispatch in `#runFills` would cost roughly 150–200 lines (about 100 for the old `#fillGroup` and `#requestFill` pair, plus encoding, dispatch and cleanup).

A scripted FETCH-only publisher and a model of the pre-0.22 relay both returned group 4 on lite-05/06 after a miss. The relay evicted its copy, fetched through the end upstream and applied the downstream cap. The lite-06 slice passed. A cold request for frames `[1, 2)` widened to `[0, 2)`, returned only frame 1 to the positioned reader and left a whole-group read pending. The test checked fixed request bytes before responding with three frames or the requested prefix. It used simulated transports and modeled the relay on `moq-net-v0.3.24` source.

Replacing all single-group recovery would regress peers such as `moq-net` 0.22.3 that reject type 3. Trying both paths adds a second request on refusal and requires distinguishing unsupported requests from authoritative misses. The narrower alternative of sending only capped requests still needs the full lifecycle and misses both whole-group cases.

## Waiting

- Maintainer: Should we restore client FETCH on lite-05/06? The prototype filled three gaps but cost 382 net Rust lines and an estimated 150–200 JS lines before handling peers that refuse FETCH.
  - Drop the client path (Recommended) - Retain bounded SUBSCRIBE and retire this quest. FETCH-only archives, evicted relays that refill only via FETCH, and capped history misses remain limited.
  - Restore single-group FETCH - Cover all three cases in Rust and JS, retaining bounded SUBSCRIBE on explicit unsupported responses at the cost of an extra round trip.
  - Restore capped slices only - Preserve whole-group recovery unchanged and pay the stream lifecycle cost for slices alone.

## Related

- [Restore server-side moq-lite-05/06 FETCH serving](/quest/0.22.0/lite06-fetch-serve.md) - restores the server side first
- [A relay answers a range FETCH by its upstream source](/quest/0.22.x/ietf-range-fetch.md) - multi-group range FETCH on lite-05/06 upstreams
