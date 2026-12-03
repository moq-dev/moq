# [M] Reject expired recovered groups when a lite-07 reader widens its max age

## Goal

A `moq-lite-07` reader in Rust (`rs/moq-net`) and JS (`js/net`) that widens its live-join `Max Age` never hands out recovered groups already expired by the new max, even when recovery groups land one at a time, without changing the `moq-lite-07` wire format.

Non-goals: changing the `moq-lite-07` wire format or `lite-05/06` recovery.

## Plan

Found in [moq-dev/moq#10307](https://github.com/moq-dev/moq/pull/10307) (tracked in [moq-dev/moq#10346](https://github.com/moq-dev/moq/issues/10346)).

Decided 2026-12-02 (maintainer, `/quest-import` pre-`0.22.0` triage):
- ✅ No `moq-lite-07` wire change is needed: place this fix in `m3` and clear [lite07-finalize](/quest/m2/lite07-finalize.md)'s `## Waiting` item (rejected: blocking `lite-07` freeze on an `m2` wire change).
- ✅ Combine a local arrival-order staleness hold with a lite-07 `Joined` recovery range carrying the merged live `Max Age`: hold a live-join arrival-order reader's staleness verdict on recovered groups until keys just above them are accounted for (matching `TrackState::join_start`), AND pass the merged recovery `Max Age` on the lite-07 recovery via `Joined(start, 0, max_age)` with `Position(end, 0)` `End` (already valid on the `moq-lite-07` wire), so the publisher avoids sending already-expired groups while local judgment remains sound under out-of-order QUIC arrival and multi-reader fanout with differing widened maxes (rejected: local arrival-order hold only; `Joined` recovery only without local hold).

Implementation and verification (update Rust and JS together):
- **Budget-scoped shared recovery (`rs/moq-net/src/lite/subscriber/fills.rs`, `js/net/src/lite/subscriber.ts`):**
  - `FillAsk::add` merges held fills from multiple readers into one range set: carry the **widest** `Max Age` of the covering live fills on a merged `Joined(start, 0, max_age)` recovery, and carry **no** `Max Age` limit (`Position` recovery) whenever any covering fill is non-live or a history fill.
  - Scope recovery coverage and stale refusals (`SUBSCRIBE_OLD` / `SUBSCRIBE_START`) to both the `Max Age` budget **and** the recovery's coverage/end (`rs/moq-net/src/model/track.rs:10423`) in both Rust and JS: never strip the budget from `SUBSCRIBE_OLD` or convert a later `SUBSCRIBE_START` into `NotFound`, never apply a merged recovery's staleness verdict to a reader whose range ends earlier than the edge that expired the group (for example, a 2 s reader stopping at 1 s sharing a recovery with a 2 s reader extending to 6 s), and re-ask upstream when an in-flight recovery's budget or end cannot settle a reader.
- **Publisher `Joined` expiry (`rs/moq-net/src/lite/publisher.rs`, `js/net/src/lite/publisher.ts`):**
  - Keep placed starts separate from expiry (`Unstarted::new`'s filter keeps start resolution from running `join_start` again so `SUBSCRIBE_START` does not move past an expired prefix and hide groups from a later widening); verify and test that bounded `Joined(start, 0, max_age)` recovery reports already-expired groups through budgeted `SUBSCRIBE_OLD` (`rs/moq-net/src/lite/publisher.rs:15093`) in both Rust and JS, while keeping the local hold as the soundness guarantee.
- **Local arrival-order hold (`rs/moq-net/src/model/track.rs`, `js/net/src/track.ts`):**
  - Hold a live-join arrival-order reader's staleness verdict on recovered groups until intervening keys just above them are accounted for.
- **Tests:**
  - Once [moq-net-publisher-accounting](/quest/m2/moq-net-publisher-accounting.md) lands, ensure `js/net/src/lite/widened_max_age.test.ts` (`a widened reader gets what was skipped on moq-lite-07-wip`) asserts that the lite-07 widened reader receives exactly groups 2 to 5.
  - Ensure `rs/moq-net/tests/integration/widened_max_age.rs` drives recovery groups landing one at a time (plus out-of-order arrival, a wider reader joining an in-flight narrower recovery, and a history fill overlapping a live recovery) and asserts exact expected groups (2 to 5 for the 6.5 s reader).
  - Run `/verify-subscribe` if drop/expiry accounting invariants change.

Public API: none. Wire: none.

## Required

- [Make unaccounted producer groups impossible and unify local and relay cache parity](/quest/m2/moq-net-publisher-accounting.md) - exposes lite-07 widened-max recovery

## Closes

- [#10346](https://github.com/moq-dev/moq/issues/10346)

## Related

- [A widened front reader asks stale keys again](/quest/m3/widened-front-reader-asks-stale-again.md) - resumed front reader widening
- [Prove cache and proven-gap soundness](/quest/m2/lite07-wire-invariants/cache-gap-soundness.md) - lite-07 gap/expiry invariants
