# [M] fMP4 passthrough declares GROUP_END

## Goal

The fMP4 (CMAF passthrough) importer in `rs/moq-mux/src/container/fmp4/import.rs` declares each
group's GROUP_END at the end of its last sample, the way `container::Producer` does. Then an HLS
or DASH segment from a passthrough track lists once its last group ends, and its `S@d` stops at
that end instead of running to the next group's start across a pause.

## Plan

[moq-dev/moq#10607](https://github.com/moq-dev/moq/pull/10607) made the exporter's listing wait
for a segment's last group to end, so `S@d` and the fragment share one end ("GROUP_END, else the
next group's start"). The importer still finishes a passthrough group at the cut with no end, so
on these tracks `S@d` still runs to the next group's start across a pause, as before that PR.

Decided 2026-12-04 (maintainer, on #10607 after review round 4): ✅ the passthrough importer
declares GROUP_END at the end of its last sample, keeping "GROUP_END, else the next group's
start" and matching `moq-mux`'s general producer.

Decided 2026-12-04 (maintainer, `/quest-advice` on #10607): ✅ split this out of #10607, whose
importer attempt took nine review rounds without settling (rejected: continuing to patch it in
that PR). #10607 finished the rest of this quest (one last-sample rule for HLS fragments and
manifests, and bounded-range max-age parity), moving it from `m2` to `m3`. Build it on this design:

- One lifecycle enum for the published group: `Empty`, `Writing`, `Open`, and `Closed { end }`.
  Keep the planned fields in a separate `Plan` struct, so planning the next fragment can never
  hide a group a cut closed.
- Share the finish rule with `Producer::finish_closing` in `rs/moq-mux/src/container/producer.rs`.
  A group finishes at the earlier of its last sample's end and the next group's start. If that
  end falls below the group's frames, as after a restated time, it finishes with no end.
- After trimming (edit-list drops and planning drops alike), normalise each kept sample's
  duration once, so the end comes from the durations the rewritten `trun` writes. Declare no end
  when it isn't exact.
- Invariant tests: one for every exit path (next group opens, finish, abort) in each state, and
  one checking that a declared end equals the reach parsed back from the published fragment.

Open review finding to settle (from #10607 round 9): when the edit list alone drops samples, the
fragment is rewritten with `kept` durations, but its end still comes from the source durations.
A kept picture can then outlast the declared end: a 10 ms sync picture written as 70 ms after a
dropped 60 ms leading picture, with the end declared at 30 ms. The normalisation above covers it.

Keep `fmp4::Muxer`'s cap: a sample starting before the content end the exporter gives never runs
past it. One starting at or after that end is contradictory publisher input (a frame at a group's
GROUP_END presents no further, and none starts inside a later group's span), so it hurts only its
own broadcast.

## Related

- [HLS metadata indexing](/quest/m3/hls-metadata-indexing.md) - also times segments from wire
  GROUP_END
