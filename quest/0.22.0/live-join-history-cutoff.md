# [M] Start live joins with finite max_age at live edge minus max_age over history handlers

## Goal

A live join with a finite, non-zero `max_age` on a time-keyed timed track backed by a history handler starts at the group containing `(live edge - max_age)`, so a cold archive reads only the objects in that window instead of every object's frame table.

Boundaries:

- Applies to both Rust (`rs/moq-net`) and JS (`js/net`) per `AGENTS.md` Cross-Package Sync.
- Keeps `max == 0` (`Start::LATEST`), unlimited live joins (`max == None` / `Duration::MAX`), sequence-keyed tracks (`starts_at_keys`), untimed tracks (`timescale.is_none()`), and received wire copies (`!looks_up()`) unchanged.
- No public API or wire changes (`just api-diff --deny` passes).

## Plan

Decided (triage of [moq-dev/moq#13813](https://github.com/moq-dev/moq/issues/13813)): ✅ fix live-join placement at the `moq-net` / `js/net` track and history-handler layer rather than adding a `moq-hls` explicit time-start workaround or folding into [max-age-refetch-and-cold-copy](/quest/0.22.0/max-age-refetch-and-cold-copy.md).

### Root cause and culprit PR

- Culprit PR: [moq-dev/moq#13632](https://github.com/moq-dev/moq/pull/13632) (`Stop using Min Age on moq-lite-07 and delete relay join-placement state`). Before `#13632`, `moq-hls`'s live join (`rs/moq-hls/src/export/rendition.rs:86`) resolved to `Join::Time` and used the history lookup.
- Now `live()` (`rs/moq-net/src/model/subscription/window.rs:1716-1738`) and JS `live()` (`js/net/src/window.ts:1734-1748`) place any non-latest live join (`budget > 0`) at whatever `holdings.reach(range.end)` returns.
- `TrackState::reach` (`rs/moq-net/src/model/track/slot.rs:349-363`) and JS `reach` (`js/net/src/track.ts:6940-6948`) call `past_departures()` (`rs/moq-net/src/model/track/state.rs:2414-2417`) / `#pastDepartures()` (`js/net/src/track.ts:6966-6971`), which return `0` whenever a fill handler exists.
- As a result, a cold live subscription with `max = 30s` on an archived track starts scanning from group `0` forward and downloads every object's frame table across the entire recording, even though archive time lookup (`look_up` and `search` in `rs/moq-archive/src/consumer/track.rs:657,721`) already exists.

### 1. Place finite live joins via time-start lookup in `rs/moq-net` (`window.rs`, `slot.rs`, `state.rs`, `cursor.rs`)

- Add a `Holdings` helper (e.g. `live_time(&self, latest: u64, budget: Duration, end: Option<u64>) -> Option<u64>`, defaulting to `None`) implemented on `TrackState` (`rs/moq-net/src/model/track/slot.rs`):
  - Return `None` unless `self.looks_up()` is true (local history handler, never a received wire copy), `self.timescale()` is `Some(scale)`, `!self.data.upstream.starts_at_keys`, `self.data.upstream.anchors != Anchors::Refused`, and `Duration::ZERO < budget && budget < Duration::MAX`.
  - Cap the anchor edge when `end` is `Some(cap)` (`edge = end.map_or(latest, |cap| latest.min(cap))`) so a bounded live range never computes a cutoff above its own end.
  - Convert `budget` to `scale` ticks rounding **up** (`ceil`, saturating to `u64::MAX`), and return `Some(edge.saturating_sub(ticks))`. Rounding up guarantees `at <= exact (edge - budget)`, so a group right on the staleness boundary is never skipped.
- In `Window::place_range` (`rs/moq-net/src/model/subscription/window.rs:1471-1515`), for `Start::Live { .. }` when `!range.is_latest()`, `!holdings.defers()`, `holdings.resolves()`, `latest` is `Some(latest_key)`, and `holdings.live_time(latest_key, budget, range.end)` returns `Some(at)` (and no upstream `Reach::Upstream` / `Reaching` state applies):
  - Resolve `at` through the existing `start(at, latest, budget, holdings)` + `unresolved(at, start, floored, holdings)` path with `Span.anchor = Some(at)`, entering `Resolution::Looking(Looking { time: at, floor })` whenever cached groups do not already prove the group containing `at`.
  - Finding the newest group starting at or before `at` (or its `GROUP_END` if it ended whole `<= at`) is exact: any group ending `<= at` is already stale against `latest`, while a group starting `<= at` whose end/successor is `> at` is fresh and included without loss.
- Audit all `Span` consumers in `window.rs` and `cursor.rs` (`Cursor::look_up` at `cursor.rs:3182`, `Window::found` at `window.rs:1418`, `Window::may_hold`, `Window::budget_of`, `Window::reads`, `Window::unplaced_times`) to confirm:
  - `Span` preserves the live range's `budget` (staleness) both during and after lookup.
  - `Found::Dropped { floor: 0 }` places `span.start = at` (for a track starting after `at`), `Found::Dropped { floor }` with `floor > 0` places `floor - 1` (the cached group containing `at`), and `Found::Unanswered` falls back cleanly if the handler drops.
- Verify `rs/moq-archive/src/consumer/track.rs:657,721` (`look_up` and `search`) handles the resulting time-start fill directly with zero changes needed in `moq-hls`.

### 2. Mirror in `js/net` (`js/net/src/window.ts`, `js/net/src/track.ts`)

- Mirror `liveTime?(latest: bigint, budget: number, end?: bigint): bigint | undefined` on `Holdings` in `js/net/src/window.ts` and `#holdings()` in `js/net/src/track.ts:6937-6971` (same guards: `looksUp()`, `timescale != null`, `!atKeys && !state.dropsAnchors.peek()`, `0 < budget < NO_MAX_DELAY`, edge capped by `end`, ceiling tick conversion).
- Route `#placeRange` (`js/net/src/window.ts:1357-1400`) for finite non-latest live joins through `startOf(at, latest, budget, holdings)` + `unresolved(at, ...)` with `at` stored on `Span`, mirroring Rust's lookup and `found()` fallback paths.

### 3. Verification

- Reproduce first with failing unit tests in `rs/moq-net/src/model/subscription/window/tests.rs`, `rs/moq-net/src/model/track/test.rs`, `js/net/src/window.test.ts`, and `js/net/src/track.test.ts`:
  - Time-keyed timed track backed by a history handler with `Start::Live { min: None, max: Some(30s) }` issues a time lookup at `live_edge - 30s` instead of reading from group `0`.
  - Boundary cases: a group starting before `at` with no `GROUP_END` or `GROUP_END > at` is delivered; a group ending `<= at` is skipped; a track whose first group starts after `at` starts at its first group via `Found::Dropped { floor: 0 }`; a bounded live join with `range.end < latest` caps its cutoff at `range.end`; a handler dropping before answering (`Found::Unanswered`) degrades cleanly.
  - Negative cases: `max == 0`, unlimited `max == None`, sequence-keyed (`starts_at_keys`), untimed (`timescale == None`), and received wire copies (`!looks_up()`) preserve existing placement.
- Add a cold archive object-read-count test in `rs/moq-archive/src/consumer/tests/traffic.rs`: a multi-object recording spanning well past `max_age` opened with a live window `Start::Live { min: None, max: Some(30s) }` downloads only the newest object and the object(s) covering `[live_edge - 30s, live_edge]`, never every older object's frame table.
- Run `just ci`, `just test js-peers`, `just test interop --all`, and `just api-diff --deny --changed=origin/main`.

Public API: none. Wire: none.

## Closes

- [#13813](https://github.com/moq-dev/moq/issues/13813)

## Related

- [Enforce Max Age on refetched time-keyed groups and cold copies](/quest/0.22.0/max-age-refetch-and-cold-copy.md) - touches overlapping live-window staleness and history-refill paths in `rs/moq-net` and `js/net`
- [Avoid starting root live watchers for cold HLS Server range and recorded requests](/quest/0.22.x/hls-server-deferred-live-watch.md) - avoids starting live watchers altogether on cold HLS recorded and range requests
