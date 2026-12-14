# [XS] Port VideoToolbox decoder session reopen to release

## Goal

Backport the VideoToolbox decoder session-invalidation recovery fix onto `release` without changing the published API so iOS apps on the next patch release recover automatically after backgrounding, then delete this quest in a deletion-only PR on `main`.

## Plan

Decided 2026-12-13 (maintainer, `/quest-import` of [moq-dev/moq#11634](https://github.com/moq-dev/moq/issues/11634)):
- ✅ Backport the VideoToolbox decoder reopen fix onto `release` once it lands on `main`.

Guidance:

- Cherry-pick or adapt the fix from [Reopen VideoToolbox decoder after session invalidation](/quest/0.22.0/videotoolbox-decode-reopen.md) onto `release` (note `release` predates `main`'s `Reorder` buffer in `rs/moq-video/src/decode/backend/videotoolbox.rs` unless an intervening cut brings it over).
- Run `just gate` and `just api-diff --deny` locally and dispatch `platform.yml` on the backport branch (per [RELEASE.md](/RELEASE.md) for macOS/iOS changes) before landing through `release`'s merge queue.
- Once the backport merges into `release`, delete this quest in a deletion-only PR into `main`.

Public API: none. Wire: none.

## Required

- [Reopen VideoToolbox decoder after session invalidation](/quest/0.22.0/videotoolbox-decode-reopen.md) - lands and verifies the fix on `main` first

## Closes

- [#11634](https://github.com/moq-dev/moq/issues/11634)
