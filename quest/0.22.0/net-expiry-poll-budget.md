# [M] Bound expired-group scans within a single ordered read

## Goal

A bounded ordered subscription encountering thousands of expired groups yields to kio without losing the resulting miss or any fresh groups.

## Plan

Found in [the HLS ordered drain regression](https://github.com/moq-dev/moq/pull/11695). In `ordered_span_yields`, remove `.with_max_age(hang::container::MAX_AGE)` to use the default zero max age. With 4,098 finished groups the simulator hits its ready-poll limit in `Cursor::poll_next_with` via `Subscriber::poll_peek_group` and `Ordered::read`, even with the HLS span budget. On this local track, the stale-group loop in `Cursor::poll_next_with` records each stale group in `seek_pending`, advances the floor and continues before returning an item.

Reproduce at the track layer under simulated time, bound that scan, and check that yields preserve expiry, wake registration, and delivery order.
