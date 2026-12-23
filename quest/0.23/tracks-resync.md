# [S] Report track inventory loss and resync directly on tracks()

## Goal

`Broadcast::Consumer::tracks()` reports track inventory loss / resync directly in both Rust (`moq-net`) and JS (`@moq/net`) with one unified shape, without a separate `tracks_with({ resync: true })` / `TracksUpdateCursor` additive shim.

## Plan

Decided 2026-12-22 (maintainer, 0.22 release audit): ✅ revert [moq-dev/moq#12800](https://github.com/moq-dev/moq/pull/12800) (`tracks_with` / `TracksUpdateCursor` / `TracksUpdate`) from `0.22.x` (tracked in [moq-dev/moq#13279](https://github.com/moq-dev/moq/pull/13279)) and land track-inventory resync directly on `tracks()` / `TracksEvent` in `0.23`.

- Add the incomplete/resync event directly to `TracksEvent` in Rust and JS so both languages share one API shape.

Public API: breaking (adds event variant to `TracksEvent`). Wire: none.
