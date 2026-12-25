# [M] Bound an ordered reader's total gap wait across route switches

## Goal

An ordered reader's `max` bounds the total time it waits on a missing group across route switches, in both Rust (`rs/moq-net/src/model/resume/reader.rs`) and JS (`js/net/src/resume.ts`): once a newer group becomes deliverable, start one clock for that gap and preserve it across route switches so repeated route failures repeating only the successor cannot extend the wait past one `max` budget, while a fresh route that answers the missing group before the budget expires still delivers it in order and wider or unlimited readers still wait within their own budgets.

Non-goals: public API or wire changes (`phase = "additive"`, `just api-diff --deny --changed=origin/main` passes); changing unordered reads or weakening recovery for groups still within the reader's total budget.

## Plan

Decided 2026-12-25 (maintainer): ✅ a reader's `max` bounds the total wait per gap across route switches: start one clock per gap when a newer group first becomes deliverable and preserve it across switches, in both Rust (`rs/moq-net/src/model/resume/reader.rs`) and JS (`js/net/src/resume.ts`) (rejected: per-route budget that resets on every replacement copy).

Note: [PR #13999](https://github.com/moq-dev/moq/pull/13999) is already merged on `main`. This quest sequences after [finished-track-group-cut.md](/quest/0/finished-track-group-cut.md) (PR #13741) to avoid conflicts on the same resume reader state.

### 1. Track per-gap wait start across route copies (Rust and JS)

- **Rust (`rs/moq-net/src/model/resume/reader.rs`)**:
  - Today, gap expiry is judged against each copy's arrival clock (`died_owing_below` at `:1287-1309`, `fill_owes_below` at `:1319-1355`, and the ordered-read gate at `:1650`), so each replacement copy serving the successor with a pending backfill starts a fresh wait budget.
  - Record a reader-owned start instant for each open gap when a newer group first becomes deliverable behind it, preserve that start instant across route switches, and clear it once the gap is filled, skipped, or passed (keeping stored state bounded by the reader's open gaps / `MAX_GAPS`).
  - Use that reader-level gap clock when deciding whether a dead copy or replacement backfill is still owed within the reader's `max` budget, and arm wakeups at the gap deadline so the reader advances promptly when the budget expires even if no further route event arrives.
  - Ensure a route switch that delivers the missing group before the shared gap clock expires still hands it out in order, and that a reader widening or clearing `max` (unlimited) recomputes expiry cleanly.
- **JS (`js/net/src/resume.ts`)**:
  - Mirror the exact same reader-owned per-gap clock across route switches (replacing the per-copy arrival clock in `#diedOwingBelow` at `:1444-1458` and the ordered-read backfill wait path), armed on the same `@moq/clock` wakeup machinery.

### 2. Tests and formal verification

- **Mocked-clock tests (`rs/moq-net/src/model/resume/test.rs` and `js/net/src/resume.test.ts`)**:
  - `FailoverChain.tla`'s budget is abstract, so mocked-clock tests in both Rust and JS must prove the total-wait bound directly:
    1. Reproduce [#14061](https://github.com/moq-dev/moq/issues/14061): 300 ms live `max`, group 0 read, group 1 missing, group 2 finished, route fails and replacement copies repeat group 2 + pending backfill every 200 ms; verify the reader advances to group 2 once total wait reaches 300 ms (not still pending at 800 ms).
    2. Fresh route answers group 1 before the 300 ms total budget expires: verify groups 1 and 2 deliver in order.
    3. Wider or unlimited reader: verify it waits up to its own budget (or indefinitely when unlimited) and still delivers group 1 when a later route supplies it.
- Run both `verify-resume` and `verify-failover` (`rs/moq-net/verify/failover/FailoverChain.tla`) to confirm no existing resume or failover invariant regresses, plus `just check` and `just api-diff --deny --changed=origin/main`.

Public API: none. Wire: none.

## Required

- [Deliver every group of a finished track whole under any task order](/quest/0/finished-track-group-cut.md) - sequences after the in-flight finished-track resume changes in `rs/moq-net/src/model/resume/` and `js/net/src/resume.ts`

## Closes

- [#14061](https://github.com/moq-dev/moq/issues/14061)

## Related

- [Prove moq-net resume reader invariants with klaw and retire ResumeReader.tla](/quest/0.22.0/moq-net-resume-reader.md) - formal verification of `resume::Reader` invariants
