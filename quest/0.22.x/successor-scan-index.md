# [M] Judging one group per call costs no rescan past runs of empty groups

## Goal

A reader taking groups one at a time pays no rescan of a run of empty groups for each one.
[moq-dev/moq#11570](https://github.com/moq-dev/moq/pull/11570) made `TrackState::successor`
(Rust) and `#successor` (JS) look past every empty group to the first stamped one, and carried one
walk through the loops that judge many keys in one pass. Paths that judge one group per call still
start a fresh search: the cursor's reads through `Cursor::poll_stale` and `Cursor::watch_stale` in
`rs/moq-net/src/model/track/cursor.rs`, a stalled group's or frame's expiry check
(`group::Consumer::poll_expired`, the frame reader's `poll_expired`), and JS `#tryRecvGroup`,
`#writeOffOldest`, and the ordered read's pass through `#stale` in `js/net/src/track.ts`. A reader
taking N empty groups beneath one stamped group costs O(N) per group, O(N²) over the run, under the
track lock.

## Plan

Index the stamped groups, held and departed, in `TrackState` and the JS track state: one ordered
map from key to stamp, kept where a group's first frame lands and where the cache lets a group go,
so `successor` seeks the first stamped group above a key instead of walking the empty ones. Keep a
departed stamped group under its own key, the lowest between two cached groups, rather than merged
into the departure record below it. That retires `Departed.first`, `keep_lowest`/`keepLowest`, and
the record-key guard in `successor`, and leaves departure records to the wall clock alone. Delete
the successor half of `Walk`, `Judge`, `successor_below`, and JS `#staleness` where the seek makes
them redundant. Add a swole benchmark of a reader taking N empty groups beneath one stamped group,
swept over N, and show the per-group cost flat with `swole sim`; mirror it with a JS test counting
group reads.

Public API: none. Wire: none.
