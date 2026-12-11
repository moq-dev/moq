# [M] The JS lite-07 publisher answers an added range where the Rust one does

## Goal

On lite-07, `js/net`'s publisher answers each range a SUBSCRIBE_UPDATE adds with the same SUBSCRIBE_START the Rust `TrackRun::report_started` gives: the same start, or none. A Rust relay reading a JS publisher then neither gives up groups the JS side holds nor waits on groups it will never send.

## Plan

Found while fixing [moq-dev/moq#9984](https://github.com/moq-dev/moq/pull/9984), which changed only the Rust side. In `js/net/src/lite/publisher.ts`, the update handler calls `lowerFrom(0n)` on every lite-07 update before `reportStarted` runs. So `max(range.start, from)` is always `range.start`, and JS answers every added range at its own start. Rust, after #9984:

- On a relay copy that doesn't place per range, Rust clamps the range to where delivery started. JS answers below it from whatever its cache happens to hold, which breaks AGENTS.md's rule that caching must never break stream correctness.
- On the track's own publisher, Rust starts at the first group the source holds in the range, or at the range's own start when a fill handler can restore what the cache let go. A bounded range inside the span of a group held whole (`finish_at`) gets no start, since no other group starts there, and a range starting inside such a span and reaching past it starts at the span's end. JS answers `range.start`, so a range such as [1100, 1200) inside group [1000, 2000) gets a start but nothing that settles it, and [1100, 3000) is owed [1100, 2000), where no group starts.

Port `SourceStart` (`rs/moq-net/src/model/track.rs`) and the clamp: stop lowering delivery to 0 on an update, and lower it per answered range as `reportStarted` already does. Then fix the "Mirrors the Rust `TrackRun::report_started`" comment. In `js/net/src/lite/publisher.test.ts`, mirror the Rust tests `lite07_an_added_range_below_delivery_starts_where_the_source_holds_it` and `lite07_an_added_range_inside_a_span_skips_it_on_a_fill_handler_source`, and add one for a relay copy's clamp; each must fail before the change. Also mirror `lite07_an_added_range_below_delivery_asks_the_source_fill_handler`: it already passes on today's JS, since lowering delivery to 0 answers every range at its own start, so it only guards the port against regressing it. Run `just test interop --all`.
