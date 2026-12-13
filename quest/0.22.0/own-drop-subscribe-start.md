# [M] Resolve a subscription's start from a local track's own drop

## Goal

A cold relay copy of an open local track whose only progress is its publisher's own `Requests::drop_groups` covering the subscribed range's start reads as the source does: the relay learns the range's start and the held drops, and its readers ask fills for the history below instead of hanging on a pending start. Non-goals: changing wire formats.

## Plan

Found by [moq-dev/moq#11455](https://github.com/moq-dev/moq/pull/11455), which made a local track's own drop above its newest group move its edge (`TrackState::settled_edge`), so the publisher's own readers fill the history below and end. A cold copy still asks nothing: `rs/moq-net/src/lite/publisher.rs` resolves no `SUBSCRIBE_START` (and so flushes no held drops) for a track whose only content is a drop, so the copy's feed start stays `Pending`. Repro: `publisher_accounting::parity` after `[Read, DropGroups(1, 2), Drop]`, where the source reads `gap 0..2 not found` and cold copies hang.

Steps:
- In `rs/moq-net/src/lite/publisher.rs`, resolve `SUBSCRIBE_START` when a local open track's only progress is an own drop covering the range's start, and flush the held drops after it.
- Check `rs/moq-net/src/ietf/publisher.rs` for the same pending start and fix it alongside.
- Remove the open drop-only exemption in `publisher_accounting::parity::History::differing` (`rs/moq-net/tests/integration/publisher_accounting.rs`), so `cold_copies_read_as_the_source` and `cold_copies_read_as_an_expiring_source` cover it.
- Update `rs/moq-net/verify/subscribe/SubscribeAccounting.tla` if its transitions change.

Public API: none. Wire: none (when a start is sent changes, not its encoding).

## Related

- [Dropped runs above the newest group](/quest/0.22.0/dropped-run-above-newest-fetch.md) - owns [#10214](https://github.com/moq-dev/moq/issues/10214), the received-copy side of drops above the newest group
