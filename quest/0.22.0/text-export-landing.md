# [S] Plan to restore text export one format at a time

## Goal

Revise the [text export plan](/quest/0.23/text-export.md) before 0.23 so
each exporter lands with its known regressions covered. Preserve all
approved formats and issue owners. This is a quest tree change only.

## Plan

[The audit](https://github.com/moq-dev/moq/pull/11879) counted 20 distinct
review rounds across 15 heads and two mid-PR advising sessions on
[the original export](https://github.com/moq-dev/moq/pull/10828).
Its [revert](https://github.com/moq-dev/moq/pull/11071) addressed the
additive API freeze. Reversing it now also conflicts in Matroska and
MP4. Keep the [new decode clock](https://github.com/moq-dev/moq/pull/11476)
and [MP4 readback](https://github.com/moq-dev/moq/pull/9598) when porting.

Make the restoration an epic. Restore the shared cue decoder and CLI sidecars
first, then separate fMP4/MP4, Matroska and HLS children requiring that
core. Give each the matching tests from the original change and the
regressions from [the six verified cases](/quest/0.23/text-export-edge-cases.md)
before its first merge. The core owns empty spans and held cues across
cuts, fMP4 owns FrameEnd, Matroska owns final flush and the long timestamp
gap, and HLS owns horizon jumps and restart. Retain the six-case quest as
the final cross-format verification and sole issue closer.

Keep the separate TTML sample entry, caption insertion and promotion
dependencies valid, with DASH excluded. Verify all six cases have an
owner, the CLI and each output can be reviewed independently after the
core, and `quest check` passes. Compare review rounds and findings by
format with the original PR when the epic finishes.

Decided 2026-12-18 (maintainer, `/quest-run`): ✅ stage text export restoration
by format with regressions tested before each lands (rejected: one 0.23 re-land
with separate follow-up fixes).

## Role

- advice
