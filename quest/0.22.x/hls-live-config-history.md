# [S] Read catalog history on every live HLS export

## Goal

Every live HLS export in `moq-hls`, regardless of `--window` length, reads the broadcast's recent catalog history via `moq_mux::catalog::History` before subscribing to media and starts listing at the last conforming in-place config change on that track so segments produced under an older config are never listed under the newest init segment.

Boundaries:

- Applies to every initial live `WatchMedia` start on a timed track when the broadcast has a catalog track (`fanout.format` is set). Embedders supplying catalogs directly without a broadcast catalog track and in-process predecessor handovers (`Step::Previous`, which already carries `follow.after = boundary`) keep their existing behavior.
- Covers conforming in-place live-state updates permitted on an existing track name by the hang draft's Track Identity section (`drafts/draft-lcurley-moq-hang.md:140-152`) and `check_identity` (`rs/moq-mux/src/catalog/tracks.rs:412`) that change the HLS init segment (`normalize_video`/`normalize_audio` in `rs/moq-hls/src/export/rendition.rs:456-483` and `moq_mux::container::fmp4::Muxer`): in-band video resizes (`codedWidth`/`codedHeight` on `avc3`/`hev1`/`vp09`/`av01`), `color` (`colr`/`mdcv`/`clli`), `projection`/`stereo`, and audio `layout`. Track-identity changes (`codec`, `description`, `container`) are forbidden in place by the draft and refused by `check_identity` (conforming publishers mint a new track name, which holds no pre-change groups), so this quest spends no cycles on protocol-violating in-place `description` edits.
- No public API breaks and no wire or stored format changes.

## Plan

