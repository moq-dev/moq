# [S] Extract CEA-608 captions in regular MP4 import

## Goal

Extract embedded H.264 and H.265 CEA-608 captions into `cea608` text tracks in `moq_mux::container::mp4::Import` on parity with `fmp4::Import` so regular MP4 files do not silently drop captions, without extracting `wvtt`/`stpp` subtitle tracks, changing `container::mp4::Reader`, or adding CEA-708 extraction.

## Plan

Imported 2026-12-07 from [moq-dev/moq#11114](https://github.com/moq-dev/moq/issues/11114) (deferred from [moq-dev/moq#9598](https://github.com/moq-dev/moq/pull/9598)). Placed in `0.22.x-later` as Wave 2 patch-safe container parity.

Decided 2026-12-07 (maintainer, `/quest-import` of [#11114](https://github.com/moq-dev/moq/issues/11114)):
- ✅ Keep scope strictly to H.264/H.265 CEA-608 SEI extraction (preserving `#9598` Decision 5 that skips non-A/V tracks and keeping `container::mp4::Reader` A/V-only; rejected: also extracting `wvtt`/`stpp` subtitle tracks via `fmp4/text.rs`).

Implementation guidance:
- Share `Captioned` and `captioned(trak: &Trak)` from `rs/moq-mux/src/container/fmp4/import.rs:104-132` (landed in [moq-dev/moq#10636](https://github.com/moq-dev/moq/pull/10636)) with `rs/moq-mux/src/container/mp4/import.rs` so H.264 (`Avc1`/`Avc3`) and H.265 (`Hev1`/`Hvc1`) video samples are scanned for CEA-608 SEI pairs in decode/display order and emitted onto the `cea608` text track identically to fMP4.
- Update `doc/concept/hang.md` and `doc/bin/cli.md` to drop the caveat that regular MP4 import extracts no captions.
- Add regression tests in `rs/moq-mux` verifying regular MP4 files carrying H.264 and H.265 CEA-608 captions emit the same `cea608` groups/frames as `fmp4::Import`, including B-frame reordering.

Public API: none. Wire: none.

## Waiting

- moq-dev/moq: [moq-dev/moq#9598](https://github.com/moq-dev/moq/pull/9598) (`feat/mp4-import`) merges to `main`. Check with `gh pr view 9598 -R moq-dev/moq --json state` (`MERGED`).

## Closes

- [#11114](https://github.com/moq-dev/moq/issues/11114)
