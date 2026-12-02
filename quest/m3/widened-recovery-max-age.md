# [M] Reject expired recovered groups when a lite-07 reader widens its max age

## Goal

A `moq-lite-07` reader in Rust (`rs/moq-net`) and JS (`js/net`) that widens its live-join `Max Age` never hands out recovered groups already expired by the new max, even when recovery groups land one at a time, without changing the `moq-lite-07` wire format.

Non-goals: changing the `moq-lite-07` wire format or `lite-05/06` recovery.

## Plan

Found in [moq-dev/moq#10307](https://github.com/moq-dev/moq/pull/10307) (tracked in [moq-dev/moq#10346](https://github.com/moq-dev/moq/issues/10346)).

Decided 2026-12-02 (maintainer, `/quest-import` pre-`0.22.0` triage):
- ✅ No `moq-lite-07` wire change is needed: place this fix in `m3` and clear [lite07-finalize](/quest/m2/lite07-finalize.md)'s `## Waiting` item (rejected: blocking `lite-07` freeze on an `m2` wire change).
- ✅ Combine a local arrival-order staleness hold with a lite-07 `Joined` recovery range carrying the reader's widened `Max Age`: hold a live-join arrival-order reader's staleness verdict on recovered groups until keys just above them are accounted for (matching `TrackState::join_start`), AND pass the widened `Max Age` on the lite-07 recovery via `Joined(start, 0, max_age)` with `Position(end, 0)` `End` (already valid on the `moq-lite-07` wire), so the publisher avoids sending already-expired groups while local judgment remains sound under out-of-order QUIC arrival and multi-reader fanout with differing widened maxes (rejected: local arrival-order hold only; `Joined` recovery only without local hold).

Implementation and verification (update Rust and JS together):
- Rust (`rs/moq-net/src/lite/subscriber/fills.rs`, `rs/moq-net/src/model/track.rs`): send widened-max lite-07 recovery with `Joined(start, 0, max_age)` and `Position(end, 0)` `End` (preserving unlimited recovery for non-live/history fills), and hold an arrival-order live-join reader's staleness verdict on recovered groups until intervening keys above them are accounted for.
- JS (`js/net/src/lite/subscriber.ts`, `js/net/src/track.ts`): mirror both the `Joined` recovery range with `Max Age` and the local arrival-order staleness hold.
- Tests:
  - Update `js/net/src/lite/widened_max_age.test.ts` (`a widened reader gets what was skipped on moq-lite-07-wip`) to assert groups 2 to 5 instead of 0 to 5.
  - Add a Rust test in `rs/moq-net/tests/integration/widened_max_age.rs` driving recovery groups landing one at a time (plus out-of-order arrival and multi-reader differing widened max ages) asserting groups 2 to 5.
  - Run `/verify-subscribe` if drop/expiry accounting invariants change.

Public API: none. Wire: none.

## Required

- [Make unaccounted producer groups impossible and unify local and relay cache parity](/quest/m2/moq-net-publisher-accounting.md) - exposes lite-07 widened-max recovery

## Closes

- [#10346](https://github.com/moq-dev/moq/issues/10346)

## Related

- [A widened front reader asks stale keys again](/quest/m3/widened-front-reader-asks-stale-again.md) - resumed front reader widening
- [Prove cache and proven-gap soundness](/quest/m2/lite07-wire-invariants/cache-gap-soundness.md) - lite-07 gap/expiry invariants
