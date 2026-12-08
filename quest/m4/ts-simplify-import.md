# [S] Simplify TS import shell clocks, multiplex health wiring, and modules

## Goal

`rs/moq-mux/src/container/ts/`'s MoQ import shells (`programs.rs`, `import.rs`, and `si.rs`) wire directly onto `kodecs-mpegts`'s consolidated `ProgramClock` and multiplex-level TR 101 290 tracker, deleting the MoQ-side counter-ownership handoff (`Before`/`Tally`/`take_over`/`hand_over`) and duplicate shell clocks (`Programs::clock`, `si::Clock`) and splitting the remaining `import.rs` adapter into cohesive submodules.

Non-goals: pure-TS `ProgramClock`, `Continuity`, multiplex TR 101 290, and Annex-B NAL scan consolidation inside `kodecs-mpegts` (migrated to [moq-dev/kodecs#219](https://github.com/moq-dev/kodecs/issues/219)).

## Plan

Decided 2026-12-01 (maintainer, `/quest-plan` of the MPEG-TS broadcast audit): ✅ land structural import simplifications in `m4` behind the `0.22.0` cut and after [ts-import-bugs](/quest/m3/ts-import-bugs/README.md) fixes live defects (rejected: skipping structural simplifications).

Amended 2026-12-07 (maintainer, `/quest-plan` on `kodecs-mpegts`): ✅ migrated the pure-TS engine consolidation to [moq-dev/kodecs#219](https://github.com/moq-dev/kodecs/issues/219), keeping the MoQ-side `programs.rs`, `import.rs`, and `si.rs` adapter cleanup here behind [kodecs-mpegts](/quest/0.22.x-later/kodecs-mpegts.md) and `kodecs#219`.

Scope:
1. **Wire onto `kodecs-mpegts`'s single `ProgramClock`**: remove duplicate MoQ-shell clocks (`Programs::clock` in `programs.rs` and `si::Clock` in `si.rs`) in favor of `kodecs-mpegts`'s shared `ProgramClock`.
2. **Delete MoQ-side health counter handoff**: switch `programs.rs` and `import.rs` onto `kodecs-mpegts`'s multiplex-level TR 101 290 tracker, deleting `Before`/`Tally`/`hand_over` (`programs.rs`) and `Import::take_over` (`import.rs`) while keeping MoQ-level stats (track names, published-frame counts) on each program.
3. **Split the remaining `import.rs` shell**: move remaining inline tests out of `import.rs` and split the MoQ import adapter into cohesive submodules (`audio.rs`, `verbatim.rs`, `import.rs`).

Public API: none. Wire: none. No behavioral changes beyond the bug fixes already landed in `ts-import-bugs`.

## Waiting

- moq-dev/kodecs: [consolidate kodecs-mpegts clocks, continuity, and multiplex TR 101 290](https://github.com/moq-dev/kodecs/issues/219) published to crates.io so `moq-mux`'s import shells can wire onto the consolidated API

## Required

- [Adopt kodecs-mpegts in moq-mux](/quest/0.22.x-later/kodecs-mpegts.md) - moves pure-TS demux/clock/health code out of `moq-mux` first
- [Fix semantic TS import corruption, unbounded SI, and broadcast resilience](/quest/m3/ts-import-bugs/README.md) - lands the behavioral bug fixes first
