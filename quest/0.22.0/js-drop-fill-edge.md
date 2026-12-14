# [S] Fill JS history below a publisher drop on an open track

## Goal

An ordered JS reader starting at zero sees the gap below an open track's first drop when a fill handler drops that history. A direct read and cold copies through one and two Lite hops should agree with Rust.

## Plan

[moq-dev/moq#11854](https://github.com/moq-dev/moq/pull/11854) reproduced this in `js/net/src/publisher_accounting.test.ts`. With `before: [{ dropGroups: [1, 2] }, "drop"]`, even the direct reader gets no early items. Rust reports `gap 0..2 not found` before a finish.

Trace the fill horizon in `js/net/src/track.ts` through `#askFills`, `#reopen` and `#accounts`. A local producer already uses `#ownDroppedEnd` at finish. Apply the same boundary to open history fills, as Rust's `TrackState::settled_edge` does, without making a received drop advance a copy's live edge. Exercise the gap before any group or end, including a drop made after the read starts.
