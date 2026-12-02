# [S] Space DeclaredClock leading frames by frame period instead of 1 tick

## Goal

`container::declared::DeclaredClock` spaces each group's leading `depth` frames by the stream's observed frame period bounded strictly above the previous group's last DTS instead of 1 tick (11.1 us), eliminating GOP-boundary `depth + 1` DTS pileups, false `Error::Rate` failures in padded TS export (including on Group 0 and after timeline restarts/discontinuities), and 135,000 fps decode bursts on broadcast IRDs without changing the wire format, without stepping DTS backwards, and while keeping independent late joiners converging to identical DTS from their second normal group onward; and `Track::steps_back` catches unmarked backward steps after short GOPs (`<= depth` frames) without false-triggering on open-GOP leading pictures.

## Plan

Decided 2026-12-01 (maintainer, `/quest-plan` of the MPEG-TS broadcast audit): ✅ keep DTS off the Hang wire and space `DeclaredClock`'s leading `depth` frames by frame period rather than 1 tick (rejected: adding an optional DTS/CTS offset on Hang video frames; keeping 1-tick leading spacing as noted in [fmp4-declared-clock](/quest/m3/fmp4-declared-clock.md)).

Context:
- Today `DeclaredClock::pop` (`rs/moq-mux/src/container/declared.rs`) assigns the first `depth` frames of every group `earliest - depth, ..., earliest - 1` (1 tick = 11.1 us apart at 90 kHz), and `ts::Export` instantiates a fresh `DeclaredClock::new(depth)` on every keyframe (`rs/moq-mux/src/container/ts/export.rs`).
- On a 25 fps stream with `depth = 2`, the I-frame, first P-frame, and first B-frame get DTS 11.1 us apart, forcing all `depth + 1` frames to finish arriving by the I-frame's deadline in `Schedule::padded` and causing 80 to 120 ms sawtooth DTS jumps at every GOP boundary on hardware IRDs.
- A purely stateless per-group step from catalog `framerate` or from the group's first `depth + 1` held frames is unsound across GOPs: a B-pyramid's first `depth + 1` frames sit `2F` apart (stepping DTS backwards across GOPs), a wrong or mid-stream-changing `framerate` crosses below the previous group's last DTS, and a `framerate` published after initial catalog creation makes early and late joiners diverge.
- `Track::steps_back` (`rs/moq-mux/src/container/ts/export.rs`) also misses an unmarked backward step after a short GOP (`<= depth` frames) where `highest.len() <= depth`.

Implementation guidance:
- Carry two cross-group values on `DeclaredClock` across group boundaries:
  - `prev_last_dts: Option<i128>`: the previous group's last released DTS. Cleared to `None` on timeline restart / discontinuity.
  - `prev_slot_step: Option<u64>`: the positive step between consecutive non-leading presentation slots released in the previous group (minimum positive delta between consecutive non-leading slots). Set to `None` whenever the previous group released fewer than two non-leading slots (i.e., short GOPs of `<= depth + 1` frames), so stale cadence from an older group is never carried across a short GOP where `prev_last_dts` came from a leading DTS. On an explicit timeline restart / discontinuity after a normal GOP, clear ONLY `prev_last_dts` and **keep `prev_slot_step`** (it is a cadence, not a timeline position) so the first group after a restart does not fall back to a 1-tick pileup.
