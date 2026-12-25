# [L] Fix Time, Oldest, and Live start placement across Rust, JS, and the lite draft

## Goal

A relay places a `Time`, `Oldest`, or `Live` start locally only when held state proves the boundary and otherwise asks upstream, never placing a start on a retracted or ended group, hanging on empty/out-of-bounds ranges, or omitting an available group. All 9 cases from [#14201](https://github.com/moq-dev/moq/issues/14201) pass and are removed from `KNOWN` in `rs/moq-net/tests/integration/cache_oracle/mod.rs`, with the matching JS fixes in `js/net` and rule update in `drafts/draft-lcurley-moq-lite.md` landed in the same PR.

Boundaries and non-goals: keep `phase = "additive"` (`just api-diff --deny --changed=origin/main` passes) with no wire message format changes (wire-compatible with published `moq-lite-07` peers).

## Plan

Decided 2026-12-25 (maintainer, triage of [#14201](https://github.com/moq-dev/moq/issues/14201)): ✅ stop using the answer to a `Joined` range to place another reader's `Time` start; update Rust (`rs/moq-net`), JS (`js/net/src/lite/subscriber.ts`), and `drafts/draft-lcurley-moq-lite.md` together in the same PR (no wire message format change; prevents a warm relay from omitting an available group) (rejected: keeping the old rule allowing `Joined` answers without `Max Age` to place `Time` starts).

### Verified code locations (`origin/main`)

- `rs/moq-net/src/model/track/state/readers.rs:43-61` (`TrackState::containing_received`) and `js/net/src/track.ts:1484-1505` (`containingReceived`): shared logic for placing a `Time` start from held spans, skips, and upstream `time_starts` answers; both suffer from `ended_group_no_longer_placed` (a group that ended before `time` can still answer it).
- `rs/moq-net/src/lite/subscriber/subscribe.rs:230-273` (`report_starts`) and `js/net/src/lite/subscriber.ts:3685-3717` (`#reportStarts`): both currently feed `Joined` range answers (when unlimited) into `time_starts` (`joined_answer_places_no_time`). Stop recording `Joined` answers in `time_starts` in both Rust and JS.
- `rs/moq-net/src/lite/publisher/run.rs:2173-2201` (`resolve_held`): resolves a subscription start from held range starts and fallbacks.
- `drafts/draft-lcurley-moq-lite.md:829-831`: Anchor Resolution & Relay Caching Rules currently permits resolving a `Time` start *"from a previously answered Range Start for that time, excluding `Max Age`-limited Joined answers"*; update to exclude all `Joined` answers (so a `Joined` range's answer never places another reader's `Time` start).

### Cases to fix (9 cases in `vectors/cache-oracle/cases/`)

1. `start_before_every_group`: a time before every group does not start at the first one.
2. `time_answered_by_nothing`: a bounded read never ends once no group holds its time.
3. `time_in_retracted_group`: the start stays on a group that was retracted (also affects direct reads in Rust, not only relays).
4. `ended_group_no_longer_placed`: a group that ended before the time still answers it (fix in both Rust `containing_received` and JS `containingReceived`).
5. `joined_answer_places_no_time`: a `Joined` range's answer places another reader's `Time` start (fix in Rust `report_starts`, JS `#reportStarts`, and `drafts/draft-lcurley-moq-lite.md`).
6. `oldest_start_from_upstream`: upstream is not asked where the oldest group starts.
7. `dropped_range_placed_past_its_end`: a range placed where no group is never ends.
8. `answered_edge_given_up`: a reader does not go live once the answered edge is given up.
9. `fresh_group_lost_to_a_live_join`: a live join with history misses a fresh group the relay could have asked for.

The earlier commits from closed [moq-dev/moq#12828](https://github.com/moq-dev/moq/pull/12828) referenced in [#14201](https://github.com/moq-dev/moq/issues/14201) are against an older `main`; re-derive clean fixes against current `main`.

### Verification

- Delete all 9 entries from `KNOWN` in `rs/moq-net/tests/integration/cache_oracle/mod.rs` and confirm:
  - `just rs test -p moq-net --features async --test integration -E 'test(=cache_oracle::found_bugs_stay_fixed)'`
- Add matching unit/integration regression tests in `rs/moq-net` and `js/net` (specifically covering `joined_answer_places_no_time` and `ended_group_no_longer_placed` in `js/net`, and `time_in_retracted_group` on direct reads in Rust).
- Run `verify-resume`, `just check`, `just api-diff --deny --changed=origin/main`, and `just test interop --all` (required for cross-language wire/draft rule sync).

Public API: none. Wire: draft relay-caching rule update only (no wire message format change; compatible with published `moq-lite-07` peers).

## Required

- [Metamorphic cache-transparency oracle and recovery branch reachability](/quest/0.22.0/sim-metamorphic-cache.md) - lands the cache oracle harness and `vectors/cache-oracle/cases/` fixtures

## Closes

- [#14201](https://github.com/moq-dev/moq/issues/14201)

## Related

- [Name given-up groups accurately once with the right cause](/quest/0.22.0/cache-oracle-bugs/given-up-group-verdicts.md) - shares `rs/moq-net/src/lite/publisher/run.rs`
- [Use a lite-07 live range's placed start everywhere](/quest/0.22.0/lite07-placed-live-ranges.md) - sibling `lite-07` `Joined` placement work aligned with the 2026-12-25 rule change
- [Replay moq-net cache-oracle cases against the @moq/net reader](/quest/0.22.0/js-net-oracle-case-replay.md) - replays the shared oracle cases in `@moq/net`
