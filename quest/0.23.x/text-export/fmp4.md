# [M] Restore fMP4 and MP4 text export

## Goal

Restore the `wvtt` writer and fMP4/MP4 text-track integration as an
independently reviewable child after the shared text-export core.

## Plan

Restore the `wvtt` writer and fMP4/MP4 text-track integration from
[moq-dev/moq#10828](https://github.com/moq-dev/moq/pull/10828), including its
original tests and MP4 readback behavior from
[moq-dev/moq#9598](https://github.com/moq-dev/moq/pull/9598). `ttml` remains
excluded from `wvtt` and waits for the separate
[TTML sample-entry quest](/quest/0.23.x/text-export-stpp.md), which writes IMSC1
`stpp`.

A completed held cue must advance the writer's settled position and emit at
`FrameEnd` without waiting for another text frame. Add the fMP4 regression for
a held cue ending at a `Cut` boundary supplied by the core contract.

Bound the output one cue can produce, however long it lasts or however many cues
overlap it (ANT-2026-UTXZ3S31).

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-UTXZ3S31.
```

## Required

- [Restore shared text export core](/quest/0.23.x/text-export/core.md)

## Role

- advice
