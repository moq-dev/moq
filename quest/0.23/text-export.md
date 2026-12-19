# [M] Re-land WebVTT and SubRip text export as a format-by-format epic

## Goal

Restore text export in independently reviewable stages. The shared cue decoder
and CLI sidecars land first, followed by fMP4/MP4, Matroska, and HLS children.
Each child includes the matching tests from [the original change](https://github.com/moq-dev/moq/pull/10828)
and its owned regressions before it merges. The [edge-case quest](/quest/0.23/text-export-edge-cases.md)
remains the final cross-format verification and the sole owner that closes
[moq-dev/moq#10965](https://github.com/moq-dev/moq/issues/10965).

The approved formats remain `vtt`, `ttml`, `utf8`, and `transcript`.
WebVTT is exported as HLS subtitle segments and `wvtt` in fMP4/MP4. SubRip is
exported as `S_TEXT/UTF8` in Matroska. Other text cues use the container-native
path described below. DASH text adaptation sets remain excluded with
[delete-hls-dash](/quest/0.23/delete-hls-dash.md).

## Plan

The original export landed as
[moq-dev/moq#10828](https://github.com/moq-dev/moq/pull/10828), then was reverted
to preserve the 0.22 additive API phase. Its audit counted 20 review rounds
across 15 heads and two mid-PR advising sessions in
[moq-dev/moq#11879](https://github.com/moq-dev/moq/pull/11879). The epic keeps
that review history as the comparison baseline and records review rounds and
findings by format when all children finish.

Port each child from the relevant paths of the original change rather than
reverting the whole revert. Preserve the new decode clock from
[moq-dev/moq#11476](https://github.com/moq-dev/moq/pull/11476) and MP4 readback
from [moq-dev/moq#9598](https://github.com/moq-dev/moq/pull/9598) while resolving
conflicts. The re-land must also retain the Matroska fix that prevents a
zero-duration cluster with an open cluster from being held until the next
frame.

### 1. Shared cue core and CLI sidecars

Restore `moq_mux::container::text::Decoder` and its reader, cue conversion,
format writers, and the `moq export vtt` and `moq export subrip` sidecars. The
core owns the shared tests from #10828, including cue conversion for `vtt`,
`ttml`, `utf8`, and `transcript`, final-segments-only transcript output, and
CLI sidecar behavior. `moq export srt` remains the SRT transport, so the
sidecar keeps the full `subrip` name.

Before this child merges it also owns these verified regressions from
[text-export-edge-cases](/quest/0.23/text-export-edge-cases.md):

- empty cue spans must not overlap another cue
- held `utf8` cues must end at a known media boundary across a `Cut`, and must
  be dropped when no strictly later boundary exists

The decoder contract must never bridge a dropped group or invent a media-time
end. Keep the CLI and decoder reviewable as one complete core child, with the
original CLI, decoder, reader, transcript, and documentation tests restored
alongside the implementation.

### 2. fMP4 and MP4 child, requiring the core

Restore the `wvtt` writer and fMP4/MP4 text-track integration from #10828.
`ttml` remains excluded from `wvtt` and waits for the separate
[TTML sample-entry quest](/quest/0.23/text-export-stpp.md), which writes IMSC1
`stpp`. Include the original fMP4/MP4 tests before this child merges and keep
MP4 readback behavior from #9598.

This child owns the `wvtt` `FrameEnd` regression. A completed held cue must
advance the writer's settled position and emit without waiting for another
text frame. It also includes an fMP4 regression for a held cue ending at a
`Cut` boundary supplied by the core contract.

### 3. Matroska child, requiring the core

Restore the `S_TEXT/WEBVTT` and `S_TEXT/UTF8` writers and Matroska integration
from #10828, including the original Matroska tests. Preserve the new decode
clock from #11476 and the zero-duration open-cluster fix while porting.

Before this child merges it owns regressions for final open-cluster flush when
media ends while text remains live, and for a timestamp gap greater than
32,767 ms. It also adds the Matroska `Cut` boundary regression required by the
core cue contract.

### 4. HLS child, requiring the core

Restore HLS WebVTT subtitle renditions, playlist/master declarations, and the
CLI HLS recording integration from #10828. Include the original HLS tests
before this child merges. HLS is the only child that changes the public
`moq-hls` API. Its breaking PR uses `!` in the title and explains migration
for `export::rendition::Kind::Text` and the additional `master::render`
`subtitles` argument, including passing `&[]` for the previous output.

This child owns horizon-jump discontinuity/reset and `set_generation` or
`restart` text-watch index reset regressions. It also adds the HLS `Cut`
boundary regression required by the core cue contract. Drop all DASH manifest
and text changes when porting, whether [delete-hls-dash](/quest/0.23/delete-hls-dash.md)
lands before or after this child.

### 5. Final cross-format verification

Keep [text-export-edge-cases](/quest/0.23/text-export-edge-cases.md) as the
last child after the core, fMP4/MP4, Matroska, and HLS children. It verifies
the six approved cases across their owners, checks that every case has an
owner and a focused regression, and alone closes #10965. It must also compare
the review rounds and findings by format with #10828 and confirm that each
format and the CLI can be reviewed independently after the core lands.

### Dependencies and ownership

- [text-export-stpp](/quest/0.23/text-export-stpp.md) remains a separate TTML
  `stpp` sample-entry step after the fMP4/MP4 child and its mp4-atom dependency.
- [caption-export](/quest/0.23/caption-export.md) keeps its caption insertion
  work separate and consumes the core cue conversion. It does not add DASH
  text output.
- [try-text-export](/quest/0.23/try-text-export.md) remains the maintainer's
  HLS and CLI try-and-promote step after the core and HLS children.
- [moq-dev/moq#10965](https://github.com/moq-dev/moq/issues/10965) has one
  closer, the final edge-case verification child. The live text-only listing
  report [#10852](https://github.com/moq-dev/moq/issues/10852) remains related,
  and [#10854](https://github.com/moq-dev/moq/issues/10854) remains the
  user-facing try-and-promote source.

Public API: breaking in `moq-hls`, additive in `moq-mux` and the CLI. Wire:
none. Run `quest check` after every child-plan update and before the epic is
considered complete.

## Role

- advice

## Related

- [moq-dev/moq#10828](https://github.com/moq-dev/moq/pull/10828) - original text export
- [moq-dev/moq#10965](https://github.com/moq-dev/moq/issues/10965) - six verified regressions, closed only by final verification
- [moq-dev/moq#10852](https://github.com/moq-dev/moq/issues/10852) - live text-only HLS playlist listing
- [moq-dev/moq#10854](https://github.com/moq-dev/moq/issues/10854) - try and promote text export

Decided 2026-12-18 (maintainer, `/quest-run`): ✅ stage text export restoration
by format with regressions tested before each lands (rejected: one 0.23
re-land with separate follow-up fixes).
