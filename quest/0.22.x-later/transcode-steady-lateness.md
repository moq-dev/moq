# [S] Exclude cold-join catch-up and fetch batches from Rendition::lateness

## Goal

Change `moq-transcode`'s `Rendition::lateness()` in place to measure steady-state live-frame encode lateness only (excluding pre-open cold-join catch-up bursts and on-demand `Pipeline::transfer` fetch batches) so `Rendition::lateness().p99()` works reliably as a live encoder overload signal, without adding duplicate lateness APIs or changing wire output.

## Plan

Imported 2026-12-07 from [moq-dev/moq#11068](https://github.com/moq-dev/moq/issues/11068). Placed in `0.22.x-later` as Wave 2 patch-safe telemetry accuracy.

Decided 2026-12-07 (maintainer, `/quest-import` of [#11068](https://github.com/moq-dev/moq/issues/11068)):
- ✅ Change `Rendition::lateness()` in place to report steady-state live frames only (rejected: keeping `Rendition::lateness()` as total and adding a second `Rendition::live_lateness()` method).

Verified state on `main`:
- `rs/moq-transcode/src/active.rs:126-133`: `Rendition::lateness(&self)` returns one combined `Lateness` histogram across all pipelines.
- `rs/moq-transcode/src/feed.rs:35-41, 351-369` (`CAPACITY = 128`) decodes the cached current GOP at decoder speed and stamps `ready: kio::clock::now()` before `rung.rs:1354-1371` lazily opens the encoder on the first frame, so encoder initialization time and cached GOP catch-up inflate `ready.elapsed()`.
- `rs/moq-transcode/src/rung.rs:1175-1276` (`Pipeline::transfer`, the on-demand fetch path) stamps `Instant::now()` on every decoded picture in the fetched group `Vec` before encoding them serially and records them into the same `lateness` histogram.
- `rs/moq-transcode/src/active/lateness.rs:27-41`: `p99()` takes nearest-rank p99 over `since()`, so >1% catch-up or fetch frames in a 10 s window inflate p99 to full batch/open duration.

Implementation guidance:
- Stop recording `Pipeline::transfer` fetch-batch frames into `Rendition::lateness()` (pass `None` for lateness on the fetch path while keeping frame/byte production counts intact).
- Exclude cold-join catch-up frames from `Rendition::lateness()` until the encoder has opened and drained the initial cached burst (for example marking frames from the initial catch-up / pre-open queue as catch-up rather than steady-state live).
- Update `Rendition::lateness()` rustdoc (`rs/moq-transcode/src/active.rs:126-133`) and add tests verifying neither cold-join encoder open/catch-up nor `Pipeline::transfer` fetch batches inflate `Rendition::lateness().p99()`, while sustained live encode overload still raises `p99()`.

Public API: behavior and doc update to existing `Rendition::lateness()` (no signature change). Wire: none.

## Closes

- [#11068](https://github.com/moq-dev/moq/issues/11068)
