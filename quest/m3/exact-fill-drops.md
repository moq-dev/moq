# [M] Keys between separate fill drops answer skipped once the head passes them

## Goal

When a fill drops keys on its publisher's own track and the head later skips past them, keys nobody filled or dropped answer skipped, not not-found, in Rust (`moq-net`) and JS (`@moq/net`), up to a per-track cap on distinct fill-drop runs above the head (past that cap, tracking falls back to the coarse `dropped_span`). A fill's own drops keep their not-found verdict whatever the cache still holds, and the state stays bounded however readers pick the keys they ask for.

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ settle on Option A: track exact fill-drop runs above `appended` in a bounded `RangeSet<u64>` (capped at a fixed run count, falling back to coarse `dropped_span` only past the cap, mirrored in Rust and JS), deleting Option B (reserving track credit at fill admission does not work because one admitted fill can call `drop_groups` on arbitrarily many disjoint subranges after admission, and JS has no byte pool) (rejected: Drop).

- Today a fill's drops widen one `TrackState::dropped_span` (`rs/moq-net/src/model/track.rs`, JS `#droppedSpan` in `js/net/src/track.ts`). Head settlement (`settle_run` / `#settleRun`) gives every key inside that span a not-found drop (`Hole::Drop`). So if fills drop `2..3` and `8..9`, a later `append_group` at `10` reports `3..8` not-found instead of skipped (`Hole::Skip`), even while `drops` still holds the exact runs.
- Replace unconditional widening into `dropped_span` with exact fill-drop runs above `appended` (`RangeSet<u64>` in Rust, sorted disjoint run list in JS), retiring keys below `appended` as `appended` advances.
- Bound the exact run set by a fixed per-track run cap (for example matching `ledger::MAX_RUNS` or `TrackState`'s drop-entry cap); only if distinct fill-drop runs above `appended` exceed that cap, fold overflow into `dropped_span` so memory stays bounded under adversarial fills.
- Keep the verdict independent of the cache: records the cache can evict cannot decide it.
- Extend `an_append_keeps_a_fill_drop_the_cache_forgot` and the publisher-accounting harnesses (Rust and JS) with two separate fill drops and a head skip past both, plus a cap-overflow fallback test.

Public API: none (behavior fix). Wire: none.
