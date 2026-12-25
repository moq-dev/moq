# [S] Keep LL-HLS predecessor parts across rendition replacements

## Goal

A replaced LL-HLS rendition keeps listing its predecessor's parts, including the open segment's parts and preload hint, and wakes blocking reloads on them until the predecessor closes.

Non-goals: changing non-low-latency playlist continuity, replacing the part index with fixed time windows (tracked in [fixed part windows](/quest/0.23/hls-part-windows.md)), or changing public APIs or wire formats.

## Plan

Culprit: [#13757](https://github.com/moq-dev/moq/pull/13757) (low-latency HLS part index).

Decided 2026-12-24 (maintainer, `/quest-plan` agent-DX audit): ✅ promoted from `0.22.x` to `0.22.0` alongside [split-hls-rendition](/quest/0.22.0/split-hls-rendition.md) now that the sibling LL-HLS continuity bugs (`#13767`, `#13769`–`#13772`) have merged in [moq-dev/moq#13779](https://github.com/moq-dev/moq/pull/13779) and [moq-dev/moq#13780](https://github.com/moq-dev/moq/pull/13780) (rejected: leaving in `0.22.x`).

### Problem

When a rendition is replaced (new track or config under the same playlist URI) on a server with `low_latency: true`, the replacement starts with an empty `parts::Index`, causing already-listed parts of the predecessor to disappear (violating RFC 8216bis sections 6.2.1 and 6.2.2):

1. **Open segment vanishes**: `snapshot_from_window` (`rs/moq-hls/src/export/rendition.rs:2051-2067`) and `parts::Watch::poll` (`rs/moq-hls/src/export/rendition/parts.rs:355-366`) read only the replacement's own `window.open`. While the predecessor's segment is still open, its listed parts and preload hint disappear until the segment completes, and blocking reloads (`_HLS_msn` / `_HLS_part`) stay unanswered because `poll_reload` (`rs/moq-hls/src/export/rendition/parts.rs:168`) and `last_part` (`rs/moq-hls/src/export/rendition/parts.rs:128`) read only the replacement's own `parts` index.
2. **Evicted completed segment loses parts**: `parts::Watch::poll` (`rs/moq-hls/src/export/rendition/parts.rs:368-370`) reuses finished entries only from its own prior index. For an inherited completed segment whose group has already left the cache, the replacement has to refetch from upstream before parts reappear, even though the predecessor's index already holds `Entry::Whole`.

### 1. Reuse finished predecessor entries for completed segments (`rs/moq-hls/src/export/rendition/parts.rs`)

- In `parts::Watch::poll` (`rs/moq-hls/src/export/rendition/parts.rs:369`), when the replacement's own `prior.cuts` has no entry for a wanted key (with `prior.resets == window.resets`), search `rendition.lineage()` for a matching `Entry::Whole` by label-free `(tag, msn, first)` (matching `Index::entry`'s fallback so a new generation label still hits).
- Guard each predecessor lookup by checking that the predecessor's `parts` index `resets` matches that predecessor's current `live.resets()`, so stale pre-reset cuts are never reused.
- Carry the reused `Entry::Whole` into `next.cuts` without opening a new `segments::Parts` reader, avoiding upstream refills for evicted cached groups.

### 2. Carry the predecessor's open segment, parts, and reload wakes until it closes (`rs/moq-hls/src/export/rendition.rs`, `rs/moq-hls/src/export/rendition/parts.rs`)

- In `parts::Watch::poll` (`rs/moq-hls/src/export/rendition/parts.rs:355-366`), when `rendition` has no adjacent own `window.open` and `!window.ended`, check the active unclosed predecessor in `rendition.lineage()` for an adjacent `open` segment (`last_segment + 1`). Observe the predecessor's `parts` index alongside its `live` window so the replacement wakes as the predecessor cuts new parts or closes.
- In `snapshot_from_window` (`rs/moq-hls/src/export/rendition.rs:2051-2067`), when `popped_open` and own `window.open` are absent (and `!finished`), fall back to the unclosed predecessor's adjacent `open` segment, carrying its init `map` (when needed), `discontinuity` flag, and currently cut parts (checking the predecessor's index `resets` or reading the mirrored entry from `index`), so its `EXT-X-PART` tags and `EXT-X-PRELOAD-HINT` stay listed until the predecessor closes or completes the segment.
- In `Rendition::last_part` (`rs/moq-hls/src/export/rendition/parts.rs:128`) and `Rendition::poll_reload` (`rs/moq-hls/src/export/rendition/parts.rs:168`), also follow the unclosed predecessor's `parts` index (guarded by its `resets`) when the replacement has not yet overtaken it, so blocking reloads for the open segment's next part wake immediately as the predecessor's frames arrive and `last_part` reflects the live edge. At the `built_init` gate in `poll_reload` (`rs/moq-hls/src/export/rendition/parts.rs:211`), check the init of the identity that owns the open segment (the predecessor while the open segment is its own, rather than `self`), so inline-codec replacements (`avc3`/`hev1`) whose own init is not built until after takeover do not hang blocking reloads on the predecessor's open segment.
- Ensure the transition from open segment to completed inherited row is seamless and that closing or resetting the predecessor drops its open segment and wakes any waiting reloads.

### 3. Verification

- Add paused-clock tests beside `rs/moq-hls/src/server/routes/tests/continuity.rs` with `low_latency: true` covering both cases from [#13768](https://github.com/moq-dev/moq/issues/13768):
  - **Open segment across replacement**: segment 1 is open with parts and a preload hint, the rendition is replaced by a new track (including an inline-codec replacement such as `avc3` whose own init is not yet built), and both the listed parts/preload hint stay intact and a blocking reload (`_HLS_msn=1&_HLS_part=2`) resolves promptly as frames arrive on the old track before it closes.
  - **Evicted completed segment across replacement**: a recent listed segment's group is evicted while upstream refill is held pending, the rendition is replaced, and the evicted segment keeps its listed parts immediately alongside the newer segments.
- Confirm compatibility with the already-merged LL-HLS continuity fixes in [moq-dev/moq#13779](https://github.com/moq-dev/moq/pull/13779) and [moq-dev/moq#13780](https://github.com/moq-dev/moq/pull/13780) (`PartTarget`, `parts.rs` relabel fallback, `open.broken`).
- Run `just ci` and `just rs hls-conformance`.

Public API: none. Wire: none.

## Closes

- [#13768](https://github.com/moq-dev/moq/issues/13768)

## Related

- [Split moq-hls export/rendition.rs into domain submodules](/quest/0.22.0/split-hls-rendition.md) - zero-behavior-change decomposition of `rs/moq-hls/src/export/rendition.rs`
- [List HLS parts as fixed time windows, cut on request](/quest/0.23/hls-part-windows.md) - removes the part index (settling evicted-segment lookups), and must also keep a predecessor's open segment windows listed across replacements
- [Keep removed live HLS segments servable for a grace period](/quest/0.22.0/hls-segment-removal-grace.md) - also touches `Rendition::lineage` retention in `rs/moq-hls/src/export/rendition.rs`
- [Read catalog history on every live HLS export](/quest/0.22.x/hls-live-config-history.md) - overlaps in `rs/moq-hls/src/export/rendition.rs` around live rendition startup and predecessor handovers
