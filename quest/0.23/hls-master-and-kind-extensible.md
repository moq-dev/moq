# [S] Make moq-hls master playlist structs and rendition::Kind non-exhaustive and drop LiveAudio hack

## Goal

In `moq-hls`, mark `export::master::{VideoVariant, AudioVariant}` and `export::rendition::Kind` `#[non_exhaustive]`, replace positional arguments on `export::master::render(...)` with a `#[non_exhaustive]` `master::Playlist` input struct, and delete the temporary `LiveAudio` / workaround shims so subsequent additions (such as WebVTT subtitle renditions in [text-export/hls](/quest/0.23.x/text-export/hls.md)) stay 100% semver-additive in `0.23.x`.

Non-goals: re-landing HLS WebVTT text export itself (lives additively in `/quest/0.23.x/text-export/hls.md`) or deleting DASH export (owned by `/quest/0.23/delete-hls-dash.md`).

## Plan

Decided 2026-12-28 (maintainer, `0.23` audit & roadmap plan): ✅ make `moq_hls::export::master::{VideoVariant, AudioVariant}` and `export::rendition::Kind` `#[non_exhaustive]`, introduce a `master::Playlist` struct for `master::render`, and delete the `LiveAudio` additive hack in `0.23.0` so `text-export/hls.md` moves cleanly to `0.23.x` without a breaking change (rejected: keeping exhaustive master structs and positional `master::render` args that force every new rendition kind to wait for a breaking cycle).

Steps:

1. **Extensible `master` API (`rs/moq-hls/src/export/master.rs`)**:
   - Mark `VideoVariant`, `AudioVariant`, and `export::rendition::Kind` `#[non_exhaustive]` (providing ergonomic constructors / builder helpers where external callers construct variants, such as `moq hls record`).
   - Replace positional slice arguments on `master::render` with a `#[non_exhaustive]` `master::Playlist<'a>` struct (carrying `video`, `audio`, and extensible for future subtitle/media groups via default-empty fields).
2. **Delete `LiveAudio` hack (`rs/moq-hls/src/export/`)**:
   - Remove the `0.22.x` additive `LiveAudio` workaround struct/shim and fold its fields cleanly onto the real rendition/config types.
3. **Update callers and verify**:
   - Update `rs/moq-cli/src/hls/` and `rs/moq-hls` unit/integration tests.
   - Mark the PR title with `!`, document migration under `## Impact`, and run `just check` and `just api-diff`.

Public API: breaking in `moq-hls` (`#[non_exhaustive]` on `master::{VideoVariant, AudioVariant}` and `rendition::Kind`, `master::Playlist` argument to `master::render`, removal of `LiveAudio` workaround). Wire: none.

## Related

- [Restore HLS WebVTT text export](/quest/0.23.x/text-export/hls.md) - builds additively on `#[non_exhaustive]` `Kind` and `master::Playlist` in `0.23.x`
- [Delete MPEG-DASH MPD export from moq-hls](/quest/0.23/delete-hls-dash.md) - sibling `0.23` `moq-hls` breaking cleanup
- [Add AudioConfig autoselect and preference](/quest/0.23/audio-config-selection.md) - adds `autoselect` to `AudioVariant`
