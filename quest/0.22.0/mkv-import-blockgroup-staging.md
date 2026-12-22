# [S] Stage MKV video BlockGroups with trailing fields within MAX_HELD_BYTES

## Goal

MKV import holds a video `Block` inside a `BlockGroup` whose keyframe status
depends on trailing fields (such as `ReferenceBlock` or `BlockDuration` after
`Block`) within the existing 32 MiB `MAX_HELD_BYTES` bound until its
`BlockGroup` ends, so ordinary variable-frame-rate files produced by
`ffmpeg -i vfr.mp4 -c copy vfr.mkv` import cleanly.

## Plan

Decided 2026-12-21 (maintainer, `/quest-import` of
[moq-dev/moq#12947](https://github.com/moq-dev/moq/issues/12947)): ✅ stage a
video `BlockGroup`'s block within the existing 32 MiB `MAX_HELD_BYTES` bound
until its group closes so trailing `ReferenceBlock` (and `BlockDuration`)
fields resolve keyframe status and timing, explicitly reversing the 2026-10-29
"no staging store" decision from
[moq-dev/moq#7234](https://github.com/moq-dev/moq/pull/7234) (rejected: keep
refusing ordinary ffmpeg VFR files).

- In `rs/moq-mux/src/container/mkv/import.rs:847-853`, `frames()` currently
  returns `Error::TrailingReference` (`rs/moq-mux/src/container/mkv/mod.rs:37-40`)
  whenever a video `Block` inside a `BlockGroup` neither follows a
  `ReferenceBlock` nor sits last in the `BlockGroup`. Instead, when a video
  `BlockGroup` has bytes remaining after its `Block`, check its declared block
  size against the shared 32 MiB `MAX_HELD_BYTES` bound
  (`rs/moq-mux/src/container/fmp4/mod.rs:35`, matching `moq-net`'s 32 MiB frame
  bound) before buffering, hold its parsed frame payloads until
  `id::BLOCK_GROUP` ends (`import.rs:610`), and then publish using the final
  `self.referenced` (and any trailing `BlockDuration`) state.
- Keep streaming `SimpleBlock`s, audio `BlockGroup`s, and video `BlockGroup`s
  whose keyframe status is already known (preceding `ReferenceBlock` or `Block`
  ending the `BlockGroup`) with zero staging overhead.
- Keep `mkv::Error::TrailingReference` intact (marked `#[deprecated]`) while
  `version.json` `phase = "additive"` so `just api-diff --deny` passes, and
  add a variant on `#[non_exhaustive]` `mkv::Error` for a staged `BlockGroup`
  declaring more than `MAX_HELD_BYTES`.
- Update `doc/lib/rs/moq-mux.md:25` to document the 32 MiB staged `BlockGroup`
  bound instead of stating that video `BlockGroup`s with fields after their
  `Block` are refused.
- Add unit/integration tests covering VFR `BlockGroup`s with trailing
  `BlockDuration` and trailing `ReferenceBlock` (both keyframe and
  non-keyframe), laced blocks if applicable, and refusal before buffering when
  a staged block declares more than `MAX_HELD_BYTES`.

Public API: additive at most (if adding a variant to `#[non_exhaustive]`
`mkv::Error`; keep `TrailingReference` until `0.23`). Wire: none.

## Closes

- [#12947](https://github.com/moq-dev/moq/issues/12947)

## Related

- [MKV imports ffmpeg's multichannel FLAC](/quest/0.24/mkv-flac-channel-mask.md) - sibling MKV import compatibility quest for ffmpeg output
- [One policy for oversized container metadata](/quest/0.24/import-metadata-policy.md) - tracks unifying fMP4 and MKV held-byte bounds
