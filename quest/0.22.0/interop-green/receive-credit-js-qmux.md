# [S] Keep the JavaScript QMux partial-frame eviction test deterministic

## Goal

`just test js-peers` reliably exercises priority eviction in `javascript_partial_frame_gives_way_qmux` even on one core. Preserve the check that the partial frame reports `Evicted` and that the low track keeps delivering afterward.

## Plan

Two single-core runs during [moq-dev/moq#11734](https://github.com/moq-dev/moq/pull/11734) failed at `rs/moq-tokio/tests/integration/receive_credit.rs:863` with `moq-lite-06: old` after the high frame arrived. The first run used the original datagram harness with a delay in its separate test process. The second used manual clocks there. The Tokio QUIC case passed both times.

Pin `just test js-peers` to one available core with `taskset`. Trace the low frame's expiry and credit eviction through the QMux peers before changing the test. Keep production bounds and the specific eviction assertion intact.
