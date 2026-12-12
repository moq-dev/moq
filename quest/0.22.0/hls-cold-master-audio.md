# [S] Wait for enabled audio renditions before serving cold HLS master playlists

## Goal

Wait for every enabled non-refused own audio and video rendition in `moq-hls`'s `Broadcaster::advertised()` (still bounded by `READY_TIMEOUT` and releasing refused renditions) so cold-export HLS `master.m3u8` responses stop omitting declared audio and causing silent sessions, without changing HTTP routes, `include` rendition handling, DASH `manifest_of`, or playlist formats.

## Plan

Imported 2026-12-07 from [moq-dev/moq#11078](https://github.com/moq-dev/moq/issues/11078). Placed in `0.22.x` as a Wave 1 patch-safe bug fix in shipped `moq-hls`.

Decided 2026-12-07 (maintainer, `/quest-import` of [#11078](https://github.com/moq-dev/moq/issues/11078)):
- ✅ Scope the fix to own enabled non-refused audio and video renditions in HLS `master.m3u8` only (rejected: also waiting on external `include` renditions and changing DASH `manifest_of`).

Verified state on `main`:
- `rs/moq-hls/src/server/routes.rs:110-119` (`master_of`) awaits `timeout(READY_TIMEOUT, broadcaster.advertised())`, then renders `broadcaster.variants(query)`.
- `rs/moq-hls/src/export/renditions.rs:538-568` (`Producer::poll_advertised`) filters strictly on `rendition.kind == Kind::Video && rendition.is_enabled() && rendition.poll_refused(waiter).is_pending()`, ignoring enabled audio renditions.
- `rs/moq-hls/src/export/mod.rs:365-367` (`master_playlist`) emits only already-advertised renditions, so when video advertises before audio on a cold export, the first `master.m3u8` omits `#EXT-X-MEDIA:TYPE=AUDIO` and `AUDIO="audio"`, leaving stock HLS players silent for the session.

Implementation guidance:
- Update `Producer::poll_advertised` in `rs/moq-hls/src/export/renditions.rs` to wait for all own enabled non-refused renditions (`Kind::Video` and `Kind::Audio`), still returning ready once all such renditions are advertised (or refused) and bounded by `READY_TIMEOUT` at the route handler.
- Update the doc comment on `Broadcaster::poll_advertised` (`rs/moq-hls/src/export/mod.rs:310-327`) to reflect audio + video.
- Add a regression test verifying that when video advertises before audio on a cold export, `master.m3u8` waits until audio advertises (or is refused) and includes `#EXT-X-MEDIA:TYPE=AUDIO` and `AUDIO="audio"`.

Public API: none. Wire: none.

## Closes

- [#11078](https://github.com/moq-dev/moq/issues/11078)
