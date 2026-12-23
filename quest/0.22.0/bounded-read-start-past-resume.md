# [S] Resolve bounded reads whose route answers a start at or past the resume point

## Goal

When a route switch forces a raised backfill asked at or below a bounded range's time start and the route answers that the range starts at or past the resume point (the backfill's cap), both Rust (`rs/moq-net`) and JS (`js/net`) accept the resolved start while keeping the reader's own end, so the bounded read resolves empty and ends cleanly instead of hanging (or delivering out-of-range groups when another range sits beside it), while ordinary failover caps below a range still say nothing about where that range starts.

Non-goals: public API or wire changes; redesigning the failover reader (see [moq-dev/moq#13065](https://github.com/moq-dev/moq/pull/13065)).

## Plan

Decided 2026-12-22 (maintainer, `/quest-import` on [moq-dev/moq#13227](https://github.com/moq-dev/moq/issues/13227)): ✅ plan an `[S]` quest in `0.22.0` fixing both Rust and JS to accept the start from a backfill asked at or below that time while keeping the reader's own end, with reader-engine-independent tests in both languages so they survive `#13065` (rejected: waiting on `#13065`; Rust-only; closing `#13227`).

### Root cause on `origin/main`

Both Rust and JS discard any capped copy's placement when `end <= start`:

- Rust: `Reader::window` (`rs/moq-net/src/model/resume/reader.rs:222-280`, line `:270`) returns `None` whenever `cap.is_some() && resolved.end.is_some_and(|end| end <= resolved.start)`.
- JS: `Reader.#window` (`js/net/src/resume.ts:1149-1186`, line `:1180`) returns `undefined` whenever `cap !== undefined && at.end !== undefined && at.end <= at.start`.

That guard exists because an ordinary failover copy capped below a range's start empties the copy's view and says nothing about where the reader's range starts. A raised backfill, however, is explicitly asked at or below the range's time start and capped at the resume point: if the route answers that the range starts at or past that cap, the start is the real answer even though the cap emptied the backfill copy's own span. Ignoring it leaves the range unresolved forever (and with a second range beside it, lets out-of-range groups slip through).

### Approach

- Distinguish a raised backfill copy asked at or below the range's time start from an ordinary capped failover copy in both `Reader::window` (`rs/moq-net/src/model/resume/reader.rs:262-276`) and `Reader.#window` (`js/net/src/resume.ts:1176-1183`).
- For such a backfill, when the route resolves `start` at or past `cap` (emptying the capped copy), still record `start` while clearing the capped `end` (`end: None` / `end: undefined`) so the reader keeps its own configured end and resolves the bounded range empty.
- Preserve the existing guard for ordinary failover caps (not raised backfills for that range) so a cap below a range never fabricates a start.
- If changing functions in the Coverage tables of `verify-resume` (`rs/moq-net/verify/resume/ResumeReader.tla`) or `verify-failover` (`rs/moq-net/verify/failover/FailoverChain.tla`), run those TLA+ checks per `REVIEW.md`.

### Verification

Write reader-engine-independent tests in both languages so they survive a reader redesign such as [moq-dev/moq#13065](https://github.com/moq-dev/moq/pull/13065):

- Rust (`rs/moq-net/src/model/resume_model.rs`, alongside `an_owed_backfill_of_an_ended_route_is_asked_once`):
  - Lone bounded range (`6..8`) where route B takes over at resume point 8 and answers late with start `8` and with start `9`: range resolves empty and the read ends.
  - Bounded range (`6..8`) beside a second range from `20`: the first range resolves empty and group `10` (outside both ranges) is never delivered.
  - Ordinary failover cap below a range still leaves the range unresolved until an unraised route/backfill places it.
- JS (`js/net/src/resume.test.ts`):
  - Mirror all three cases above through the public `@moq/net` resume surface.

Public API: none. Wire: none.

## Closes

- [#13227](https://github.com/moq-dev/moq/issues/13227)

## Related

- [moq-dev/moq#12828](https://github.com/moq-dev/moq/pull/12828) - metamorphic cache-transparency oracle and recovery branch reachability
- [moq-dev/moq#13065](https://github.com/moq-dev/moq/pull/13065) - proposed failover reader redesign; keep tests engine-independent
