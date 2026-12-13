# [S] A JS live join measures its edge from a tail group too

## Goal

`@moq/net`'s live join (`#join` in `js/net/src/track.ts`) places its `min` lag from the same edge
that `#drift` judges against and Rust's `TrackState::join` uses. That edge counts a tail group, one
joined mid-group with `offset !== 0`, by its known frames. Today the join picks its `stamped` edge
with `hooks.groupTimestamp`, which is undefined for a tail. A copy whose newest group is a tail
therefore aims the join at the group below it, while `#drift` and Rust measure from the tail's
newest frame.

## Plan

Pick the join's stamped edge with `hooks.groupMinimum` and measure it with `hooks.groupLatest`, as
`#drift` does. Add a JS test mirroring the Rust join over a tail at the top: a copy that joined
mid-group holds a tail with frames at 2000 ms above a group ending at 1000 ms, and a live join
with `min` of 500 ms starts where Rust starts. The test must fail on today's code.

Found reviewing [moq-dev/moq#11570](https://github.com/moq-dev/moq/pull/11570). Public API: none.
Wire: none.
