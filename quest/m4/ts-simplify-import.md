# [L] Consolidate TS import clocks, continuity, audio framing, and modules

## Goal

The semantic MPEG-TS importer (`rs/moq-mux/src/container/ts/`) runs on one shared `ProgramClock`, one `Demux`-owned continuity layer, one multiplex-level TR 101 290 health tracker, one generic `FramedAudio<C>` state machine, and focused submodules instead of the 11.9k-line `import.rs` monolith, eliminating the structural duplication that drove repeated clock, continuity, and multi-program bugs.

## Plan

Decided 2026-12-01 (maintainer, `/quest-plan` of the MPEG-TS broadcast audit): ✅ land structural import simplifications in `m4` behind the `0.22.0` cut and after [ts-import-bugs](/quest/m3/ts-import-bugs.md) fixes live defects (rejected: skipping structural simplifications).

Scope:
1. **Single `ProgramClock`**: consolidate the 8 overlapping PCR/clock trackers (`Demux::pcrs`, `Import::placement`, `Import::liveness`, `Import::mux_rate`, `Health::clock`'s duplicate `mux_rate::Meter`, `si::Clock`, `Steps::clock`, `Programs::clock`) behind one monotonic 27 MHz `ProgramClock` shared by placement, liveness, health, mux-rate, and SI.
2. **Single `Continuity` layer in `Demux`**: remove the 3 redundant per-packet `Continuity` copies (`Multiplex::continuity`, `SectionReassembler::continuity`, `step::Headers`), passing `Continuation` verdicts from `Demux`.
3. **Multiplex-level TR 101 290 in `Demux`**: move PAT interval, per-PMT-PID `PMT_error_2`, and per-PCR-PID checks out of per-program `Health` into `Demux`, deleting ~400 lines of counter-ownership hot-potato (`Before`/`Tally`/`take_over`/`hand_over`) in `programs.rs` and eliminating `N+1` CRC warnings on shared PMT PIDs.
4. **Unified `FramedAudio<C>`**: collapse `AacStream` (`import.rs:3759-4125`) and `LegacyStream` (`import.rs:4420-4755`) behind one generic framed-audio state machine.
5. **Single Annex-B NAL scan & module split**: pass parsed NAL slices from one shared Annex-B AU assembler into parameter-set reconciliation and `video_timing.rs`, move the 7,063 lines of inline tests out of `import.rs`, and split production code into cohesive modules (`framer.rs`, `clock.rs`, `audio.rs`, `verbatim.rs`, `import.rs`).

Public API: none. Wire: none. No behavioral changes beyond the bug fixes already landed in `ts-import-bugs`.

## Required

- [Fix semantic TS import corruption, unbounded SI, and broadcast resilience](/quest/m3/ts-import-bugs.md) - lands the behavioral bug fixes first
