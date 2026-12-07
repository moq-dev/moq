# [M] Preserve in-window groups when returning to a previously capped route copy

## Goal

When a resumed reader switches from route A to route B and later switches back to route A (whose copy was previously capped), `Reader::sync` and backfill recover any intermediate groups still within the reader's `max_age` that B never delivered, without losing groups or double-asking already-delivered ones.

Non-goals: changing wire formats or public `moq-net` APIs.

## Plan

Found while building [moq-dev/moq#10314](https://github.com/moq-dev/moq/pull/10314) (which keeps a test workaround in `a_moved_track_moves_back_once_its_new_route_stalls`), tracked in [moq-dev/moq#10337](https://github.com/moq-dev/moq/issues/10337).

In `rs/moq-net/src/model/resume.rs`, `Reader::sync`'s returning-copy (`same_channel`) branch raises `copy.floor = copy.floor.max(boundary)` and re-asks only from `copy.floor` upward, while `backfill` / `backfill_gaps` fails to recover intermediate groups within `max_age` that the stalled route never delivered before the bounce-back.

Steps:
- Reproduce with a paused-clock unit test in `rs/moq-net/src/model/resume/test.rs` switching A -> B -> A where B stalls before delivering an in-window group.
- Fix `Reader::sync` / `backfill_gaps` so returning to a previously capped copy backfills missing in-window groups without double-asking delivered ones, and check `js/net/src/resume.ts` parity.
- Run `/verify-resume`, and remove the `#10337` workaround in `a_moved_track_moves_back_once_its_new_route_stalls` if `#10314` has already landed.

Public API: none. Wire: none.

## Related

- [A stalled route yields to its standby](/quest/m3/route-health/failover.md) - carries the test workaround for `#10337`
- [A front's ordered read never passes a lost group a copy still owes (Rust and JS)](/quest/m3/resume-owed-gap-fixes.md) - sibling `resume.rs` backfill fixes

## Closes

- [#10337](https://github.com/moq-dev/moq/issues/10337)
