# [M] Fix Matroska, TS export, HLS, and transcode bugs from the v0.27 re-review

## Goal

Seven bugs in shipped media code that the retroactive review of PRs merged under quest v0.27.0 to
v0.29.0 confirmed on `main` are fixed, each with a regression test: Matroska audio keeps its
timing across a gap, a TS export resumed mid-group never writes DTS past PTS, an HLS cursor never
mislabels a segment after a gap, a missed group never changes the bytes under a segment URL, a publisher clock cannot panic playlist rendering, a transcode
rung drains its fills when media ends before the catalog, and the HLS media-timing test runs on
the paused clock.

## Plan

Decided 2026-11-29 (maintainer, /quest-run): ✅ keep the re-review findings this quest tracks (rejected: drop them).

The fixing PR lists each culprit under `## Caused by`.

- **Matroska audio jumps forward after a gap.** With neither `BlockDuration` nor
  `DefaultDuration`, the block after a gap joins the open audio group because nothing checks
  `join.opens` first (`rs/moq-mux/src/container/mkv/import.rs:916-924`); the producer takes the
  jump as its packet spacing (`rs/moq-mux/src/container/producer.rs:1205`), so `settle`'s
  `cut(None)` (`import.rs:1032`) ends the group at 9980 ms for blocks at 0, 20, 5000, and 5020 ms
  and moves the 5020 ms keyframe there (`producer.rs:771-775`, `:1235-1240`), breaking A/V sync.
  In `write()`, close an open audio group with `cut_unended()` when `join.opens(start)` and reset
  the join before opening the frame as a keyframe; in `settle()`, use `cut_unended()` when the
  last block's duration is unknown. Caused by
  [moq-dev/moq#9561](https://github.com/moq-dev/moq/pull/9561) (found by reviewer).
- **A TS export resumed mid-group writes DTS past PTS.** `resubscribe` resumes past the group only
  when `DeclaredClock::forced` is set (`rs/moq-mux/src/container/ts/export.rs:2876`), but video
  whose catalog declares no `reorder` uses the inferred `DecodeClock`, which `resume()` still
  flushes with `Settle::All` (`export.rs:3229`, `:868`) while keeping its `last`. The group's
  remaining B-frames are then nudged past the last DTS (`decode.rs:143-146`) to DTS > PTS, and
  `Track::push` (`export.rs:904`) does not cap it. Have `DecodeClock` record when a `Settle::All`
  flush releases frames `Settle::Due` would not, and resume past the group in that case too.
  Caused by [moq-dev/moq#9662](https://github.com/moq-dev/moq/pull/9662) (found by reviewer).
- **An HLS cursor skips expired media after yielding a gap.** `listed` clears only when a row
  with media is returned (`rs/moq-hls/src/export/segments.rs:603-607`, `:661-664`), so after
  yielding leading gap rows `skips()` (`:681`) still skips an expired row and yields the next;
  `moq-cli`'s recorder then fails with `missed segments 3 to 3`
  (`rs/moq-cli/src/hls/record.rs:134-140`). Clear `listed` whenever `peek` or `next` returns any
  row. Test a window of gap, gap, expired, retained. Caused by
  [moq-dev/moq#9590](https://github.com/moq-dev/moq/pull/9590) (found by reviewer).
- **A missed group changes an HLS segment's membership.** `Grid` marks a segment whole once an
  earlier segment was seen (`rs/moq-hls/src/export/grid.rs:477`, `before.is_some()`), but the
  watcher reads groups with `poll_next_group` (`rs/moq-hls/src/export/rendition.rs:2565`), which
  skips Ordered gaps silently (they surface only as `Item::Gap` from `poll_next_item`), and
  `rendition.rs:2234` drops untimed groups too. On a 2 s grid an edge that misses the group at
  2.0 s lists segment 1 as one group while a complete edge lists two at the same URL, so caches
  serve different bytes under one URL. Read groups through `poll_next_item`, and on an ordered gap
  verdict or a skipped untimed group, mark not whole every segment the missing group could change:
  each segment it could itself belong to (an off-grid group before a line can belong to the next
  segment when its successor starts past it), and each segment holding a group still pending
  placement at the gap, since the missing group may have been that group's true successor
  (`rs/moq-hls/src/export/grid.rs:307`). Only segments whose full membership is proven are listed. Timed group keys are timestamps, so
  unused values between two keys are not loss: never infer a gap from key arithmetic. Test one
  dropped group, one normal timestamp jump, a lost group that starts before a line and belongs
  to the segment after it, and a lost group that was a pending predecessor's true successor. Caused by
  [moq-dev/moq#9700](https://github.com/moq-dev/moq/pull/9700) (found by reviewer).
- **A publisher clock can panic playlist rendering.** `Clock::wall_clock` bounds a segment start
  only by `Wall`'s range (`rs/hang/src/catalog/clock.rs:95`), so a catalog wall near the end of
  that range makes `pdt + segment.duration` panic through `Wall`'s `Add`
  (`rs/kio/src/clock/wall.rs:72`) at `rs/moq-hls/src/export/playlist.rs:120` and
  `rs/moq-cli/src/hls/record.rs:523` and `:543`. Use `checked_add` in all three, so an
  out-of-range end restates the next PDT instead. A peer's catalog is hostile input, so this is a
  remote panic. Caused by [moq-dev/moq#9700](https://github.com/moq-dev/moq/pull/9700) (found by
  reviewer).
- **The HLS media-timing test reads the host clock.** `a_segment_is_timed_by_its_media`
  (`rs/moq-hls/src/export/mod.rs:2476`) runs on an unpaused `#[tokio::test]` and calls
  `until_listed`, whose 10 ms `kio::clock::sleep` (`mod.rs:1643`) exits the process under
  `KIO_DENY_HOST_TIMERS=1` (`rs/justfile:386`) whenever fewer than six segments are listed at the
  first check. Use `#[tokio::test(start_paused = true)]` like every other `until_listed` caller.
  Caused by [moq-dev/moq#9700](https://github.com/moq-dev/moq/pull/9700) (found by reviewer).
- **A transcode rung cancels its fills when media ends before the catalog.** The live path sends
  only a bool when it ends (`rs/moq-transcode/src/rung.rs:234`); `fetches` breaks on it
  (`rung.rs:637`) and drains only if retired or `rung.ending` fired (`rung.rs:649`), else
  `tasks.shutdown()` (`rung.rs:687`) cancels in-flight history fills and the track then finishes
  cleanly (`rung.rs:250`). The CLI publisher finishes media before its catalog, so a reader can
  lose a group it already holds. Send the live path's outcome over the watch channel and drain
  when it finished cleanly. Test media finishing before the catalog. Caused by
  [moq-dev/moq#9706](https://github.com/moq-dev/moq/pull/9706) (found by reviewer).

Public API: none. Wire: none.

