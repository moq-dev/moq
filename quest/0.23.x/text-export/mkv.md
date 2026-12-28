# [M] Restore Matroska text export

## Goal

Restore Matroska WebVTT and SubRip text tracks as an independently reviewable
child after the shared text-export core.

## Plan

Restore the `S_TEXT/WEBVTT` and `S_TEXT/UTF8` writers and Matroska integration
from [moq-dev/moq#10828](https://github.com/moq-dev/moq/pull/10828), including
the original Matroska tests. Preserve the new decode clock from
[moq-dev/moq#11476](https://github.com/moq-dev/moq/pull/11476) and the fix that
prevents a zero-duration cluster with an open cluster from waiting for the
next frame.

Add regressions for final open-cluster flush when media ends while text stays
live and for a timestamp gap greater than 32,767 ms. Add the Matroska `Cut`
boundary regression required by the core cue contract.

Hold pending cues in the core's ordered, byte-bounded map rather than a scanned
list (ANT-2026-NB97ML28).

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-NB97ML28.
```

## Required

- [Restore shared text export core](/quest/0.23.x/text-export/core.md)

## Role

- advice
