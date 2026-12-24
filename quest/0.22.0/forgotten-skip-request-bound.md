# [S] Bound upstream requests during forgotten-skip recovery across task orders

## Goal

Upstream requests for one forgotten-skip recovery stay within a fixed bound, whatever the history length or task order.

Non-goals: masking order sensitivity with retries, sleeps, or disabling kio's random task scheduler.

## Plan

Decided 2026-12-24 (`/quest-import` triage of [#13476](https://github.com/moq-dev/moq/issues/13476)): ✅ fix the task-order-dependent upstream request doubling and relax the overly strict equality check in `rs/moq-net/tests/integration/forgotten_skip.rs:139` after [drop-lite-07-min-age](/quest/0.22.0/drop-lite-07-min-age.md) rewrites live join demand, rather than closing because the random scheduler is experimental.

### Background

- `an_ordered_reader_passes_a_skip_its_relay_forgot` (`rs/moq-net/tests/integration/forgotten_skip.rs:139`, added by [#13345](https://github.com/moq-dev/moq/pull/13345); JS mirror `js/net/src/lite/forgotten_skip.test.ts` issues 1 upstream request for either length) currently asserts `assert_eq!(long, short)` between 16-group and 40-group histories.
- Under kio's random task scheduler (before `drop-lite-07-min-age` landed), 4 of 24 task orders roughly doubled upstream `SUBSCRIBE` counts (11-12 vs 6), while 3 of 24 orders used *fewer* requests for the longer history (`long < short`) when demand coalesced earlier, meaning strict equality is too tight while the doublings are a real inefficiency.

### Implementation

1. **Remeasure after `drop-lite-07-min-age`**:
   - Once [drop-lite-07-min-age](/quest/0.22.0/drop-lite-07-min-age.md) has landed (deleting per-`Min Age` join-placement state and rewriting live join demand folding), remeasure `rs/moq-net/tests/integration/forgotten_skip.rs` across kio random scheduler orders/seeds to record the baseline request counts and isolate any remaining order-dependent request doublings.
2. **Fix order-dependent request doubling in `rs/moq-net`**:
   - Trace why unfavorable task interleavings open extra upstream `SUBSCRIBE` streams for a single forgotten-skip recovery (inspect `rs/moq-net/src/model/track/demand/`, `rs/moq-net/src/model/track/miss.rs`, and `rs/moq-net/src/lite/subscriber.rs`).
   - Fix the race/splitting so one recovery stays within a small constant number of upstream `SUBSCRIBE` requests independent of history length (`groups`) and task scheduling order.
   - Mirror any shared `moq-lite-07` model/subscriber change to `js/net` if applicable and keep `js/net/src/lite/forgotten_skip.test.ts` consistent.
3. **Replace the brittle equality assertion**:
   - Update `rs/moq-net/tests/integration/forgotten_skip.rs:139` to assert both `short` and `long` stay within a documented, protocol-grounded fixed upper bound (independent of `groups`, allowing coalesced schedules that use fewer requests to pass while failing any doubling or per-gap scaling).
   - Verify across random scheduler seeds/orders and run `just check`.

Public API: none. Wire: none.

## Required

- [Stop using Min Age on moq-lite-07 and delete relay join-placement state](/quest/0.22.0/drop-lite-07-min-age.md) - rewrites live join demand and folding; remeasure after it lands

## Closes

- [#13476](https://github.com/moq-dev/moq/issues/13476)
