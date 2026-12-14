# [S] moq-tokio's QUIC driver counts oversized data sends

## Goal

An operator running the tokio QUIC backend can see how many data datagrams the
route refused with `EMSGSIZE` (MTU probes excluded), as moq-uring already
reports through `metrics::Snapshot::tx_oversized` and the relay's
`moq_relay_uring_tx_oversized_total`. Today moq-tokio only logs them, through a
warning rate-limited to once a minute and shared with every other send error,
so other send errors in the same minute can hide a burst of them.

## Plan

From [moq-dev/moq#11559](https://github.com/moq-dev/moq/pull/11559), which
classifies probes in both drivers (`Payload` in
`rs/moq-tokio/src/quic/driver/runtime/mod.rs`) but counts only in moq-uring,
because moq-tokio's driver has no metrics surface of its own.

Decided 2026-12-13 (maintainer, `/quest-run`): ✅ expose the oversized data send count as an endpoint-level counter on `moq-tokio` (matching `moq-uring`'s socket-wide count, read from the endpoint or server handle) and export it in `moq-relay` next to its uring series (rejected: per-connection field on `moq-net` `transport::Wire` and JS; log-only without API).

- Count in `send_failed` before the log throttle, for every non-probe
  `EMSGSIZE`, counting each GSO segment.
- Expose the count as an endpoint-level counter on `moq-tokio`, and have
  `moq-relay` export it next to its uring series.

Public API: additive endpoint-level counter on `moq-tokio` only. Wire: none.
