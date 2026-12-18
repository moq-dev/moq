# [S] Fail fetch_group promptly on Hole::Drop and Hole::Skip

## Goal

`fetch_group` in both Rust `moq-net` and JS `@moq/net` fails promptly on `Hole::Drop` (`NotFound`) and `Hole::Skip` (`Skipped`) while preserving `Hole::Old` stale recovery and archive error distinctions.

Non-goals: failing on `Hole::Old` (which resume tests expect a fetch to recover from) or treating eviction as non-refillable.

## Plan

Decided 2026-12-17 (maintainer, `/quest-import` of [moq-dev/moq#12346](https://github.com/moq-dev/moq/issues/12346)): ✅ `fetch_group` fails fast on both `Hole::Drop` (`NotFound`) and `Hole::Skip` (`Skipped`) while keeping `Hole::Old` recoverable, mirrored across Rust `moq-net` and JS `@moq/net` (rejected: resolving only in-flight fetches on `drop_groups`, Close).

Today `TrackState::poll_fetch_cached` (`rs/moq-net/src/model/track/state.rs:2287`) checks only the cache, the track's abort, and `final_key`. When a track's `Requests` handle calls `drop_groups` (recording `Hole::Drop`) or a publisher skips a group (`Hole::Skip`), either before `fetch_group(key)` or while it is waiting, a fetch that misses queues a fill and waits forever if no handler answers it (affecting `moq-hls`'s `GroupRead` retry path as well).

Approach:
- Update `TrackState::poll_fetch_cached` (`rs/moq-net/src/model/track/state.rs`) and its wake path on `drop_groups` / `skip` to inspect the hole kind for `key`:
  - `Hole::Drop` -> `Err(Error::Stream(StreamError::NotFound))`
  - `Hole::Skip` -> `Err(Error::Stream(StreamError::Skipped))`
  - `Hole::Old { .. }` -> stay pending/refillable so stale-recovery fetches (`resume/test.rs`) and eviction refills continue to recover from upstream.
- Mirror the exact contract in JS `@moq/net` (`js/net/src/broadcast.ts` `fetchGroup` and `js/net/src/track.ts`), ensuring both pre-fetch and in-flight `dropGroups` / skip transitions fail promptly with `NotFound` / `Skipped` while preserving stale recovery and archive error distinctions.
- Add mirrored Rust (`rs/moq-net`) and JS (`js/net`) regression tests covering pre-existing and in-flight `Hole::Drop`, `Hole::Skip`, `Hole::Old`, and eviction, plus `moq-hls` retry coverage showing a dropped group no longer hangs.

Public API: none (enforces documented `Requests::drop_groups` contract). Wire: none.

## Closes

- [#12346](https://github.com/moq-dev/moq/issues/12346)
