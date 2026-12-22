# [S] Speed up the moq-srt slow publisher clock test

## Goal

`server::test::semantic_export_follows_a_slow_publisher_clock`
(`rs/moq-srt/src/server/test.rs:559`) finishes well under nextest's 30 s slow
mark on a loaded Mac, and still fails when the egress's `follow` correction
(`rs/moq-srt/src/server.rs:912`) is removed. No higher timeout and no retry.

## Plan

Decided 2026-12-21 (maintainer, `/quest-import`): ✅ make the export cheaper
before touching the test (rejected: a higher timeout or a retry).

The test took 18 to 53 s alone on a mostly idle Mac (debug build, `6ab68cfb83`)
and was killed at 60 s in a full workspace run. `slow_export_lag(2)` sends two
hours of one-second frames through the real export on a paused clock, so the
cost is CPU, not waiting. Nobody has profiled it: do that first, and record
retired instructions, which hold steady on a shared host.

1. Make each export step cheaper. Start with `lead()`
   (`rs/moq-mux/src/jitter.rs:2271`): every call copies a track's history of up
   to 300 entries and sorts it, several times per frame, in production too. The
   history changes only where a lead is recorded or removed, so keep the median
   from there. Results must stay identical.
2. Then cut timer wakeups that release nothing.
3. Shorten the simulation only if the broken variant still fails. The release
   clock takes a couple of hours to settle, so check this rather than assume it.

Record before and after for the test, and the failure with `follow` removed.

Public API: none. Wire: none.

## Closes

- [#12871](https://github.com/moq-dev/moq/issues/12871)
