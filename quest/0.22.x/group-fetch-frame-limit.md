# [M] Bound group fetches to the first frames of a group

## Goal

Callers of `track::Consumer::fetch_group` (Rust) and `Track.Consumer.fetchGroup` (JS) can cap a fetch to the first `N` frames of a group, carrying that bound over `moq-lite-07`, through relays, and down to ranged frame-prefix reads in `moq-archive` without ever letting a bounded reply satisfy a later whole-group or wider-bound fetch. `moq-hls` uses a 1-frame fetch for VOD and live size/marker probes so listing `avc3`, `hev1`, `VP8`, `VP9`, or `AV1` recordings downloads only frame 0 of each probed keyframe rather than whole groups.

Boundaries and non-goals:

- Keep all `moq-net` and `@moq/net` public API additions strictly additive under `version.json` `phase = "additive"` (`just api-diff --deny` passes).
- Make no wire format changes: `moq-lite-07` already carries `Position` frame bounds on `SUBSCRIBE` ranges (with immediate subscriber FIN) and bare `FIN` without `GROUP_END` for back-cut group streams.
- Do not add `moq-ffi` / native binding options here (no binding caller needs bounded fetches yet; update all bindings together if one asks).
- Keep `moq-hls` `"tail"` probes (`Step::Tail` in live and VOD) unbounded because they read the whole last group to time its final sample, and leave `InitRead` unchanged.

## Plan

