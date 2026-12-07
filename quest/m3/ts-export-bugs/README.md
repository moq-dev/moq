# Fix semantic TS export T-STD, table repeat, SCTE-35, and blackout bugs

## Goal

`moq export ts` (`ts::Export` and `ts::Schedule`) keeps PAT/PMT repetition inside TR 101 290's 500 ms limit even for multi-packet PMTs, computes profile- and HRD-accurate H.264/H.265 T-STD limits, never silently blacks out audio or leaves a dead track announced in the PMT, keeps SCTE-35 cues alive across minor jitter ahead of their splice point, and eliminates the remaining PCR, precision, and state-corruption defects found in the audit.

## Plan

Decided 2026-12-01 (maintainer, `/quest-plan` of the MPEG-TS broadcast audit): ✅ fix all semantic TS export and scheduler defects in `m3` (rejected: deferring behind the `m4` structural refactor). Split into focused per-area children so each PR stays small and independent.
