# [S] Wake queued stream opens and preserve grant order under adversarial schedules

## Goal

Make `Stall` timer ownership follow the active waiter and keep the newest eligible group ranked ahead of closing streams so `stream_credit::{a_lite07_burst_fills_the_grant,a_closing_stream_does_not_rank_a_waiting_group}` pass under random and PCT schedules with `KIO_SIM_PROBE=1` alongside the credit model.

## Plan

Found by [moq-dev/moq#11648](https://github.com/moq-dev/moq/pull/11648). Replay with `KIO_SIM_PROBE=1 KIO_SIM_SCHEDULE=random KIO_SIM_SEED=1` using the epic replay command, and verify under both `random` and `pct` with `KIO_SIM_PROBE=1`.

Steps:
- Trace `moq-net` `stream_credit::a_lite07_burst_fills_the_grant` (`rs/moq-net/tests/integration/stream_credit.rs:804`) through `Stall::poll` (`rs/moq-net/src/transport/open.rs:483-495`): a parked child observes another open's admission progress and updates `deadline.set(...)` without waking the active waiter. Make timer ownership follow the active waiter.
- Trace `stream_credit::a_closing_stream_does_not_rank_a_waiting_group` (`rs/moq-net/tests/integration/stream_credit.rs:607`), where group 8 wins ahead of 11. Trace grant, close, and pending rank at that point so a closing stream never ranks a waiting group ahead of the newest eligible group.
- Keep existing assertions intact, add deterministic regressions for both invariants, and run the credit TLA+ model (`verify-credit`) alongside the Rust regressions.

Public API: none. Wire: none.

## Closes

- [#12046](https://github.com/moq-dev/moq/issues/12046)
