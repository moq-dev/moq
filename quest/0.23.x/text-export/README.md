# [M] Re-land WebVTT and SubRip text export as a format-by-format epic

## Goal

Restore text export in independently reviewable stages. The shared cue decoder
and CLI sidecars land first, followed by fMP4/MP4, Matroska, and HLS children.
Each child includes the matching tests from [the original change](https://github.com/moq-dev/moq/pull/10828)
and its owned regressions before it merges. The [edge-case quest](/quest/0.23.x/text-export-edge-cases.md)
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

Children

- [Restore shared text export core](/quest/0.23.x/text-export/core.md)
- [Restore fMP4 and MP4 text export](/quest/0.23.x/text-export/fmp4.md)
- [Restore Matroska text export](/quest/0.23.x/text-export/mkv.md)
- [Restore HLS WebVTT text export](/quest/0.23.x/text-export/hls.md)

Final cross-format verification

Keep [text-export-edge-cases](/quest/0.23.x/text-export-edge-cases.md) as the
last child after the core, fMP4/MP4, Matroska, and HLS children. It verifies
the six approved cases across their owners, checks that every case has an
owner and a focused regression, and alone closes #10965. It must also compare
the review rounds and findings by format with #10828 and confirm that each
format and the CLI can be reviewed independently after the core lands.

Dependencies and ownership

- [text-export-stpp](/quest/0.23.x/text-export-stpp.md) remains a separate TTML
  `stpp` sample-entry step after the fMP4/MP4 child and its mp4-atom dependency.
- [moq-dev/moq#10965](https://github.com/moq-dev/moq/issues/10965) has one
  closer, the final edge-case verification child. The live text-only listing
  report [#10852](https://github.com/moq-dev/moq/issues/10852) remains related.

Decided 2026-12-25 (afk, /quest-afk): ✅ pruned the separate `caption-export`
and `try-text-export` follow-up quests during backlog cleanup while keeping
[text-export-edge-cases](/quest/0.23.x/text-export-edge-cases.md) and
[text-export-stpp](/quest/0.23.x/text-export-stpp.md) (rejected: keeping
speculative caption insertion and manual try-and-promote quests open in `0.23`).

Public API: additive in `moq-hls` (after
[hls-master-and-kind-extensible](/quest/0.23/hls-master-and-kind-extensible.md)
marks `rendition::Kind` and `master::Playlist` `#[non_exhaustive]` in `0.23.0`),
`moq-mux`, and the CLI. Wire: none. Run `quest check` after every child-plan
update and before the epic is considered complete.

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
