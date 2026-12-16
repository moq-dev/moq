# [XS] Make wide-delay tune-in pre-deadline assertion deterministic

## Goal

`play::media::tests::a_wide_delay_observes_the_whole_tune_in_burst` deterministically verifies both full-burst live-edge scheduling and pre-deadline non-presentation regardless of decoder-startup timing.

## Plan

Imported 2026-12-15. Failed on [PR #11764's merge queue run](https://github.com/moq-dev/moq/actions/runs/49539016246/job/152522890681) at `rs/moq-cli/src/play/media.rs:2760` (`nothing is due before its delay`).

The test publishes 61 frames 33 ms apart (1980 ms span) with a 2 s delay, leaving only 20 ms before frame 0 is due. Although it calls `tokio::time::pause()`, `Sink::open` or `Video::run` can auto-advance paused Tokio time by >=20 ms before `recorder.present(&media)` samples the current clock at the end of the test.

- Capture where paused Tokio time advances (between `landed`, `Sink::open`, `Video::run`, and `recorder.present`) and reproduce the >=20 ms advance.
- Assert pre-deadline non-presentation at a controlled instant strictly before frame 0's deadline (without relying on decoder startup taking <20 ms of paused-clock auto-advance), while keeping the 61-frame full-burst live-edge scheduling assertion (`schedule.due(last) == Some(landed.saturating_add(delay))`).

Public API: none. Wire: none.

## Closes

- [#12013](https://github.com/moq-dev/moq/issues/12013)
