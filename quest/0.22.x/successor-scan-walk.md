# [S] Per-key staleness checks cost no rescan past runs of empty groups

## Goal

Judging each key of a track one at a time costs linear work over a run of N empty groups, not
O(N²). [moq-dev/moq#11570](https://github.com/moq-dev/moq/pull/11570) made
`TrackState::successor` (Rust) and `#successor` (JS) look past every empty group to the first
stamped one. Callers that check keys one by one through `Afresh` or `is_stale` now rescan the
whole run for every key: `join_start` and `fresh_start` in `rs/moq-net/src/model/track/state.rs`,
the cursor's per-key checks in `rs/moq-net/src/model/track/cursor.rs`, and JS `#joinStart`,
`#freshStart`, and `#lowestBuffered`. A publisher that sends thousands of empty groups makes
one join cost millions of group reads under the track lock on a shared relay.

## Plan

Carry one `Walk` across each such loop, as `drifted_through` already does, so a successor found
for one key serves every key below it. Mirror the change in JS with its `#walk`. Add a swole
benchmark over a run of N empty groups beneath one stamped group, swept over N, and show the
per-key cost flat before and after with `swole sim`.

Public API: none. Wire: none.
