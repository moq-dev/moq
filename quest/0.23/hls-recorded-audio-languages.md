# [S] Share AudioVariant renderer and preserve audio languages in recorded HLS masters

## Goal

Public `moq_hls::export::master::render` and `moq-cli` HLS recordings write the same audio labels and languages as the live HLS server through one shared `AudioVariant` renderer in `0.23`.

## Plan

Imported 2026-12-15 (follow-up from [moq-dev/moq#11922](https://github.com/moq-dev/moq/pull/11922); decided 2026-12-14 to keep publicly constructible `AudioVariant` compatible in `0.22.x` via a crate-private `LiveAudio` / `render_live` wrapper).

- In `rs/moq-hls/src/export/master.rs`, mark `AudioVariant` `#[non_exhaustive]`, add a constructor, and add `pub lang: Option<String>`.
- Remove the crate-private `LiveAudio` / `render_live` wrapper so live HLS serving and public `moq_hls::export::master::render` share one renderer (keeping RFC 8216 `LANGUAGE` and per-language `AUTOSELECT` behavior identical).
- In `rs/moq-cli/src/hls/record.rs`, snapshot each rendition's label and language alongside its codec and bandwidth in `Slot` / `Variant` so finished slots retain both after `slot.rendition` is released. Use the label for `NAME` with the rendition ID as fallback while leaving the recorded URI unchanged.
- Add a test verifying the recorded `master.m3u8` writes both audio labels and `LANGUAGE` attributes after both audio tracks finish.

Public API: breaking change to `moq_hls::export::master::AudioVariant` (`#[non_exhaustive]`, constructor, `pub lang: Option<String>`) in `0.23`. Wire: none.

## Closes

- [#12022](https://github.com/moq-dev/moq/issues/12022)
