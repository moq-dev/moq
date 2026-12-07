# [S] Honor Hang rendition start/end windows in moq-gst

## Goal

`moqsrc` (`rs/moq-gst`) honors Hang catalog rendition `start`, `end`, and `timescale` windows (trimming before `start` and flushing/stopping queued audio/media at `end` on catalog updates), while continuing to drain buffered audio cleanly when an open rendition's track ends unexpectedly without an `end`.

## Plan

Decided 2026-12-07 (maintainer, `/quest-import` of [moq-dev/moq#10940](https://github.com/moq-dev/moq/issues/10940) after PR [moq-dev/moq#11056](https://github.com/moq-dev/moq/pull/11056) closed `#10827` and replaced `player-unfinished-audio.md` with `hang-rendition-window.md`):
- ✅ Rescope `#10940` to `0.23.0-wire` to honor Hang catalog rendition `start`/`end` windows in `moq-gst` instead of cutting queued audio on unfinished track `Err` (rejected: cutting on unfinished track end, which cuts buffered audio on transient live drops; closing `#10940` as superseded without tracking `moq-gst` parity).

Implementation guidance:
- Once [moq-dev/moq#11056](https://github.com/moq-dev/moq/pull/11056) and `quest/0.23.0-wire/hang-rendition-window.md` land Hang catalog `start`, `end`, and `timescale` fields on `rs/hang` and `drafts/draft-lcurley-moq-hang.md`:
  - Update `rs/moq-gst/src/source/imp.rs` so `moqsrc` applies `[start, end)` bounds on audio (and video/text where applicable) renditions: skip/trim media before `start`, and when a catalog update sets or tightens `end` in place, clamp/flush queued downstream audio past `end` (via GStreamer `FlushStart`/`FlushStop` or segment clamping without wedging dynamic pads in `audiomixer`/`autoaudiosink`) and stop reading past `end`.
  - Keep existing smooth drain behavior when a rendition has no `end` and its track ends unexpectedly (transient network or relay drop).
  - Update `doc/bin/gstreamer.md` (around lines 192-209) to document rendition window handling and add GStreamer integration tests.

Public API: none (behavior + docs in `moq-gst`). Wire: consumes additive `moq-hang-04` catalog rendition `start`/`end`/`timescale` fields from `hang-rendition-window.md`.

## Waiting

- moq-dev/moq: [moq-dev/moq#11056](https://github.com/moq-dev/moq/pull/11056) plans and `quest/0.23.0-wire/hang-rendition-window.md` lands Hang catalog `start`, `end`, and `timescale` windows in `rs/hang` and `drafts/draft-lcurley-moq-hang.md`. Check both merged into `main`, then delete this item.

## Closes

- [#10940](https://github.com/moq-dev/moq/issues/10940)
