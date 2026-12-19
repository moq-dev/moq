# [S] Advance multipath LossDetection PTO past now when firing

## Goal

Fix `Conn::pto_time_and_space` in `rs/kuic` so a multipath `LossDetection` timer that fires always advances past `now` (never re-arming at the instant it fired and spinning `poll_timeout`), and check in the seed 21 input 3926 `kuic-failover` repro as a regression test.

## Plan

Imported 2026-12-18 from [#12549](https://github.com/moq-dev/moq/issues/12549).

Verified on `main` (`rs/kuic/src/connection/mod.rs:2930-2944`): when `p.pto_count > 0`, `since = since.max(fired)` runs before the multipath oldest-unanswered check `since = since.min(oldest)` (using `p.route.unacked_since()`). When `unacked_since()` is older than `fired`, `since.min(oldest)` overwrites `since.max(fired)` and can compute a deadline `<= now`, so polling the server never advances the timer and `check_timers` fails (`timer stuck at Instant(...), now Instant(...)`).

Steps:

- Reproduce first with seed 21, input 3926 (`StdRng::seed_from_u64(21)`, `kuic-failover` + `[i % 3]` + 3,072 random bytes) through `kuic::fuzz::connection` and confirm `check_timers` fails on `main`.
- Fix `Conn::pto_time_and_space` in `rs/kuic/src/connection/mod.rs` so a fired multipath `LossDetection` timer never re-arms at or before `now` (apply the `unacked_since()` base before clamping against `p.pto_fired`, and verify firing either sends a probe/declares loss or advances the deadline strictly past `now`).
- Check the seed 21 input 3926 repro into `rs/kuic/fuzz/regressions/connection/` as a permanent regression test and run `just rs test -p kuic` (and `just rs net-fuzz` / `kuic` fuzz regressions).

Public API: none. Wire: none.

## Closes

- [#12549](https://github.com/moq-dev/moq/issues/12549)
