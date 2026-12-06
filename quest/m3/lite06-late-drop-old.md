# [S] A late lite-05/06 SUBSCRIBE_DROP leaves no Old hole for a group a recovery answered NotFound

## Goal

On a lite-05/06 copy, a subscription's `SUBSCRIBE_DROP` landing after a fill's recovery answered or started delivering a group changes nothing that recovery gave: a later fetch of a group the publisher lacks still reads NotFound, and a group still arriving on the recovery arrives whole. This holds in Rust and JS alike.

## Plan

[moq-dev/moq#10770](https://github.com/moq-dev/moq/pull/10770) made a fill's recovery answer a group that the copy's main subscription drops meanwhile: before lite-07, the main subscription's `SUBSCRIBE_DROP` records no hole for groups a fill still owes. It covers only drops that land while the fill is out.

The publisher answers a missing group on both the recovery (`SUBSCRIBE_START` past it, read as NotFound) and the main subscription (`SUBSCRIBE_DROP`, read as stale before lite-07). When the main drop lands after the recovery already answered, no fill owes the group any more, so the copy records a budget-less Old hole (`Hole::superseded()` in Rust, `{ reason: "old" }` in JS). A second fetch of that group on the same copy then reads Old.

The same late drop also ends a group still arriving on a recovery: once its stream opens, no fill owes the group, so the drop gives it up as stale and aborts the copy mid-stream, and a fetch reading it fails after its first frames. This predates [moq-dev/moq#10770](https://github.com/moq-dev/moq/pull/10770) in both languages.

Options to weigh, in both `rs/moq-net/src/lite/subscriber.rs` (`ServeLoop::apply_response`) and `js/net/src/lite/subscriber.ts`:

- Read a pre-07 drop as not found when it cannot be staleness: the subscription never sent a finite max delay, and the track has no publisher max age. Watch for a relay's `cache_duration`, which bounds freshness without changing `TRACK_INFO.max_age`, and for a drop judged under a finite budget that an update widened while it was in flight.
- Record the verdict a recovery gave (NotFound) on the copy, so a later drop of the same group does not replace it.

Reproduce with the `tail.test.ts` harness, as `a fill's recovery answers a group its subscription drops meanwhile` does: answer the recovery first, then send the main subscription's drop, then fetch the group again.

## Related

- [js-received-copy-reader-parity](/quest/m3/js-received-copy-reader-parity.md) - other received-copy reader behavior the two languages should share
