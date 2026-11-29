# [M] A range before every group hangs on a track with no history handler

## Goal

An ordered reader asking from a time before every group of a track whose publisher has no
history handler reads what `Start::Time`'s documentation promises: the range reaches back to the
oldest group, so a bounded range ending before it is empty and the reader moves on to later
ranges. The same holds directly at the publisher and through a relay, in Rust and JS.

## Plan

Found while finishing [moq-dev/moq#9830](https://github.com/moq-dev/moq/pull/9830). On `main`
at 62c0ec81fa, with the `waiting_time_start` integration fixture in `rs/moq-net/tests/integration/`
minus its `requests()` handler, a publisher holding only group 66 and a reader with ranges
`Time(10)..=20` and `Time(66)..` (ascending, no max age) hand out nothing within 5 s, directly at
the publisher and through a relay, in either order. The same fixture with a handler that drops
every fill reads `[Err(11..21), Ok(66)]` everywhere. With ranges `Oldest..=20` and `Time(66)..`
instead, the direct reader reads `[Ok(66)]` while the relayed one hands out nothing, though the
publisher answers the first range with no start.

`Start::Time`'s doc (`rs/moq-net/src/model/subscription.rs`) says a time no held group places,
with no handler to ask, reaches back to the oldest group. `Window::found`'s unanswered branch
places such a span at 0, unfloored, so the reader likely waits on keys `0..21` that a local track
never owes. Find where the wait comes from and fix it at the root, matching the doc or changing
the doc if the wait is the right answer for a producer that may still create lower groups, then
mirror it in JS (`js/net/src/window.ts`) and add the no-handler case to the integration tests.

The maintainer decided on [moq-dev/moq#9830](https://github.com/moq-dev/moq/pull/9830)
(2026-11-29) that a lite-07 publisher reports every key of a range it answered, and one that
doesn't has the bug: a relay adds nothing to tolerate it. So the hang through a relay is this
publisher's to fix, here, not the relay's.
