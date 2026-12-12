# [M] A lite-07 publisher starts a SUBSCRIBE's ranges and an update's ranges by one rule

## Goal

On lite-07, a range the SUBSCRIBE carries and the same range a SUBSCRIBE_UPDATE adds get the same SUBSCRIBE_START from the same publisher state. Today they can differ: on a source with a fill handler, a fresh SUBSCRIBE carrying [1000, 3000) skips a group 1000 the cache let go, while the same range sent in an update asks the handler to restore it.

## Plan

Found while fixing [moq-dev/moq#9984](https://github.com/moq-dev/moq/pull/9984). In `rs/moq-net/src/lite/publisher.rs`, `TrackRun::report_started` answers an update's non-join range on the track's own publisher from `track::Subscriber::source_start` (`SourceStart`), while `TrackRun::starts` answers the SUBSCRIBE's own ranges with `resolved.start.max(start)`, except that both take `SourceStart::Named` first ([moq-dev/moq#10178](https://github.com/moq-dev/moq/pull/10178)): only the `SourceStart::At` and `SourceStart::Empty` answers still differ (an exact range inside a whole group's span gets an empty reply when an update adds it, but can get a start when the SUBSCRIBE carries it). So on a feed that declared its start, an unfloored bounded time range below the first group held can start at its time when the SUBSCRIBE carries it, but at the feed's start, or nowhere, when an update adds it.

Share one helper for a non-join range's start between `starts()` and `report_started`. Moving `starts()` onto `source_start` directly broke `held_first_group_resolves_to_the_floor_under_the_source`, because it bypassed the floor a source feed's start gives `delivery_start`; the shared helper must keep that floor. Add a test that sends the same range once in a SUBSCRIBE and once in an update on a handler-backed source with an evicted group, asserting equal answers, and one for a range inside a whole group's span. Each must fail before the change. Run `just test drill bursts_cross_a_flapping_peer` and `just test interop --all`.

## Related

- [JS added range starts](/quest/0.22.0/js-lite07-added-range-starts.md) - ports the Rust update rule to `js/net`, which should follow the shared rule once it lands
