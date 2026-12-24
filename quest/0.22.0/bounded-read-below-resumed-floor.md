# [M] Serve fresh held groups below a resumed live floor on bounded reads

## Goal

On a timed track with a finite `max_age`, a bounded subscription with an unlimited reader delay budget (`Subscription::default().with_ranges([range])`) reading groups below a resumed upstream feed's gap delivers held groups that are still within `max_age` (or requests missing ones upstream) and never ends empty, so listed `moq-hls` segments preceding a dropped or paused group remain readable instead of answering 404.

Preserve the existing cache-floor guarantees for finite-budget subscriptions across an unjudgeable idle gap, as covered by the six `model::track` floor tests in `rs/moq-net/src/model/track/test.rs` (`an_answer_past_a_reset_group_skips_the_cache`, `an_unjudgeable_gap_does_not_hide_a_fresh_ordered_gap`, `a_fill_crossing_the_cache_floor_keeps_its_fresh_suffix`, `a_floor_raised_under_an_asked_fill_keeps_its_fresh_suffix`, `the_cache_below_the_floor_is_unread_only_to_unlimited_reads`, and `an_evicted_group_below_the_floor_stays_stale`).

Non-goals: public API or wire changes; retrying 404s in `moq-hls`; the overlapping expiry/refetch `NOT_FOUND` race in [Fix relay NOT_FOUND race when a cached copy expires during an overlapping refetch](/quest/0.22.0/relay-expired-copy-not-found.md).

## Plan

