# [S] Widen a Rust copy opened by an empty bounded read

## Goal

On a finished track, a bounded reader below the first group ends empty. While
that reader still holds the copy, a new `Range::from(Start::LATEST)` reader gets
the last group and a subsequent `Range::ALL` reader gets every group. Preserve
public APIs and wire formats.

## Plan

1. Extend `rs/moq-net/tests/integration/history_after_live.rs` on one session
   each of `moq-lite-06`, `moq-transport-18`, `moq-transport-22` and the passing
   `moq-lite-07` control. Use four groups starting at `FIRST = 60_000_000`.
   Keep the ordered `keys(0..FIRST)` reader alive after `next_group()` returns
   `None` (`Chain::read` drops it). On the same consumer, drain `latest()` then
   `all()` and require `whole(4, 3)` then `whole(4, 0)`.
2. In `rs/moq-net/src/lite/subscriber/serve.rs` and `ietf/subscriber/plan.rs`,
   trace `ServeEnd::Finished` and `publisher_ended` through `finish_shared` in
   `model/track/producer.rs`. Settle the bounded feed without inferring an empty
   track from zero deliveries. Preserve a declared final end and let wider
   demand resume upstream or fill missing history using `model/track/miss.rs`.
   Exercise the subscriber with a lite-06 peer that still FINs the bounded feed.
3. Also mirror the JS publisher in Rust's `lite/publisher/run.rs`. At
   `Recv::Finished`, when the lite-06 start is still unanswered, the source
   start is resolved and the bounded range is empty, send `SUBSCRIBE_START`
   at its exclusive end. Verify that a widening update on that stream delivers
   groups. A FIN would cut off that update. Preserve genuine empty-track ends.
4. Add direct draft-18 to the wider-reader test in
   `js/net/src/history_after_live.test.ts` and run it alongside the Rust matrix
   to verify `@moq/net` parity.

## Related

- [#14562](https://github.com/moq-dev/moq/pull/14562) - landed the history fill rules and JS wider-reader test for [#14422](https://github.com/moq-dev/moq/issues/14422) and identified this Rust follow-up

## Closes

- [#14578](https://github.com/moq-dev/moq/issues/14578)
