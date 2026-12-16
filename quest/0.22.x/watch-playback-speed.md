# [M] Variable playback speed on historical playheads in @moq/watch

## Goal

`@moq/watch` supports variable playback speed (`speed`, default `1`, muting audio when `speed != 1` and returning automatically to `1` upon reaching the live edge) on historical playheads using whole-group video over the sliding `Range.end` DVR window at modest speeds and the catalog `thumbnail` track for high-speed skimming, with no `moq-net` partial-group read API.

## Plan

Decided 2026-12-15 (maintainer, `/quest-import` of [moq-dev/moq#11966](https://github.com/moq-dev/moq/issues/11966)):
- ✅ Plan `@moq/watch` variable playback speed using whole-group video at modest speeds and catalog `thumbnail` tracks for high-speed skimming, with no `moq-net` partial-group API (rejected: closing as premature; whole-group speed only without thumbnail skim; full `moq-net` partial-group frame-end API).

Verified state on `main` (`841ee16fd6`):
- `js/watch/src/sync.ts:383-420` (`Sync`) advances playback at fixed 1x real time only (`wall() - reference - presentation`), with no playback-rate multiplier.
- `js/hang/src/catalog/root.ts:56` and `js/hang/src/catalog/thumbnail.ts` already carry the Hang catalog's `thumbnail` section (`thumbnail.renditions`), and [Watch thumbnail previews and hover playback](/quest/0.22.x/watch-thumbnail-preview.md) adds the `@moq/watch` thumbnail reader.
- `js/net/src/track.ts:361-401` (`Range`) delivers whole groups (`Range.end` includes its group); no partial-group or frame-end API will be added to `moq-net` or `@moq/net`.

Implementation guidance:
- **Public API (`js/watch/src/player.ts`, `js/watch/src/element.ts`)**:
  - Add an additive `speed` input/property/attribute on `Player` and `<moq-watch>` (positive finite number, default `1`; reject non-positive / `NaN` / `Infinity` loudly).
  - Enforce live-edge invariant: when `speed != 1`, mute/stop audio downloads and playback; when a historical playhead catches up to the live edge, automatically reset effective speed back to `1` and restore normal live playback (including audio if unmuted).
- **Scaled `Sync` playhead (`js/watch/src/sync.ts`)**:
  - Scale the historical playhead advance rate by `speed` while playing (`deltaMedia = deltaWall * speed`), re-anchoring smoothly whenever `speed` changes so changing speed never jumps the current playhead backward or forward.
  - Scale the sliding `Range.end` lookahead window in [Sliding-window DVR/VOD playback mode in @moq/watch](/quest/0.22.x/watch-dvr-mode.md) appropriately with `speed` (staying bounded in memory and bytes).
- **Modest-speed whole-group mode vs. high-speed thumbnail skimming (`js/watch/src/video/`)**:
  - At modest speeds (e.g., up to sustainable decode/receive capacity, such as `<= 2x`-`4x` or driven by receive-rate / decode-rate / rendition bitrate budget), play whole-group video over the sliding `Range.end` DVR window, preferring a lighter video rendition when bandwidth or decode rate is constrained.
  - At high speeds (past sustainable whole-group video decode), switch to skimming the catalog's `thumbnail` track along the playhead's time range (reusing [Watch thumbnail previews and hover playback](/quest/0.22.x/watch-thumbnail-preview.md)'s thumbnail discovery/decoding) and stop full video decoding until speed drops back to normal/modest range, painting thumbnails onto the player's canvas.
  - **Fallback when no `thumbnail` track is advertised or no thumbnail group covers the requested playhead**: because `rs/moq-video/src/thumbnail.rs` currently publishes on-demand live-only stills (`max_age = 0`), a recording advertising a `thumbnail` track may have no thumbnail group covering a historical playhead. Whenever no `thumbnail` track is advertised or no thumbnail group covers the requested playhead, fall back to the lowest available video rendition and keep decode work bounded at high speeds by stepping/skipping whole groups via targeted `Range` windows (clamping to a sustainable decode rate rather than trying to decode `speed * fps` frames per second).
  - Return cleanly to whole-group video (and audio when `speed === 1`) when speed returns to `1` or modest speed, without losing the current playhead timestamp.
- **Verification**:
  - Add deterministic manual-clock unit tests in `js/watch/src/` (`sync.test.ts`, `player.test.ts`, `element.test.ts`) covering:
    - Smooth playhead scaling across speed changes (`1 -> 2 -> 0.5 -> 1`) without timestamp jumps.
    - Audio muted/stopped whenever `speed != 1` and restored on return to `1`.
    - Catching up to the live edge resets effective speed to `1`.
    - High-speed skimming switches to the catalog `thumbnail` track when present and covering the playhead, and falls back cleanly (lowest rendition + group stepping / bounded decode) when no `thumbnail` track exists or no thumbnail group covers the historical playhead.
    - Invalid `speed` values (`<= 0`, `NaN`, `Infinity`) are rejected cleanly.
  - Update `js/watch/api/*.api.md` and run `just api-diff --deny js`.

Public API: additive `speed` input on `Player` (`@moq/watch`) and `speed` attribute/property on `<moq-watch>` (`@moq/watch/element`). Wire: none (no `moq-net` partial-group API).

## Required

- [Sliding-window DVR/VOD playback mode in @moq/watch](/quest/0.22.x/watch-dvr-mode.md) - provides the bounded sliding `Range.end` DVR engine and historical `Sync` playhead
- [Watch thumbnail previews and hover playback](/quest/0.22.x/watch-thumbnail-preview.md) - provides catalog `thumbnail` track discovery and decoding in `@moq/watch`

## Related

- [DVR rewind](/quest/m4/archive-dvr.md) - archive-path switching and return-to-live splicing

## Closes

- [#11966](https://github.com/moq-dev/moq/issues/11966)
