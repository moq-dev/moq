# [S] Verify Firefox and Safari single-decoder playback of H.264 intra-refresh warmup

## Goal

Verify on real Firefox (Linux) and Safari (macOS) browsers whether WebCodecs opens and decodes an H.264 intra-refresh rendition from [h264-import](/quest/m4/intra-refresh/h264-import.md) on a non-IDR recovery point sent as `key` (with and without Chromium's zero-count recovery-point SEI insertion), recording the browser compatibility matrix in `drafts/draft-lcurley-hang.md` and `doc/lib/js/watch.md` so the `hang` `warmup` catalog version can publish safely.

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ split the mandatory Firefox and Safari single-decoder compatibility check out of speculative [dual-decoder](/quest/m4/intra-refresh/dual-decoder.md) into this small quest right after [h264-import](/quest/m4/intra-refresh/h264-import.md), unblocking `hang` catalog `warmup` publication without tying it to second-decoder measurements.

Steps:
- Run a real x264 `--intra-refresh` broadcast imported by [h264-import](/quest/m4/intra-refresh/h264-import.md) through `@moq/watch`'s single-decoder warmup path on real Firefox (Linux) and real Safari (macOS) (Playwright's Firefox lacks H.264 and Linux WebKit cannot stand in for Safari).
- Test with and without the zero-count recovery-point SEI (`insertRecoveryPoint` used for Chromium), and document exact browser behavior (including Chromium's refusal of non-IRAP H.265 frames).
- Update `drafts/draft-lcurley-hang.md` and `doc/lib/js/watch.md` with verified engine support, clearing the publication gate noted in [catalog-warmup](/quest/m4/intra-refresh/catalog-warmup.md).

Public API: none. Wire: unlocks publishing the `warmup` hang catalog version once verified.

## Hosts

- linux - real Firefox
- macos - real Safari

## Required

- [H.264 import publishes warmup from the recovery-point SEI](/quest/m4/intra-refresh/h264-import.md) - produces the real intra-refresh `warmup` stream tested here
