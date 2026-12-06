# Fix semantic TS export T-STD, table repeat, SCTE-35, and blackout bugs

## Goal

`moq export ts` (`ts::Export` and `ts::Schedule`) keeps PAT/PMT repetition inside TR 101 290's 500 ms limit even for multi-packet PMTs, computes profile- and HRD-accurate H.264/H.265 T-STD limits, never silently blacks out audio or leaves a dead track announced in the PMT, keeps SCTE-35 cues alive across minor jitter ahead of their splice point, and eliminates the remaining PCR, precision, and state-corruption defects found in the audit.

## Plan

Decided 2026-12-01 (maintainer, `/quest-plan` of the MPEG-TS broadcast audit): ✅ fix all semantic TS export and scheduler defects in `m3` (rejected: deferring behind the `m4` structural refactor). Split into focused per-area children so each PR stays small and independent.

Note on [moq-dev/moq#10045](https://github.com/moq-dev/moq/issues/10045): `moq-net` on `main` already removed subscription-level `Error::Lagged` / `TooFarBehind` in [moq-dev/moq#9579](https://github.com/moq-dev/moq/pull/9579) (the `record.rs` pool-eviction failure from `7c05013e` is gone and `moq-net` skips lagged groups cleanly). What remains on the export side is withdrawing a genuinely failed track's PID from the PMT when `Export::survive` keeps the export alive, and fixing the `leads_video` blackout in [blackout-and-pmt-withdrawal](/quest/m3/ts-export-bugs/blackout-and-pmt-withdrawal.md).
