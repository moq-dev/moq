# [S] Space DeclaredClock leading frames by frame period instead of 1 tick

## Goal

`container::declared::DeclaredClock` spaces each group's leading `depth` frames after the first group by the stream's observed frame period bounded strictly above the previous group's last DTS instead of 1 tick (11.1 us), eliminating GOP-boundary `depth + 1` DTS pileups, false `Error::Rate` failures in padded TS export, and 135,000 fps decode bursts on broadcast IRDs without changing the wire format, without stepping DTS backwards, and while keeping independent late joiners converging to identical DTS from their second group onward; and `Track::steps_back` catches unmarked backward steps after short GOPs (`<= depth` frames) without false-triggering on open-GOP leading pictures.

## Plan

Decided 2026-12-01 (maintainer, `/quest-plan` of the MPEG-TS broadcast audit): ✅ keep DTS off the Hang wire and space `DeclaredClock`'s leading `depth` frames by frame period rather than 1 tick (rejected: adding an optional DTS/CTS offset on Hang video frames; keeping 1-tick leading spacing as noted in [fmp4-declared-clock](/quest/m3/fmp4-declared-clock.md)).

Context:
- Today `DeclaredClock::pop` (`rs/moq-mux/src/container/declared.rs`) assigns the first `depth` frames of every group `earliest - depth, ..., earliest - 1` (1 tick = 11.1 us apart at 90 kHz), and `ts::Export` instantiates a fresh `DeclaredClock::new(depth)` on every keyframe (`rs/moq-mux/src/container/ts/export.rs`).
- On a 25 fps stream with `depth = 2`, the I-frame, first P-frame, and first B-frame get DTS 11.1 us apart, forcing all `depth + 1` frames to finish arriving by the I-frame's deadline in `Schedule::padded` and causing 80 to 120 ms sawtooth DTS jumps at every GOP boundary on hardware IRDs.
- A purely stateless per-group step from catalog `framerate` or from the group's first `depth + 1` held frames is unsound: a B-pyramid's first `depth + 1` frames sit `2F` apart (stepping DTS backwards across GOPs), a wrong or mid-stream-changing `framerate` crosses below the previous group's last DTS, and a `framerate` published after initial catalog creation makes early and late joiners diverge.
- `Track::steps_back` (`rs/moq-mux/src/container/ts/export.rs`) also misses an unmarked backward step after a short GOP (`<= depth` frames) where `highest.len() <= depth`.

Implementation guidance:
- Carry only two cross-group values on `DeclaredClock` across group resets (cleared on timeline restart / discontinuity): `prev_last_dts: Option<i128>` (the previous group's last released DTS) and `prev_slot_step: Option<u64>` (the positive step between consecutive non-leading presentation slots released in the previous group, e.g., minimum or last positive delta between consecutive slots).
- **Group 0 / joiner's first group (`prev_last_dts` is `None`) or when `prev_slot_step` is `None`**: keep 1-tick leading spacing (`earliest - depth .. earliest - 1`), which stays safe at `PTS = 0` (`-depth .. -1`) and needs no catalog framerate.
- **Every subsequent group (`prev_last_dts = Some(prev)` and `prev_slot_step = Some(slot_step)`)**: let `gap = earliest - prev`. When `gap > depth`, choose `step = (gap / (depth + 1)).min(slot_step).max(1)` and assign leading DTS `earliest - (depth - i) * step`. Because `depth * floor(gap / (depth + 1)) < gap`, `earliest - depth * step > prev` holds strictly for every GOP boundary (even on B-pyramids, IBBP, wrong catalog framerates, or 50 -> 25 fps switches), while capping by `slot_step` prevents stretching leading frames across a stall or dropped GOP. Because both `prev_last_dts` and `prev_slot_step` depend solely on the previous group's released PTS slots (never on its leading DTS or on mutable catalog `framerate`), two independent joiners converge to bit-for-bit identical DTS on every frame from their second group onward.
- **Short-GOP `Track::steps_back` check**: trigger on a keyframe (`pending.frame.keyframe`) whose PTS steps below the previous group's highest PTS (or below the previous group's earliest slot), rather than a naive check against `highest` on non-keyframe pictures, so HEVC open-GOP leading RASL pictures (`PTS < keyframe PTS`) never trigger a false timeline restart.
- Verify across TS, FLV, and MKV exporters (including `declared.rs` `PYRAMID` and IBBP multi-GOP tests, wrong/missing/changing framerate tests, dropped-GOP stall tests, HEVC open-GOP RASL tests, and `export_timing_test.rs` two-leg convergence from group 2 onward) that DTS never steps back, padded CBR exports with B-pyramids stop hitting false `Error::Rate`, and Group 0 at `PTS = 0` behaves cleanly.

Public API: none. Wire: none.

## Related

- [fMP4 decode times come from the declared reorder depth](/quest/m3/fmp4-declared-clock.md) - adopts the same `DeclaredClock` rule for fMP4/HLS/MP4
