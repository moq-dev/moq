# [S] Avoid starting root live watchers for cold HLS Server range and recorded requests

## Goal

A cold `moq_hls::Server` answering a recorded master (`master.m3u8?start=...`), media range playlist, recorded init (`{hash}.{first}`), or recorded segment request reads only what that request needs without starting root live watchers, while the first live request (live master, live media playlist, DASH manifest, live init, or non-recorded segment) starts every root watcher once as today; public `Broadcaster::new` stays eager, with no public API or wire change.

Boundaries:

- Do not reuse `export/include.rs`'s `lazy` mode (`renditions::Producer::lazy`), which also defers `Media::bind` resolution, changes `is_lazy()` request deadlines, and tears down live watchers after idle release.
- Keep public `Broadcaster::new` eager so direct embedders and push recorders (`Broadcaster::renditions()` / `segments::Consumer`) see no behavior change.
- No public API or wire changes (`just api-diff --deny` passes).

## Plan

Decided (triage of [moq-dev/moq#13814](https://github.com/moq-dev/moq/issues/13814)): ✅ decouple `Server` root watcher startup from recorded/range requests while keeping `Broadcaster::new` eager and without overloading `include`'s `lazy` mode (rejected: closing after [live-join-history-cutoff](/quest/0.22.0/live-join-history-cutoff.md) lands; reusing `include`'s `lazy` mode).

### Background (`origin/main` includes [moq-dev/moq#13609](https://github.com/moq-dev/moq/pull/13609))

- `renditions::Producer::register` (`rs/moq-hls/src/export/renditions.rs:782`) calls `rendition.watch()` for every root rendition unless `self.fanout.lazy`, and `sync` (`renditions.rs:913`) starts `Hold` waits when `sync.interval` is `None`. `Server::Inner::serve` (`rs/moq-hls/src/server/mod.rs:687`) calls `Broadcaster::start`, which constructs `renditions::Producer::new` (`lazy = false`), so even a single range or segment request on a cold `Server` starts live `WatchMedia` subscriptions on every root rendition.
- `vod()` (`rs/moq-hls/src/server/routes.rs:297`) already resolves via `Found::Rendition` and needs no live window, and `segment()` (`routes.rs:475`) also uses `Found::Rendition`.
- Three server-route catches must be handled together or cold recorded requests will still stall or miss variants, while cold live requests on a multi-server deployment must keep working:
  1. `master_of()` (`routes.rs:256-269`) currently awaits `broadcaster.advertised()` even when `recorded` is `true`, and `Rendition::is_recorded()` (`rs/moq-hls/src/export/rendition.rs:2191`) only returns `true` once `self.live.failure().is_some()` (after a live watcher ran and failed).
  2. `init()` (`routes.rs:451`) currently calls `rendition_for(server, at)` (`Found::Playable`, awaiting `broadcaster.ready()`), which would stall for `READY_TIMEOUT` (5 s) on a cold recorded init (`{hash}.{first}`), whereas a live init hash has no `.{first}` suffix (`rendition.rs:2344`) and inline codecs (`avc3`/`hev1`) need listed live groups from `init_read` (`rendition.rs:2433-2436`) to build it.
  3. `segment()` (`routes.rs:483`) awaits `rendition.indexed(id)` for up to `READY_TIMEOUT` (5 s) so a cold server asked for a live/open segment another server listed does not answer a spurious 404 (`a_cold_server_serves_the_first_part_at_once` at `rs/moq-hls/src/server/routes/tests/parts.rs:505`), while a recorded segment (`recorded()` at `rs/moq-hls/src/export/rendition/vod.rs:254-275`) can be served directly without a live watcher.

### 1. Decouple root live-watcher startup in `Broadcaster::start` (`rs/moq-hls/src/export/renditions.rs`, `rs/moq-hls/src/export/mod.rs`, `rs/moq-hls/src/server/mod.rs`)

- Add a dedicated root-watching state on `Fanout` / `Feed` (for example `watching: bool` guarded under `Feed` or an `AtomicBool`, separate from `fanout.lazy`):
  - `Broadcaster::new` keeps `watching = true` (eager, unchanged).
  - `Server::Inner::serve` (`rs/moq-hls/src/server/mod.rs:687`) starts `Broadcaster::start` with `watching = false` and `lazy = false` (preserving eager `Media::bind` resolution, authorization, and `poll_resolved`).
- In `renditions::Producer::register` (`renditions.rs:782`) and `sync` (`renditions.rs:913`), spawn `rendition.watch()` and `Hold` waits only when `watching` is `true`.
- Add `pub(crate) fn start_watching(&self)` on `Broadcaster` / `renditions::Producer`:
  - Atomically transitions `watching` from `false` to `true` once, collects all live registered root renditions, releases the `Feed` lock (preserving the lock-order invariant in `register` at `renditions.rs:780`), calls `rendition.watch()` on each, and triggers `Hold` waits if `sync.interval` is still `None`.
  - Subsequent calls are no-ops, and any rendition registered afterward watches immediately as today.

### 2. Keep recorded/range/init/segment routes off live watchers (`rs/moq-hls/src/server/routes.rs`, `rs/moq-hls/src/export/mod.rs`, `rs/moq-hls/src/export/rendition.rs`)

- **Start root watchers on the first live request**: call `broadcaster.start_watching()` on live master (`master_of` when `!recorded`), live media playlist (`media` after `recorded(query)` returns `Ok(None)`), DASH manifest (`manifest_of`), live init (plain `{hash}`), and segment misses on `recorded(id)`.
- **Recorded master (`master_of` when `recorded == true`)**:
  - Do not call `start_watching()` and do not await `broadcaster.advertised()`.
  - Wait only for the root catalog and rendition bindings (plus includes' catalogs/bindings, via `poll_catalogued` / `poll_resolved`) instead of waiting for live segments.
  - Update `broadcaster.variants(..., recorded = true)` (`export/mod.rs:644`) and `Rendition::is_recorded()` (`rendition.rs:2191`) so an authorized, resolved, non-minted rendition is listed for a recorded master both before live watching starts and after a live window failure (still excluding failed broadcasts / unauthorized / minted renditions).
- **Range media (`vod()` at `routes.rs:297`)**: stays on `Found::Rendition` and never starts live watchers.
- **Init (`init()` at `routes.rs:451`)**: branch on whether `hash` is a recorded init (`hash.contains('.')`, matching `rendition.rs:2344`):
  - Recorded init (`{hash}.{first}`): do not start root watchers; use `rendition_found(server, at, Found::Rendition)` so cold recorded init requests go straight to `rendition.init_with_sources(hash)` -> `recorded_init` without waiting for a live segment.
  - Live init (plain `{hash}`): call `broadcaster.start_watching()` and keep `rendition_for(server, at)` (`Found::Playable`) so a cold server serving a live init (including inline `avc3`/`hev1` codecs) starts watching and serves 200.
- **Segment (`segment()` at `routes.rs:475-483`)**: when the broadcaster is not yet watching, try `rendition.recorded(id)` first and serve any hit directly (both whole and ranged) without starting live watchers or stalling on `READY_TIMEOUT`; on a miss (`Ok(None)`, such as an open or live segment), call `broadcaster.start_watching()`, await `kio::clock::timeout(READY_TIMEOUT, rendition.indexed(id))`, and serve via `whole`/`ranged` (`parts_with_sources(id)`) as today. Once live watching is already active, keep the existing `rendition.indexed(id)` -> `whole`/`ranged` path unchanged.

### 3. Verification

- Add an archive object-read-count test directly through `moq_hls::Server::respond` (in `rs/moq-hls/src/export/archive_tests/vod.rs` or `rs/moq-hls/tests/integration/recording.rs`; `a_range_downloads_its_own_tables` at `archive_tests/vod.rs:200` constructs `renditions::Producer::lazy` directly and misses `Server`):
  - On a cold multi-rendition archive, request `master.m3u8?start=0`, a single rendition's range `media.m3u8?start=...&end=...`, a recorded init segment (`{hash}.{first}`), and a recorded segment via `Server::respond`; assert zero live watchers started, zero unrequested renditions' frame tables or payloads were downloaded, and zero `READY_TIMEOUT` stalls occurred.
  - Then send a live request (`master.m3u8`, live `media.m3u8`, or `manifest.mpd`) to the same `Server` and assert every root watcher starts once and serves live playlists/manifests cleanly.
- Verify existing `Broadcaster::new` eager-watcher, push-recorder, and cold-server live segment/init tests pass unchanged, explicitly including `a_cold_server_serves_the_first_part_at_once` (`rs/moq-hls/src/server/routes/tests/parts.rs:505`) plus a cold-server live inline-codec (`avc3`/`hev1`) init request with no prior playlist request.
- Run `just ci`, `just rs hls-conformance`, and `just api-diff --deny --changed=origin/main`.

Public API: none. Wire: none.

## Closes

- [#13814](https://github.com/moq-dev/moq/issues/13814)

## Related

- [Start live joins with finite max_age at live edge minus max_age over history handlers](/quest/0.22.0/live-join-history-cutoff.md) - prioritized ahead in `0.22.0`; bounds archive reads once live watchers do start
- [Start a lazy HLS encoder only when a player fetches media](/quest/0.23/hls-lazy-demand.md) - `0.23` lazy encoder demand for included/transcoded rungs
- [Read catalog history on every live HLS export](/quest/0.22.x/hls-live-config-history.md) - sibling `0.22.x` `moq-hls` quest
- [Fix HLS VOD zero-length gap downgrades and staggered rendition starts](/quest/0.22.x/hls-vod-gaps-and-staggered-starts.md) - sibling `0.22.x` `moq-hls` quest
