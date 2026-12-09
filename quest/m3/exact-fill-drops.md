# [M] Keys between separate fill drops answer skipped once the head passes them

## Goal

When a fill drops keys on its publisher's own track and the head later skips past them, keys nobody filled or dropped answer skipped, not not-found, in Rust (`moq-net`) and JS (`@moq/net`). A fill's own drops keep their not-found verdict whatever the cache still holds, and the state stays bounded however readers pick the keys they ask for.

## Plan

- Today a fill's drops widen one `TrackState::dropped_span` (JS `#droppedSpan`). Head settlement (`settle_run`/`#settleRun`) gives every key inside that span a not-found drop. So if fills drop `2..3` and `8..9`, a later `append_group` at `10` reports `3..8` not found instead of skipped.
- Replace the span with exact fill-drop records, bounded by either:
  - a per-track cap, falling back to the span past it; or
  - track credit reserved before a fill that can add a record is admitted, and released when records merge or the head passes them.
  Pick the bound with the maintainer: these were the two options rejected for 0.22.
- Keep the verdict independent of the cache. Records the cache can evict cannot decide it.
- Extend `an_append_keeps_a_fill_drop_the_cache_forgot` and the publisher-accounting harnesses (Rust and JS) with two separate fill drops and a head skip past both.

## Waiting

- Maintainer (action): run a dedicated `/quest-plan` session to pick the fill-drop record bound (per-track cap with span fallback vs reserved track credit) before implementation starts (verify: chosen bound is recorded in Plan and this wait is deleted).
