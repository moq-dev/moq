# [S] Filter end-bounded presentation windows in moq-hls and warn once

## Goal

`rs/moq-hls` stops silently serving end-bounded presentation-windowed renditions that HLS would play past their declared `end` bound, without dropping open live turns:
- Keep serving unwindowed `(None, None)` renditions and open start-only `(Some(start), None)` renditions (how live voice turns are declared, e.g. `second: { start: 1600 }` in `js/watch/src/turns.test.ts:187-198`, whose media begins at `start` and has no end bound).
- Filter out end-only `(None, Some(end))` renditions completely, and do not register newly declared closed `(Some(start), Some(end))` renditions when a live (`end.is_none()`) rendition of that kind is already active (while still keeping finished `(Some(start), Some(end))` renditions served when no live rendition exists for finished VOD/recording playback, and keeping an already-active live rendition draining its playlist if it finishes in place per `Metadata::current` at `config.rs:170-175`).
- Emit a single bounded warning per skipped windowed rendition.

Non-goals: implementing full `[start, end)` segment/playlist clipping in `rs/moq-hls` (follow-up if HLS consumers need mid-track barge-in truncation); changing `rs/hang` or `rs/moq-mux` catalog schemas or breaking `moq-hls` public APIs.

## Plan

Decided 2026-12-31 (maintainer, `/quest-plan` `0.23` audit): ✅ filter unclippable windowed renditions in `rs/moq-hls` + warn once, rather than silently stripping `(start, end)` to `(None, None)` and serving end-bounded barge-in windows as unwindowed timelines (rejected: warn-only while still serving all stripped windows; implementing full `[start, end)` HLS clipping in `0.23.x` instead of filtering now). Refined in review so open `(Some(start), None)` live voice turns stay audible in HLS instead of leaving an empty audio master.

Baseline verified on `main`:
- `rs/moq-hls/src/export/rendition/config.rs:74-76,89-91,112-114` unconditionally zeroes `(config.start, config.end) = (None, None); config.timescale = 1_000` during normalization.
- `rs/moq-hls/src/export/renditions.rs:1068-1144` calls `live.retain_current()` (`rs/hang/src/catalog/mod.rs:84-92`, which treats `config.end.is_none()` as live and drops ended renditions from `live` when an enabled live rendition exists), yet still registers and serves `(None, Some(end))` end-only renditions and freshly added superseded `(Some(start), Some(end))` renditions as unwindowed playlists.
- Note why `rs/moq-mux/src/catalog/window.rs:144-167` (`unwindowed()`) must NOT be copied verbatim for `(Some(start), None)`: in a live voice-turn catalog (`first: { start: 0, end: 1200 }, second: { start: 1600 }`), `second` makes `live = true` (dropping `first`) while `unwindowed()` would also drop single-bound `second`, leaving the HLS master with zero audio renditions.

Steps:
1. **Add an HLS-specific window filter helper in `rs/moq-hls/src/export/renditions.rs`**:
   - Per kind (`video`, `audio`, `text`), determine whether an enabled live rendition (`config.end.is_none()`) exists (matching `retain_current()`).
   - Allow `(None, None)` and `(Some(_), None)` (open live turns).
   - Skip `(None, Some(_))` unconditionally (HLS would play past `end` with no start anchor), and skip newly added `(Some(_), Some(_))` renditions whenever a live rendition of that kind already exists (while keeping an already-registered rendition alive via `Metadata::current(false)` if it transitioned live -> finished in place, and serving closed `(Some(_), Some(_))` renditions when no live rendition exists so finished VOD/recording broadcasts keep working).
   - Emit a single bounded `tracing::warn!` per skipped windowed rendition (deduplicated per broadcast/rendition name so repeated catalog updates cannot spam logs).
2. **Tests & verification**:
   - Add tests in `rs/moq-hls` covering:
     - Active voice-turn catalog (`first: { start: 0, end: 1200 }, second: { start: 1600 }`): `second` stays listed and served in the HLS master (audio is never empty), while freshly declared `first` is skipped with one warning.
     - End-only `(None, Some(end))` renditions are excluded from HLS master/media playlists and emit one warning.
     - Closed `(Some(start), Some(end))` finished renditions remain served when no live rendition exists (finished VOD/recording case), and a live rendition that finishes in place keeps serving its playlist via `Metadata::current(false)` when a live replacement arrives (preserving existing `#15011` finished-track behavior).
     - Unwindowed `(None, None)` renditions are unchanged.
   - Run `just rs fast moq-hls` and `just check`.

Public API: none. Wire: none.
