# [S] Restore server-side moq-lite-05/06 FETCH serving

## Goal

Restore server-side `moq-lite-05/06` `FETCH` (`0x3`) serving in `rs/moq-net` and `js/net` so released `lite-05/06` subscribers can fetch cached or upstream-filled groups (including `lite-06` frame bounds) from current relays and publishers without a compatibility break, clearing `lite-05-06-fetch` and `lite-05-06-fetch-js-publish` from `test/interop/compat/planned-breaks.json`.

Non-goals: sending `FETCH` from `moq-net` or `js/net` to `lite-05/06` publishers, adding `FETCH` to `moq-lite-07`, or gating the `0.22.0` cut.

## Plan

Decided 2026-12-04 (maintainer, `/quest-plan`): ✅ restore server-side `moq-lite-05/06` `FETCH` (`0x3`) serving in `rs/moq-net` and `js/net` in `m3` (post-`0.22.0`, targeting `0.22.1`) and evaluate sending it separately (rejected: restoring both server-side and client-side `FETCH` together now; gating `0.22.0` in `m2`; keeping `lite-05/06` `FETCH` refused).

Culprit PR: [moq-dev/moq#10590](https://github.com/moq-dev/moq/pull/10590) (`e7da84db81`), which dropped both server-side and client-side `lite-05/06` `FETCH` under the assumption that no released clients called it. Inspect `e7da84db81^` as reference for what existed, stripping all dead `lite-07` fields and paths (`identity`, `node`, `ietf` records, compression, `GROUP_END`) so the restored server path stays small and self-contained.

Because `Rekey` was deleted in [moq-dev/moq#9954](https://github.com/moq-dev/moq/pull/9954), a `lite-05/06` subscriber already sees `group.start` directly as the wire Group ID (sequences on untimed tracks, timestamps on timed `lite-07` tracks), and `FETCH` requests one exact group key. There is no gap scanning or max-delay wait: `track.fetch_range(msg.group, ...)` serves the group from cache or pulls it upstream (`lite-07` bounded `SUBSCRIBE`, `moq-transport` `FETCH`, or `lite-05/06` `RangeFills` for whole groups), or resets immediately with `NotFound`, `Old`, or `Skip`. Uncapped suffixes can also use bounded `SUBSCRIBE` and skip the prefix locally. A capped miss on a legacy hop has no independent recovery through `FeedFetches`. Cache hits and capable upstreams can still serve slices.

Decided 2026-12-14 (afk, /quest-afk): drop client-side `FETCH` after the [spike](https://github.com/moq-dev/moq/pull/11811) and keep bounded `SUBSCRIBE` for legacy recovery. This leaves FETCH-only archives, evicted relays that refill only on FETCH, and capped history misses without that recovery path. Serving released clients remains independent.

### Client spike results

The temporary Rust client added 388 lines and removed 6 after formatting (382 net, plus 126 test lines). It reused `FillServeRun` for one non-flight group on an accepted copy. That avoids a second `TRACK_INFO` race. The copy still needs its metadata. `FrameIngest` reads the mandatory zigzag delta and length, discards media time and ends on FIN. No lite-07 identity, node, object records, compression or `GROUP_END` handling was needed in the client.

The remaining work is a second stream lifecycle. Open under grant and credit, flush, wait for a byte or empty FIN before accepting, then ingest until completion. Cancellation must follow readers across acceptance. Local eviction frees the copy while a peer reset preserves lent frames. Multi-group requests still need `RangeFills`. In JS, keeping legacy `fetchGroup` on its existing copy and adding single-group dispatch in `#runFills` would cost roughly 150–200 lines (about 100 for the old `#fillGroup` and `#requestFill` pair, plus encoding, dispatch and cleanup).

A scripted FETCH-only publisher and a model of the pre-0.22 relay both returned group 4 on lite-05/06 after a miss. The relay evicted its copy, fetched through the end upstream and applied the downstream cap. On lite-06 a cold request for frames `[1, 2)` widened to `[0, 2)`, returned only frame 1 to the positioned reader and left a whole-group read pending. The test used simulated transports and modeled the relay on `moq-net-v0.3.24` source.

Replacing all single-group recovery would regress peers such as `moq-net` 0.22.3 that reject type 3. Trying both paths adds a second request on refusal and requires distinguishing unsupported requests from authoritative misses. The narrower alternative of sending only capped requests still needs the full lifecycle and misses both whole-group cases.

### Implementation

- **Rust (`rs/moq-net`):**
  - Re-add `ControlType::Fetch = 3` in `rs/moq-net/src/lite/stream.rs` and `Version::has_fetch(self)` (`matches!(self, Self::Lite05 | Self::Lite06)`) in `rs/moq-net/src/lite/version.rs`.
  - Re-add a minimal `lite::Fetch` decoder (`rs/moq-net/src/lite/fetch.rs`) for `lite-05` (`broadcast`, `track`, `priority`, `group`) and `lite-06` (adding `start_frame` and `end_frame`, rejecting `end_frame < start_frame` with `DecodeError::InvalidSubscribeLocation`). Omit `lite-07`-only `identity` and `node` fields; keep any encoder under `#[cfg(test)]`.
  - Re-add `ControlState::Fetch(RequestServe<FetchServe>)` and `FetchServe` in `rs/moq-net/src/lite/publisher.rs`, dispatched only when `version.has_fetch()` (all other versions continue resetting `0x3` with `NOT_SUPPORTED`). Call `broadcast.track(track)?.fetch_range(msg.group, track::FetchOptions { options: group::Fetch { priority: msg.priority, frame_start: msg.start_frame }, end: msg.end_frame.and_then(|end| end.checked_add(1)) })`, apply `.with_range(msg.start_frame..)` to the resolved `group::Consumer` **before** checking `group.index() == msg.start_frame` (else `Error::Lagged`, since a history handler or cache hit may return a cursor at frame 0), then cap with `group.with_end(msg.end_frame.and_then(|end| end.checked_add(1)))`, bill `writer.bill(group.delegate())`, stream frames via existing `Stamp::new(version, group.timescale())`, `lite::Clock::new(version, group.start, msg.start_frame)`, and `buffer_frame_info`, honor `poll_given_up(group, waiter)` while parked on transport flow control, and finish with a bare FIN (no `GROUP_END`, no `ietf` records, no compression).
  - Restore `Fetch` decoding coverage in `rs/moq-net/src/fuzz.rs` if applicable and keep `rs/moq-net/benches/parameters.rs` aligned.
- **JavaScript (`js/net`):**
  - Re-add `StreamId.Fetch = 3` in `js/net/src/lite/stream.ts`, `hasFetch(version)` (`DRAFT_05 | DRAFT_06`) in `js/net/src/lite/version.ts`, and a minimal `Fetch` decoder in `js/net/src/lite/fetch.ts` (no `identity` or `node`).
  - Re-add server-side `FETCH` dispatch and `#runFetchGroup` in `js/net/src/lite/publisher.ts` and `js/net/src/lite/connection.ts`, using `fetchGroup` and `lite-05/06` bare-frame encoding (zigzag delta from 0, bare FIN, no compression, no `GROUP_END`), keeping client-side `#runFetch` deleted.
- **Docs, rules, and compatibility pins:**
  - Remove `lite-05-06-fetch` and `lite-05-06-fetch-js-publish` from `test/interop/compat/planned-breaks.json`.
  - Update `rs/moq-net/AGENTS.md`, `BREAKING.md`, `doc/concept/moq-lite.md`, and `doc/lib/js/net.md` to reflect that `lite-05/06` `FETCH` is served to subscribers (and still not sent upstream).
- **Validation:**
  - Direct wire-level tests in both `rs/moq-net` and `js/net` that open bidi stream type `0x3` with raw `lite-05` and `lite-06` `FETCH` frames against both server implementations (covering cached and upstream-filled groups, `start_frame..=end_frame` slices where the fill returns from frame 0, inverted frame bounds, `NOT_SUPPORTED` on `lite-01..04` and `lite-07`, `NotFound`/`Old`/`Lagged` resets, flow-control expiry `an_expired_fetch_resets_rather_than_finishing`, and egress billing), so regression coverage does not depend on `wire-compat`'s resolved `moq-cli` version after `0.22.0` cuts.
  - Run `just check`, `just test interop --all`, and `just test wire-compat` (confirming `lite-05` and `lite-06` `fetch` and `js-publish` cells pass without planned-break skips; if `0.22.0` has already published when claimed, also verify against pre-`0.22` `moq-cli 0.14.20` which sends wire `FETCH` `0x3`).

Public API: none. Wire: restores serving published `moq-lite-05/06` `FETCH` (`0x3`) streams.

## Related

- [A relay answers a range FETCH by its upstream source](/quest/0.22.x/ietf-range-fetch.md) - multi-group range FETCH still treats lite-05/06 upstreams as cache-only
