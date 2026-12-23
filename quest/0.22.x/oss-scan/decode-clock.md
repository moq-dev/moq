# [S] Fold decode times once

## Goal

Deriving decode times from presentation order costs near-linear time and holds a bounded number of frames.

## Plan

From the 2026-12-15 security scan (ANT-2026-FKLVHOBB). `DecodeClock` (`rs/moq-mux/src/container/decode.rs`) rewinds on every out-of-order insert and rescans pairs it already folded. An insert only moves later slots up a rank, so folded pairs can only become less binding: delete the rewind, and property-test it against the full rescan. Bound held frames by the reorder span times the highest frame rate an H.264 or H.265 level allows, citing the table. Public API: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-FKLVHOBB.
```
