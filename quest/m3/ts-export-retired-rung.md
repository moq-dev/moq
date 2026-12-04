# [S] The TS export treats a withdrawn rendition's NotFound end as leaving

## Goal

`moq export ts` keeps running when a transcoded broadcast retires a rung the export was
reading: a track the catalog withdrew that ends with `StreamError::NotFound` counts as a
clean withdrawal, never as a failure that ends the export, even when it was the last track
reading.

## Plan

Since [moq-dev/moq#10594](https://github.com/moq-dev/moq/pull/10594), a retired
`moq-transcode` rung ends its track with `NotFound` instead of `Cancel`. The export's
`follower::left` (`rs/moq-mux/src/container/ts/follower.rs`) counts only a retryable or
remote error as the publisher leaving, and an in-process `NotFound` is `Retry::Never`, so
`Export::survive` (`export.rs`) logs "rendition failed" while other tracks are live and fails
the whole export when the rung was the last track reading. Every rung retires when the
source's codec description changes, and the export subscribes to every cataloged video
rendition, rungs included.

[drop-track-abort](/quest/m2/drop-track-abort.md) deletes the public `track::Producer::abort`
the rung ends through (`rs/moq-transcode/src/rung.rs`), so after it a retired rung ends by
`Drop`: readers see `Error::Dropped` (or `Unroutable` once the broadcast closed), which
`follower::left` already counts as leaving (`Retry::Same`). So first write the regression test
through the export, with a transcoded broadcast whose source changes codec description while
the export reads only a rung, covering both orders: the rung ending before and after the
replacement catalog arrives. If it passes, land the test only if no other test reaches that
sequence, else delete this quest. If it fails, base retirement on the catalog withdrawing the
track, never on the error the track ended with (AGENTS.md: never match on errors), so a rung
ending before its catalog update waits for that update instead of failing the export. A track
that fails and stays listed is still a failure, ending the export when it was the last
reader, as `Export::survive` does today.

Decided 2026-12-04 (maintainer, `/quest-import`): ✅ m3, since it does not block the 0.22
cut (rejected: m0).

Public API: none. Wire: none.

## Required

- [Delete track and datagram producer abort(err)](/quest/m2/drop-track-abort.md) - changes how a retired rung ends

## Closes

- [#10619](https://github.com/moq-dev/moq/issues/10619)

## Related

- [Fix TS export blackout, dead PMT PIDs, and SCTE-35 jitter drops](/quest/m3/ts-export-bugs/blackout-and-pmt-withdrawal.md) - withdraws a failed track's PID under `Export::survive`
