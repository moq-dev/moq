# [M] Report or deliver every owed group to an ordered reader across relay session loss

## Goal

Every group an ordered reader in `rs/moq-net` was owed is either delivered whole or reported as an `Item::Gap` across a relay session loss, never silently skipped.

Non-goals: public API or wire changes; blindly lowering the new copy's start height in ways that resend already-held data.

## Plan

Decided 2026-12-22 (afk, /quest-afk): ✅ plan fixing [#13075](https://github.com/moq-dev/moq/issues/13075) now against the current reader with an engine-independent test rather than waiting on the unapproved redesign in [moq-dev/moq#13065](https://github.com/moq-dev/moq/pull/13065) (marked `AFK (unsure)` on the import PR so `/quest-back` can defer if #13065 settles first; rejected: blocking immediately on an unapproved draft PR).

### Contract and verified evidence

- `rs/moq-net/src/model/track/ordered.rs:36-46` (`# Gaps`) promises that every group an ordered reader gives up on "is not lost silently" and is returned as an `Item::Gap` before any higher group (keys the publisher declared skipped are not gaps).
- Starting the replacement copy at the largest held or handed-out group (`rs/moq-net/src/model/resume/reader.rs:536-539`, computed by `Reader::boundary` at `reader.rs:1144-1149`) while leaving lower groups to `Reader::backfill_gaps` (`reader.rs:2524`) is by design. Avoid blindly lowering the start height to fix this, because that risks resending data and masking the real root cause.
- Because the lost group had arrived and was aborted unread when the session died, the likely bug is backfill or gap reporting missing an aborted unread group at or below the resume boundary. Audit how aborted unread groups are withheld and accounted for on the track and resume paths first (check the Rust aborted-group accounting in [moq-dev/moq#10447](https://github.com/moq-dev/moq/pull/10447) and [moq-dev/moq#10478](https://github.com/moq-dev/moq/pull/10478), as well as the JS withholding counterpart [moq-dev/moq#12651](https://github.com/moq-dev/moq/pull/12651) for parallel assumptions; treat these as leads rather than confirmed culprits).

### Approach

1. **Reproduce first:** write a standalone failing test at the `rs/moq-net/src/model/resume_model.rs` (engine-independent) level so the regression test survives any future failover reader redesign in [moq-dev/moq#13065](https://github.com/moq-dev/moq/pull/13065), without relying on `rs/moq-relay/tests/integration/fault_schedules.rs` ([moq-dev/moq#12829](https://github.com/moq-dev/moq/pull/12829) is still a draft and not on `main`). Model an ordered reader whose route loses a session while a group has arrived and is aborted unread, then resumes on a route serving higher groups, and assert every owed group is either delivered whole or reported via `Item::Gap`.
2. **Fix the verified root cause:** make sure an aborted unread group on the dying copy does not advance the switch boundary past an undelivered group without `backfill_gaps` asking the replacement route for it, and that ordered gap reporting emits `Item::Gap` if the replacement route cannot supply it.
3. If changing functions listed in the Coverage tables of `verify-resume` (`ResumeReader.tla`) or `verify-failover` (`FailoverChain.tla`), run those TLA+ checks per `REVIEW.md`.
4. Whichever PR lands after [moq-dev/moq#12829](https://github.com/moq-dev/moq/pull/12829) deletes the `#13075` `KNOWN` entry from `rs/moq-relay/tests/integration/fault_schedules.rs`.

Public API: none. Wire: none.

## Closes

- [#13075](https://github.com/moq-dev/moq/issues/13075)

## Related

- [One logical track per front spike](/quest/0.22.0/failover-one-track-spike.md) - draft PR #13065 proposes deleting resume/reader.rs; keep tests engine-independent
