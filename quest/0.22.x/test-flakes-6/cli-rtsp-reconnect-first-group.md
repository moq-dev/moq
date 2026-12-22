# [M] moq-cli: every_rtsp_session_is_a_fresh_broadcast returns Stream(Internal) on first video group

## Goal

Fix the RTSP importer or relay lifecycle race that causes `integration::rtsp::every_rtsp_session_is_a_fresh_broadcast` to receive `Stream(Internal)` from `track.recv_group()` on the first video group.

Non-goals: raising `TIMEOUT` in `rs/moq-cli/src/integration/rtsp.rs`, adding retries, or assuming a shared cause with [#10788](https://github.com/moq-dev/moq/issues/10788) without trace proof.

## Plan

Imported 2026-12-20 from [moq-dev/moq#12767](https://github.com/moq-dev/moq/issues/12767) into the open [test-flakes-6](/quest/0.22.x/test-flakes-6/README.md) epic (observed during local Linux `just ci` on [moq-dev/moq#12751](https://github.com/moq-dev/moq/pull/12751) while the activity benchmark ran concurrently).

Observed failure: `every_rtsp_session_is_a_fresh_broadcast` failed after 10.437 s at `rs/moq-cli/src/integration/rtsp.rs:127-130`: the catalog arrived and the video subscription succeeded, then `track.recv_group()` returned `Err(Stream(Internal))`. The test runs three successive RTSP sessions (`rtsp.rs:178-196`: initial PLAY, RTP clock reset redial, and camera restart reconnect), invokes `next_broadcast` for each without distinguishing which session failed, and reads the importer's `stderr` only after `child.kill()` on success (`rtsp.rs:156-161,197-198`).

Decided 2026-12-22 (maintainer): ✅ land the diagnostics from [moq-dev/moq#12896](https://github.com/moq-dev/moq/pull/12896) and wait for the failure to recur with them (rejected: hunting for it now with injected delays; dropping the quest). A failure anywhere in the test now names the session and prints all of the importer's stderr, including why each subscription ended. Runs on `azure-arm` did not reproduce it. Gating the announcement on the first group was tried and reverted: the importer already writes that group first, and the gate broke audio-only imports.

Approach, once a failure is logged:

1. Trace which session and hop (RTSP importer teardown or remint, relay cache eviction or route takeover, or subscriber track open) closes the video track with `Stream(Internal)` after the catalog arrives.
2. Fix that race without increasing the 10 s timeout or adding retries, and add a deterministic regression test (a paused or simulated clock where it applies) that fails before the fix.

Public API: none. Wire: none.

## Waiting

- moq-dev/moq: the test fails again with its session label and importer stderr kept. Check failed `main`, queue and Nightly runs, and open issues, for `every_rtsp_session_is_a_fresh_broadcast`.

## Closes

- [#12767](https://github.com/moq-dev/moq/issues/12767)

## Related

- [moq-cli: ts_passthrough_crosses_a_relay_through_a_flagged_jump flakes on first group](/quest/0.22.x/test-flakes-6/cli-ts-passthrough-first-group.md) - separate MPEG-TS first-group flake (#10788) seen in the same run; do not assume a shared cause without trace proof
