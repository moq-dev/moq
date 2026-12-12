# [M] Prioritized send-buffer admission and priority-ordered unblock in kuic

## Goal

When `send_window` or peer `max_data` is saturated by low-priority streams (such as a video track), higher-priority streams (such as audio or control) are still admitted without waiting for low-priority data to be ACKed, and freeing send credit wakes blocked writers in priority/group order instead of waking every stream in `connection_blocked` at once.

## Plan

Decided 2026-12-12 (maintainer, `/quest-import` of [moq-dev/moq#11407](https://github.com/moq-dev/moq/issues/11407)): ✅ promoted from `m4` to `0.22.0` alongside State-bounded route outbox sync and no Overrun cascades ([moq-dev/moq#11413](https://github.com/moq-dev/moq/pull/11413)) because production relay mesh load showed grouped media saturating `send_window`/`max_data` can block the ungrouped Announce Stream's `poll_write` (rejected: leaving this parked in `m4`).

Prior decision (2026-11-26, maintainer, `/quest-plan` of the `kuic` audit): ✅ include prioritized send-buffer admission among the planned net-new features (rejected: leaving it out of this batch).

Problem found in the audit (`rs/kuic/src/connection/streams/state.rs:77, 1266-1291`, `send.rs:489-531`):

- `Schedule` (two-level priority + DRR send groups) only schedules bytes already admitted to `SendBuffer`. Once `buffered_data >= send_window` (default 10 MB) or `data_sent >= max_data`, admission ignores priority completely, so a single low-priority video stream can fill the entire window and head-of-line block newly opened high-priority audio/control streams.
- `StreamsState::unblock()` pops and wakes *every* stream in `connection_blocked` (`IndexSet`) in LIFO order whenever `write_limit() > 0`, causing a lock thundering herd on saturated relays and letting whichever low-priority task wakes first grab the freed budget.

Guidance:

- Reserve headroom (or enforce per-priority / per-group admission fairness) against `send_window` and `max_data` so higher-priority streams can always write even when lower-priority streams have saturated the buffer. Ordered wakes alone enforce nothing, since every writer takes budget directly in `write_now` (`send.rs`): grant admission under the state lock, so the woken writer, not whichever task runs first, holds the budget. Once peer `max_data` is spent, only more peer credit admits another write.
- Order `connection_blocked` by `(group_priority, stream_priority)` and wake only enough top-priority writers to consume the newly available `write_limit()` instead of waking the entire set. A woken writer that leaves credit unused (dropped, stopped, finished, idle, or writing less than its share) passes it to the next waiter in priority order; otherwise nothing calls `unblock()` again and the rest hang (found re-reviewing [moq-dev/moq#9707](https://github.com/moq-dev/moq/pull/9707)).
- Add a multi-stream saturation test (unlike `saturated.rs`, which sets `send_window = u64::MAX` and `max_data = VarInt::MAX`) proving high-priority audio/control writes make immediate progress under a saturated video stream, testing the `send_window` and `max_data` limits separately, plus a test where the top woken writer stays idle and a lower-priority blocked writer still progresses.

Public API: none expected. Wire: none.

## Related

- State-bounded route outbox sync and no Overrun cascades ([moq-dev/moq#11413](https://github.com/moq-dev/moq/pull/11413)) - sibling root fix for [moq-dev/moq#11407](https://github.com/moq-dev/moq/issues/11407) bounding route outbox memory and removing route-churn `Overrun` cascades
