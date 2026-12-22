# [S] Stop relay backfill spin when a raised backfill is dropped in the same poll

## Goal

An owed backfill in `rs/moq-net` is requested at most once per route and preference change, so polling always settles instead of spinning a relay core forever.

Non-goals: public API or wire changes; refactoring `resume/reader.rs` beyond stopping the spin.

## Plan

Decided 2026-12-22 (afk, /quest-afk): ✅ plan fixing [#13078](https://github.com/moq-dev/moq/issues/13078) now against the current reader with an engine-independent test rather than waiting on the unapproved redesign in [moq-dev/moq#13065](https://github.com/moq-dev/moq/pull/13065), because this livelock can pin a relay core indefinitely (rejected: deferring until #13065 settles).

### Root cause

In `rs/moq-net/src/model/resume/reader.rs`:

1. `Reader::backfill_gaps` (`reader.rs:2524-2548`) finds the window unplaced and an owed raised time start, calls `self.backfill(*start..resumed, true, delivered)` (`reader.rs:2544-2546`), and returns early with `self.resumed` still set ("kept until a copy places the ranges").
2. `Reader::backfill` (`reader.rs:2376-2462`) subscribes a new bounded copy and wakes the reader when registering its preferences. Its duplicate check (`reader.rs:2398-2406`) only inspects copies still present in `self.copies`.
3. In the same poll, `Reader::let_go` (`reader.rs:712-789`) judges the new copy `Retains::No` via `Copy::retains` (`rs/moq-net/src/model/resume/copy.rs:470-550`) and drops it (`reader.rs:772-777`). Dropping its preferences wakes the reader again, so the next poll repeats from step 1 indefinitely.

### Approach

- Prefer keeping the raised backfill copy alive in `let_go` / `Copy::retains` while `self.resumed` still needs it to place the window (similar to how `let_go` retains `asked` for `self.asking` at `reader.rs:724-730, 764-766`). Avoid blindly recording it in `self.refused` (`reader.rs:2390-2396`), which is the existing "don't ask again" record for failed backfills, because marking a dropped raised backfill refused can leave the range unplaced and turn the spin into a stall.
- Ensure every path through `backfill_gaps`, `backfill`, and `let_go` asks at most once per route generation and preference change and settles in bounded polls.
- If changing functions listed in the Coverage tables of `verify-resume` (`rs/moq-net/verify/resume/ResumeReader.tla`) or `verify-failover` (`rs/moq-net/verify/failover/FailoverChain.tla`), run those TLA+ checks per `REVIEW.md`.
- Write a standalone failing regression test at the `rs/moq-net/src/model/resume_model.rs` (engine-independent) level so the test survives any future failover reader redesign such as [moq-dev/moq#13065](https://github.com/moq-dev/moq/pull/13065). Do not depend on `rs/moq-relay/tests/integration/fault_schedules.rs` ([moq-dev/moq#12829](https://github.com/moq-dev/moq/pull/12829) is still a draft and not on `main`).
- Whichever PR lands after [moq-dev/moq#12829](https://github.com/moq-dev/moq/pull/12829) deletes the `#13078` `KNOWN` entry from `rs/moq-relay/tests/integration/fault_schedules.rs`.

Public API: none. Wire: none.

## Closes

- [#13078](https://github.com/moq-dev/moq/issues/13078)

## Related

- [One logical track per front spike](/quest/0.22.0/failover-one-track-spike.md) - draft PR #13065 proposes deleting resume/reader.rs; keep tests engine-independent
