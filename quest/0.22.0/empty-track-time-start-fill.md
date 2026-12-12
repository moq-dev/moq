# [S] Ask a live fill handler for Start::Time on an empty own-publisher track

## Goal

A `Start::Time` subscription on an empty own-publisher track with a live `track::Requests` handler asks that handler (floor 0) instead of waiting for a live group, unblocking cold `moq-transcode` tracks (and `moq.pro`'s transcriber, formerly `rs/moq-transcribe`).

Non-goals: changing relay copies, which must keep waiting on upstream to place times.

## Plan

Imported 2026-12-06 from [moq-dev/moq#10888](https://github.com/moq-dev/moq/issues/10888).

Root cause verified on `main`: in `rs/moq-net/src/model/subscription/window.rs:1255-1280, 1444-1489`, `Window::place_range` calls `start()`, which returns `Placed::Waiting` when the track holds no groups, leaving `looking: None`. Even `unresolved()` returns `None` when `holdings.next_start(0)` is `None`. Consequently `Cursor::look_up_pass` never queues a `FillGroups` time start for an empty track, forcing the former `rs/moq-transcribe` ([moq-dev/moq#10858](https://github.com/moq-dev/moq/pull/10858), now moving to `moq.pro`) and `moq-transcode` (`rs/moq-transcode/src/rung.rs`) to work around it by publishing a dummy group first.

Steps:
- Reproduce with the minimal test from `#10888`: create a track, take `requests()`, subscribe with `Range::from(Start::Time(t)).with_end(t)`, and poll `requested_fill()`.
- Allow an own-publisher track with a live fill handler to issue a floor-0 time-start lookup when no group is held yet, while ensuring relay copies (`anchors.received()`) keep waiting on upstream.
- Check `js/net` for the same behavior and update in parity if applicable; remove the stand-in group workaround in `rs/moq-transcode/src/rung.rs` (`a_time_start_inside_a_group_serves_the_group_containing_it`) if appropriate.

Public API: none. Wire: none.

## Closes

- [#10888](https://github.com/moq-dev/moq/issues/10888)