Decided 2026-12-24 (maintainer, `/quest-import` of [moq-dev/moq#13640](https://github.com/moq-dev/moq/issues/13640)):

- ✅ Add a public frame limit on `group::Fetch` in Rust (building on existing private `FetchOptions.end` at `rs/moq-net/src/model/track/consumer.rs:1740`) and mirror it in `@moq/net` (`js/net`), carry it over existing `moq-lite-07` bounded `SUBSCRIBE` ranges through relays and `moq-archive` while preserving incomplete cache provenance so a bounded reply never satisfies a later whole-group fetch, and wire `moq-hls` VOD and live probes to use it (rejected: reading frame 0 locally and dropping the consumer/stream, which still pulls whole groups from `moq-archive` and across relays before cancellation arrives).

Decided 2026-12-24 (afk, /quest-afk): Advisor (revise) gated FillGroups::{frame_end, accept_bounded} behind #[cfg(feature = "_archive")] (Rust) and internal fillOps (JS), keeping lite-05/06 whole-group wire fallback with local consumer capping (alternatives: public FillGroups bounded methods in 0.22.x; NotSupported or revived lite-06 FETCH sender on lite-05/06).

### 1. Public API and cache provenance in Rust (`rs/moq-net/src/model/`)

- **`group::Fetch` (`rs/moq-net/src/model/group.rs:7637-7661`)**:
  - Add `pub frame_limit: Option<NonZeroU64>` (default `None`, the whole group) and builder `pub fn with_frame_limit(mut self, limit: impl Into<Option<NonZeroU64>>) -> Self` to `#[non_exhaustive] pub struct Fetch`. Using `NonZeroU64` makes a zero-frame fetch (which cannot be expressed as a non-empty `moq-lite-07` `Position` range since every group binds frame 0) unrepresentable, matching `Timescale`, `Hop`, `max_hops`, and `receive_window` in `moq-net`.
  - Update the comment on `group::Fetch::frame_start` (currently stating "There is no public matching end") to document that `frame_limit` bounds the prefix fetched while keeping incomplete cache provenance (`range_end`) intact so a bounded copy never answers a later whole-group or wider-bound fetch.
- **`track::Consumer::fetch_group` (`rs/moq-net/src/model/track/consumer.rs:862-960`)**:
  - Pass `end: options.frame_limit.map(NonZeroU64::get)` into `FetchOptions` instead of hardcoding `end: None` (public `frame_start` is always `0`, so a limit of `n` frames is exclusive frame end `n`, frames `0..n`).
  - Keep `parked_whole` (`consumer.rs:770,910`) serving whole cached copies wrapped with `.with_end(frame_end)`.
  - Preserve compressed-track behavior (`consumer.rs:895`, pinned by `a_bounded_fetch_keeps_its_cap_until_the_track_is_known_compressed` in `rs/moq-net/src/model/track/test.rs:683`): when the track is known compressed (`Compression::Deflate`), widen the fill to `end = None` while still capping the returned `group::Consumer` with `.with_end(frame_end)`.
  - Carry `frame_end: Option<u64>` into `resume::Recover` (`rs/moq-net/src/model/resume/fetch.rs:185-209` and `rs/moq-net/src/model/resume/recover.rs:1-60,555-565`) so a mid-read failover during a bounded fetch (`frame_limit > 1`) asks the replacement route only up to `frame_end` (via `fetch_range`) and ends cleanly if `index >= end`.
- **Dynamic producers (`rs/moq-net/src/model/track/fill.rs:1506-1560`)**:
  - Gate `FillGroups::frame_end(&self, key: u64) -> Option<u64>` (returning `self.inner.bounds(key).end`, beside `frame_start`) and `FillGroups::accept_bounded(&self, key: u64, info: impl Into<Option<Info>>) -> Result<Option<group::Producer>>` behind `#[cfg(feature = "_archive")]` (matching `Requests::expire_at` at `rs/moq-net/src/model/track/producer.rs:1956`, already enabled by `rs/moq-archive/Cargo.toml:23`). Keeping them private to `_archive` avoids shipping a `0.22.x` public dynamic-producer API whose callers must close back-cut copies via deprecated `group::Producer::finish()` (deleted in `0.23` by `/quest/0.23/group-finish-end.md`).
  - Keep public `FillGroups::accept(&self, key, info)` unbounded (`end: None`) so existing dynamic producers that always write whole groups do not hit `group::Producer::bound`'s `limit` error (`group.rs:3001`) on frame `>= end`.
  - Have `accept_bounded` pass `self.inner.bounds(key)` into `self.inner.accept_from(...)` (setting `state.range_end` and `state.limit` before publishing to `TrackState`). Existing cache invariants already enforce safety once `range_end` is set: `TrackState::insert_group_request` (`state.rs:5504`) never displaces an existing whole copy with a back-cut copy, `group::Handle::covers` (`group.rs:4658`) refuses to serve a back-cut copy to a whole-group or wider-bound fetch, and `FillState::join` (`fill.rs:824,942`) never coalesces a whole-group or wider-bound fetch onto a taken narrower fill.
  - Guard `group::Producer::finish_at` (`rs/moq-net/src/model/group.rs:3607`) to reject or debug-assert against `back_cut()` copies so a bounded producer cannot accidentally declare a whole-group span on a truncated copy (keeping wire `RecvGroup::finish_at` on a dedicated internal path or clearing `range_end` only when an explicit wire `GROUP_END` proves a short group finished whole).

### 2. Wire and relay propagation (`rs/moq-net/src/lite/`, `rs/moq-net/src/ietf/`)

- **Confirm zero wire changes**: `moq-lite-07`'s `SubFillRun` (`rs/moq-net/src/lite/subscriber.rs:8806-8843`) already encodes a bounded single-group fill as a one-shot `SUBSCRIBE` + immediate `FIN` with `ranges: [Range { start: Absolute(Position { group, frame: frame_start }), end: Absolute(Position { group, frame: end }) }]`, and `lite/publisher.rs` stops the group stream at `Position End` with bare `FIN` (no `GROUP_END`), which the subscriber marks back-cut (`range_end = Some(end)` / `bound_back()`).
- **Cold pre-`TRACK_INFO` bounded fetch (`rs/moq-net/src/lite/subscriber.rs:8804-8807`)**:
  - Today `SubFillRun` widens `frame_end` to `None` whenever `TRACK_INFO` has not landed yet (`known` is `None`, so `plain` is `false`). On a cold payload track (such as `moq-hls` VOD launching its first `AHEAD` probes before `TRACK_INFO` returns on the payload copy), that downloads up to 16 whole groups before `TRACK_INFO` arrives.
  - Keep `request.frame_end()` on the wire for `frame_start == 0` requests when `TRACK_INFO` is not yet known (only widening `frame_start` to `0` when `!plain`, and widening `frame_end` only if `known` is `Some(info)` with `info.compressed()`). Verify that if `TRACK_INFO` later arrives reporting `Compression::Deflate` on an in-flight bounded fetch from frame 0, `flate` handles the prefix cleanly (`group.rs:3653` already passes `original_fin = None` to `flate.finish` when `range_end.is_some()`), or safely finishes/retries without protocol error.
- **Relay forwarding (`rs/moq-net/src/lite/publisher.rs`)**:
  - Today `SubscribeServe::start` (`rs/moq-net/src/lite/publisher.rs:2586,3384`) serves every `lite-07` `SUBSCRIBE` through `track::Subscriber`. Even if `Misses` queued a bounded fill, `track::Subscriber` never delivers back-cut copies (`Slot::serves_end()` at `rs/moq-net/src/model/track/slot.rs:60-63` is `false` for `back_cut()` copies, gating both `Misses` at `miss.rs:1134-1139` and `Cursor` at `cursor.rs:2407-2411`).
  - Keep `track::Subscriber`'s whole-group invariant (`Slot::serves_end()`) untouched, and instead add a single-group frame-capped path in `SubscribeServe` for `lite-07` `SUBSCRIBE` messages whose sole range is `[Absolute(Position { group: k, frame: s }), Absolute(Position { group: k, frame: e }))` with `e > s` (the exact request `SubFillRun` and JS `#runFetchSubscribe` send). Serve that path via `track.fetch_range(k, FetchOptions { options: group::Fetch { priority, frame_start: s, .. }, end: Some(e) })` (whose `CachedFetch` at `consumer.rs:1998-2016` already resolves both `covering_range` cache hits and `outcome.partial` back-cut fills):
    - On `Ok(group)`, emit `SUBSCRIBE_START { id: 0, start: Some(k), .. }`, stream frames `s..e` via `GroupServe` capped at `e` (bare `FIN` at `e`, or `GROUP_END` if the group finished whole before `e`), and `FIN` the subscribe stream once `peer_fin` is set.
    - On `Err(err)`, map `StreamError::Skip`, `StreamError::Old`, and `StreamError::NotFound` to `SUBSCRIBE_START { id: 0, start: None }` plus `SUBSCRIBE_SKIP`, `SUBSCRIBE_OLD`, or `SUBSCRIBE_DROP`/`SUBSCRIBE_END` and `FIN` once `peer_fin` is set (matching `SubFillRun`'s parser at `lite/subscriber.rs:8943-9025`).
    - If a non-FINned stream receives a `SUBSCRIBE_UPDATE`, transition to normal `SubscribeServe::subscribe` with the updated ranges.
    - Multi-range `SUBSCRIBE` streams keep using `track::Subscriber` (whole-group fills truncated downstream at `bounds.frames.stops`).
  - On a relay cache miss for `[Position(k, 0), Position(k, n))`, `fetch_range` asks upstream for `Position(k, n)`, caches the back-cut copy (`range_end = Some(n)`), delivers frames `0..n` + bare `FIN` downstream, and leaves later whole-group fetches and subscriptions missing upstream for the complete group.
- **Older wire versions (`lite-05/06`, `ietf`)**:
  - Today `FinishedServe::take_fill` (`rs/moq-net/src/lite/subscriber.rs:6225-6232`) refuses `frame_end.is_some()` with `StreamError::NotSupported` on versions without `has_ranges()` because `replayable(&fill)` (`rs/moq-net/src/lite/subscriber.rs:8499`) rejects `frame_end.is_some()`. That would break callers like `moq-hls` against released `lite-05/06` relays or IETF peers.
  - On `lite-05/06` and `ietf`, widen bounded non-flight fills to whole-group wire fetches (`replayable(&fill) = !fill.is_flight()` in `rs/moq-net/src/lite/subscriber.rs`) while keeping the local `group::Consumer::with_end(Some(limit))` cap so callers transparently get bounded reads across older peers without branching on protocol version.

### 3. Mirror in `@moq/net` (`js/net/`)

- **Public API (`js/net/src/track.ts:758-840`, `js/net/api/index.api.md`)**:
  - Add `frameLimit?: number` to `Track.FetchGroupOptions`, validating a positive safe integer (`>= 1`, rejecting `0`, negatives, non-integers, and values above `Number.MAX_SAFE_INTEGER` with `RangeError`, matching Rust's `Option<NonZeroU64>`).
  - Do not add public `Track.FillGroups.{frameEnd, acceptBounded}` or change `FillGroups` in `js/net/api/index.api.md`: keep bounded-fill support internal to `js/net/src/fill.ts` (`fillOps`) and `js/net/src/group.ts` (used by local `fetchGroup` and JS `lite-07` relay forwarding), matching Rust's deferral of a public dynamic-producer bounded-fill API to `0.23`.
  - Cleanly separate `frameLimit?: number` (exclusive count from frame 0) from `wire.ts:29`'s existing internal `frameEnd?: number` (inclusive `lite-05/06` `FETCH` end frame) so the two cannot be confused by off-by-one semantics.
- **Cache provenance and local fetch (`js/net/src/fill.ts`, `js/net/src/group.ts`, `js/net/src/broadcast.ts`, `js/net/src/track.ts`)**:
  - Add a read-side frame cap on `Group.Consumer` (ending cleanly with `undefined` after `frameLimit` frames) and back-cut provenance (`rangeEnd`) on `Group.Producer` / `GroupState` (rejecting `finishAt` on back-cut copies) so a bounded cached copy never displaces a whole copy and never answers a later whole-group or wider-bound `fetchGroup` or `subscribe`.
  - Keep bounded fill helpers internal in `js/net/src/fill.ts` (`fillOps`) and `js/net/src/group.ts`, and update local `broadcast.ts:fetchGroup` (`js/net/src/broadcast.ts:461`) to honor `frameLimit` (serving cached copies covering `0..frameLimit`, otherwise requesting a bounded fill and capping the returned `Group.Consumer`).
- **Wire, relay, and failover (`js/net/src/lite/subscriber.ts`, `js/net/src/lite/publisher.ts`, `js/net/src/resume.ts`)**:
  - In `js/net/src/lite/subscriber.ts:2360-2490` (`fetchGroup` / `#runFetchSubscribe`): update `#fetches` coalescing so a whole-group or wider-bound fetch never joins a narrower bounded fetch (while a narrower fetch may mirror a wider/whole in-flight fetch with a local cap); send `end: { absolute: key, frame: frameLimit }` on the `lite-07` one-shot `SUBSCRIBE + FIN` range; mark the produced `Group.Producer` back-cut when closed by bare `FIN` without `GROUP_END`.
  - On `lite-05/06` (`js/net/src/lite/subscriber.ts:4477`), widen public `frameLimit` fetches to whole-group wire fetches while capping the returned `Group.Consumer` locally at `frameLimit` (keeping `cached: true` only for internal `lite-05/06` `FetchOptions.frameEnd`).
  - In `js/net/src/lite/publisher.ts:1440-1520` (`#runSubscribe`), mirror the Rust relay single-group frame-capped path: when `hasRanges(this.version)` and `msg.ranges?.length === 1` with same-group `Absolute` bounds `end.frame > start.frame`, serve via `consumer.fetchGroup(key, { priority, frameStart: start.frame, frameLimit: end.frame, signal: left.signal, drain })` (emitting `SUBSCRIBE_START`, streaming frames `start.frame..end.frame` with bare `FIN` or `GROUP_END`, mapping refusals to `SKIP`/`OLD`/`DROP`/`END`, and falling back to `#runTrack` if a `SUBSCRIBE_UPDATE` arrives on a non-FINned stream) so a JS relay both requests and delivers bounded copies without loosening subscription whole-group invariants.
  - In `js/net/src/resume.ts:5465-5540`, preserve `frameLimit` across failover recovery and end cleanly when `index >= frameLimit`.

### 4. Ranged frame-prefix reads in `moq-archive` (`rs/moq-archive/src/consumer/`)

- **Byte-ranged frame reads (`rs/moq-archive/src/consumer/object.rs`)**:
  - Add a frame-range read helper (e.g., `object::read_frames`) that computes the exact byte offset span inside `entry.payload` from the already-loaded `Table`'s per-frame `Header.size` entries.
  - If `Key::Group(path, sequence)` is already cached whole in `shared.cache`, slice frames `start..end` from memory with zero storage GETs. Otherwise issue a single `get_range(&object.path, byte_start..byte_end)` for only the requested frames without reading neighbouring groups and without inserting the partial slice into `Key::Group(path, sequence)` (so whole-group cache entries stay whole).
- **Bounded fill handling (`rs/moq-archive/src/consumer/track.rs`)**:
  - In `serve_stored` (`track.rs:975-1205`), read `let frame_end = fill.frame_end(sequence);`. Ensure `fill.takes(*start, ...)` returns `false` when `frame_end.is_some()` so `object::open` reads only the `TABLE_READ` prefix rather than the whole object.
  - When `frame_end` is satisfied within the first object(s) (including frame 0 in the first object), skip loading unnecessary continuation objects while still checking `index.torn` and validating timestamps on the frames being served.
  - If the stored group is settled/complete (`end.is_some()`) and has `<= frame_end` frames in total (for example, a 1-frame marker group), serve it whole via `fill.accept(sequence, None)` and `finish(producer, end)` so it caches whole with zero wasted reads.
  - Otherwise (strict prefix, or unsettled group past `frame_end`), fetch only the frame-prefix byte range via `object::read_frames`, accept via `fill.accept_bounded(sequence, None)`, write frames `frame..cap`, and close without `GROUP_END` (`finish(producer, None)`).
  - In `serve_open` (`track.rs:815-920`) and `read_chunk` (`track.rs:923-955`), pass `fill.frame_end(sequence)` into the storage read so `read_chunk` avoids whole-object `load` and reads only the requested frame span via `object::read_frames` when bounded; accept via `fill.accept_bounded` and stop `replay_open` at `cap` so probing an open group on a growing archive never downloads frames past the limit.

### 5. Wire `moq-hls` VOD and live probes (`rs/moq-hls/src/export/`)

- Update `Rendition::probe` (`rs/moq-hls/src/export/rendition.rs:3600-3609`) to accept a frame limit (or split `probe_first` for 1-frame probes vs unbounded `probe`):
  - Pass `frame_limit = Some(NonZeroU64::MIN)` (`1`) for `"size"` probes in `rs/moq-hls/src/export/rendition/vod.rs` (`poll_sizes`) and `"marker"` probes in both `vod.rs` (`Step::Marker`) and the live index (`rs/moq-hls/src/export/rendition.rs:4621`).
  - Keep `"tail"` probes (`Step::Tail` in `rendition.rs:4549` and `vod.rs`) unbounded (`None`) because they read all frames of the final group to compute the last sample's duration.
  - Update any stale comments in `rendition.rs` / `vod.rs` saying `fetch_group` downloads the whole group.

### 6. Tests and verification

- **`rs/moq-net`**:
  - Unit tests for `group::Fetch::with_frame_limit`, `_archive`-gated `FillGroups::{frame_end, accept_bounded}`, and the `group::Producer::finish_at` back-cut guard: whole cached group serves capped consumer; bounded copy satisfies `<= cap` fetches and never satisfies whole-group or `> cap` fetches or subscriptions; concurrent bounded and whole-group fetches do not starve the whole-group fetch.
  - Wire, relay, and failover tests: cold pre-`TRACK_INFO` `lite-07` bounded fetch sends `Position(key, limit)` on the first round trip; multi-hop relay forwards the frame cap upstream and caches only a back-cut copy so a subsequent whole-group fetch still fetches the full group; failover recovery preserves `frame_limit`; `lite-05/06` and `ietf` fall back cleanly to whole-group wire fetch with local capping.
- **`js/net`**:
  - Unit and protocol tests mirroring Rust: `RangeError` validation on invalid `frameLimit`, local cache and internal `fillOps` bounded-fill provenance, `lite-07` `Position` end encoding and coalescing, JS relay forwarding, failover recovery, `lite-05/06` fallback, and updated `js/net/api/index.api.md` (adding only `Track.FetchGroupOptions.frameLimit`).
- **`rs/moq-archive` (`rs/moq-archive/src/consumer/tests/traffic.rs`)**:
  - Fetching frame 0 (`frame_limit = 1`) of a multi-frame group downloads only the object table prefix plus frame 0's byte range (never later frames or continuation objects), leaves `Key::Group` unpolluted, and a follow-up whole-group fetch downloads and serves all frames cleanly.
  - Fetching a 1-frame complete group with `frame_limit = 1` caches whole and serves a subsequent whole-group fetch with zero extra GETs.
- **`rs/moq-hls` (`rs/moq-hls/src/export/archive_tests.rs` / `vod.rs`)**:
  - Listing an `avc3` or `VP8` VOD recording with multi-frame GOPs over a `moq-lite-07` session (including through a relay) downloads only frame tables plus frame 0 of each probed keyframe (asserting probe bytes stay bounded to keyframe headers/frame 0 rather than full GOPs), and fetching a segment afterwards delivers complete multi-frame GOPs.
- Run `just api-diff --deny`, `just test interop --all`, and `just ci`.

Public API: additive `moq_net::group::Fetch::{frame_limit, with_frame_limit}` in Rust and mirrored `@moq/net` `Track.FetchGroupOptions.frameLimit` in JS (`FillGroups::{frame_end, accept_bounded}` stay behind `#[cfg(feature = "_archive")]` in Rust and internal `fillOps` in JS; a public dynamic-producer bounded-fill API is deferred to `0.23` after `/quest/0.23/group-finish-end.md`). Wire: none (uses existing `moq-lite-07` `Position` range bounds and bare `FIN`).

## Required

- [VOD and range HLS playlists over an archive in moq-hls](/quest/0.22.x/hls-archive-vod.md) - ships `rs/moq-hls/src/export/rendition/vod.rs`, whose size and marker probes this quest switches to bounded fetches

## Closes

- [#13640](https://github.com/moq-dev/moq/issues/13640)

## Related

- [Open the newest archived group on demand instead of downloading its payload upfront](/quest/0.22.x/archive-lazy-newest-group.md) - also edits `rs/moq-archive/src/consumer/` and its storage-traffic tests
- [Require an explicit group end on finish and make dropping a group keep its frames](/quest/0.23/group-finish-end.md) - replaces deprecated end-less `group::Producer::finish()` used to close back-cut copies in `0.22.x`; any public dynamic-producer bounded-fill API is deferred to `0.23` once dropping the writer provides the non-deprecated partial-close surface
