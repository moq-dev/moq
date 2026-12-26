# [S] Report gaps for aged-out holes in the serving route's feed in Rust front ordered reads

## Goal

When a Rust front ordered reader (`moq-net`) passes a missing group in its serving route's live feed once its `max` budget expires (whether on a single route or after a route failover, such as group 3 before group 4 in [#14243](https://github.com/moq-dev/moq/issues/14243)), return the `Hole::Old` gap (`gap 3..4`) before returning the next group (`group 4`), matching `Ordered`'s contract (`rs/moq-net/src/model/track/ordered.rs:39-47`) and `@moq/net` (`js/net/src/resume.ts`). Update `a_hole_in_the_next_routes_feed_keeps_its_own_budget` (added by [PR #14231](https://github.com/moq-dev/moq/pull/14231)) and `a_front_reports_a_late_arrival_as_a_gap` in `rs/moq-net/src/model/resume/test.rs` to assert the gap before the next group.

Non-goals: public API or wire changes (`phase = "additive"`, `just api-diff --deny --changed=origin/main` passes); `@moq/net` (`js/net/src/resume.ts`) already reports the gap.

## Plan

### 1. Fix stale-drop filtering in `Reader::take_drops_below`

- **Root cause**: when a serving copy's `take` passes keys whose `max` budget expired, it already queues `Hole::stale(budget)` (`rs/moq-net/src/model/track/cursor.rs:4541-4544`), matching direct (non-front) ordered reads, which report the hole as `Hole::Old` with the judged budget per `Ordered`'s docs (`rs/moq-net/src/model/track/ordered.rs:39-47`).
- When the front hands out the next group, `Subscriber::take_drops_below` (`rs/moq-net/src/model/resume/subscriber.rs:131,838-844`) calls `Reader::take_drops_below` (`rs/moq-net/src/model/resume/reader.rs:2215-2298`), which drains the serving copy's queued drops (`sub.take_queued_drops(below)` at `reader.rs:2234`) and then filters every `hole.stale_budget()` drop through `self.received.overlapping(&run)` (`reader.rs:2265-2273`). That filter drops every locally-judged `Hole::Old` that did not arrive as an upstream `SUBSCRIBE_OLD` verdict (the comment at `reader.rs:2258-2264` claiming direct reads pass them is out of date). By contrast, `@moq/net`'s `Reader.#takeDrops` (`js/net/src/resume.ts:2214-2275`, `2233`) only checks `staleHeld` when `run.received` is true and takes locally-judged runs whole.
- **Leave `Reader::lost_below` unchanged**: its `copy.floor` cap (`rs/moq-net/src/model/resume/reader.rs:2301-2324`) is intentional. Keys at or above a live serving copy's floor are judged by that copy with `Hole::Old { max_age: Some(..) }`; raising `lost_below`'s cap to `below` would double-judge them as `Hole::Drop` or budget-less `Hole::superseded()`, which `rejudge` (`reader.rs:2565`) skips, breaking budget widening.
- **Repro trace ([#14243](https://github.com/moq-dev/moq/issues/14243))**: mocked clock, `max = 300 ms`: route A delivers 0, cuts 1 short, finishes 2, and dies at `T0`; at `T0+100 ms` route B takes over from 2, repeats it, and leaves the fill for 1 unanswered; at `T0+150 ms` route B writes 4 with 3 absent; at `T0+300 ms` the reader returns `gap 1..2` and `group 2`; at `T0+450 ms` group 3's budget expires and `take_drops_below` must return `gap 3..4` (`Hole::Old` with the judged budget) before `group 4`.
- **Update `Reader::take_drops_below`** (and its outdated comment at `reader.rs:2258-2264`) so locally-judged stale drops are returned rather than filtered out by `self.received`, while still filtering `received` (upstream `SUBSCRIBE_OLD`) drops against the reader's current budget and `stale_held`.
- Preserve direct (non-front) ordered reads, budget widening (`rejudge` reopening stale drops when `max` widens), and `collect_drops` (`reader.rs:2143-2191`) / `route_failed` filtering.

### 2. Verify

- Update `a_front_reports_a_late_arrival_as_a_gap` (`rs/moq-net/src/model/resume/test.rs:4570-4598`, which currently pins the missing single-route gap by asserting `["group 5"]`) and `a_hole_in_the_next_routes_feed_keeps_its_own_budget` in `rs/moq-net/src/model/resume/test.rs` (from [PR #14231](https://github.com/moq-dev/moq/pull/14231)) to assert the `Hole::Old` gap before the next group, and confirm the JS counterpart in `js/net/src/resume.test.ts` stays aligned.
- Run `verify-resume` (or the `klaw` resume model if [PR #13987](https://github.com/moq-dev/moq/pull/13987) has landed), `just rs test -p moq-net --all-features --lib`, `just check`, and `just api-diff --deny --changed=origin/main`.

Public API: none. Wire: none.

## Required

- [Bound an ordered reader's total gap wait across route switches](/quest/0.22.0/net-ordered-read-total-gap-budget.md) - edits `rs/moq-net/src/model/resume/reader.rs` and adds `a_hole_in_the_next_routes_feed_keeps_its_own_budget` in `rs/moq-net/src/model/resume/test.rs` ([PR #14231](https://github.com/moq-dev/moq/pull/14231))

## Closes

- [#14243](https://github.com/moq-dev/moq/issues/14243)

## Related

- [Preserve read completion and verdicts across route replacement](/quest/0.22.0/cache-oracle-bugs/route-handover-verdicts.md) - adjacent drop/verdict handling across route switches in `rs/moq-net/src/model/resume/reader.rs`
- [Prove moq-net resume reader invariants with klaw and retire ResumeReader.tla](/quest/0.22.0/moq-net-resume-reader.md) - formal verification of `resume::Reader` invariants ([PR #13987](https://github.com/moq-dev/moq/pull/13987))
