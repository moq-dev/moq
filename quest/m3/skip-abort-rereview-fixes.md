# [M] Settle skips, aborts, drops, and refusals the way the other side does (Rust and JS)

## Goal

A `moq-net` track, in Rust and in `@moq/net`, settles a permanent skip, a
retryable abort, a received drop, and a fetch refusal the same way in both
languages and within the cache's budget: a peer's drops are charged to the
pool, a skipped largest group settles `largest()`, a refused fetch reports its
own error, a skipped group's unread frames are discarded, and a one-shot fetch
sees `Skip` and the OLD budget upstream named. Each bug gets a regression test,
mirrored in Rust and JS where both have it. No public API or wire change.

## Plan

Found by the retroactive Codex review of PRs that landed while Codex was at its
usage limit (2026-12-01T18:30Z to 2026-12-02), each verified against main at
`a62650a98f`. The fixing PR lists every originating PR below under
`## Caused by` as `- [moq-dev/moq#N](url) - what it got wrong (found by
reviewer)`.

1. **A peer's drops grow the cache's debt unpaid.** `Writer::drop_received` ->
   `account_dropped` (`rs/moq-net/src/model/track.rs:2684-2691`) adds a
   `Lost::order` entry per newly dropped key (`model/track/miss.rs:2324-2330`)
   and bills it through `Extra::add` (`model/cache.rs:2462-2468`), but unlike
   `skip_received` (`track.rs:6188`) never calls `charge_debt`. On a proven feed
   `arrival_grace()` is `Duration::MAX`, so a peer streaming drops with no group
   writes grows the entries without bound while other tracks evict their own
   content to pay. Fix: call `state.charge_debt()` after `account_dropped`.
   Test: a feed of drops alone stays within the track's charge.
   Caused by [moq-dev/moq#10112](https://github.com/moq-dev/moq/pull/10112) (found by reviewer)
2. **Skipping the largest group never settles `largest()`.** Rust
   `group::Producer::skip` (`rs/moq-net/src/model/group.rs:2834-2840`) and
   `TrackState::skip_groups` never call `finish_largest`, so `Largest.open`
   stays true and `poll_largest` (`track.rs:5882-5895`) waits forever while the
   producer is retained. JS `#endLargest` returns early on `#largestOpen`
   (`js/net/src/track.ts:3559-3569`) and `largest()` hangs (`track.ts:6530`).
   Fix: a permanent skip covering the largest group settles it (Rust clears
   `open` as `finish_largest` does; JS sets `largestFinished`); a retryable
   abort keeps it open.
   Caused by [moq-dev/moq#10112](https://github.com/moq-dev/moq/pull/10112) (found by reviewer)
3. **JS reports NotFound for a fetch refused with another error.** `refuse`
   stores `{ ...holeOf(error) }` (`js/net/src/track.ts:5158`), and `holeOf` maps
   Cancel to `drop` (`js/net/src/internal.ts:388-397`), so `fetchGroup` throws
   NotFound (`js/net/src/broadcast.ts:372-378`). Rust returns the refusal's own
   error (`track.rs:10124-10144`), as JS `refuseGroups`'s doc promises
   (`js/net/src/fill.ts:862-866`). Fix: keep the supplied error on the
   requesting fetch's refusal, normalizing only the range disposition, and
   restore `js/net/src/fill.test.ts:635-639`'s expectation.
   Caused by [moq-dev/moq#10112](https://github.com/moq-dev/moq/pull/10112) (found by reviewer)
4. **JS reads a skipped group's buffered frames before Skip.** `skip()`
   (`js/net/src/group.ts:880`) ends through `#end` (`group.ts:884-911`), which
   keeps the source and mirror frame queues, so `#readFrame`
   (`group.ts:1781-1793`) drains them first, and a retained producer keeps the
   bytes `#skipCopy` uncached. Rust drops them (`group.rs:3486`, `:1832`). Fix:
   on a Skip outcome clear the queues as `#evict` does (`group.ts:1481-1501`).
   Also correct `abort()`'s doc (`group.ts:864-869`): an unread live mirror
   still fails its readers, as `track.test.ts:4440-4458` pins.
   Caused by [moq-dev/moq#10112](https://github.com/moq-dev/moq/pull/10112) (found by reviewer)
5. **JS turns SKIP on an open one-shot fetch into NotFound.**
   `js/net/src/lite/subscriber.ts:2293-2304` aborts a taken group with
   NotFound, so the track withholds it (`track.ts:2942-2946`) instead of
   recording the skip through `#skipCopy`, and the later Skip reset is ignored
   (`group.ts:885`). Rust delivers `req.skip()` (`rs/moq-net/src/lite/subscriber.rs:18026-18030`).
   Fix: abort a taken group with `StreamError(Skip)`; keep NotFound only for a
   pending lookup.
   Caused by [moq-dev/moq#10112](https://github.com/moq-dev/moq/pull/10112) (found by reviewer)
6. **A one-shot fill's OLD verdict loses its Max Age.** `SubFillRun` maps OLD to
   `req.reject(Old)` and drops `max_age` (`rs/moq-net/src/lite/subscriber.rs:18009-18021`),
   and `Inner::reject` records the prefix as `Hole::stale(max_age_bound())`
   (`model/track/fill.rs:1814-1830`). When upstream's cache ceiling is narrower
   than this hop's bound, a reader between the two settles on a verdict
   upstream never made. Fix: record `stale(min(bound, old.max_age))`. This
   predates the split; it was found re-reviewing
   [moq-dev/moq#10138](https://github.com/moq-dev/moq/pull/10138).

Public API: none. Wire: none.

## Related

- [Lite-05/06 budgets and served-copy skips after the re-review](/quest/m3/lite-budget-rereview-fixes.md) - the same review's other `moq-net` findings
