# [L] A front's ordered read never passes a lost group a copy still owes (Rust and JS)

## Goal

A `moq-net` front's ordered read, in Rust and in `@moq/net`, plain or nested,
hands out a higher group only once no copy it keeps can still deliver a lower
one: an unanswered route or inner copy counts as owing, a group landing during
the check reopens the read, a take never runs past the key the check cleared,
a route walk the copy scan queued runs first, and a budget increase can still
recover groups a replaced copy skipped. Each bug has a regression test, nested
and non-nested where both apply. No public API or wire change.

## Plan

Decided 2026-11-29 (maintainer, /quest-run): ✅ keep the re-review findings this quest tracks (rejected: drop them).

Found by the retroactive reviews of PRs merged under quest `v0.27.0` to
`v0.29.0` ([moq-dev/moq#9917](https://github.com/moq-dev/moq/pull/9917)), each verified
against main at `c77db46fb6`. The fixing PR lists every originating PR below
under `## Caused by` as `- [moq-dev/moq#N](url) - what it got wrong (found by
reviewer)`, and adds one regression test per bug.

1. **A nested front's `owes` ignores an unanswered copy.** `Resume::owes`
   (`rs/moq-net/src/model/resume.rs:1622-1627`) consults only `Sub::Ready`
   copies, while the top-level `fill_owes_below` (`resume.rs:3097-3100`)
   treats `Sub::Pending` as owing; `track::Subscriber::owes` forwards nested
   fronts to it (`rs/moq-net/src/model/track.rs:13853`), so when an inner front
   switches routes and its new route has not answered, the outer ordered read
   hands out 3 and passes the lost 2. Fix: count a `Sub::Pending` copy as owing
   any non-empty clipped range and register the waiter on it; add nested
   variants of `an_ordered_read_waits_for_a_lost_group_while_the_serving_route_is_unanswered`.
   Caused by [moq-dev/moq#9846](https://github.com/moq-dev/moq/pull/9846) (found by reviewer)
2. **JS misses the unanswered serving route entirely.** `#fillOwesBelow`
   (`js/net/src/resume.ts:1090`) and `Resume.owes` (`resume.ts:2579`) ask
   `hooks.owes`, which ends in `Subscriber.#waitOwed` and returns false while
   the subscriber has no producer (`js/net/src/track.ts:7127`); a remote copy
   gets its producer only after the answer (`js/net/src/lite/subscriber.ts:1748`).
   Fix: in `hooks.owes` (`track.ts:5821`) return `start < end` for a subscriber
   with no producer that is neither closed nor refused. The read then parks in
   `#fillOwesBelow` (`resume.ts:1533`), whose wakes register `opened` only for
   a subscriber that already has a producer (`track.ts:6662`), and the answer
   assigns `state.producer` (`subscriber.ts:1913`) without notifying anything:
   add a signal the producer's assignment fires, registered whether or not a
   producer exists yet. Port the Rust test to `resume.test.ts` with nested and
   non-nested cases, plus one where only the route's answer wakes the read.
   Caused by [moq-dev/moq#9846](https://github.com/moq-dev/moq/pull/9846) (found by reviewer)
3. **A group landing during a nested backfill check is skipped.** For a nested
   front copy, `cached()` returns 0 and `cached_in` returns false
   (`rs/moq-net/src/model/track.rs:13947-13957`), while the inner live feeds
   already count a just-landed group as arrived, so `fill_owes_below`
   (`rs/moq-net/src/model/resume.rs:3101-3114`) returns clear, the read hands
   out 3, and `forget_below(3)` drops the just-landed 2. Fix: recurse
   `cached()` / `cached_in` through `Inner::Resume` with a per-copy snapshot
   taken when the nested read parks, and disarm the nested read so a lower
   landing reopens it before the hand-out.
   Caused by [moq-dev/moq#9846](https://github.com/moq-dev/moq/pull/9846) (found by reviewer)
4. **A JS take runs past the key the backfill check cleared.** `#fillOwesBelow`
   checks only keys below `first.key` (`js/net/src/resume.ts:1084`), but the
   take at `resume.ts:1535` is not capped there, and `#tryNextBuffered`
   (`js/net/src/track.ts:7293-7307`) gives up a headless group and returns the
   next one in the same call, which `resume.ts:1544-1552` hands out. Fix: pass
   `admit = min(admit, first.key + 1n)` to the take and rerun `#first` when the
   capped take returns idle.
   Caused by [moq-dev/moq#9846](https://github.com/moq-dev/moq/pull/9846) (found by reviewer)
5. **An ordered read passes a lost drain when the old route fails.** The copy
   scan sets `self.resumed` for a replaced copy that just failed
   (`rs/moq-net/src/model/resume.rs:3366-3388`) before the ordered path
   snapshots it (`resume.rs:3402`), so the retry guard at `resume.rs:3404`
   cannot fire, and `fill_owes_below` (`resume.rs:3071`) sees no backfill yet.
   Fix: snapshot `self.resumed.is_some()` at the top of `poll_first`, before
   the copy scan, so a route walk queued by the scan or `rescan_drains` runs
   before the ordered candidate; test a replaced copy failing in the same poll
   the serving copy offers a higher group.
   Caused by [moq-dev/moq#9750](https://github.com/moq-dev/moq/pull/9750) (found by reviewer)
6. **A budget increase cannot recover groups a replaced copy skipped.** Resume's
   `forget_past` protects replaced copies only through `lowest_owed`
   (`rs/moq-net/src/model/resume.rs:1494`), which scans only `filter.owed`
   (`rs/moq-net/src/model/track.rs:12100`, `:11945`); a stale skip leaves
   `owed` for `record.skipped` (`track.rs:12965`), so the serving copy folds
   the gap as delivered and a later widening's reoffer is discarded. A cached
   copy is not the right test: `prune_skipped` releases a skipped run with no
   read cache slot at once, `fold_below` then counts it as handed out, and
   delivery would depend on what a copy holds. Fix: keep a skipped,
   undelivered run owed while any budget the reader can still widen to may
   read it, whether or not a copy caches it, in both the replaced-copy bound
   (`Subscriber::lowest_owed`) and the serving copy's bound
   (`record.skipped.lowest()`), so a single-copy reader is covered too; test a
   single-copy reader whose skipped group no copy caches being refetched
   after the budget widens. Decided 2026-11-29 (maintainer, /quest-run): bound the retained skip
   proof so a narrow reader skipping sparse keys on a long-lived track with
   no max age cannot grow it for the subscription's life or pin the delivery
   fold (`rs/moq-net/src/model/track.rs:12726`): retire the oldest runs past
   the bound, and treat a retired span as unknown rather than delivered, so a
   later widening re-asks upstream for it. Test a reader past the bound
   widening over a retired span.
   Caused by [moq-dev/moq#9750](https://github.com/moq-dev/moq/pull/9750) (found by reviewer)
7. **A replaced copy let go with its track open loses a group it gave up under the resume point (folded 2026-12-02 from [moq-dev/moq#10340](https://github.com/moq-dev/moq/issues/10340), found by Codex review on [moq-dev/moq#10176](https://github.com/moq-dev/moq/pull/10176)).** `Reader::owed` (`rs/moq-net/src/model/resume.rs`) subtracts the entire fed span `from..until` whenever `copy.replaced && !copy.fills && copy.feeds && !copy_failed(&copy.track)`, ignoring groups the replaced copy already dropped. When `Reader::let_go` drops that copy with its track still open (all remaining keys skipped), `ran_short` does not fire because `copy.done` is `None`, so the dropped group under the resume point is lost. Fix: in `Reader::owed`, subtract only the runs the replaced copy can still deliver (excluding its drops), keeping the fill for dropped groups without breaking `a_kept_out_key_above_a_finished_backfill_is_asked_from_itself` or `an_unplaced_time_start_waits_on_a_replaced_copy*`. Check `js/net/src/resume.ts` parity and run `/verify-resume`.
   Caused by [moq-dev/moq#9407](https://github.com/moq-dev/moq/pull/9407) (found by reviewer)

Public API: none. Wire: none.

## Closes

- [#10340](https://github.com/moq-dev/moq/issues/10340)

## Related

- [Fix moq-net resume reader audit bugs](/quest/m3/resume-reader-audit-fixes.md) - earlier resume bugs from the same PRs
- [Consolidate moq-net track and resume state machines](/quest/m3/resume-track-consolidation.md) - the structural fix for this class of bug
