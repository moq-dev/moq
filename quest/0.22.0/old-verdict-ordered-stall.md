# [M] Stop a narrower reader's OLD verdict from stalling an ordered reader

## Goal

One reader's "too old" (`OLD`) verdict in `rs/moq-net` never settles or stalls a group that another reader with a wider or unbounded budget still wants.

Non-goals: public API or wire changes; reworking `#10340`'s replaced-copy give-up path unless investigation proves it shares the same root cause.

## Plan

Decided 2026-12-22 (afk, /quest-afk): ✅ plan fixing [#13077](https://github.com/moq-dev/moq/issues/13077) now against the current reader and fill paths with an engine-independent test rather than waiting on the unapproved redesign in [moq-dev/moq#13065](https://github.com/moq-dev/moq/pull/13065) (marked `AFK (unsure)` on the import PR so `/quest-back` can defer if #13065 settles first; rejected: blocking immediately on an unapproved draft PR).

### Verified state on main

Part of the fix suggested in [#13077](https://github.com/moq-dev/moq/issues/13077) already exists on `main`, so do not assume budgeted `OLD` tracking is missing:

- `OLD` verdicts already carry `max_age` (`rs/moq-net/src/lite/subscriber.rs:8657-8666`, `Recv::Message(lite::SubscribeResponse::Old(old))` calling `req.reject_old(old.max_age)`).
- `TrackState::hole_end` (`rs/moq-net/src/model/track/state.rs:795-802`) already keeps a budgeted stale drop non-final so a wider budget can take it back.
- `RangeFills` (`rs/moq-net/src/lite/subscriber/fills.rs:458-494`) already rechecks demand on the poll after `OLD` and retries outstanding keys without expiry once narrower readers withdraw their keys.
- However, the `"subscribe fill abandoned"` log cited in the issue is in `SubFillRun::poll` (`rs/moq-net/src/lite/subscriber.rs:8455-8470`), a separate single-group fill path from `RangeFills`.

### Approach

1. **Reproduce first:** write a standalone failing test at an engine-independent `rs/moq-net` level (such as `rs/moq-net/src/model/resume_model.rs` or subscriber/origin integration tests that survive any reader redesign in [moq-dev/moq#13065](https://github.com/moq-dev/moq/pull/13065)) without relying on `rs/moq-relay/tests/integration/fault_schedules.rs` ([moq-dev/moq#12829](https://github.com/moq-dev/moq/pull/12829) is still a draft and not on `main`). Drive multiple readers on one track (budgeted readers alongside an ordered reader with no budget) through an `OLD` verdict and fill abandonment to pinpoint the exact lost wakeup or missing re-request.
2. **Fix the verified root cause:** ensure that when a budgeted reader's `OLD` verdict or departure causes a fill to settle or abandon (whether in `SubFillRun`, `RangeFills`, track fill demand, or `resume` recovery), any wider or unbounded reader that still owes the group keeps or re-issues the fill and wakes promptly rather than stalling until track end.
3. Compare against [#10340](https://github.com/moq-dev/moq/issues/10340) (a similar stall via a replaced copy giving up a group) and keep it separate unless it is the exact same bug.
4. If changing functions listed in the Coverage tables of `verify-resume` (`StaleRecover.tla`, `ResumeReader.tla`) or `verify-failover` (`FailoverChain.tla`), run those TLA+ checks per `REVIEW.md`.
5. Whichever PR lands after [moq-dev/moq#12829](https://github.com/moq-dev/moq/pull/12829) deletes the `#13077` `KNOWN` entry from `rs/moq-relay/tests/integration/fault_schedules.rs`.

Public API: none. Wire: none.

## Closes

- [#13077](https://github.com/moq-dev/moq/issues/13077)

## Related

- [One logical track per front spike](/quest/0.22.0/failover-one-track-spike.md) - draft PR #13065 proposes deleting resume/reader.rs; keep tests engine-independent
