# [M] moq-cli: every_rtsp_session_is_a_fresh_broadcast returns Stream(Internal) on first video group

## Goal

Identify which RTSP reconnect session fails and fix the underlying RTSP importer or relay lifecycle race that causes `integration::rtsp::every_rtsp_session_is_a_fresh_broadcast` to receive `Stream(Internal)` from `track.recv_group()` on the first video group, while also surfacing the failing session and importer stderr on failure.

Non-goals: raising `TIMEOUT` in `rs/moq-cli/src/integration/rtsp.rs`, adding retries, or assuming a shared cause with [#10788](https://github.com/moq-dev/moq/issues/10788) without trace proof.

## Plan

Imported 2026-12-20 from [moq-dev/moq#12767](https://github.com/moq-dev/moq/issues/12767) into the open [test-flakes-6](/quest/0.22.x/test-flakes-6/README.md) epic (observed during local Linux `just ci` on [moq-dev/moq#12751](https://github.com/moq-dev/moq/pull/12751) while the activity benchmark ran concurrently).

Observed failure: `every_rtsp_session_is_a_fresh_broadcast` failed after 10.437 s at `rs/moq-cli/src/integration/rtsp.rs:127-130`: the catalog arrived and the video subscription succeeded, then `track.recv_group()` returned `Err(Stream(Internal))`. The test runs three successive RTSP sessions (`rtsp.rs:178-196`: initial PLAY, RTP clock reset redial, and camera restart reconnect), invokes `next_broadcast` for each without distinguishing which session failed, and reads the importer's `stderr` only after `child.kill()` on success (`rtsp.rs:156-161,197-198`).

Approach:

1. Improve failure diagnostics in `rs/moq-cli/src/integration/rtsp.rs` so panics identify which of the three sessions failed and include captured importer `stderr` (killing/draining the child log on failure rather than only at line 198).
2. Reproduce with `just rs test -p moq-cli --bin moq every_rtsp_session_is_a_fresh_broadcast` (slowing the code under test with `taskset` or targeted delays if timing-sensitive; never load host CPU). Trace which session and hop (RTSP importer broadcast teardown/remint, relay cache/origin eviction or route takeover, or subscriber track open) closes the video track with `Stream(Internal)` after delivering the catalog.
3. Fix the demonstrated lifecycle race without increasing the 10 s timeout or adding retries, and add a deterministic regression test (preferring a paused or simulated clock where applicable per [test-flakes-6](/quest/0.22.x/test-flakes-6/README.md)) that fails before the fix and passes after.

Public API: none. Wire: none.

## Closes

- [#12767](https://github.com/moq-dev/moq/issues/12767)

## Related

- [moq-cli: ts_passthrough_crosses_a_relay_through_a_flagged_jump flakes on first group](/quest/0.22.x/test-flakes-6/cli-ts-passthrough-first-group.md) - separate MPEG-TS first-group flake (#10788) seen in the same run; do not assume a shared cause without trace proof
