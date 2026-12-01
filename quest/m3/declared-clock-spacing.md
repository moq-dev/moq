# [S] Space DeclaredClock leading frames by frame period instead of 1 tick

## Goal

`container::declared::DeclaredClock` spaces each group's first `depth` frames by the stream's declared or observed frame period instead of 1 tick (11.1 us), eliminating GOP-boundary `depth + 1` DTS pileups, false `Error::Rate` failures in padded TS export, and 135,000 fps decode bursts on broadcast IRDs without changing the wire format, and `Track::steps_back` catches unmarked backward steps after short GOPs (`<= depth` frames).

## Plan

Decided 2026-12-01 (maintainer, `/quest-plan` of the MPEG-TS broadcast audit): ✅ keep `DeclaredClock` stateless per group with no Hang wire change, but space its leading `depth` frames by frame period (from catalog framerate or observed PTS spacing within the group) rather than 1 tick (rejected: adding an optional DTS/CTS offset on Hang video frames; keeping 1-tick leading spacing as noted in [fmp4-declared-clock](/quest/m3/fmp4-declared-clock.md)).

Context:
- Today `DeclaredClock::pop` (`rs/moq-mux/src/container/declared.rs:140-146`) assigns the first `depth` frames of every group `earliest - depth, ..., earliest - 1` (1 tick = 11.1 us apart at 90 kHz), and `ts::Export` instantiates a fresh `DeclaredClock::new(depth)` on every keyframe (`rs/moq-mux/src/container/ts/export.rs:543-547`).
- On a 25 fps stream with `depth = 2`, the I-frame, first P-frame, and first B-frame get DTS 11.1 us apart, forcing all `depth + 1` frames to finish arriving by the I-frame's deadline in `Schedule::padded` and causing 80 to 120 ms sawtooth DTS jumps at every GOP boundary on hardware IRDs.
- Also fix `Track::steps_back` (`export.rs:581-595`) missing an unmarked backward step after a short GOP (`<= depth` frames) where `highest.len() <= depth`.

Implementation guidance:
- Derive the leading frame step deterministically from the catalog's declared framerate when present, falling back to the smallest positive PTS step among the group's first `depth + 1` held frames (so two independent joiners still compute identical DTS for every group without cross-group history), clamping so DTS remains strictly increasing and `<= PTS`.
- Verify across TS, FLV, and MKV exporters (and `export_timing_test.rs` two-leg convergence tests) that two late-joining exporters still agree on every DTS, padded CBR exports with B-pyramids stop hitting false `Error::Rate`, and Group 0 at `PTS = 0` behaves cleanly.

Public API: none. Wire: none.

## Related

- [fMP4 decode times come from the declared reorder depth](/quest/m3/fmp4-declared-clock.md) - adopts the same `DeclaredClock` rule for fMP4/HLS/MP4
