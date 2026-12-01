# [L] Fix semantic TS export T-STD, table repeat, SCTE-35, and blackout bugs

## Goal

`moq export ts` (`ts::Export` and `ts::Schedule`) keeps PAT/PMT repetition inside TR 101 290's 500 ms limit even for multi-packet PMTs, computes profile- and HRD-accurate H.264/H.265 T-STD limits, never silently blacks out audio or leaves a dead track announced in the PMT, keeps SCTE-35 cues alive across minor jitter ahead of their splice point, and eliminates the remaining PCR, precision, and state-corruption defects found in the audit.

## Plan

Decided 2026-12-01 (maintainer, `/quest-plan` of the MPEG-TS broadcast audit): ✅ fix all semantic TS export and scheduler defects in `m3` (rejected: deferring behind the `m4` structural refactor). Note on [moq-dev/moq#10045](https://github.com/moq-dev/moq/issues/10045): `moq-net` on `main` already removed subscription-level `Error::Lagged`/`TooFarBehind` in [moq-dev/moq#9579](https://github.com/moq-dev/moq/pull/9579) (the `record.rs` pool-eviction failure from `7c05013e` is gone and `moq-net` skips lagged groups cleanly). What remains on the export side is removing a genuinely failed track's PID from the PMT when `survive()` keeps the export alive, and fixing the `leads_video()` blackout below.

Defects to fix (each with a regression test):
1. **Multi-packet PMT breaks TR 101 290 PAT/PMT cadence** (`rs/moq-mux/src/container/ts/schedule.rs:1508-1510`, `export.rs:3833-3862`): remove the `3 * psi.packets.len() > BSYS` bailout that silently disables `Schedule::repeat()` for any >= 2-packet PMT; pace periodic PAT/PMT repeats on wire time within `TBsys`/`Bsys` regardless of PMT size, and prevent an open-GOP keyframe with lower PTS from stepping `last_psi` backwards.
2. **H.264/H.265 profile scaling & HRD clamping** (`export.rs:1011-1024,4879-4914`): apply profile-specific `cpbBrNalFactor` multipliers (H.264 Baseline/Main `1200`, High `1500`, High 10 `3600`, High 4:2:2/4:4:4 `4800`; H.265 RExt multipliers) and honor SPS VUI HRD `bit_rate` instead of clamping MB leak down to `level.leak`.
3. **Permanent blackout & dead PIDs in PMT** (`export.rs:1827-1862,2048-2070,2450-2456,3247-3281`): fix `leads_video()` and `pending` replacement waiting forever when video fails before `video_out` is set while audio stays live; when `survive()` keeps an export alive after a track fails permanently, withdraw that track's PID from the PMT cleanly at the next PMT version instead of announcing a silent PID.
4. **SCTE-35 cues dropped on minor jitter** (`export.rs:955,4804`): stop dropping `Kind::Verbatim` SCTE-35 sections as `Push::Late` under minor jitter when they are still ahead of their splice point (give verbatim/section tracks appropriate `max_age` and placement tolerance).
5. **PCR, mux-rate, and timestamp precision bugs**:
   - Fix `to_ticks()` (`export.rs:4771-4773`) double truncation (`nanos -> micros -> 90 kHz`), which introduces -1 tick jitter on 29.97/59.94 fps video and 48 kHz AAC.
   - Fix mid-stream `mux_rate` changes (`schedule.rs:118-128,1527-1536`) stepping PCR backwards or breaking +/-500 ns accuracy without `discontinuity_indicator`; reject invalid rates `1..=60_160` b/s (`<= PACKET`) in `sanitize_mux_rate` (`export.rs:1740-1749`).
   - Stop a single transient jitter spike in the last 1 s (`jitter.margin() < 25ms`, `export.rs:2780-2816`) from fatally aborting on a catalog `mux_rate` update, and re-arm `revised` when `decode >= rate_from` (clearing `rate_from` if `mux_rate` is cleared).
6. **Framing, state-safety, and jitter hygiene**:
   - On `rewind()`/`shed()` (`export.rs:3287-3315,4213-4229`), avoid silently leaving truncated mid-flight PES/sections with continuous CC on non-PCR PIDs.
   - Guard `std::mem::swap(&mut self.program, pending)` (`export.rs:1818-1854,1906-1917`) against early `?` returns leaving `self.program` corrupted, and contain `jitter::Error::Drift` / `Lag` on a pending replacement handoff so the old live program keeps playing instead of ending the export (follow-up from [moq-dev/moq#10012](https://github.com/moq-dev/moq/pull/10012)).
   - Reject > 65,535-byte audio/private PES instead of emitting illegal length `0` (`export.rs:4415`); fix `write_si_tail()` backwards timestamp (`export.rs:2111-2148`); fix reserved-PID (`0x0001..=0x000F`) SI/ES collision check and auto-PID skipping SI PIDs (`export.rs:2606-2665`); fix `schedule.rs:479` checking packet index instead of value equality; fix `jitter::envelope()` (`jitter.rs:1723-1740`) handling non-monotonic `x` when the floor switches tracks.

Public API: none. Wire: none.

## Closes

- [#10045](https://github.com/moq-dev/moq/issues/10045) - dead track PID stays announced in PMT (`moq-net` already removed subscription-level `TooFarBehind`/`Lagged` in `#9579`)

## Related

- [TS SI tables repeat on the schedule's grid](/quest/m3/ts-si-grid.md) - edits the same wire-time table scheduler
- [The TS export releases its multiplex on its PCR](/quest/m3/ts-export-pace.md) - edits the same `export.rs`/`schedule.rs` slot loop
- [A TS export that learns its rate mid-stream keeps its audio on time](/quest/m3/ts-export-audio-rate.md) - edits `rate_from` and audio send-ahead
