# [M] An RTSP pull keeps audio and video in sync across replays and missing sender reports

## Goal

`moq-rtsp` publishes a camera's audio and video on one shared timeline when either stream lacks
a usable RTCP sender report, a replayed GOP cannot make a fast camera clock look valid, and a
replayed frame that lands before a fixed catalog clock's zero is dropped instead of ending the
pull.

## Plan

Decided 2026-11-29 (maintainer, /quest-run): ✅ keep the re-review findings this quest tracks (rejected: drop them).

Found by the retroactive review of [moq-dev/moq#9633](https://github.com/moq-dev/moq/pull/9633),
which moved RTSP ingest onto `Timebase::shift`. The fixing PR lists it under `## Caused by` and
adds a test per bug (a camera with RTP-Info but no sender report, a replayed keyframe with a
fast report, and a replay on a catalog whose clock was fixed beforehand).

- **Each stream is placed alone without a sender report.** `Permissive` became `Ignore`
  (`rs/moq-rtsp/src/client.rs:277`), so every advertised `rtptime` is discarded, and without a
  usable sender report each stream is placed on its own fastest arrival (`client.rs:498`,
  `:525`). Audio and video then differ by their encoder latencies for the whole session, while
  the shared RTP-Info origin, and the A/V mapping of a report on a wrong camera clock, go unused.
  When the streams share an anchor, keep each stream's offset from that shared mapping and place
  the group once on its arrivals. RTP-Info maps to presentation time and a sender report to wall
  time, so the anchor is every stream having RTP-Info, every stream having a sender report, or a
  stream with both linking the two; with mixed mappings and no linking stream, place each stream
  alone as today, since neither clock fixes the A/V offset; keep publishing frames from before
  `rtptime` up to `LEAD`. Caused by [moq-dev/moq#9633](https://github.com/moq-dev/moq/pull/9633)
  (found by reviewer).
- **A replay hides a fast camera clock.** A keyframe captured 4 s ago arrives looking 1 s old on
  a camera whose clock runs 3 s fast: `usable()` passes (`client.rs:578`), `reported()` lets
  `ready()` release at once (`client.rs:809`), and `place()` fixes zero at the fast report
  (`client.rs:539`), so live frames publish up to `MAX_CAPTURE_LATENCY` ahead of their arrival.
  [moq-dev/moq#9704](https://github.com/moq-dev/moq/pull/9704) handled only reports that never
  agree. Don't let a report end the wait while held frames may be a replay (the arrival bound is
  still dropping, or no frame has arrived at live pace yet); wait out `REPORT_INTERVAL` and check
  the report again, or place at the lower of the report and the live frames' bound. Caused by
  [moq-dev/moq#9633](https://github.com/moq-dev/moq/pull/9633) (found by reviewer).
- **A replayed frame before catalog zero ends the pull.** On a catalog whose clock was fixed
  beforehand (a shared catalog or `Config::with_clock`), `Timebase::place` gives a negative
  offset (`rs/moq-mux/src/catalog/producer.rs:804`). A replayed frame passes the local range check
  (`client.rs:891`) but fails `Offset::apply` (`rs/moq-mux/src/catalog/timebase.rs:106`), and the
  `?` at `client.rs:897` aborts every track. Check the shifted value first (a non-erroring
  shift returning `None` below zero), drop frames before catalog zero like the local-range drop,
  and let video resume at the next keyframe through the existing keyframe gate. Caused by
  [moq-dev/moq#9633](https://github.com/moq-dev/moq/pull/9633) (found by reviewer).

Public API: none expected; a non-erroring shift stays crate-private unless another importer
needs it. Wire: none.
