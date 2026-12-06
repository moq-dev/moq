# [M] Fix multi-packet PMT repeat cadence and H.264/H.265 T-STD limits

## Goal

`ts::Schedule` and `ts::Export` keep PAT/PMT repetition inside TR 101 290's 500 ms ceiling for multi-packet PMTs and open-GOP keyframes, and compute profile- and VUI-HRD-accurate H.264/H.265 T-STD leak rates.

## Plan

Defects to fix (each with a regression test):
1. **Multi-packet PMT breaks TR 101 290 PAT/PMT cadence** (`Schedule::repeat` in `rs/moq-mux/src/container/ts/schedule.rs`, `last_psi` handling in `rs/moq-mux/src/container/ts/export.rs`): remove the `3 * psi.packets.len() > BSYS` bailout that silently disables `Schedule::repeat()` for any >= 2-packet PMT; pace periodic PAT/PMT repeats on wire time within `TBsys`/`Bsys` regardless of PMT size, and prevent an open-GOP keyframe with lower PTS from stepping `last_psi` backwards.
2. **H.264/H.265 profile scaling & HRD clamping** (`video_level` and T-STD setup in `export.rs`): apply profile-specific `cpbBrNalFactor` multipliers (H.264 Baseline/Main `1200`, High `1500`, High 10 `3600`, High 4:2:2/4:4:4 `4800`; H.265 RExt multipliers) and honor SPS VUI HRD `bit_rate` instead of clamping MB leak down to `level.leak`.

Public API: none. Wire: none.

## Related

- [TS SI tables repeat on the schedule's grid](/quest/m3/ts-si-grid.md) - edits the same wire-time table scheduler
- [The TS export releases its multiplex on its PCR](/quest/m3/ts-export-pace.md) - edits the same `export.rs`/`schedule.rs` slot loop
