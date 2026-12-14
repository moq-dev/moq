# [M] moq-tokio's bufferbloat receive-credit test times out in a full run

## Goal

Find and fix why `receive_credit::bufferbloat_is_not_a_stuck_window` can time out waiting for a group. Keep the check that every frame arrives intact, the shaper throttles the sender, and the receiver evicts no streams.

## Plan

During local Linux x86_64 `just ci` for [moq-dev/moq#11610](https://github.com/moq-dev/moq/pull/11610), `next_group` timed out at `rs/moq-tokio/tests/integration/receive_credit.rs:229` after 11.176 s of test time. The same binary with `MOQ_SHAPER_SEED=1797233153887735469` passed alone in 1.96 s. The test runs on Tokio over loopback UDP, outside the simulator changed in that PR.

Reproduce with that seed and delays in the test's own driver or shaper. Trace the stream and round waiting for a group, queue drops, and sender and receiver credit to distinguish delayed socket service from a stuck window. Fix the cause and verify the regression fails before the fix without retries or a longer timeout.
