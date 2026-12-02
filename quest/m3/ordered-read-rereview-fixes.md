# [M] Fix ordered-read losses and stalls in moq-net's track cursor (Rust and JS)

## Goal

A `moq-net` ordered group read, in Rust and in `@moq/net`, never loses a group
it handed out of the cursor, never sleeps past a skip it could already judge,
and never ends before a fill for a group its newly placed window covers. Each
bug below has a mirrored Rust/JS regression test, and the group-read docs say
when a key can come back. No public API or wire change.

## Plan

Decided 2026-11-29 (maintainer, /quest-run): ✅ keep the re-review findings this quest tracks (rejected: drop them).

Found by the retroactive reviews of PRs merged under quest `v0.27.0` to
`v0.29.0` ([moq-dev/moq#9917](https://github.com/moq-dev/moq/pull/9917)), each verified
against main at `c77db46fb6`. The fixing PR lists every originating PR below
under `## Caused by` as `- [moq-dev/moq#N](url) - what it got wrong (found by
reviewer)`, and adds one regression test per bug (Rust `#[kio::test]` with
mocked time, mirrored in `js/net` where JS has the same path).

1. **A lower cursor group overwrites the held group.** `Ordered::read` runs the
   cursor while group H is held and can return a lower group L, keeping H in
   `held` (`rs/moq-net/src/model/track.rs:15619-15622`); `poll_item` then sets
   `held = L` when a queued gap lies below L (`track.rs:15571`), losing H,
   which the cursor already handed out. JS mirrors it in `#readHeld` and
   `#tryItem` (`js/net/src/track.ts:6822-6825`, `:6763`). Reachable on a front
   reader when a backfill copy gives up a key and lands a lower group in the
   same tick. Fix: in the held branch, find queued gaps first and cap the
   cursor below `min(H, lowest gap start)` (or hold an ordered set instead of
   one slot), in both languages.
   Caused by [moq-dev/moq#9577](https://github.com/moq-dev/moq/pull/9577) (found by reviewer)
2. **JS drops a group past the held one on a closed track with an unplaced
   live join.** `Window.contains` is true for every key while a live join is
   pending (`js/net/src/window.ts:1183`), so `#tryNextGroup`
   (`js/net/src/track.ts:6853`) hands out a buffered group past the held one,
   which `track.ts:6857` then turns into idle: the group is lost and its
   consumer never closed. Rust keeps the held group and returns it
   (`rs/moq-net/src/model/track.rs:15640-15652`). Returning the held group H
   alone still loses the buffered group J the call consumed, and returning J
   while H stays held breaks the order, so the fix must leave J in the buffer:
   in this branch poll only for the track or the read ending (`done` or
   `error`) without taking a group, keep `items.held`, and go idle until the
   placed ranges widen. Check that Rust's `Held::Wait` arm, which falls through
   to `poll_next_group`, cannot hand out a group past the held one either, and
   fix it the same way if it can. Add the `ordered.test.ts` case at `:570`
   without its `{ start: 4n }` range: a held H, a buffered J above H, and no
   placed range above H, asserting J is neither lost nor read before H.
   Caused by [moq-dev/moq#9577](https://github.com/moq-dev/moq/pull/9577) (found by reviewer)
3. **An ordered read misses the first-frame wake behind a gap.** `poll_owed`
   (`rs/moq-net/src/model/track.rs:12192`) calls `poll_drifted` without
   parking on the landing index, so with only unstarted successors
   `poll_drifted` returns at `track.rs:3222` having watched only aborts and the
   wall clock; the successor's first frame wakes only landing waiters
   (`track.rs:3978`), so the read sleeps until arrival plus budget even though
   media time already put the missing group out of budget. Fix: call
   `state.cache.wakes().watch_landing(owed, waiter)` before `poll_drifted` in
   `poll_owed` and `watch_stale`, as `poll_head_stale` and
   `Consumer::poll_stale` do; test two headers above a missing group with the
   wall clock held still.
   Caused by [moq-dev/moq#9722](https://github.com/moq-dev/moq/pull/9722) (found by reviewer)
4. **A join placed at the end of probing skips its backfill.** `probe`'s final
   `if !is_settled && self.sync()` (`rs/moq-net/src/model/track.rs` near
   `:12611`) places a live join answered with the track's end without
   re-judging misses; the walk's `watch_time()` (`track.rs:11473`) then sees a
   settled window and both read orders return `Walked::Ended` without a fill
   for evicted, still fetchable groups the new window covers. Fix: have
   `probe` return whether its final sync moved the window and restart the
   probe in `poll_peek_recv` / `poll_peek_next` instead of relying on a wake.
   Caused by [moq-dev/moq#9810](https://github.com/moq-dev/moq/pull/9810) (found by reviewer)
5. **Probing a group turns off its pacing before first delivery.** The ordered
   cursor consumes a group at `rs/moq-net/src/model/track.rs:13248` before the
   `poll_drift` / `poll_time_start` / `poll_owed` checks that can park and drop
   that consumer, but `Handle::consume` sets the never-cleared `held` flag
   (`rs/moq-net/src/model/group.rs:3795`), so `owed()` / `poll_unowed`
   (`group.rs:3935`, `:3957`) report nobody owed and the pace gate
   (`group.rs:2851`, `:2868`) lets ingest shed the front frames the parked
   cursor will read. Fix: set `held` only when the cursor hands the group out,
   so a consumer dropped before hand-out counts only while it lives.
   Caused by [moq-dev/moq#9770](https://github.com/moq-dev/moq/pull/9770) (found by reviewer)
6. **The group-read docs still promise exactly-once delivery.** The Rust
   next-group docs (`rs/moq-net/src/model/track.rs:13560`, `:13599`) and the
   TS `nextGroup` docs (`js/net/src/track.ts:6225`, `:6240`) promise exactly
   once and widening without replay, but `Subscriber::update`
   (`track.rs:4951`, `track.ts:7487`) and the test at `track.rs:36349` show a
   range replaced off a group and widened back returns it again. Fix: qualify
   both docs with the continuous-coverage rule and link to `update`.
   Caused by [moq-dev/moq#9767](https://github.com/moq-dev/moq/pull/9767) (found by reviewer)

Public API: none (docs only for item 6). Wire: none.

## Related

- [History budget and drop cursor fixes](/quest/m3/history-budget-rereview-fixes.md) - the sibling quest for the same cursor's budget judging
- [Consolidate moq-net track and resume state machines](/quest/m3/resume-track-consolidation.md) - the structural fix for this class of Rust/JS drift