Decided 2026-12-24 (maintainer, `/quest-import` of [moq-dev/moq#13651](https://github.com/moq-dev/moq/issues/13651)):

- ✅ Read catalog history on every live HLS export using `moq_mux::catalog::History` (from [moq-dev/moq#13609](https://github.com/moq-dev/moq/pull/13609)) and start at the last config change (rejected: restricting the history read to windows longer than `FEED_MAX_DELAY` 30 s; leaving live exports to list pre-change segments under the newest init).

### Background and code pointers

- Triage showed this affects every live window on `main`, not only windows of 30 s or less: [moq-dev/moq#13661](https://github.com/moq-dev/moq/pull/13661) landed `Rendition::reach()` (`rs/moq-hls/src/export/rendition.rs:1188`), which covers the whole configured `--window` (floored at `FEED_MAX_DELAY`, 30 s, and capped at `segments::MAX_SEGMENTS`, 256 segments). `index::Opening::new()` (`rs/moq-hls/src/export/rendition/index.rs:69`) joins `rendition.reach()` behind the live edge with no catalog history read, and `WatchMedia` (`rs/moq-hls/src/export/rendition.rs:4310-4360`) subscribes immediately with `follow.after = None`.
- When a conforming publisher updates live-state init fields on the same track within `reach()` of a live export join:
  - On metadata-indexed tracks (`avc1`/`hvc1`/`mp4a`/`Opus` with in-place `color`, `projection`/`stereo`, or audio `layout` updates), there is no keyframe probe at all, so pre-change segments are listed directly under the newest init (`colr` transfer/primaries or channel layout mismatch).
  - On payload-indexed in-band codecs (`avc3`/`hev1`/`vp09`/`av01` with an in-place `codedWidth`/`codedHeight` resize), `WatchMedia` starts with the newest catalog dimensions in `follow.size`, reads older pre-resize keyframes from before the change, and either lists pre-resize segments under the new init or triggers a bogus backwards `follow.resized` handover (`rs/moq-hls/src/export/rendition.rs:3726-3730`).
- PR [moq-dev/moq#13609](https://github.com/moq-dev/moq/pull/13609) introduces `moq_mux::catalog::History` (and prototyped `vod::Since` / `Step::Reach` only for `back > FEED_MAX_DELAY`).
- Note on catalog timestamps: live publishers emit catalog edits on real-time `clock.now()` (`rs/moq-mux/src/catalog/producer.rs:625`), which tracks media time, and `moq-mux` also accepts explicit media timestamps via `emit(..., Some(at))`. Media-timestamping faster-than-real-time container importers is tracked separately in [mux-export-catalog-history](/quest/0.22.x/mux-export-catalog-history.md).

### 1. Run bounded catalog-history config lookup on every live export (`rs/moq-hls/src/export/rendition.rs`, `rs/moq-hls/src/export/rendition/vod.rs`)

- First reproduce the failure on `main` with a conforming in-place update on the same track (both an in-band `avc3` `codedWidth`/`codedHeight` resize and an in-place `color` or audio `layout` update within both `<= 30s` and `> 30s` live windows).
- On every initial live `WatchMedia` start (`!follow.succeeds`, i.e., not taking over from an in-process predecessor via `Step::Previous`), when the broadcast has a catalog track (`fanout.format.get()` is `Some`) and the media track has a `timescale`, run `Step::Reach` using `moq_mux::catalog::History` (removing any `back <= FEED_MAX_DELAY` bypass if still present after `#13609`, or wiring `vod::Since` + `Step::Reach` on top of `rendition.reach()` from `#13661` if `#13609` drops its duplicate `#13623` reach path).
- Scope the catalog-history scan to `rendition.reach()` behind the catalog track's `largest` timestamp (rather than scanning from time `0` over the entire broadcast lifetime) and ignore/coalesce updates where `matches_video`/`matches_audio` stays true (such as measured `bitrate`, `jitter`, or `framerate` updates) so long-running broadcasts with frequent bitrate updates never hit `MAX_UPDATES` (`RangeTooLong`) and regress `#13661`.
- Keep `Step::Reach` bounded (`MAX_UPDATES` and `kio::coop::Budget`) and avoid holding an `Arc<Rendition>` across awaits (upgrade `self.rendition` per poll, so a pending history scan never pins a retired rendition alive).
- Once `Since` returns the timestamp of the last transition into `rendition`'s current normalized config (`since`), set `follow.after` to `vod::key(since, scale).checked_sub(1)` so `Follow::open` (`rs/moq-hls/src/export/rendition.rs:4008`) and `Follow::place` (`rs/moq-hls/src/export/rendition.rs:4147`) exclude every segment containing pre-change groups and begin listing at the first whole segment decoded under the current config.
- Ensure pre-change groups (`sequence <= follow.after`) that still flow through the grid before the first listed segment never trigger a false in-band resize handover (`follow.resized` / `claim.resized` in `rs/moq-hls/src/export/rendition.rs:3726-3730`).
- Preserve `#13661`'s full-window behavior for unaffected streams:
  - When no config change is found within `rendition.reach()`, or when the catalog track is untimed (no timescale), keep the full `rendition.reach()` join rather than falling back to `Duration::ZERO`.
  - Fall back to live-edge join (`Duration::ZERO` initial reach while preserving `FEED_MAX_DELAY` staleness budget once caught up) only if a catalog-history read error prevents checking the window or an observed config change carries an unresolvable timestamp.
  - After `Step::Reach` finishes, subscribe with `feed(reach, reach)` (or live-edge join on fallback) and preserve `#13661`'s tightening back to `FEED_MAX_DELAY` once caught up.

### 2. Verification

- Add regression tests in `rs/moq-hls/src/export/mod.rs` or `rs/moq-hls/src/export/archive_tests.rs` using conforming in-place live-state config updates on the same track (published with media-aligned timestamps):
  - Default short live window (`<= 30s`, e.g. 16 s) starting within 30 s of an in-place `avc3` `codedWidth`/`codedHeight` resize (and an in-place `color` or audio `layout` update on a metadata-indexed track) lists only segments from the last config change onward and triggers no spurious pre-change resize handover.
  - Long live window (`> 30s`, e.g. 60 s) crossing a conforming in-place config change lists from the last config change onward, and still lists the full window when no config change occurred (including after many bitrate-only catalog updates and on an untimed catalog, verifying `#13661` does not regress).
  - Catalog read failure inside `Step::Reach` falls back to live-edge join rather than listing pre-change segments under the newest init; embedder-supplied catalogs without a broadcast catalog track keep working.
- Run `just ci` and `just rs hls-conformance`.

Public API: none. Wire: none. Stored format: none.

## Required

- [VOD and range HLS playlists over an archive in moq-hls](/quest/0.22.x/hls-archive-vod.md) - ships `moq_mux::catalog::History` and `fanout.format` catalog-track discovery

## Closes

- [#13651](https://github.com/moq-dev/moq/issues/13651)

## Related

- [moq-dev/moq#13609](https://github.com/moq-dev/moq/pull/13609) - open PR introducing `moq_mux::catalog::History`
- [moq-dev/moq#13661](https://github.com/moq-dev/moq/pull/13661) - landed `Rendition::reach()` covering the whole `--window` on `main`
- [Replay catalog history in unbounded fMP4, MP4, H.264, and H.265 exports](/quest/0.22.x/mux-export-catalog-history.md) - plans media-timestamped catalog updates for faster-than-real-time container importers
- [Fix HLS VOD zero-length gap downgrades and staggered rendition starts](/quest/0.22.x/hls-vod-gaps-and-staggered-starts.md) - sibling `0.22.x` `moq-hls` quest also built on `hls-archive-vod`
