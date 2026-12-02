# [M] Fix TS export framing, Program swap safety, SI tail, and jitter envelope

## Goal

`ts::Export`, `ts::Schedule`, and `jitter::Buffer` keep `self.program` intact across fallible pending handoffs, avoid truncated PES/sections with continuous CC on rewind/shed, reject oversized non-video PES, validate reserved/SI PID collisions, and keep `jitter::envelope` sound when the floor switches tracks.

## Plan

Defects to fix (each with a regression test):
1. **Truncated mid-flight PES/sections on `rewind()`/`shed()`** (`export.rs`): avoid silently leaving truncated mid-flight PES packets or sections with continuous continuity counters on non-PCR PIDs after `rewind()` or `shed()`.
2. **Pending handoff swap & error containment** (`std::mem::swap(&mut self.program, pending)` in `export.rs`): guard against early `?` returns leaving `self.program` corrupted, and contain `jitter::Error::Drift` / `Lag` on a pending replacement handoff so the old live program keeps playing instead of ending the export (follow-up from [moq-dev/moq#10012](https://github.com/moq-dev/moq/pull/10012)).
3. **PES bounds, SI tail, PID collisions, schedule lookup, and jitter envelope**:
   - Reject > 65,535-byte audio/private PES instead of emitting illegal PES length `0` (`export.rs`).
   - Fix `write_si_tail()` emitting a backwards timestamp (`export.rs`).
   - Fix reserved-PID (`0x0001..=0x000F`) SI/ES collision checks and make auto-PID allocation skip SI PIDs (`export.rs`).
   - Fix `schedule.rs` comparing packet index instead of packet value equality when scanning queued packets.
   - Fix `jitter::envelope()` (`rs/moq-mux/src/jitter.rs`) handling non-monotonic `x` when the floor switches tracks.

Public API: none. Wire: none.
