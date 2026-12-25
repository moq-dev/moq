# [M] Prevent unplaced reads from stalling or hiding held groups on the same track

## Goal

A subscription or fetch whose start is not placed yet never causes other reads of the same track at a relay to hang, lose wakeups, or miss groups the relay already holds. All 6 cases from [#14198](https://github.com/moq-dev/moq/issues/14198) pass and are removed from `KNOWN` in `rs/moq-net/tests/integration/cache_oracle/mod.rs`.

Boundaries and non-goals: keep `phase = "additive"` (`just api-diff --deny --changed=origin/main` passes) with no public API or wire changes; preserve `AGENTS.md`'s cache correctness rule (never invent content, skips, or track ends, and never resolve an unplaced anchor locally without proof).

## Plan

### Verified code locations (`origin/main`)

- `rs/moq-net/src/model/track/state/lifecycle.rs:422-424` (`TrackState::serves_bounded`): currently returns `self.readable() || self.data.upstream.fed.is_none() && window.end().is_some()`, which blocks bounded reads from reading held groups while an unplaced upstream feed is pending.
- `rs/moq-net/src/lite/subscriber/subscribe.rs:430-448` (`fed()`): treats an unplaced range as feeding from `0` (`self.range_start(id, range).unwrap_or(Some(0))`), so a waiting range can claim it feeds groups below where it will actually start (including treating its own unplaced time start as feeding groups below it).
- `rs/moq-net/src/model/track/miss.rs:1400-1435` (`Misses::judge`): short-circuits when `state.data.upstream.start` is `FeedStart::Pending(_)` (except for fetches outside `Fed::Groups(fed)`), preventing missing groups from being asked for again while the feed's start waits.

### Cases to fix (6 cases in `vectors/cache-oracle/cases/`)

1. `bounded_beside_waiting_feed`: a bounded range beside a feed waiting for its start gets nothing.
2. `unplaced_time_feeds_from_itself`: a read by time treats its own unplaced start as a feed of the groups below it.
3. `withheld_time`: a withheld time start holds back other reads.
4. `miss_under_pending_start`: a missing group is not asked for again while the feed's start waits.
5. `fetch_beside_a_waiting_fetch`: publishing one group, fetching it, fetching a time that does not exist yet, and fetching the first group again hangs at a warm relay even though the relay holds the group.
6. `lookup_beside_a_live_join`: a task that could proceed is never woken, reproducing under `KIO_SIM_PROBE=1` (note that a `Woken` `KNOWN` entry does not fail once fixed, so verify directly with `KIO_SIM_PROBE=1`).

The earlier commits from closed [moq-dev/moq#12828](https://github.com/moq-dev/moq/pull/12828) referenced in [#14198](https://github.com/moq-dev/moq/issues/14198) (including its 4 lost-wakeup fixes) are against an older `main`; use them only as diagnostic references and re-derive clean fixes against current `main`.

### Verification

- Delete all 6 entries from `KNOWN` in `rs/moq-net/tests/integration/cache_oracle/mod.rs` and confirm:
  - `just rs test -p moq-net --features async --test integration -E 'test(=cache_oracle::found_bugs_stay_fixed)'`
  - `KIO_SIM_PROBE=1 just rs test -p moq-net --features async --test integration -E 'test(=cache_oracle::found_bugs_stay_fixed)'`
- Add focused unit tests in `rs/moq-net` for `serves_bounded`, `fed()`, `Misses::judge`, and the lost-wakeup path.
- Run `verify-resume`, `just check`, and `just api-diff --deny --changed=origin/main`.

Public API: none. Wire: none.

## Required

- [Metamorphic cache-transparency oracle and recovery branch reachability](/quest/0.22.0/sim-metamorphic-cache.md) - lands the cache oracle harness and `vectors/cache-oracle/cases/` fixtures

## Closes

- [#14198](https://github.com/moq-dev/moq/issues/14198)

## Related

- [Name given-up groups accurately once with the right cause](/quest/0.22.0/cache-oracle-bugs/given-up-group-verdicts.md) - shares `rs/moq-net/src/model/track/miss.rs`
- [Replay moq-net cache-oracle cases against the @moq/net reader](/quest/0.22.0/js-net-oracle-case-replay.md) - replays the shared oracle cases in `@moq/net`