- **Leading-frame step selection** (assigning leading DTS `earliest - (depth - i) * step` for `i in 0..depth`):
  1. **Prior group exists (`prev_last_dts = Some(prev)`)**: let `gap = earliest - prev`.
     - If `gap <= depth` (including negative `gap`, e.g. an unmarked backward step in exporters without `steps_back` such as FLV/MKV): treat as a discontinuity, clearing `prev_last_dts = None` (keeping `prev_slot_step`) and applying rule 2 below, so DTS never steps backwards silently.
     - If `gap > depth` and `prev_slot_step = Some(slot_step)`: choose `step = (gap / (depth + 1)).min(slot_step).max(1)`. Because `depth * floor(gap / (depth + 1)) < gap`, `earliest - depth * step > prev` holds strictly at every GOP boundary (B-pyramids, IBBP, wrong catalog framerate, 50 -> 25 fps switches), while capping by `slot_step` prevents stretching leading frames across a stall or dropped GOP.
     - If `gap > depth` and `prev_slot_step = None` (immediately following a short GOP of `<= depth + 1` frames): use 1-tick spacing (`step = 1`) so two joiners with differing short-GOP `prev_last_dts` agree on this group's leading DTS and re-establish identical `prev_last_dts` and `prev_slot_step` once this group finishes.
  2. **No prior DTS lower bound (`prev_last_dts = None`, i.e., Group 0 or immediately after a timeline restart/discontinuity)**:
     - If `prev_slot_step = Some(slot_step)` (preserved across a restart): use `step = slot_step`, eliminating the `depth + 1` pileup and false `Error::Rate` after encoder switches and discontinuities.
     - If `prev_slot_step = None` (Group 0): use the smallest positive delta among the group's own first `depth + 1` held PTS (falling back to 1 tick if fewer than 2 frames are held on a forced flush). Because Group 0 has no prior DTS lower bound, it cannot step backwards, and avoids a Group 0 pileup (note Group 0 at `PTS = 0` produces negative DTS `-depth * step`. TS and MKV accept that, but FLV's `shift` is the declared reorder depth in ms sized for 1-tick spacing (`rs/moq-mux/src/container/flv/export.rs`), and `dts + shift < 0` fails with `TimestampRange`; FLV's shift, shared by audio and video, must cover every leading DTS without moving once a tag has gone out: hold the FLV header and every tag until the first video group's leading frames are released, then size the shift to cover their DTS (`-min(dts)` rounded up to ms); for a declared clock that starts or restarts after the header (a rendition replacement, a timeline restart), clamp its leading step so `dts + shift >= 0` holds (`step <= (earliest + shift) / depth`), never raising the shift mid-stream).
- Because both `prev_last_dts` and `prev_slot_step` depend solely on released PTS slots (never on mutable catalog `framerate`), two independent joiners converge to bit-for-bit identical DTS on every frame after the first normal GOP (`>= depth + 2` frames) both observe.
- **Short-GOP `Track::steps_back` check**: keep the existing `reorders_past` check for every picture (`a_declared_reorder_bounds_a_step_back` pins that a non-keyframe rewind restarts the timeline), and additionally trigger on a keyframe (`pending.frame.keyframe`) whose PTS steps below the previous group's highest PTS (`pts < high`), which covers short GOPs where `highest.len() <= depth`. Non-keyframes trigger only through `reorders_past`, so HEVC open-GOP leading RASL pictures (`PTS < keyframe PTS`) never trigger a false timeline restart.
- **Update dependent docs and tests** that currently document or assert the old group-local 1-tick contract:
  - `rs/moq-mux/src/container/declared.rs` struct and leading-spacing doc comments.
  - `rs/moq-mux/src/container/ts/export_test.rs` (`export_declared_reorder_decodes_each_group_from_its_frames`).
  - `test/ts/holes.test.py` (leading-frame spacing expectations).
- Verify across TS, FLV, and MKV exporters: `declared.rs` `PYRAMID` and IBBP multi-GOP tests, Group 0 at `PTS = 0` (through FLV too), a replacement rendition starting after the FLV header with a small first PTS, timeline restart/discontinuity keeping `prev_slot_step` without `Error::Rate`, `gap <= depth` discontinuity handling, wrong/missing/changing framerate tests, dropped-GOP stall tests, HEVC open-GOP RASL tests, and `export_timing_test.rs` two-leg joiner convergence across both normal GOPs and short GOPs.

Public API: none. Wire: none.

## Related

- [fMP4 decode times come from the declared reorder depth](/quest/m3/fmp4-declared-clock.md) - adopts the same `DeclaredClock` rule for fMP4/HLS/MP4
