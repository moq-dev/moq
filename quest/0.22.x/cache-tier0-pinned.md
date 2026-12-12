# [M] Bill Tier 0 pacing window bytes as pinned on reflyable live copies

## Goal

Bill Tier 0 (the unread fastest-reader pacing window on reflyable live copies, plus canonical payload release on shared-content copies) to `Pool::pinned` and benchmark the read/write hot path so `debt()` stops over-shedding warm heads and sibling tracks under live load, without adding cross-track global tier queues ([moq-dev/moq#11121](https://github.com/moq-dev/moq/issues/11121)) or JS cache budgets.

## Plan

Imported 2026-12-07 from [moq-dev/moq#11122](https://github.com/moq-dev/moq/issues/11122) (maintainer-requested follow-up to [moq-dev/moq#10988](https://github.com/moq-dev/moq/pull/10988), which also assigned shared-copy canonical payload release accounting here). Placed in `0.22.x-later` as Wave 2 patch-safe cache accounting.

Context:
- In `#10988` (`dynamic-tail`), reflyable live edges carry the `REFLY` footprint flag and are classified as evictable, so Tier 0 (unread bytes within the fastest reader's pacing window) is protected by shed paths but not billed to `Pool::pinned` (`rs/moq-net/src/model/cache.rs`).
- When Tier 0 alone exceeds `cap - target`, `debt()` counts Tier 0 as reclaimable and over-sheds Tiers 1-5 once the reader moves on (dropping `pool_debt_sheds_a_flight` to ~1.4 MB under a 4 MiB cap and evicting the warm head).
- [moq-dev/moq#11018](https://github.com/moq-dev/moq/pull/11018) already landed on `main`, so this builds on `#11018` + `#10988`.

Implementation guidance:
- Bill Tier 0 unread pacing-window bytes to `Pool::pinned` as writers append and readers advance, choosing update granularity (exact vs coarse/batched deltas) backed by before/after benchmarks (`group_read_frames`, `group_flights`, and fanout benchmarks) so hot-path throughput does not regress.
- Credit canonical payload release on shared-content copies (assigned here during `#10988` review).
- Add regression tests verifying `pool_debt_sheds_a_flight` holds near the pool target and preserves the warm head while Tier 0 exceeds the cap.

Public API: none. Wire: none.

## Waiting

- moq-dev/moq: [moq-dev/moq#10988](https://github.com/moq-dev/moq/pull/10988) (`dynamic-tail`) merges to `main`. Check with `gh pr view 10988 -R moq-dev/moq --json state` (`MERGED`).

## Closes

- [#11122](https://github.com/moq-dev/moq/issues/11122)

## Related

- [Cache fair share across tenants](/quest/m4/cache-fairness.md) - post-`dynamic-tail` cross-track measurement including `#11121`
