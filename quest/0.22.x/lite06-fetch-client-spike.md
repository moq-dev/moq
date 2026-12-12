# [S] Spike client-side moq-lite-05/06 FETCH

## Goal

Prototype the minimal `moq-lite-05/06`-only client `FETCH` (`0x3`) path (sending `FETCH` to `lite-05/06` publishers) in `rs/moq-net` and estimate its `js/net` counterpart, measure its actual line count, state-machine complexity, and behavioral delta versus `RangeFills` bounded `SUBSCRIBE`, and present a build-or-drop recommendation before deciding whether to restore client-side `FETCH`.

Non-goals: shipping production client-side `lite-05/06` `FETCH` or changing public APIs before the spike's results are reviewed.

## Plan

Decided 2026-12-04 (maintainer, `/quest-plan`): ✅ place client-side `moq-lite-05/06` `FETCH` in `m3` (post-`0.22.0`) as a prototype/evaluation spike while restoring server-side `FETCH` separately in [lite06-fetch-serve](/quest/0.22.0/lite06-fetch-serve.md) (rejected: restoring client-side `FETCH` immediately alongside server-side `FETCH`; gating `0.22.0` in `m2`; deferring to `m4`; dropping without spiking).

### Background

[moq-dev/moq#10590](https://github.com/moq-dev/moq/pull/10590) (`e7da84db81`) removed ~700 LOC from `rs/moq-net/src/lite/subscriber.rs` (`FetchServeRun`) and ~380 LOC from `js/net/src/lite/subscriber.ts` (`#runFetch`). Without client-side `FETCH`, whole-group cache misses on a `lite-05/06` upstream go through `RangeFills` bounded `SUBSCRIBE` (`rs/moq-net/src/lite/subscriber.rs:6634-6654`), which fails only when:

1. the `lite-05/06` upstream is a `FETCH`-only history or archive publisher that does not answer past groups on bounded `SUBSCRIBE`;
2. the `lite-05/06` upstream is a previous-release relay whose cache evicted the group (it answers `SUBSCRIBE` from cache only and does not chain-`FETCH` upstream); or
3. a cache miss asks for a partial frame slice (`start_frame > 0` or `end_frame` on `lite-06`), which falls into `FeedFetches` (live wait only, or `Unsupported` once finished).

Because `lite-05/06` copies arrive untimed keyed directly by wire sequence ([moq-dev/moq#9954](https://github.com/moq-dev/moq/pull/9954)), single-group `FETCH(group=G)` has no timestamp or gap-waiting issue. The question is whether a stripped-down `lite-05/06`-only client `FETCH` (without dead `lite-07` fields or paths) is small enough to earn its keep.

### Spike tasks

- Inspect `e7da84db81^`'s `FetchServeRun` (`rs/moq-net/src/lite/subscriber.rs`) and `#runFetch` (`js/net/src/lite/subscriber.ts`) to see how much of the deleted ~1,080 LOC existed only for `lite-07` (`identity`, `node`, `GROUP_END`, `ietf` records, compression, `SubFillRun` sharing) or obsolete `TRACK_INFO` coupling.
- Check whether a `lite-05/06`-only `FetchServeRun` can skip `TRACK_INFO` waiting/racing altogether (since `lite-05/06` frames always carry a leading zigzag delta varint before payload length and copies drop frame timestamps unconditionally since [moq-dev/moq#9954](https://github.com/moq-dev/moq/pull/9954)) and reuse `FrameIngest` cleanly.
- Prototype the minimal `lite-05/06`-only client `FETCH` in `rs/moq-net`, measure exact Rust LOC and estimate/prototype `js/net` LOC (required for Cross-Package Sync if shipped), and check interactions with `RangeFills`, `FeedFetches`, eviction vs peer-reset accounting, and `js/net` `Subscriber.fetchGroup`.
- Verify the prototype against the three gaps above (evicted previous-release relay, `FETCH`-only `lite-06` publisher, and partial frame slice on `lite-06`).
- Present measurements, complexity risks, and a clear build-or-drop recommendation to the maintainer before merging any production client-side `FETCH` code.

Public API: none (spike). Wire: none.

## Related

- [Restore server-side moq-lite-05/06 FETCH serving](/quest/0.22.0/lite06-fetch-serve.md) - restores the server side first
- [A relay answers a range FETCH by its upstream source](/quest/0.22.x/ietf-range-fetch.md) - multi-group range FETCH on lite-05/06 upstreams
