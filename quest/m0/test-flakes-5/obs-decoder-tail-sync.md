# [S] Synchronize OBS reordered-tail test on held frames

## Goal

The "media breaks preserve decoder tail and subscription ownership" scenario in
`cpp/obs/test/moq-source-test.cpp` passes reliably in local runs and Nightly
without racing the decode thread, fixed at its synchronization root cause
rather than by raising timeouts or retrying.

## Plan

Split out from [OBS source moq-video rewrite](/quest/m3/obs-moq-video/source.md)
(decided 2026-11-29, maintainer, on
[moq-dev/moq#9992](https://github.com/moq-dev/moq/pull/9992)) so Nightly
stabilizes independently of the XL decoder rewrite.

In `cpp/obs/test/moq-source-test.cpp` (`media breaks preserve decoder tail and
subscription ownership`), the test sets `g_reorder_delay = 2`, waits for
`g_output_frames > 0`, and then locks `ctx->mutex` and asserts `pending > 0`
on `state->held.size()`. By the time the test thread acquires the mutex, the
decode thread can already have drained the reordered pictures, failing
`pending > 0` and the checks after it (observed failing 1 in 3 local runs).

Fix the test synchronization so it waits deterministically on held frames
(or blocks the decode drain until the boundary is injected) instead of racing
after the first output frame. Reproduce before fixing and run repeated local
iterations of the OBS test suite (`just test obs` / `cpp/obs` sanitizer suite)
to confirm the flake is gone.

Public API: none. Wire: none.

## Related

- [Replace OBS source FFmpeg video decoding with moq-video](/quest/m3/obs-moq-video/source.md) - keeps reordered-tail coverage once the decoder moves to moq-video
