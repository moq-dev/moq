# [S] Tolerate transient congestion bursts in moq-mux lag hold and save ts-recovery evidence on error

## Goal

`moq-mux`'s jitter buffer sheds late frames and recovers across transient congestion bursts instead of failing with `Error::Lag` (while still rejecting permanently growing lag), and `ts-recovery` writes its diagnostic evidence before panicking on export errors.

Non-goals: changing `--delay` CLI/config or fixing the separate ramp-then-drain turnaround plateau `Error::Drift` bug (`/quest/0.22.0/mux-lag-hold-turnaround.md`).

## Plan

Decided 2026-12-13 (maintainer, `/quest-plan`): ✅ separate transient congestion from permanently growing lag in `rs/moq-mux/src/jitter.rs` with a time-bounded sustained-growth floor (at least `max(2 * delay, 2 * STEER)` of unbroken `Verdict::Growth` across holds before setting `Error::Lag`), and keep `a_lag_that_keeps_growing_fails` / `a_lag_that_keeps_growing_on_one_track_fails` passing (rejected: never failing on `Verdict::Growth` alone and relying on `Error::Drift`).

Caused by [moq-dev/moq#10012](https://github.com/moq-dev/moq/pull/10012) (`fix(moq-mux): a paused source re-anchors the clock instead of reading as drift`). Every scheduled `ts.yml` run since it merged (`2026-12-08`) has failed `just rs ts-recovery` (`long_faults_hold_their_latency`) with `export error: Lag`.

Why it fails:
- `Engine::acquired` (`rs/moq-mux/src/jitter.rs`) treats a second `Verdict::Growth` hold on a still-suspected track (`suspect.grew`) as fatal `Error::Lag`.
- The `jitter.rs` unit tests use `LAGGED = 2 s` to `3 s`, so two holds span 4 to 6 s; `recovery_test.rs` uses `DELAY = 500 ms`, so two holds span only 1 s, shorter than the 2 s `Bottleneck` congestion bursts in `long_faults_hold_their_latency`.
- `run()` in `rs/moq-mux/src/container/ts/recovery_test.rs` panics on `export.next()` (`next.expect("export error")`) before `recover()` calls `Evidence::save(&run)`, discarding `export.ts`, `ledgers.txt`, and `stats.txt` on every export error.

Implementation guidance:
- Track when unbroken growth began on `Suspect` (cleared when the track catches up, rebases, or goes silent, just like `suspect.grew` today) and fail with `Error::Lag` only once unbroken growth has lasted at least the sustained-growth floor (e.g. `max(2 * self.delay, 2 * STEER)`, matching the existing `LAGGED >= 2 s` behavior while tolerating multi-second congestion bursts at small delays like `500 ms` and still failing permanent 90%-rate feeds well within the `< 30 s` unit-test bound).
- Add a fast deterministic unit test in `rs/moq-mux/src/jitter.rs` reproducing a multi-hold transient congestion burst at `DELAY = 500 ms` that recovers cleanly, and retain all existing permanent-growth `Error::Lag` tests.
- In `rs/moq-mux/src/container/ts/recovery_test.rs`, return or save partial `Run` evidence (including the export error) before panicking so failed runs always preserve artifacts under `$HARNESS_RUNS/ts-recovery/`.
- Verify `just rs ts-recovery` passes end-to-end.

Public API: none. Wire: none.

## Related

- [Reject bufferbloat turnaround plateaus in moq-mux lag hold](/quest/0.22.0/mux-lag-hold-turnaround.md) - separate PR #10012 follow-up in `jitter.rs` lag-hold logic
