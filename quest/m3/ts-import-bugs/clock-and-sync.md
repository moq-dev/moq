# [M] Fix TS import clock breaks, Steps, Sync, and section initialization

## Goal

`ts::Import`, `ts::Steps`, `ts::Sync`, and `ts::Health` update liveness and mux-rate meters on flagged PCR packets without double-firing breaks, keep non-cadenced `PesPacket` streams out of `Steps` timing, detect PAT/PMT PID-changing encoder switches in `Ahead::scan`, avoid double-counting `Sync::drained`, and never mark refused unclocked sections initialized.

## Plan

Defects to fix across `rs/moq-mux/src/container/ts/import.rs`, `step.rs`, and `health.rs` (each with a regression test):
1. **Flagged PCR liveness & break accounting**: feed `liveness.pcr` and `mux_rate.pcr` on flagged PCR packets and avoid double-firing `broken()` / `lost()` on the same packet (`import.rs`, `health.rs`).
2. **Non-cadenced `PesPacket` in `Steps`**: exclude non-cadenced `PesPacket` streams from `Steps` `timed` accounting (`step.rs`).
3. **PAT/PMT PID-changing encoder switches**: detect PAT/PMT PID remaps during encoder switches inside `Ahead::scan` (`step.rs`).
4. **`Sync::drained` double-counting**: cap `Sync::drained` to `off` so frames held under `Verdict::Hold` are not double-counted (`import.rs`).
5. **Refused unclocked section initialization**: fix `ensure_section` marking refused unclocked streams `initialized = true` (`import.rs`).

Public API: none. Wire: none.