Imported 2026-12-23 from [moq-dev/moq#13414](https://github.com/moq-dev/moq/issues/13414).

### Verified root cause on `main`

- The trigger is broader than a dropped group (`Requests::drop_groups`): whenever the last payload subscriber leaves (for example at a gap, `rs/moq-net/src/lite/subscriber.rs:5405-5425`), `begin_subscription` calls `producer.set_idle()` (`rs/moq-net/src/model/track/state.rs:4841-4895`). When the next upstream feed resumes past the cached head (`start > cached.saturating_add(1)`), `TrackState::answered` (`rs/moq-net/src/model/track/state.rs:5011-5036`, line `5029`) sets `self.data.upstream.live_floor = Some(cached + 1)`.
- `moq-hls` opens each segment read with an unlimited caller budget (`Subscription::default().with_ranges([range])`, `rs/moq-hls/src/export/rendition.rs:5095-5100`) on a timed `hang` track with a 30 s `max_age`.
- Every reader path clamps its budget to `state.max_age_bound()` (`rs/moq-net/src/model/track/cursor.rs:2203, 2222, 2567`, `subscriber.rs:1082, 1731`, `state.rs:2353, 2384`). Because `max_age` is finite (30 s != `Duration::MAX`), the clamped budget is no longer `Duration::MAX`.
- `TrackState::cache_floor(budget)` (`rs/moq-net/src/model/track/state.rs:2430-2436`) and `Budget::floor(live_floor)` (`rs/moq-net/src/model/subscription/window.rs:408-414`) apply `live_floor` to every budget where `!= Duration::MAX`, conflating a track's `max_age` clamp with a caller's finite live-delay budget.
- `TrackState::stale` (`state.rs:2283-2285`), `TrackState::poll_head_stale` (`state.rs:2334-2336`), `Subscriber::has_unread_group` (`subscriber.rs:1082-1086`), `Cursor::poll_pending_groups` and `Cursor::poll_time_start` (`cursor.rs:2631, 2704`), and `Misses` (`miss.rs:1809, 2106, 2125`) then treat all held groups below `live_floor` as `Stale::Budget` and drop missing prefixes without asking upstream. `Ordered::poll_next_item` returns `None` immediately, which `moq-hls` serves as 404.

### Approach

1. **Decouple `live_floor` from `max_age` clamping**: carry whether `live_floor` applies explicitly alongside the clamped budget (for example in `Drift` and into `stale` / `is_stale` / `poll_head_stale` / `Budget::floor`) instead of inferring it from a post-clamp `budget != Duration::MAX`. Keep `live_floor` active for live joins (`TrackState::latest_live`, `state.rs:1668-1677`) and for subscriptions whose own unclamped reader budget is finite (matching all six existing floor tests in `rs/moq-net/src/model/track/test.rs:3748-3965`), while never applying `live_floor` solely because the track's `max_age` clamped an unlimited reader budget. Just as `fetch_group` already does (`test.rs:3774-3782`), an unknown reach across an idle gap is not proof that a held group exceeded `max_age`; judge held and missing groups below `live_floor` by actual `max_age` staleness (`aged_past` / `drifted`), serving fresh held groups and requesting evicted fresh groups upstream.
2. **Audit every `live_floor`, `cache_floor`, and clamped `is_stale` consumer**: update all sites consistently so no caller infers `live_floor` from a `max_age`-clamped budget:
   - `TrackState::cache_floor`, `stale`, `is_stale`, `poll_head_stale`, `join_start`, and `fresh_start` (`state.rs:2277-2293, 2324-2395, 2430-2436`)
   - `Budget::floor` (`window.rs:408-414`)
   - `Subscriber::has_unread_group` (`subscriber.rs:1082-1086`) and `Taking::may_take` (`subscriber.rs:152-167`)
   - `Cursor::lowest_owed` (`cursor.rs:2508-2528`, called by `forget_past` in `rs/moq-net/src/model/resume/subscriber.rs:333, 377`, which passes raw `drift.bound` and must not discard fresh held groups below `live_floor`), plus `Cursor` cache/pending/seek paths (`cursor.rs:2191-2225, 2560-2575, 2631, 2704, 4084-4206`)
   - `Misses` (`miss.rs:1405, 1809, 2106, 2125`)
3. If changing any function listed in the Coverage tables of `verify-resume` (`rs/moq-net/verify/resume/ResumeReader.tla`) or `verify-failover` (`rs/moq-net/verify/failover/FailoverChain.tla`), run those TLA+ checks per `REVIEW.md`.

### Verification

- **Direct `moq-net` unit tests** (`rs/moq-net/src/model/track/test.rs`, alongside `the_cache_below_the_floor_is_unread_only_to_unlimited_reads`):
  - Timed track with 30 s `max_age`, held groups `0..4`, `set_idle()`, resumed at group `8` (`live_floor` set to `4`): a bounded read over `0..3` with `Subscription::default().with_range(0..3)` delivers groups `0..3` instead of ending empty.
  - Same setup with one group in `0..3` evicted: the bounded read requests a fill upstream rather than dropping the prefix silently.
  - Same setup once the live edge advances past `max_age`: groups genuinely older than `max_age` are still rejected as stale.
  - All six existing `cache_floor` / `live_floor` tests (`test.rs:3748-3965`) plus `history_below_a_resumed_live_floor_is_refilled_after_a_live_arrival` (`test.rs:21199`) continue to pass unchanged.
- **`moq-hls` integration regression** (`rs/moq-hls/tests/integration/open_segment.rs`):
  - Update `rides_out` (`open_segment.rs:276-289`) so `a_dropped_group_does_not_hold_later_segments` verifies segment `0` (before the drop) alongside segments `2` and `3` (after the drop), skipping only segment `1` (`ODD / SEGMENT`, which contains the dropped group at 5.0 s and is legitimately listed with `#EXT-X-GAP` / 404). Remove the stale workaround comment on line `276`. Repro catch: simply setting `first = 0` without skipping segment `1` fails legitimately on the gap segment.
  - Keep `a_late_group_keeps_its_place` and `a_pause_is_read_past` passing.

### Coordination and backport

- Open PRs touching overlapping `rs/moq-net/src/model/track/` files at planning time: [moq-dev/moq#13184](https://github.com/moq-dev/moq/pull/13184) (`cursor.rs`, `miss.rs`, `subscriber.rs`) and [moq-dev/moq#13402](https://github.com/moq-dev/moq/pull/13402) (`state.rs`, `cursor.rs`, `subscriber.rs`, `window.rs`, `test.rs`). Rebase/merge cleanly against whichever lands first.
- Confirmed `TrackState::cache_floor` exists on `origin/release` (`rs/moq-net/src/model/track/state.rs:2282`), so this fix is a `release` backport candidate once landed on `main`.

Public API: none. Wire: none.

## Closes

- [#13414](https://github.com/moq-dev/moq/issues/13414)

## Related

- [Fix relay NOT_FOUND race when a cached copy expires during an overlapping refetch](/quest/0.22.0/relay-expired-copy-not-found.md) - separate overlapping-expiry refetch race (#13370)
- [moq-dev/moq#13410](https://github.com/moq-dev/moq/pull/13410) - added `open_segment.rs` and surfaced the `live_floor` root-cause lead
- [moq-dev/moq#13184](https://github.com/moq-dev/moq/pull/13184) - open PR touching `model/track` `cursor.rs`, `miss.rs`, and `subscriber.rs`
- [moq-dev/moq#13402](https://github.com/moq-dev/moq/pull/13402) - open PR touching `model/track` `state.rs`, `cursor.rs`, `subscriber.rs`, `window.rs`, and `test.rs`
