# [M] Simplify TS export table ownership, Program handoff, and CLI runner

## Goal

`ts::Schedule` is the single owner of periodic PAT/PMT/SI repetition, `ts::Export` drops all `std::mem::swap(&mut self.program, pending)` handoff hacks in favor of methods on `Program<S>` split across cohesive modules, and `moq-cli` shares one generic `Follower` runner across semantic and passthrough TS exports.

Non-goals: deleting audio PES re-packing (`Pack`), which `test/ts/overhead.py` ([moq-dev/moq#5362](https://github.com/moq-dev/moq/issues/5362)) requires for zero-null CBR multiplexes.

## Plan

Decided 2026-12-01 (maintainer, `/quest-plan` of the MPEG-TS broadcast audit): ✅ simplify `export.rs`, `schedule.rs`, and CLI `Follower` wiring in `m4` after the `m3` export quests settle, while keeping `Pack` (rejected: deleting `Pack`, which would fail `overhead.py` on zero-null CBR feeds).

Scope:
1. **Single-owner table scheduling**: remove the dual `Psi` state mirroring (`begun`/`tables`/`retable()`/`last_psi`) between `export.rs` and `schedule.rs` by giving `Schedule` sole ownership of periodic PAT/PMT/SI repetition on wire time with immutable `Arc<Laid>` table snapshots.
2. **Eliminate `Program` swaps & split `export.rs`**: move single-program logic onto `Program<S>` (passing `&mut jitter::Buffer`), removing all 4 `std::mem::swap(&mut self.program, pending)` sites, and split the 5.4k production lines of `export.rs` into focused submodules (`packetize.rs`, `tstd.rs`, `si_export.rs`, `psi_state.rs`, `program.rs`, `export.rs`).
3. **Unify unpadded & padded table/admission helpers in `schedule.rs`**: factor duplicated occupancy, table holding/dedup, `enforce()`, and `retire()` logic shared between `next()`/`admit()` and `padded()`.
4. **Deduplicate `moq-cli` `Follower` & `Pending::announce` wiring**: share one generic runner over `ts::Followed` between `write_ts` and `run_ts_passthrough` in `rs/moq-cli/src/subscribe.rs:517-622`, and reuse `republish::listed` instead of duplicating `Pending::announce` in `rs/moq-cli/src/publish.rs:395-417`.

Public API: none. Wire: none.

## Required

- [Fix semantic TS export T-STD, table repeat, SCTE-35, and blackout bugs](/quest/m3/ts-export-bugs.md) - lands behavioral fixes before restructuring
- [TS SI tables repeat on the schedule's grid](/quest/m3/ts-si-grid.md) - moves SI onto `Schedule` first
- [The TS export releases its multiplex on its PCR](/quest/m3/ts-export-pace.md) - edits the same `export.rs`/`schedule.rs` loop
