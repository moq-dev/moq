# [M] Every lite-07 start a group or reset leaves unnamed still gets a verdict (Rust and JS)

## Goal

On lite-07, every start inside a group span is named to the subscriber
(`GROUP_END` or `SUBSCRIBE_DROP(SKIP)`) or re-asked, even when the group's
stream is reset mid-send, evicted after its FIN, or outside a bounded request's
range, so no ordered reader, `SUBSCRIBE_START`, or graceful close waits until
track end or eviction. Each bug has a regression test. No public API or wire
change: the fixes use messages lite-07 already carries.

## Plan

Decided 2026-11-29 (maintainer, /quest-run): ✅ keep the re-review findings this quest tracks (rejected: drop them).

Found by the retroactive reviews of PRs merged under quest `v0.27.0` to
`v0.29.0` ([moq-dev/moq#9917](https://github.com/moq-dev/moq/pull/9917)), each verified
against main at `c77db46fb6`. The fixing PR lists every originating PR below
under `## Caused by` as `- [moq-dev/moq#N](url) - what it got wrong (found by
reviewer)`, and adds one regression test per bug.

These are non-breaking fixes in shipped lite-07-wip code, so they sit in m3
with the other lite-07 subscriber fixes, not under
[lite-07 finalization](/quest/m2/lite07-finalize.md).

1. **A reset before `GROUP_END` leaves inner starts unaccounted for.**
   `settle_reset` pushes `cut` only when `GROUP_END` was already buffered
   (`rs/moq-net/src/lite/publisher.rs:8920`, `:9022`), and an accounted group
   skips settle's drop (`publisher.rs:9043`), so a finished group reset
   mid-send by congestion expiry or preemption leaves `key+1..end` unnamed
   until track end and ordered readers stall; JS does the same through
   `spanEnd` (`js/net/src/lite/publisher.ts:3561`, `:3579`). Fix: when the
   reset stream still accounts for the group and `GROUP_END` was not sent, use
   the source group's known end and queue SKIP for `key+1..end`, deferring it
   until the end is known if the group has not finished.
   Caused by [moq-dev/moq#9686](https://github.com/moq-dev/moq/pull/9686) (found by reviewer)
2. **Receive eviction discards `GROUP_END` after the FIN is acknowledged.** A
   complete group stream that parks before `TRACK_INFO` can be evicted under
   receive-credit pressure (`rs/moq-quic/src/connection/streams/lease.rs:814-821`)
   with its `GROUP_END` unread, and `stop` sends no `STOP_SENDING` when the
   final size is known with no gaps (`rs/moq-quic/src/connection/streams/recv.rs:51`),
   so `try_drain_end` (`rs/moq-net/src/lite/subscriber.rs:1738`) has nothing to
   read and the proven tail, which has no grace, waits forever in
   `poll_finishing` (`subscriber.rs:16081`). Fix: when an evicted stream had
   its FIN, treat its inner starts as unproven in `moq-net` and re-ask them
   (fill or `SUBSCRIBE_UPDATE`), or never evict a stream whose remaining bytes
   reach a known FIN; pick by which keeps receive credit bounded.
   Caused by [moq-dev/moq#9686](https://github.com/moq-dev/moq/pull/9686) (found by reviewer)
3. **A bounded Position range inside a known span can hang.** `miss::holes`
   (`rs/moq-net/src/model/track/miss.rs:2245`) suppresses keys inside a cached
   whole group's span, but a lite-07 Position range never includes that group
   (`rs/moq-net/src/lite/publisher.rs:5462`), so its `GROUP_END` is never sent,
   `told_covered` (`publisher.rs:7257`, coverage check at `:7304`) never holds,
   and `SUBSCRIBE_START` and the one-shot FIN wait until eviction or track end.
   Fix: queue SKIP for the requested keys inside a proven span whose group
   falls outside the reader's ranges. Re-check the path after
   [moq-dev/moq#9889](https://github.com/moq-dev/moq/pull/9889) (every lite-07
   SUBSCRIBE through `TrackRun`) lands, since it rewrites this publisher path.
   Caused by [moq-dev/moq#9686](https://github.com/moq-dev/moq/pull/9686) (found by reviewer)

Public API: none. Wire: none.

## Related

- [Bound JS Tail.#dropped and stop leaked runGroup streams](/quest/m3/js-tail-dropped-bounds-and-cleanup.md) - the subscriber side of lite-07 drop handling
