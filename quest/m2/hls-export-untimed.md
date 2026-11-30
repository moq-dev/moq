# [M] Export HLS from lite-05/06 copies as untimed tracks

## Goal

`moq-hls`'s export (playlists and archive) segments and records a broadcast
published over `moq-lite-05`/`06` after [lite06-refuse-anchors](/quest/m2/lite06-refuse-anchors.md)
refuses time-addressed subscriptions and `FETCH` on those copies. It reads such
a copy as the untimed track it is: groups by sequence, media time from the
container, never a time-addressed read. A test proves a lite-06 publisher,
relayed, is served and recorded as segments covering all its media.
Byte-for-byte equality with the same broadcast over lite-07 belongs to
[hls-group-end-timing](/quest/m2/hls-group-end-timing.md), since lite-07's
declared group ends can time a final sample differently.

Non-goals: keeping lite-05/06 frame timestamps or any time-addressed emulation
on lite-05/06; changing lite-07 export.

## Plan

Decided 2026-11-30 (maintainer, `/quest-plan` of a downstream pin bump's
follow-ups): ✅ lite-05/06 timestamps were never load-bearing, so the export
treats those copies as untimed tracks (rejected: requiring lite-07 to export or
record, as HLS playback over a route instance already does; keeping
time-addressed reads on lite-05/06). ✅ its own quest, required by
lite06-refuse-anchors (rejected: an edit to lite06-refuse-anchors' Plan).

Found on a pin carrying [moq-dev/moq#9848](https://github.com/moq-dev/moq/pull/9848):
the export's by-key and time-started reads on a lite-05/06 copy fail with
`NOT_SUPPORTED`, so an archive of a lite-06 publisher stores nothing.
[moq-dev/moq#9954](https://github.com/moq-dev/moq/pull/9954)
([drop-lite06-rekey-and-timestamps](/quest/m0/drop-lite06-rekey-and-timestamps.md))
makes those copies untimed and serves key-named requests by sequence again;
this quest makes the export rely only on what an untimed copy still serves
after lite06-refuse-anchors.

- Audit every read `rs/moq-hls/src/export/` issues (segment fetches, joins,
  catalog, gap fills) for a time start, time end, time-bounded range, or
  `FETCH`, and replace each with a sequence or live read on an untimed track.
- Take segment timing from the container's own timestamps, which the export
  already parses for playlists.
- Extend `export/archive_tests.rs` (or the relay-level export test) with a
  lite-06 publisher behind a relay, checking that every group is served and
  recorded in some segment.

## Required

- [Drop lite-05/06 timestamps and delete Rekey](/quest/m0/drop-lite06-rekey-and-timestamps.md) - makes lite-05/06 copies untimed and serves their key-named requests by sequence

## Related

- [Recheck HLS segment timing once lite-07 settles](/quest/m2/hls-group-end-timing.md) - lite-07 export timing
