# [S] MP4 and fMP4 imports fail loudly on truncated input and keep held samples

## Goal

A subscriber can tell a truncated MP4 or fMP4 import from a complete one, and `mp4::Import`
imports every fragmented file `mp4::Reader` indexes, including one whose edit list cuts
inside a fragment.

## Plan

Decided 2026-12-04 (maintainer, `/quest-import`): ✅ on truncated input (input ending inside
a `moov` or `moof`, or before a sample they list) and on a refused `decode`, both importers
drop their track producers without `finish()`, so readers get every complete group and then
an incomplete end, while `finish()` still returns the error (rejected: documenting a clean
end as intended). `fmp4::Import::finish` (`rs/moq-mux/src/container/fmp4/import.rs`) ends
every track today and documents that; change it and its doc together with `mp4::Import`.

Held samples ([moq-dev/moq#9598](https://github.com/moq-dev/moq/pull/9598) review):
`mp4::Import` decides some samples only after later ones arrive (a picture at or past an
edit's end held until a picture decoding after it presents before the end; pictures from the
latest keyframe kept before an edit's start). It doesn't hold their bytes meanwhile, so when
the deciding picture is in the next fragment it fails with `BackwardsDataOffset` or
`SampleOutsideMedia`. Keep the undecided samples' bytes, bounded by the 16 pictures a decoder
reorders for the end case and by the keyframe interval for the start case, or decide from
the fragment's own samples where it can. Test with a fragmented file whose edit list cuts
inside a non-keyframe fragment.

Public API: none. Wire: none.

## Required

- [moq-mux imports a regular MP4](/quest/m3/mp4-import.md) - `mp4::Import` lands there

## Closes

- [#10599](https://github.com/moq-dev/moq/issues/10599)
- [#10600](https://github.com/moq-dev/moq/issues/10600)
