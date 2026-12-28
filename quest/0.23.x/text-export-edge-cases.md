# [M] Verify WebVTT and SubRip text export across formats

## Goal

Perform the final cross-format verification for the staged text-export epic.
The shared core, fMP4/MP4, Matroska, and HLS children must each have landed
with their matching tests and owned regressions before this quest starts. This
quest is the sole closer for [moq-dev/moq#10965](https://github.com/moq-dev/moq/issues/10965).

## Plan

Verify the six cases from the review of
[moq-dev/moq#10828](https://github.com/moq-dev/moq/pull/10828) across their
owners. Case five has two independent checks, so the verification covers seven
owned regression checks:

- **Shared core** checks that empty cue spans do not overlap and that held
  `utf8` cues end only at a known strictly later media boundary across a `Cut`,
  dropping the cue when no such boundary exists.
- **fMP4/MP4** checks that a held `wvtt` cue settles and emits at `FrameEnd`
  without another text frame.
- **Matroska** checks final open-cluster flush when media ends while text stays
  live, and a timestamp gap greater than 32,767 ms.
- **HLS** checks discontinuity/reset on a forward text-horizon jump and reset
  of the text-watch index on `set_generation` or `restart`.

Confirm that every approved format has an owner, that the CLI and each output
can be reviewed independently after the core, and that no DASH text output was
restored. Compare review rounds and findings by format with #10828 and the
20-round audit in [moq-dev/moq#11879](https://github.com/moq-dev/moq/pull/11879).
Confirm that the port preserved the decode clock from
[moq-dev/moq#11476](https://github.com/moq-dev/moq/pull/11476), MP4 readback
from [moq-dev/moq#9598](https://github.com/moq-dev/moq/pull/9598), and the
Matroska zero-duration open-cluster fix.

The original implementation guidance lives with the owning child in
[the staged epic](/quest/0.23.x/text-export/README.md). This quest records the final
verification evidence and closes #10965 only after all checks pass.

## Required

- [Restore shared text export core](/quest/0.23.x/text-export/core.md)
- [Restore fMP4 and MP4 text export](/quest/0.23.x/text-export/fmp4.md)
- [Restore Matroska text export](/quest/0.23.x/text-export/mkv.md)
- [Restore HLS WebVTT text export](/quest/0.23.x/text-export/hls.md)

## Closes

- [#10965](https://github.com/moq-dev/moq/issues/10965)

## Related

- [moq-dev/moq#10828](https://github.com/moq-dev/moq/pull/10828) - original export and review findings
- [moq-dev/moq#10852](https://github.com/moq-dev/moq/issues/10852) - live text-only HLS playlist listing

Decided 2026-12-19 (afk, `/quest-afk`): ✅ retain this quest as the final
cross-format verifier and sole #10965 closer, with case five recorded as two
owned checks so no regression is omitted (alternatives: leave implementation
guidance here, which would duplicate the staged children).

## Role

- advice
