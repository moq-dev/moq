# [S] A late lite-05/06 SUBSCRIBE_DROP leaves no Old hole for a group a recovery answered NotFound

## Goal

On a lite-05/06 copy, a subscription's `SUBSCRIBE_DROP` landing after a fill's recovery answered or started delivering a group changes nothing that recovery gave: a later fetch of a group the publisher lacks still reads NotFound, and a group still arriving on the recovery arrives whole. This holds in Rust and JS alike.

## Plan

[moq-dev/moq#10770](https://github.com/moq-dev/moq/pull/10770) made a fill's recovery answer a group that the copy's main subscription drops meanwhile: before lite-07, the main subscription's `SUBSCRIBE_DROP` records no hole for groups a fill still owes. It covers only drops that land while the fill is out.

The publisher answers a missing group on both the recovery (`SUBSCRIBE_START` past it, read as NotFound) and the main subscription (`SUBSCRIBE_DROP`, read as stale before lite-07). When the main drop lands after the recovery already answered, no fill owes the group any more, so the copy records a budget-less Old hole (`Hole::superseded()` in Rust, `{ reason: "old" }` in JS). A second fetch of that group on the same copy then reads Old.

The same late drop also ends a group still arriving on a recovery: once its stream opens, no fill owes the group, so the drop gives it up as stale and aborts the copy mid-stream, and a fetch reading it fails after its first frames. This predates [moq-dev/moq#10770](https://github.com/moq-dev/moq/pull/10770) in both languages.

Lands after [moq-dev/moq#10770](https://github.com/moq-dev/moq/pull/10770), whose fix and `tail.test.ts` fixture this builds on.

Direction: scope a pre-07 drop to the subscription that sent it, as a lite-07 `SUBSCRIBE_DROP` already is (`drop_received` in Rust, `hooks.loseTrackGroups` in JS), in both `rs/moq-net/src/lite/subscriber.rs` (`ServeLoop::apply_response`) and `js/net/src/lite/subscriber.ts`. It gives up only a copy arriving on that subscription, leaves a group arriving on an independent recovery stream alone, and records nothing a later reader settles on, so a later miss asks upstream again. Never cache a recovery's NotFound or read a pre-07 drop as NotFound on the copy: a subscriber may stop a group stream and get `SUBSCRIBE_DROP` while the publisher still holds the group, and a recovery's miss may be served by a later request, so either would make the copy refuse what upstream could serve.

Weigh what readers lose: today a pre-07 drop settles readers at once as Old. A scoped drop makes them ask a fill instead, which costs a recovery per dropped group on lite-05/06. Measure that against a live viewer on a lossy link before choosing.

Reproduce with the fixture `%s: a fill's recovery answers a group its subscription drops meanwhile` in `js/net/src/lite/tail.test.ts` (from #10770): answer the recovery first, then send the subscription's drop, then fetch the group again; and send the drop while a group is still arriving on the recovery.

## Related

- [js-received-copy-reader-parity](/quest/0.22.0/js-received-copy-reader-parity.md) - other received-copy reader behavior the two languages should share
