# [M] Fix warm-relay bounded time-range hang after route drain

## Goal

A bounded time-range subscription (`Time(t)..=end` where `t` falls off a group start) through a warm two-relay chain after an upstream route drain (GOAWAY) that delivered a group twice promptly resolves (`SUBSCRIBE_START` and drops) instead of hanging forever, matching a cold relay and satisfying `drafts/draft-lcurley-moq-lite.md`.

Non-goals: wire changes, timeouts or polling loops, or redesigning the failover reader.

## Plan

Imported 2026-12-22 from [#13164](https://github.com/moq-dev/moq/issues/13164).

Decided 2026-12-22 (maintainer, `/quest-import` of [#13164](https://github.com/moq-dev/moq/issues/13164)): ✅ plan now in `0.22.0` with a standalone two-relay regression test because the hang reproduces directly against `origin/main` production code, coordinating with draft PRs [#12828](https://github.com/moq-dev/moq/pull/12828) and [#13065](https://github.com/moq-dev/moq/pull/13065) without waiting on them (rejected: waiting on [#12828](https://github.com/moq-dev/moq/pull/12828); waiting on [#13065](https://github.com/moq-dev/moq/pull/13065); dropping without a quest).

Verified facts and protocol contract on `origin/main`:

- **Protocol requirement**: `drafts/draft-lcurley-moq-lite.md:218` requires a publisher to answer `SUBSCRIBE_START` once no group can resolve a bounded range (or the track finishes). `drafts/draft-lcurley-moq-lite.md:847` specifies that widening ranges serves newly covered groups not already delivered or dropped and never reopens already-delivered or dropped groups.
- **Repro against `origin/main` production code** (lite-07, publisher max age 0, two relays `publisher -> relay1 -> relay2 -> viewer`; disappears if removing any one of: route drain, second relay, zero max age, or off-group start time):
  1. Publisher creates group 0; a live viewer joins from group 0 through both relays and stays subscribed.
  2. Publisher drops groups 1..4000 and creates group 4000.
  3. Relay 1's upstream route drains (GOAWAY) onto the publisher's second route, which sends relay 1 group 4000 again.
  4. Publisher creates group 8000, expiring group 4000.
  5. A viewer requests `Time(5)..=4000`. Against a cold relay, the publisher immediately answers `START 2`, `DROP 2..4000`, `DROP 4000..4001`. Through the warm relays, nothing comes back.
- **Actual hang site**: contrary to the issue's initial guess (that relay 2 waited on a verdict for group 4000), the hang occurs at **relay 1's placement of the range**. Relay 1 receives `START 2` and `DROP 2..4000` from upstream, yet never sends `SUBSCRIBE_START` to relay 2. Likely cause: group 4000 was already delivered on the live subscription, so upstream sends no verdict for 4000 again (`drafts/draft-lcurley-moq-lite.md:847`), leaving relay 1 unable to rule group 4000 out as containing time 5.

Verified code locations on `origin/main`:

- `rs/moq-net/src/lite/publisher.rs`: `Unstarted::start` (line 4824), `TrackRun::report_started` (line 5591), `TrackRun::placer` (line 6615), and `TrackRun::resolve` (line 6825).
- `rs/moq-net/src/model/track/cursor.rs`: `poll_time_start` (line 2689) and `poll_gap_held` (line 2757).
- `rs/moq-net/src/lite/subscriber/fills.rs`: `RangeFills` (line 102) and `RangeFills::poll` (line 350).
- `rs/moq-net/src/tail.rs`: `Tail::spent` (line 118) and `Tail::forget_span` (line 139).

Implementation steps and risks:

1. **Reproduce first with a standalone two-relay test**: add an integration test under `rs/moq-net/tests/integration/` (alongside `waiting_time_start.rs`, `time_start_fill.rs`, and `warm_backfill.rs`) reproducing the exact five-step sequence directly against production `moq-net` code, plus the four passing control variants (no route drain, single relay, nonzero max age, and on-group start time). Confirm the exact root cause in relay 1 before editing production code.
2. **Fix the root cause without breaking cache or liveness invariants**: settle a delivered-and-expired group either from held state (only when held state proves the boundary, per `AGENTS.md` caching rules) or via at most one bounded upstream ask.
   - Never invent content, skips, drops, or track ends.
   - Never re-ask upstream forever (cross-check against the relay backfill-spin bug class in [#13078](https://github.com/moq-dev/moq/issues/13078) / [#13099](https://github.com/moq-dev/moq/pull/13099) so settling a delivered-and-expired group terminates in bounded polls without spinning a core).
3. **Model checks**: if any function covered by `verify-resume` (`rs/moq-net/verify/resume/ResumeReader.tla`), `verify-failover` (`rs/moq-net/verify/failover/FailoverChain.tla`), or the Rust `klaw` models in `rs/moq-net/verify/README.md` (`accounting_model`, `relay_model`, `tail_model`, `stale_model`) changes, run those checks and keep them green.
4. **Coordinate with draft PRs [#12828](https://github.com/moq-dev/moq/pull/12828) and [#13065](https://github.com/moq-dev/moq/pull/13065)**: `Report::regained` is not yet present in [#12828](https://github.com/moq-dev/moq/pull/12828)'s pushed head (`5507123e29`); whichever PR lands after [#12828](https://github.com/moq-dev/moq/pull/12828) removes that skip from `rs/moq-net/tests/integration/cache_oracle/check.rs` and verifies the oracle seed. Keep the regression test self-contained so it stays valid if [#13065](https://github.com/moq-dev/moq/pull/13065) refactors the failover reader later.

Verification:

- Confirm the new standalone two-relay regression test hangs/fails before the fix and passes after it, and all four control variants (no drain, single relay, nonzero max age, on-group start time) pass.
- Run `moq-net` integration tests (including `waiting_time_start`, `time_start_fill`, `warm_backfill`, `failover_chain`, `max_age_cache`) and affected `klaw` / TLA+ checks (`verify-resume`, `verify-failover`) if covered functions change.
- Once [#12828](https://github.com/moq-dev/moq/pull/12828) lands, run `MOQ_CACHE_SEED=227 MOQ_CACHE_CASES=100 just rs test -p moq-net --features async --test integration a_cache_serves_nothing_past_its_max_age` without the `Report::regained` skip.

Public API: none. Wire: none.

## Closes

- [#13164](https://github.com/moq-dev/moq/issues/13164)

## Related

- [moq-dev/moq#12828](https://github.com/moq-dev/moq/pull/12828) - draft cache-transparency oracle that surfaced this hang (`Report::regained` skip to remove once merged)
- [moq-dev/moq#13065](https://github.com/moq-dev/moq/pull/13065) - draft one-logical-track-per-front spike; coordinate without waiting on it
- [moq-dev/moq#13078](https://github.com/moq-dev/moq/issues/13078) - related relay backfill spin planned in [moq-dev/moq#13099](https://github.com/moq-dev/moq/pull/13099) (`resume-backfill-spin.md`); ensure this fix never re-asks forever
- [Metamorphic cache-transparency oracle and recovery branch reachability](/quest/0.22.0/sim-metamorphic-cache.md) - quest implemented by [#12828](https://github.com/moq-dev/moq/pull/12828)
- [Spike: one logical track per front instead of failover in every reader](/quest/0.22.0/failover-one-track-spike.md) - quest implemented by [#13065](https://github.com/moq-dev/moq/pull/13065)
