# [M] Restore HLS WebVTT text export

## Goal

Restore HLS WebVTT subtitle renditions and recording integration as an
independently reviewable child after the shared text-export core.

## Plan

Restore HLS WebVTT subtitle renditions, playlist and master declarations, and
the CLI HLS recording integration from
[moq-dev/moq#10828](https://github.com/moq-dev/moq/pull/10828), including the
original HLS tests. Because `export::rendition::Kind` and `master::Playlist` are already
`#[non_exhaustive]` on `main`, adding `Kind::Text` and `Playlist::subtitles` is
additive on `main` (promoted from `0.23.x` to `0.23` in `#14848` to ship in
`0.23.0`).

Add regressions for discontinuity and reset on a forward text-horizon jump and
for resetting the text-watch index on `set_generation` or `restart`. Add the
HLS `Cut` boundary regression required by the core cue contract. Drop all DASH
manifest and text changes when porting.

The 2026-12-15 security scan found these in the removed code, so the restored
version must hold them:

- One decoded index per text track, shared by every rendition, and the watcher
  keeps cue times only (ANT-2026-G1ENEIRQ).
- A cue time that doesn't fit `Timestamp` fails the rendition
  (ANT-2026-CU2FHYAI).
- The media edge is kept incrementally, not recomputed per cue
  (ANT-2026-5BGN0L59), and a horizon jump resets in one step
  (ANT-2026-GO937XPE).

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-G1ENEIRQ.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-CU2FHYAI.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-5BGN0L59.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-GO937XPE.
```

## Required

- [Restore shared text export core](/quest/0.23/text-export/core.md)

## Role

- advice
