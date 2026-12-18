# [M] Complete native playout backlog, transitions, and click fixtures

## Goal

Finish the remaining native Rust audio playout correctness and perceptual checks in `rs/moq-audio` without changing public APIs, wire formats, or the fixes already landed by PR #12502.

## Plan

- Separate arrival observation (`delay + 2s`) from the playback missing-group deadline in `playout.rs` so one missing group does not stall native playback for the observation window.
- Reuse native `Backpressure` to bound decoded PCM independently of encoded reach, filter stale join backlog trailing the shared clock past `stretch`, and populate frame duration at the observation point for CMAF, Opus TOC, and codec-constant paths.
- Add causal rate-scaled de-click ramps and crossfades for general transitions that remain uncovered, including underrun/refill, clock lead and snap, comfort-noise entry and exit, media holes, and sink removal. Preserve comfort-noise state across registration rebuilds and carry hole boundaries through rendering so stretch history and comfort noise exclude them.
- Enable zero-click assertions on controlled Rust fixtures using the existing detector, checked against native audio-quality rows.

Already completed in PR #12502 and intentionally excluded here are ring arithmetic, startup PCM and pre-roll, device clock and delay handling, conversion latency, sink startup frames, and Opus concealment behavior.

## Waiting

- AFK (unsure): maintainers should confirm the split between the completed fixes and the remaining missing-group deadline, backlog filtering, general transition ramps, and zero-click fixture work in `/quest-back`.
