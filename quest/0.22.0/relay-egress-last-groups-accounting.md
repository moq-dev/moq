# [M] Reproduce and fix real-QUIC relay egress under-counting on finished groups

## Goal

Reproduce the two-relay real-QUIC/WebTransport egress under-counting reported in [#11142](https://github.com/moq-dev/moq/issues/11142) (`Traffic.bytes` stopping short on the last finished groups a subscriber read), fix the root cause in the real-QUIC acknowledgment and delivery accounting path if still present on `main`, and land a real-QUIC two-relay regression test verifying `Traffic.bytes` counts every acknowledged group before a subscriber goes quiet or disconnects.

## Plan

Imported 2026-12-08 from [moq-dev/moq#11142](https://github.com/moq-dev/moq/issues/11142). Placed in `0.22.x` as a Wave 1 patch-safe billing-accuracy bug fix.

Verified state on `main`:
- Reported on `258d32ca57` with two relays (B dialing A, customer publisher on A sending 8 finished 1000-byte single-frame groups one at a time, viewer on B over WebTransport reading all 8 groups): ingress counters recorded `8000` on both relays, while publisher-side egress `Traffic.bytes` stayed at `5000` (missing the last 3 groups) on both moq-lite-06 and moq-lite-07, even 15 s after the viewer read the last frame and after disconnect.
- Code inspection on `main` shows `GroupServe` (`rs/moq-net/src/lite/publisher.rs:7366-7414`) stays in `GroupState::Closed` until `writer.poll_closed` resolves (`rs/moq-net/src/coding/writer.rs:304-309` calls `poll_settle`, `stream.poll_closed`, then `settle`), and `kuic` (`rs/kuic/src/connection/streams/state.rs:1128-1180, 1607-1614`; `send.rs:703-721`) wakes `Wait::Acked` and `Wait::End`. So the reporter's guessed cause in `coding/writer.rs` does not obviously hold by inspection alone.
- However, `rs/moq-net/tests/integration/egress_stats.rs` runs only over in-memory `connect_mock` (where `poll_acked` is immediately ready), with no real-QUIC (`kuic` / `moq-tokio` / `moq-uring`) or two-relay egress-billing test.
- [moq-dev/moq#10949](https://github.com/moq-dev/moq/pull/10949) (`d5da402aab`) refactored `rs/moq-tokio/src/quic/web/send.rs` and `rs/moq-uring/src/quic/web/send.rs` after `258d32ca57`, and open PR [moq-dev/moq#11070](https://github.com/moq-dev/moq/pull/11070) only adds per-track stats without testing real-QUIC egress.

Implementation guidance:
- First write a real-QUIC two-relay integration test matching the exact reproduction in [#11142](https://github.com/moq-dev/moq/issues/11142) (two relays with B dialing A, publisher on A sending 8 finished 1000-byte groups across moq-lite-06 and moq-lite-07, WebTransport viewer on B reading all 8 groups, checking `Traffic.bytes` both while the viewer sits idle and after disconnect).
- If it reproduces on `main`, trace the real-QUIC ack/close wakeup path across `kuic`, `moq-tokio` (`quic/web/send.rs`, `quic/driver/send.rs`), `moq-uring`, `moq-net` (`coding/writer.rs`, `lite/publisher.rs`), and `moq-relay` stats draining/flushing (including checking whether any stats batching or stream-close wake is dropped) and fix the root cause.
- If `#10949` already resolved it, verify against `258d32ca57` (to be sure the test reproduces the original bug) and land the real-QUIC two-relay regression test on `main`.

## Impact

- Add `observe_acks` to kuic send streams and the kixel-net poll transport trait re-exported by moq-net. Both WebTransport adapters support it.
- No wire changes.

## Closes

- [#11142](https://github.com/moq-dev/moq/issues/11142)
