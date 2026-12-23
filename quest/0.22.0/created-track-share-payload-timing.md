# [M] Share payload timing for created tracks when serving metadata separately

## Goal

When a broadcast enables separate metadata serving (`broadcast::Producer::serve_meta` or `serve_timestamps` in `rs/moq-net`, and `Broadcast.Producer.serveMeta` or `serveTimestamps` in `js/net`), tracks created or reserved up front (`create_track`, `unique_track`, `reserve_track`, and `reserve_unlisted_track` in Rust; `createTrack` in JS) share their payload copy for metadata and timing readers by default, sending zero requests to `Requests`. Only track names served on demand through `Requests` receive separate metadata requests.

Pre-creation metadata requests still queued when `create_track`, `unique_track`, or `createTrack` runs are taken over and served from the created payload track rather than left on the handler or refused.

Non-goals: wire changes, relay-side copy reuse ([meta-reuse.md](/quest/parked/meta-reuse.md)), language bindings (neither FFI crate exposes `serve_meta` or `serve_timestamps`), and a per-track opt-in on `track::Producer` (can be added additively later if a caller needs it).

## Plan

Decided 2026-12-22 (maintainer, `/quest-import` of [moq-dev/moq#13253](https://github.com/moq-dev/moq/issues/13253)):

- ✅ With separate metadata (`serve_meta` / `serve_timestamps`, JS `serveMeta` / `serveTimestamps`) enabled on a broadcast, created and reserved tracks share their payload copy for metadata readers by default; only names served through `Requests` get separate metadata requests. Do not add a per-track opt-in on `track::Producer` yet (an on-demand publisher that also wants its tracks listed, such as `moq-archive` in [hls-archive-vod.md](/quest/m3/hls-archive-vod.md), can serve tracks via `Requests` paired with `Requests::lister()` instead, and a per-track opt-in can be added additively later if needed) (rejected: keeping current broadcast-wide behavior; adding a per-track opt-in now).
- ✅ Gate [cut.md](/quest/0.22.0/release/cut.md) on this quest in `0.22.0`: `serve_meta` and `serve_timestamps` are not public on `origin/release` yet (`pub(crate)` in Rust, `hooks.serveMeta` in JS), so landing before the next `0.22` patch cut avoids publishing the mixed-broadcast behavior.
- ✅ Land this quest before draft PR [moq-dev/moq#12416](https://github.com/moq-dev/moq/pull/12416) so `#12416` drops its manual `metadata::mirror` workaround instead of shipping it (rejected: merging `#12416` first).
- ✅ Pre-creation metadata requests: `create_track` (and `unique_track` / JS `createTrack`) also takes over queued metadata requests, handing them off onto the created payload track so early metadata readers are not refused or left on the handler (rejected: leaving pre-creation metadata requests on the handler).

### 1. Rust (`rs/moq-net`)

- **Distinguish created/reserved tracks from handler-served tracks in `state.tracks`:**
  - Both created/reserved tracks and handler-served tracks live in `BroadcastData::tracks` (`rs/moq-net/src/model/broadcast.rs:134`). Today `Requests::poll_requested_track` marks handler-served tracks `renewable` on `Alive` (`broadcast.rs:1180`, `rs/moq-net/src/model/track/producer.rs:2141`) after `poll_pending` releases the broadcast lock and caches the weak entry (`broadcast.rs:1219-1221`).
  - Record whether a payload track was created/reserved vs requested on `TrackState` / `TrackWeak` (set under the broadcast lock when created by `create_track` / `unique_track` / `reserve_track` / `reserve_unlisted_track` or when `create_track` adopts a queued request) so lookup checks see it atomically without racing `poll_requested_track` dropping the lock.
- **Resolve copy choice per use instead of fixing it at handle lookup:**
  - Today `BroadcastState::key` (`broadcast.rs:345-355`) runs once in `Consumer::lookup` (`broadcast.rs:1489-1520`), baking `key.meta` into `track::Consumer` (`rs/moq-net/src/model/track/consumer.rs:14, 240-299`). Keep the caller's requested `Option<crate::meta::Format>` on `track::Consumer` and resolve the copy in `BroadcastState::key` on every `Consumer::resolve_track` (`broadcast.rs:1647-1709`) and `Consumer::peek_track` (`broadcast.rs:1713-1716`) call under the broadcast lock. That way a lazy `meta()` / `timestamps()` handle taken before `create_track` shares the payload copy once created, and one taken while a created track lives still falls through to `Requests` after an unfinished created track drops and stops answering.
  - Under `Metadata::Separate(format)`: follow the exact same retention rule as payload reads of a created track. When a created/reserved payload entry exists in `state.tracks` under `Key::payload(name)` and either `weak.is_live()` (open or finished while its `track::Producer` is held) or `weak.answers(read, state.requests.has_handlers())` (`rs/moq-net/src/model/track/producer.rs:2817`, e.g. bounded subscriptions/fetches below a dropped track's declared end or cut, or, with no `Requests` handler, the further reads its kept history or held groups still serve; a fetch at or beyond the cut is never answered, handler or not), resolve metadata reads to `Key::payload(name)`. Otherwise keep `Key { name, meta: Some(format) }` (with `Format::Times` + `Format::Sizes` still falling back to payload as today). Leave `Metadata::Routed` (origin fronts) unchanged so fronts keep payload and metadata logical tracks apart and delegate each route's copy choice to its source broadcast.
  - In `Consumer::lookup`, also check any live or kept created payload entry when deciding `Unserved::Absent`, so a broadcast with `serve_meta` / `serve_timestamps` and no `Requests` handler still succeeds for created tracks.
- **Take over queued pre-creation metadata requests in `create_track` / `insert_created` (`broadcast.rs:529-593`, also called by `unique_track` at `:707-716`):**
  - When `state.meta` is `Metadata::Separate(format)`, check `state.requests` for a queued metadata request under `Key { name, meta: Some(format) }` alongside `Key::payload(name)` (`broadcast.rs:569-571`).
  - With no payload request queued, first run the existing live-payload conflict check (`insert_track`): while a live payload track holds the name, such as one a handler already took, return `None` as today and leave the queued metadata request for its handler.
  - Otherwise, if only a fresh (unaccepted, non-renewal) metadata request is queued, clear its `TrackState::meta` (`rs/moq-net/src/model/track/state.rs:3347-3366`) to `None` before accepting and caching it under `Key::payload(name)`, so every waiting metadata `Subscribing`, `Resolving`, and `Fetching` handle resolves directly against the created payload track.
  - If both a payload request and a fresh metadata request are queued for `name`, accept the payload track (handling renewal conflict as today) and synchronously hand off the unaccepted metadata request's `TrackState` onto the created payload track (redirecting waiting `Subscribing`, `Resolving`, and `Fetching` handles to join the created payload track and re-register their subscriptions/fetches on wake, with no background task or frame mirroring).
  - Do not flip `TrackState::meta` on a queued metadata renewal that was already accepted by an earlier handler-served metadata copy (end or conflict-reject it cleanly instead of mixing payload and metadata-only groups).
  - Mark `reserve_track` and `reserve_unlisted_track` (`broadcast.rs:675-702`) entries as created so metadata lookups once reserved wait on the reservation instead of asking `Requests`.
- **Docs:** update doc comments on `Producer::serve_meta` and `Producer::serve_timestamps` (`broadcast.rs:438-462`) to state that created and reserved tracks share their payload copy by default and only names served through `Requests` get separate metadata requests (removing "even for a track created with `Self::create_track`").

### 2. JS (`js/net`)

- **Resolve per name against `state.tracks` before `state.metaRequests`:**
  - Created tracks already live in `state.tracks` apart from `state.requests` and `state.metaRequests` (`js/net/src/broadcast.ts:73-78`). Update `lookup` (`broadcast.ts:292-305`), `logical` (`:322-382`), `largest` (`:451-459`), `fetchGroup` (`:467-537`), and `metaView` (`:578-587`) so metadata reads (`meta = true`) check `state.tracks` first with the same retention rule as payload reads (open or finished track kept in `state.tracks` until `removeTrack`, mirroring a held Rust `Producer`, or an unfinished released track that still answers `read` via `hooks.trackAnswers`) before falling back to `state.metaRequests`.
  - Because `metaView` passes `meta = true` per call (`subscribe`, `resolveTrackInfo`, `largest`, `fetchGroup`), resolving per name handles lazy `meta()` / `timestamps()` handles taken before `createTrack` as well as origin fronts (`js/net/src/resume.ts:298-299`).
- **Take over queued pre-creation metadata requests in `takeQueued` (`broadcast.ts:560-568`) and `Producer.createTrack` (`:756-797`):**
  - With no payload request queued, first run the existing check for an open track or live request holding the name (`broadcast.ts:787-792`), returning `undefined` as today and leaving the queued metadata request for its handler.
  - Otherwise also dequeue any unaccepted queued metadata request (`request.meta === true`) for `name` from `state.requested` and `state.metaRequests`.
  - If only an unaccepted metadata request is queued, clear its `#meta` flag (internal hook counterpart to `hooks.metaTrack` in `js/net/src/track.ts:2466`) before accepting and adopting it into `state.tracks`.
  - If both a payload request and an unaccepted metadata request are queued, accept and adopt the payload track and synchronously migrate the metadata placeholder's waiting sinks (`#addSink` at `js/net/src/track.ts:3419`, preferences, audiences, and `info()` / `fetchGroup` waiters) onto the created payload producer before retiring the placeholder.
  - Leave any already-accepted queued metadata renewal safe from mode corruption.
- **Docs:** update JSDoc on `Producer.serveMeta`, `Producer.serveTimestamps` (`broadcast.ts:694-710`), and `Producer.createTrack` (`:744-755`), plus `doc/lib/js/net.md:44` if helpful. No signature changes (`js/net/api/index.api.md` stays unchanged).

### 3. Tests and verification

- **Update existing tests** that currently create `"video"` with `create_track` / `createTrack` while expecting separate metadata requests on `"video"`:
  - Rust `rs/moq-net/src/lite/meta_tests.rs`: `publishers_can_serve_metadata_separately` (`:525`) and `lite08_carries_frame_timing_without_lengths_or_payload` (`:569`) use `chain` (`:107-114`), which calls `create_track("video", info)`. Serve `"video"` through `Requests` instead where testing separate metadata serving.
  - JS `js/net/src/lite/meta.test.ts`: `lite-08 carries timestamps without lengths through a %s` (`:522`) uses `chain` (`:103`), which calls `createTrack("video", ...)`. Serve payload through `requests` instead where testing separate metadata serving.
- **Add tests in both Rust (`rs/moq-net/src/model/broadcast/test.rs`, `rs/moq-net/src/lite/meta_tests.rs`) and JS (`js/net/src/broadcast.test.ts`, `js/net/src/lite/meta.test.ts`):**
  - Created track timing (`timestamps`) and sizes (`meta`) with `serve_meta` and `serve_timestamps` each enabled: reads from the payload copy with zero requests delivered to `Requests`.
  - Reserved track (`reserve_track` and `reserve_unlisted_track` in Rust): metadata reader waits for accept and reads headers from the accepted payload track with zero `Requests` calls.
  - Lazy handle taken before `create_track` / `createTrack`: subscribing after creation shares the payload copy with zero `Requests` calls.
  - Metadata request queued before `create_track` / `createTrack` (both alone and alongside a queued payload request): seamlessly served from the created payload track once `create_track` / `createTrack` runs, with zero refusals and zero handler requests.
  - Metadata request queued while a handler-accepted payload track is live: `create_track` / `createTrack` still returns `None` / `undefined`, and the metadata request stays queued for the handler.
  - Requested track served via `Requests` still gets separate payload and metadata copies, including after renewal.
  - Finished and released created tracks follow payload-read retention parity: a held finished created track (Rust: `Producer` held; JS: finished in `state.tracks` before `removeTrack`) keeps sharing its payload copy for live and history metadata reads with zero `Requests` calls; a released created track (Rust: finished or unfinished `Producer` dropped; JS: closed unfinished) shares for reads `TrackWeak::answers` / `hooks.trackAnswers` accepts (bounded reads below end/cut, plus, with no handler, the further reads its kept groups still serve) and falls through to `Requests` as a separate metadata request (or `NotFound` with no handler) for reads it does not answer (such as an open-ended live join while a `Requests` handler is live, or a fetch at or beyond the cut even with no handler); in JS, a track removed via `removeTrack` always falls through to `Requests` or `NotFound`.
  - Mixed broadcast (created track beside on-demand track) through an origin front and lite-07 / lite-08 relay hops.
- Run `just test interop --all`, `just api-diff --deny`, and `just ci`.

Public API: behavior change only on unreleased `serve_meta` / `serve_timestamps` (`serveMeta` / `serveTimestamps`) with doc comment updates; no signature or wire changes.

## Closes

- [#13253](https://github.com/moq-dev/moq/issues/13253)

## Related

- [Serve metadata readers from the payload copy on lite-07 hops](/quest/parked/meta-reuse.md) - relay-side copy reuse across lite-07 hops (non-goal here)
- [Zero-payload archive and VOD HLS indexing in moq-hls](/quest/m3/hls-archive-vod.md) - downstream consumer of separate metadata serving on on-demand broadcasts
- [moq-dev/moq#12416](https://github.com/moq-dev/moq/pull/12416) - draft `moq-transcode` timing PR that drops its manual `metadata::mirror` workaround once this quest lands
