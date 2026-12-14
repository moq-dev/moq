# [M] Re-rank in-flight groups when a frame places a measured live join

## Goal

A lite-07 group stream already in flight re-ranks as soon as a frame places the live join covering it, not only once another group or edit wakes the subscription. A copy that measures its live joins itself (a wire copy that doesn't answer joins, such as one received over lite-05/06, or a lite-07 copy once complete) can't place a join that reaches past every frame it holds, so the join covers every group meanwhile. When a later frame of a group already in flight proves where the join starts, an older group in flight keeps the join's priority until the next group arrives. Rust and JS match.

## Plan

Found in [moq-dev/moq#11582](https://github.com/moq-dev/moq/pull/11582), which re-ranks in-flight groups when a placement lands but learns of it only on a wake of the track side.

- Reproduce, failing first in both languages: a received wire copy (`received()`, `anchored()`, no `answers_joins()`) reporting a largest group past every frame held (`report_largest`, JS `reported`), a history range at priority 2 and a live join with `min` 1s at priority 7, groups 0 and 2000 in flight at priority 7, then a frame at 3000 written to group 2000. Group 0 should fall to priority 2. In Rust, `TrackRun::poll_step`'s idle check skips the track side because only group 2000's stream woke, and forcing the track side (`run.idle = None`) places it. JS is the same with no new group served.
- Check whether a plain reader parked on such a join also waits for the next group; the fix below should cover it too if so.
- Wake on the frames that can place a measured join, for subscriptions with a range still unplaced, then re-rank through the existing `Window::revision` recheck. Each such wake settles the window once; `publisher_update::routed_unplaced_arrive` counts what that costs per arrival (about 5.4k instructions on the relay front path).

## Waiting

- Maintainer: Where should a frame that may place a measured live join wake the subscription?
  - Track-level edge signal (Recommended) - the newest group's frames bump a track signal that only windows with a measured join still unplaced wait on. That fixes readers and publishers alike and costs nothing once every join is placed.
  - Publisher-only - `TrackRun` stops skipping the track side while a range is unplaced on a measuring copy. This is smaller, but it settles once per frame of every stream in flight until the join places and leaves readers as they are.
