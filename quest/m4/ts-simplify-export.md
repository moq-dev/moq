# [S] Simplify TS export Program handoff and CLI runner

## Goal

`ts::Export` drops all `std::mem::swap(&mut self.program, pending)` handoff hacks in favor of methods on `Program<S>` split across cohesive adapter modules, and `moq-cli` shares one generic `Follower` runner across semantic and passthrough TS exports.

Non-goals: pure-TS `Schedule` single-owner PAT/PMT/SI repetition and unpadded/padded unification (migrated to [moq-dev/kodecs#219](https://github.com/moq-dev/kodecs/issues/219)); deleting audio PES re-packing (`Pack`), which `test/ts/overhead.py` ([moq-dev/moq#5362](https://github.com/moq-dev/moq/issues/5362)) requires for zero-null CBR multiplexes.

## Plan

Decided 2026-12-01 (maintainer, `/quest-plan` of the MPEG-TS broadcast audit): ✅ simplify `export.rs`, `schedule.rs`, and CLI `Follower` wiring in `m4` after the `m3` export quests settle, while keeping `Pack` (rejected: deleting `Pack`, which would fail `overhead.py` on zero-null CBR feeds).

Amended 2026-12-07 (maintainer, `/quest-plan` on `kodecs-mpegts`): ✅ migrated the pure-TS `Schedule` sole-ownership and unpadded/padded unification work to [moq-dev/kodecs#219](https://github.com/moq-dev/kodecs/issues/219) alongside `ts-simplify-import`'s engine work, keeping the MoQ `Program<S>` handoff and `moq-cli` `Follower` deduplication here behind [kodecs-mpegts](/quest/0.22.x-later/kodecs-mpegts.md).

Scope:
1. **Eliminate `Program` swaps and split `export.rs`**: move single-program MoQ adapter logic onto `Program<S>` (passing `&mut jitter::Buffer`), removing all `std::mem::swap(&mut self.program, pending)` sites, and split remaining `export.rs` adapter code into focused submodules (`program.rs`, `si_export.rs`, `export.rs`).
2. **Deduplicate `moq-cli` `Follower` and `Pending::announce` wiring**: share one generic runner over `ts::Followed` between `write_ts` and `run_ts_passthrough` in `rs/moq-cli/src/subscribe.rs`, and reuse `republish::listed` instead of duplicating `Pending::announce` in `rs/moq-cli/src/publish.rs`.

Public API: none. Wire: none.

## Required

- [Adopt kodecs-mpegts in moq-mux](/quest/0.22.x-later/kodecs-mpegts.md) - moves pure-TS scheduling and packetization out of `export.rs` first
- [Fix semantic TS export T-STD, table repeat, SCTE-35, and blackout bugs](/quest/m3/ts-export-bugs/README.md) - lands behavioral fixes before restructuring
