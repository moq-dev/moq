# [M] Pin listed HLS segments and unread archive groups in the relay cache

## Goal

Pin listed, open, and grace-window segment groups in `rs/moq-hls` and unread cached groups in `rs/moq-archive` via crate-local sidecar pins backed by [rattle-cache-consumer-pins.md](/quest/0.23.x/rattle-cache-consumer-pins.md), without exposing internal group ranges or producer pin hooks in public APIs and without double-holding archive budget memory across object-store PUTs.

Non-goals: adding public embedder pin APIs or exposing `Row::groups` in `moq-hls` or `moq-archive`; holding cache pins across S3/object-store PUTs; blocking HLS listing or archive recording when `cache.pins` is exhausted; unifying `moq-hls`'s live and VOD engines (tracked independently in [hls-unified-index-spike.md](/quest/0.23.x/hls-unified-index-spike.md)).

## Plan

Decided 2027-01-01 (maintainer, [#15151](https://github.com/moq-dev/moq/issues/15151)):

- ✅ Wire both `rs/moq-hls` and `rs/moq-archive` via crate-local pins using Rattle's bounded and sliding/live range pins, releasing each archive group's pin as soon as its frames are copied into `Building` (never holding pins across S3 PUTs) (rejected: HLS-only wiring; exposing internal group ranges/hooks to embedders; holding archive pins across S3 PUTs and double-holding memory alongside `#15137`'s `Budget`).

### Steps

1. **`rs/moq-hls` crate-local sidecar pins:**
   - Keep pure `segments::State` (`rs/moq-hls/src/export/segments.rs:88-127,420-600`) and `Row` (`rs/moq-hls/src/export/segments.rs:265-305`, preserving `Row: Clone`) pin-free so the exhaustive `klaw` window model in `rs/moq-hls/src/export/segments/model.rs` stays pure and intact.
   - Maintain a crate-local pin sidecar synchronized with `segments::Producer` mutations (`push_all`, `set_open`, `clear`, `clear_window`, `leave`, `end`, `unserve`, `fail`, `cut`, `remove`, grace pruning, and drop):
     - Pin groups belonging to `open` (LL-HLS parts), `rows` (listed segments), and `grace` (RFC 8216 6.2.2 post-listing grace window).
     - Cover both **media renditions** (`rs/moq-hls/src/export/rendition/index.rs:13-63`, where `Reader::Headers` carries the payload `track::Consumer` alongside `meta::Ordered` for timed Legacy/Raw/LOC tracks and `Reader::Payload` reads payload directly, plus `rs/moq-hls/src/export/rendition/watch.rs:28-85`) and **text renditions** (`rs/moq-hls/src/export/rendition/text.rs:151-475`, pinning the cue-bearing groups referenced by `Index::groups` / `Index::row` across open and listed segments). Because `Reader::Headers` lists segments from metadata before payload is cached across a `moq-lite-07` hop (`rs/moq-hls/src/export/rendition/fetch.rs:26-27`), use the live-attaching bounded range pin from [rattle-cache-consumer-pins.md](/quest/0.23.x/rattle-cache-consumer-pins.md) so payload groups automatically pin as soon as the first player fetch inserts them into the cache, protecting subsequent player GETs under cache pressure for the remainder of `rows` + `grace`.
     - Release pins immediately as soon as a segment leaves `grace`, `open` rolls over or clears, a window resets/leaves/cuts/fails, or the rendition drops, ensuring idempotent updates with zero duplicate leaks.
     - Degrade cleanly when `pin` returns `None` (`cache.pins` exhausted): continue listing and serving unpinned as today, relying on `moq_relay_cache_pin_refused_total` plus a rate-limited `tracing::warn!` for operator visibility.
     - Keep the sidecar pin owner cleanly separated from `segments::State` internals so it remains compatible with [hls-unified-index-spike.md](/quest/0.23.x/hls-unified-index-spike.md) if `PlaylistIndex` replaces the dual live/VOD indexing engine.
2. **`rs/moq-archive` sliding/live range pin:**
   - On each recorded track's subscription in `Track::run` (`rs/moq-archive/src/producer/track.rs:541-698`), attach the sliding/live range pin from [rattle-cache-consumer-pins.md](/quest/0.23.x/rattle-cache-consumer-pins.md) starting at `self.next.map_or(0, |next| next.group)` so newly arriving unread groups are pinned automatically without spawning a concurrent arrival-watcher task.
   - This protects unread cached groups while `Track::run` is blocked in `self.write().await` (`track.rs:597`) or while `Track::poll_frame` (`track.rs:706-751`) is waiting on `#15137`'s shared producer `Budget` (`claim.poll(waiter)` at `track.rs:739`).
   - Advance the sliding pin's floor immediately to `sequence + 1` as soon as a group finishes copying its frames into `Building` (or ends/aborts in `Track::frame`, `track.rs:768-799`, or is skipped below `self.next.group` at `track.rs:656`). **Never** hold cache pins across S3/object-store PUTs: once frames are copied into `Building`, `#15137`'s `Budget` owns their memory, and releasing the cache pin prevents double-holding, `Budget`/`cache.pins` deadlocks, and starving `moq-hls`.
   - Never block waiting on `cache.pins`: if the pin budget is exhausted, degrade cleanly to unpinned reading with `moq_relay_cache_pin_refused_total` and a rate-limited warning.
   - Drop the pin handle on every exit path from `Track::run` (clean track end, track error, subscribe refusal, `Event::Finish`, or future cancellation/drop) so zero pinned bytes leak.
3. **Integration tests & negative controls:**
   - Add integration tests exercising shared relay cache pressure (`pool.resize(0)` / tight capacity) with both `moq-hls` and `moq-archive`:
     - **`moq-hls` pressure & lifecycle:** verify media segments (`open` LL-HLS parts, `rows` listed segments, and `grace` segments), a **headers-only (`Reader::Headers`, e.g. Legacy/LOC over `moq-lite-07`) rendition with a remote publisher** (distinct pool, publisher drops old groups after first player fetch so payload enters the relay cache only on demand and must attach to the segment's live-attaching range pin to serve a second player after `pool.resize(0)`), and text-rendition cue groups survive cache pressure and serve complete responses; verify readback of `pinned` bytes rising while held and returning to `0` after grace expiry, window reset, replacement cut, and rendition drop.
     - **`moq-archive` pressure, `Budget` coordination, & early release:** verify unread groups arriving while `Track::run` is blocked on `#15137`'s `Budget` or slow `store.write()` survive cache pressure and record completely; verify each group's cache pin releases immediately after copying into `Building` (before slow S3 PUTs finish) so `pinned` returns to `0` during in-flight PUTs with zero deadlock against `Budget`; verify cancellation/failure drops all pins immediately.
     - **Exhaustion & recovery:** verify `cache.pins = 0` or a saturated pin budget never blocks HLS or archive, increments `moq_relay_cache_pin_refused_total`, and resumes pinning once earlier pins drop.
     - **Negative controls:** run the same pressure scenario with `cache.pins = 0` (unpinned) and assert that the same HLS segments and unread archive groups are evicted without pins.
   - Run `just api-diff --deny --changed=origin/main`, `just test rs` (including `moq-hls`, `moq-archive`, and `moq-relay` integration suites), and `moq-hls`'s `segments/model.rs` `klaw` tests.

Public API: none. Wire: none.

## Required

- [Add bounded consumer pins and sliding live-range pins to Rattle group_cache and moq-relay](/quest/0.23.x/rattle-cache-consumer-pins.md) - provides Rattle bounded and sliding/live range pins, governor pin budget, and refusal counter

## Closes

- [#15151](https://github.com/moq-dev/moq/issues/15151)

## Related

- [Spike: unified moq-lite-08 stateless timeline index for moq-hls](/quest/0.23.x/hls-unified-index-spike.md) - keep HLS sidecar pin lifecycle decoupled from pure window state so it composes cleanly with `PlaylistIndex`
