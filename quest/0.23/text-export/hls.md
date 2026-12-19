# [M] Restore HLS WebVTT text export

## Goal

Restore HLS WebVTT subtitle renditions and recording integration as an
independently reviewable child after the shared text-export core.

## Plan

Restore HLS WebVTT subtitle renditions, playlist and master declarations, and
the CLI HLS recording integration from
[moq-dev/moq#10828](https://github.com/moq-dev/moq/pull/10828), including the
original HLS tests. HLS is the only child that changes the public `moq-hls`
API. Its breaking PR uses `!` in the title and explains migration for
`export::rendition::Kind::Text` and the additional `master::render`
`subtitles` argument, including passing `&[]` for the previous output.

Add regressions for discontinuity and reset on a forward text-horizon jump and
for resetting the text-watch index on `set_generation` or `restart`. Add the
HLS `Cut` boundary regression required by the core cue contract. Drop all DASH
manifest and text changes when porting, whether
[delete-hls-dash](/quest/0.23/delete-hls-dash.md) lands before or after this
child.

## Required

- [Restore shared text export core](/quest/0.23/text-export/core.md)

## Role

- advice
